//! One board console. Only its BSP task reads history and awaits TX.
//! IRQs and panic output borrow the same reserved registers for short accesses.
use crate::{
    arch::{self, Uart},
    drivers::DeviceTimer,
    log::HISTORY,
};
use core::{cell::Cell, fmt::Arguments, pin::pin};
use embassy_futures::select::{Either, select};
use embedded_io_async::{ErrorKind, ErrorType, Write};
use kernel_devices::driver::{Driver, bind};
use kernel_interrupts::{IrqMutex, IrqSignal};
use kernel_log::{Cursor, Lost};
use kernel_time::Timer;
use spin::Once;

// Nominally one second. The shutdown budget covers the entire backlog.
const DRAIN_TICKS: u64 = 100;

struct Reservation {
    port: IrqMutex<Uart>,
    irq: IrqMutex<Option<u32>>,
}
static UART: Once<Reservation> = Once::new();
static TX: IrqSignal = IrqSignal::new();
static NEW_RECORD: IrqSignal = IrqSignal::new();

pub fn reserve(port: Uart, irq: Option<u32>) {
    UART.call_once(|| Reservation {
        port: IrqMutex::new(port),
        irq: IrqMutex::new(irq),
    });
}
pub fn notify() {
    NEW_RECORD.raise()
}
pub fn interrupt() {
    if UART.get().is_some_and(|r| r.port.with(Uart::acknowledge)) {
        TX.raise()
    }
}

pub fn emergency(args: Arguments) {
    if let Some(r) = UART.get() {
        r.port.try_with(|p| p.emergency(args));
    }
}

struct Serial(&'static IrqMutex<Uart>);
struct Writer(&'static IrqMutex<Uart>);

impl Driver for Serial {
    const NAME: &'static str = "serial";
    type Resources = &'static Reservation;
    type Interface = Writer;
    type Error = ErrorKind;
    async fn start(r: Self::Resources, _: &impl kernel_devices::Timer) -> Result<Self, ErrorKind> {
        let irq = r.irq.with(Option::take).ok_or(ErrorKind::Unsupported)?;
        if !r.port.with(Uart::prepare) || !arch::route_uart(irq) {
            return Err(ErrorKind::Unsupported);
        }
        Ok(Self(&r.port))
    }
    fn interface(&self) -> Writer {
        Writer(self.0)
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        self.0.with(Uart::stop);
        TX.clear_waker();
        NEW_RECORD.clear_waker();
    }
}

impl ErrorType for Writer {
    type Error = ErrorKind;
}
impl Write for Writer {
    // No software buffering. Each write awaits its hardware interrupt.
    async fn flush(&mut self) -> Result<(), ErrorKind> {
        Ok(())
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<usize, ErrorKind> {
        if bytes.is_empty() {
            return Ok(0);
        }
        Ok(transmit(&TX, || self.0.with(|p| p.queue(bytes))).await)
    }
}

// The IRQ may arrive between releasing the port and polling wait(). A
// full FIFO also needs a wakeup, but must not report a zero-length write.
async fn transmit(ready: &IrqSignal, mut submit: impl FnMut() -> usize) -> usize {
    loop {
        let n = submit();
        ready.wait().await;
        if n > 0 {
            return n;
        }
        embassy_futures::yield_now().await;
    }
}

async fn pump(
    timer: &'static Timer,
    closing: &Cell<bool>,
) -> Result<(), alloc::boxed::Box<dyn core::error::Error>> {
    let r = UART.get().ok_or(ErrorKind::NotFound)?;
    let (_owner, mut writer) = bind::<Serial>(r, &DeviceTimer(timer), async |_| Ok(())).await?;
    let mut cursor = Cursor::default();
    let mut first = true;
    loop {
        let record = match HISTORY.read(&mut cursor) {
            Ok(None) if closing.get() => return Ok(()),
            Ok(None) => {
                NEW_RECORD.wait().await;
                continue;
            }
            Ok(Some(record)) => record,
            Err(Lost(n)) => kernel_log::Record::new(
                log::Level::Warn,
                "console",
                format_args!("log: lost {n} records\n"),
            ),
        };
        let send = async {
            writer.write_all(record.message.as_bytes()).await?;
            if record.truncated {
                writer.write_all(b" [truncated]\n").await?;
            }
            Ok::<_, ErrorKind>(())
        };
        match select(send, timer.sleep(DRAIN_TICKS)).await {
            Either::First(result) => result?,
            Either::Second(()) => return Err(ErrorKind::TimedOut.into()),
        }
        if first && !record.message.is_empty() {
            first = false;
            crate::logln!("uart: TX interrupt received");
        }
        embassy_futures::yield_now().await;
    }
}

/// The console has no power to delay other drivers or fail the workload.
/// After work completes give pending output one bounded drain before reset.
pub async fn run<T>(timer: &'static Timer, work: impl Future<Output = T>) -> T {
    let closing = Cell::new(false);
    let mut work = pin!(work);
    let mut service = pin!(pump(timer, &closing));
    match select(&mut service, &mut work).await {
        Either::First(status) => {
            if let Err(err) = status {
                ::log::warn!("console offline: {err}");
            }
            work.await
        }
        Either::Second(result) => {
            closing.set(true);
            notify();
            match select(service, timer.sleep(DRAIN_TICKS)).await {
                Either::First(Ok(())) => {}
                Either::First(Err(err)) => ::log::warn!("console offline: {err}"),
                Either::Second(()) => ::log::warn!("console drain timed out"),
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::{Context, Poll, Waker};

    #[test]
    fn idle_polls_do_not_write_again_and_full_fifo_waits_for_irq() {
        let irq = IrqSignal::new();
        let calls = Cell::new(0);
        let mut tx = pin!(transmit(&irq, || {
            let n = calls.get();
            calls.set(n + 1);
            n * 8
        }));
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..3 {
            assert!(tx.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(calls.get(), 1);
        irq.raise();
        for _ in 0..3 {
            assert!(tx.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(calls.get(), 2);
        irq.raise();
        assert_eq!(tx.as_mut().poll(&mut cx), Poll::Ready(8));
    }

    #[test]
    fn irq_before_wait_is_not_lost() {
        let irq = IrqSignal::new();
        let mut tx = pin!(transmit(&irq, || {
            irq.raise();
            16
        }));
        assert_eq!(
            tx.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(16)
        );
    }
}
