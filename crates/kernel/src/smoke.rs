//! Embedded guest, clock and live entropy checks for the default boot smoke test.

use crate::{CpuId, Error, drivers, logging, run, work};
#[cfg(any(feature = "virtio-rng", feature = "edu"))]
use kernel_devices::pci::{self, driver};
use kernel_devices::pci::{PciRoot, driver::Devices};
use kernel_time::Timer;

const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

pub(super) async fn run(
    timer: &'static Timer,
    pci: Option<PciRoot>,
    ready: alloc::vec::Vec<CpuId>,
) -> Result<run::Completed, Error> {
    let first_ap = ready.get(1).copied();
    // Start the shutdown budget only when the cancellation path polls it.
    const SHUTDOWN_TICKS: u64 = 100;
    // Compile once before starting live devices. Run at most two stores,
    // one here and one on the first available AP.
    let program = kernel_wasm::Program::compile(WSHELL).map_err(|error| Error::Guest {
        cpu: CpuId::BSP,
        error,
    })?;
    let mut devices = drivers::start(timer, pci).await.map_err(Error::Driver)?;
    let checks = checks(timer, &devices);
    let remote = run::supervise(
        async || devices.next_failure().await,
        shell(program.clone(), timer),
        || {
            first_ap
                .map(|cpu| {
                    let mailbox = work::mailbox(cpu).ok_or(Error::Cancelled { cpu })?;
                    run::Remote::spawn(cpu, mailbox, shell(program, timer))
                })
                .transpose()
        },
        checks,
        async { timer.sleep(SHUTDOWN_TICKS).await },
    )
    .await?;
    Ok(run::Completed { ready, remote })
}

/// Each shell gets the kernel log and the shared tick clock.
struct Services<'a>(&'a Timer);

impl kernel_wasm::Host for Services<'_> {
    fn print(&self, text: &str) {
        logging::guest(text);
    }

    async fn sleep(&self, ticks: u64) {
        self.0.sleep(ticks).await;
    }
}

async fn shell(program: kernel_wasm::Program, timer: &Timer) -> Result<(), kernel_wasm::Error> {
    program.run(&Services(timer)).await
}

// Clone the selected interface now so the supervisor can mutably poll
// the live devices throughout the checks.
fn checks(
    timer: &'static Timer,
    _devices: &Devices<drivers::Capabilities>,
) -> impl Future<Output = Result<(), drivers::Error>> + use<> {
    #[cfg(feature = "virtio-rng")]
    let entropy = _devices.first_interface(|caps| caps.entropy.as_ref());
    async move {
        let mut seen = [0; 3];
        for tick in &mut seen {
            timer.next_tick().await;
            *tick = kernel_time::now();
        }
        log::info!("timer: ticks {seen:?}");
        #[cfg(feature = "virtio-rng")]
        if let Some(reader) = entropy {
            const READ_TICKS: u64 = 500;
            let address = reader.address;
            check_entropy(reader, timer.sleep(READ_TICKS)).await?;
            log::info!("rng: {address} post-start read passed");
        }
        Ok(())
    }
}

#[cfg(feature = "virtio-rng")]
async fn check_entropy<R: embedded_io_async::Read>(
    interface: driver::Interface<R>,
    deadline: impl Future<Output = ()>,
) -> Result<(), drivers::Error>
where
    R::Error: 'static,
{
    use alloc::boxed::Box;
    use embassy_futures::select::{Either, select};

    let mut reader = interface.handle;
    let failure = |source| drivers::Error {
        address: interface.address,
        driver: interface.driver,
        source,
    };
    // Submit once and drop the pending read. The retry must progress even
    // on a one-slot queue after the abandoned descriptor is returned.
    if let core::task::Poll::Ready(result) = embassy_futures::poll_once(reader.read(&mut [0; 16])) {
        result.map_err(|err| failure(Box::new(err)))?;
    }
    match select(reader.read_exact(&mut [0; 16]), deadline).await {
        Either::First(Ok(())) => Ok(()),
        Either::First(Err(err)) => Err(failure(Box::new(err))),
        Either::Second(()) => Err(failure("post-start entropy read timed out".into())),
    }
}

#[cfg(any(feature = "virtio-rng", feature = "edu"))]
pub(super) struct Boot;

#[cfg(feature = "edu")]
impl driver::Diagnostic<driver_edu::Edu> for Boot {
    async fn check(
        device: &mut driver_edu::Edu,
        address: pci::Address,
        log: driver::Log,
    ) -> Result<(), driver_edu::Error> {
        let (major, minor) = device.version();
        device.check_liveness()?;
        log(format_args!(
            "edu: {address} version {major}.{minor}, liveness passed"
        ));
        Ok(())
    }
}

#[cfg(feature = "virtio-rng")]
impl driver::Diagnostic<driver_virtio_rng::VirtioRng> for Boot {
    async fn check(
        device: &mut driver_virtio_rng::VirtioRng,
        address: pci::Address,
        log: driver::Log,
    ) -> Result<(), driver_virtio_rng::Error> {
        use embassy_futures::join::join;
        use embedded_io_async::Read;

        let (a, b) = device
            .with_entropy(async |entropy| {
                let (mut first, mut second) = (entropy, entropy);
                join(
                    first.read_exact(&mut [0; 16]),
                    second.read_exact(&mut [0; 16]),
                )
                .await
            })
            .await?;
        a?;
        b?;
        log(format_args!("entropy: {address} two 16-byte reads passed"));
        Ok(())
    }
}

#[test]
fn embedded_wshell_links_and_sleeps_between_messages() {
    use alloc::string::String;
    use core::cell::{Cell, RefCell};
    use futures_util::FutureExt;

    #[derive(Default)]
    struct Recorder {
        output: RefCell<String>,
        sleep_ticks: Cell<Option<u64>>,
    }

    impl kernel_wasm::Host for Recorder {
        fn print(&self, text: &str) {
            self.output.borrow_mut().push_str(text);
        }

        fn sleep(&self, ticks: u64) -> impl Future<Output = ()> + Send {
            assert_eq!(self.sleep_ticks.replace(Some(ticks)), None);
            assert_eq!(self.output.take(), "Hello, world!\n");
            embassy_futures::yield_now()
        }
    }

    let host = Recorder::default();
    let mut guest = core::pin::pin!(kernel_wasm::run(WSHELL, &host));
    // Allow fuel yields but fail the test if the guest loops indefinitely.
    (0..100)
        .find_map(|_| guest.as_mut().now_or_never())
        .expect("WSHELL did not finish within 100 polls")
        .unwrap();
    assert_eq!(host.sleep_ticks.get(), Some(5));
    assert_eq!(host.output.take(), "Slept for 5 ticks\n");
}

#[cfg(all(test, feature = "virtio-rng"))]
mod tests {
    use super::*;
    use core::{
        cell::Cell,
        future::{pending, ready},
        task::Poll,
    };
    use embassy_futures::poll_once;
    use embedded_io_async::ErrorKind as Error;
    use embedded_io_async::{ErrorType, Read};

    struct Stalled<'a>(&'a Cell<usize>);
    impl ErrorType for Stalled<'_> {
        type Error = Error;
    }

    impl Read for Stalled<'_> {
        async fn read(&mut self, _: &mut [u8]) -> Result<usize, Error> {
            self.0.set(self.0.get() + 1);
            pending().await
        }
    }

    #[test]
    fn stalled_retry_has_its_own_deadline_and_device_identity() {
        let address = pci::Address::new(0, 0, 3, 0);
        let calls = Cell::new(0);
        let Poll::Ready(Err(err)) = poll_once(check_entropy(
            driver::Interface {
                address,
                driver: "test-rng",
                handle: Stalled(&calls),
            },
            ready(()),
        )) else {
            panic!("stalled read exceeded the deadline");
        };
        assert_eq!(calls.get(), 2);
        assert_eq!(err.address, address);
        assert_eq!(err.driver, "test-rng");
        assert_eq!(
            alloc::format!("{}", err.source),
            "post-start entropy read timed out"
        );
    }
}
