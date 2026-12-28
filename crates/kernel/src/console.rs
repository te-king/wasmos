//! One board console. Only its BSP task reads history and awaits TX.
//! IRQs and panic output borrow the same reserved registers for short accesses.
use crate::{
    arch::{self, Uart},
    drivers::DeviceTimer,
    log::HISTORY,
};
use core::{
    cell::Cell,
    fmt::Arguments,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
};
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
static TX_SEEN: AtomicBool = AtomicBool::new(false);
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
        TX_SEEN.store(true, Ordering::Relaxed);
        TX.raise()
    }
}

pub fn emergency(args: Arguments) {
    if let Some(r) = UART.get() {
        r.port.try_with(|p| p.emergency(args));
    }
}

struct Serial(&'static IrqMutex<Uart>, &'static Timer);
struct Writer {
    port: &'static IrqMutex<Uart>,
    timer: &'static Timer,
}

impl Driver for Serial {
    const NAME: &'static str = "serial";
    type Resources = (&'static Reservation, &'static Timer);
    type Interface = Writer;
    type Error = ErrorKind;
    async fn start(
        (r, timer): Self::Resources,
        _: &impl kernel_devices::Timer,
    ) -> Result<Self, ErrorKind> {
        let irq = r.irq.with(Option::take).ok_or(ErrorKind::Unsupported)?;
        if !r.port.with(Uart::prepare) || !arch::route_uart(irq) {
            return Err(ErrorKind::Unsupported);
        }
        Ok(Self(&r.port, timer))
    }
    fn interface(&self) -> Writer {
        Writer {
            port: self.0,
            timer: self.1,
        }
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
    // Only used during shutdown. Neither UART promises an IRQ when
    // the last stop bit leaves the shift register. Sleep between checks.
    async fn flush(&mut self) -> Result<(), ErrorKind> {
        if self
            .timer
            .within(DRAIN_TICKS, || self.port.with(Uart::drained))
            .await
        {
            Ok(())
        } else {
            Err(ErrorKind::TimedOut)
        }
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<usize, ErrorKind> {
        if bytes.is_empty() {
            return Ok(0);
        }
        Ok(transmit(&TX, || self.port.with(|p| p.queue(bytes))).await)
    }
}

// The IRQ may arrive between releasing the port and polling wait(). A
// full FIFO also needs a wakeup, but must not report a zero-length write.
async fn transmit(ready: &IrqSignal, mut submit: impl FnMut() -> usize) -> usize {
    loop {
        let n = submit();
        if n > 0 {
            return n;
        }
        // Signals can be coalesced or left over from an earlier burst.
        // Always recheck hardware before reporting progress.
        ready.wait().await;
        embassy_futures::yield_now().await;
    }
}

async fn pump(
    timer: &'static Timer,
    closing: &Cell<bool>,
) -> Result<(), alloc::boxed::Box<dyn core::error::Error>> {
    let r = UART.get().ok_or(ErrorKind::NotFound)?;
    let (_owner, mut writer) =
        bind::<Serial>((r, timer), &DeviceTimer(timer), async |_| Ok(())).await?;
    let mut cursor = Cursor::default();
    let mut first = true;
    loop {
        let record = match HISTORY.read(&mut cursor) {
            Ok(None) if closing.get() => {
                writer.flush().await?;
                return Ok(());
            }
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
        if first && TX_SEEN.load(Ordering::Relaxed) {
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
    fn accepted_bytes_do_not_need_a_completion_irq() {
        for n in [1, 3, 16] {
            let irq = IrqSignal::new();
            assert_eq!(
                embassy_futures::poll_once(transmit(&irq, || n)),
                Poll::Ready(n)
            );
        }
    }

    #[test]
    fn full_fifo_waits_for_irq_and_rechecks_room() {
        let irq = IrqSignal::new();
        let calls = Cell::new(0);
        let mut tx = pin!(transmit(&irq, || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 { 8 } else { 0 }
        }));
        let mut cx = Context::from_waker(Waker::noop());
        for expected in [1, 2] {
            for _ in 0..3 {
                assert!(tx.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(calls.get(), expected);
            irq.raise();
            assert!(tx.as_mut().poll(&mut cx).is_pending()); // cooperative yield
        }
        assert_eq!(tx.as_mut().poll(&mut cx), Poll::Ready(8));
    }

    #[test]
    fn irq_between_submit_and_wait_is_not_lost() {
        let irq = IrqSignal::new();
        let mut full = true;
        let mut tx = pin!(transmit(&irq, || {
            if full {
                full = false;
                irq.raise();
                0
            } else {
                1
            }
        }));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(tx.as_mut().poll(&mut cx).is_pending());
        assert_eq!(tx.as_mut().poll(&mut cx), Poll::Ready(1));
    }
}
