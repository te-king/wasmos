//! Embedded guest, clock and live entropy checks for the default boot smoke test.

use crate::{drivers, log, logln};
use kernel_devices::pci::Address;
use kernel_time::Timer;

pub(super) const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

/// Each shell gets the kernel log and the shared tick clock.
struct Services<'a>(&'a Timer);

impl kernel_wasm::Host for Services<'_> {
    fn print(&self, text: &str) {
        log!("{}", wasmos_abi::boot::GuestText(text));
    }

    async fn sleep(&self, ticks: u64) {
        self.0.sleep(ticks).await;
    }
}

pub(super) async fn shell(
    program: kernel_wasm::Program,
    timer: &Timer,
) -> Result<(), kernel_wasm::Error> {
    program.run(&Services(timer)).await
}

pub(super) async fn checks(
    timer: &Timer,
    reader: Option<(Address, drivers::Reader)>,
) -> Result<(), drivers::Error> {
    let mut seen = [0; 3];
    for tick in &mut seen {
        timer.next_tick().await;
        *tick = kernel_time::now();
    }
    logln!("timer: ticks {seen:?}");
    #[cfg(not(feature = "virtio-rng"))]
    let _ = reader;
    #[cfg(feature = "virtio-rng")]
    if let Some((address, reader)) = reader {
        const READ_TICKS: u64 = 500;
        check_entropy(address, reader, timer.sleep(READ_TICKS)).await?;
        logln!("rng: {address} post-start read passed");
    }
    Ok(())
}

#[cfg(feature = "virtio-rng")]
async fn check_entropy(
    address: Address,
    mut reader: impl embedded_io_async::Read<Error = driver_virtio_rng::Error>,
    deadline: impl Future<Output = ()>,
) -> Result<(), drivers::Error> {
    use alloc::boxed::Box;
    use driver_virtio_rng::VirtioRng;
    use embassy_futures::select::{Either, select};
    use kernel_devices::pci::driver::Driver;

    let failure = |source| drivers::Error {
        address,
        driver: VirtioRng::NAME,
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
    use driver_virtio_rng::Error;
    use embassy_futures::poll_once;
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
        let address = Address::new(0, 0, 3, 0);
        let calls = Cell::new(0);
        let Poll::Ready(Err(err)) = poll_once(check_entropy(address, Stalled(&calls), ready(())))
        else {
            panic!("stalled read exceeded the deadline");
        };
        assert_eq!(calls.get(), 2);
        assert_eq!(err.address, address);
        assert_eq!(err.driver, "virtio-rng");
        assert_eq!(
            alloc::format!("{}", err.source),
            "post-start entropy read timed out"
        );
    }
}
