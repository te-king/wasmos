//! Live device service while other PCI functions are still starting.

use super::*;

// Device 1 waits for entropy during its check. Other RNGs can start
// servicing interrupts immediately, all on the same executor.
struct CheckSecond;

impl Diagnostic<driver_virtio_rng::VirtioRng> for CheckSecond {
    async fn check(
        device: &mut driver_virtio_rng::VirtioRng,
        address: Address,
        log: Log,
    ) -> Result<(), driver_virtio_rng::Error> {
        if address.device() == 1 {
            ReadOnce::check(device, address, log).await?;
        }
        Ok(())
    }
}

const RNGS: &[Registration<Clock>] =
    &[Registration::new::<driver_virtio_rng::VirtioRng, CheckSecond>()];

#[test]
fn reports_fault_before_another_check_times_out() {
    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let live = rng();
    let slow = rng_at(Address::new(0, 0, 1, 0));
    let clock = Clock::default();
    let mut start = pin!(driver::start(
        [live, slow].map(discover),
        RNGS,
        &clock,
        |line| LOG.lock().unwrap().push(line.to_string())
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(start.as_mut().poll(&mut cx).is_pending());
    clock.0.set(driver::STARTUP_TICKS - 1);
    live.needs_reset();
    assert!(start.as_mut().poll(&mut cx).is_pending());
    let fault = "virtio-rng at 0000:00:00.0: the device needs a reset";
    assert!(LOG.lock().unwrap().last().unwrap().contains(fault));
    assert_eq!(live.config(COMMAND) & BUS_MASTER, 0);
    assert_ne!(slow.config(COMMAND) & BUS_MASTER, 0);

    // The sibling still has its original deadline. Its timeout must
    // neither replace the first cause nor poll the failed service again.
    clock.0.set(driver::STARTUP_TICKS);
    let Poll::Ready(Err(err)) = start.poll(&mut cx) else {
        panic!("expected both failures");
    };
    assert_eq!(err.address, live.location);
    assert!(matches!(
        err.source.downcast_ref::<driver_virtio_rng::Error>(),
        Some(driver_virtio_rng::Error::Broken(
            virtqueue::Broken::NeedsReset
        ))
    ));
    assert_eq!(slow.config(COMMAND) & BUS_MASTER, 0);
    let log = LOG.lock().unwrap();
    assert_eq!(log.iter().filter(|line| line.contains(fault)).count(), 1);
    assert!(
        log.last()
            .unwrap()
            .contains("virtio-rng at 0000:00:01.0: startup timed out")
    );
}

#[test]
fn simultaneous_service_faults_are_drained_before_the_last_timeout() {
    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let first = rng();
    let second = rng_at(Address::new(0, 0, 2, 0));
    let slow = rng_at(Address::new(0, 0, 1, 0));
    let clock = Clock::default();
    let mut start = pin!(driver::start(
        [first, second, slow].map(discover),
        RNGS,
        &clock,
        |line| LOG.lock().unwrap().push(line.to_string())
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(start.as_mut().poll(&mut cx).is_pending());
    first.needs_reset();
    second.needs_reset();
    clock.0.set(driver::STARTUP_TICKS);
    let Poll::Ready(Err(err)) = start.poll(&mut cx) else {
        panic!("startup should have finished");
    };
    assert_eq!(err.address, first.location);
    let log = LOG.lock().unwrap();
    for live in [first, second] {
        let fault = format!("virtio-rng at {}: the device needs a reset", live.location);
        assert_eq!(log.iter().filter(|line| line.contains(&fault)).count(), 1);
        assert_eq!(live.config(COMMAND) & BUS_MASTER, 0);
    }
    assert_eq!(slow.config(COMMAND) & BUS_MASTER, 0);
}

#[test]
fn interrupts_wake_startup_and_continue_during_guest_work() {
    use std::{sync::Arc, task::Wake};
    struct WakeFlag(AtomicBool);
    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let live = rng();
    let slow = rng_at(Address::new(0, 0, 1, 0));
    let clock = Clock::default();
    let mut start = pin!(driver::start(
        [slow, live].map(discover),
        RNGS,
        &clock,
        |_| {}
    ));
    let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(start.as_mut().poll(&mut cx).is_pending());
    // A signal consumes its waker. Each interrupt must wake the boot
    // task again even while the second device is waiting for entropy.
    for _ in 0..2 {
        flag.0.store(false, Ordering::Relaxed);
        live.interrupt_driver();
        assert!(flag.0.load(Ordering::Relaxed));
        assert!(start.as_mut().poll(&mut cx).is_pending());
    }
    // SAFETY: ReadOnce owns the sole pending one-byte request on slow.
    unsafe { complete(slow, &[42], 1) };
    assert!(start.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(Ok(devices)) = start.poll(&mut cx) else {
        panic!("expected both devices");
    };
    live.needs_reset();
    let run = pin!(drive(devices, async {
        panic!("work ran after device failure")
    }));
    assert!(matches!(run.poll(&mut cx), Poll::Ready(Err(err)) if err.address == live.location));
    for fake in [live, slow] {
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    }
}

#[test]
fn cancelling_startup_stops_both_running_and_checking_devices() {
    let live = rng();
    let slow = rng_at(Address::new(0, 0, 1, 0));
    let clock = Clock::default();
    {
        let start = pin!(driver::start(
            [live, slow].map(discover),
            RNGS,
            &clock,
            |_| {}
        ));
        assert!(
            start
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        for fake in [live, slow] {
            assert_ne!(fake.address(8), 0);
            assert_ne!(fake.config(COMMAND) & BUS_MASTER, 0);
        }
    }
    for fake in [live, slow] {
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(fake.word(5), 0);
    }
}

#[test]
fn a_failed_device_stops_without_tearing_down_its_healthy_peer() {
    let a = rng();
    let b = rng_at(Address::new(0, 0, 2, 0));
    let clock = Clock::default();
    let mut cx = Context::from_waker(Waker::noop());
    let start = pin!(driver::start([a, b].map(discover), RNGS, &clock, |_| {}));
    let Poll::Ready(Ok(mut devices)) = start.poll(&mut cx) else {
        panic!("expected both devices");
    };
    // Dropping a wait leaves the services available to the shutdown path.
    assert!(pin!(devices.next_failure()).poll(&mut cx).is_pending());
    a.needs_reset();
    assert!(
        matches!(pin!(devices.next_failure()).poll(&mut cx), Poll::Ready(err) if err.address == a.location)
    );
    assert_eq!(a.config(COMMAND) & BUS_MASTER, 0);
    assert_ne!(b.config(COMMAND) & BUS_MASTER, 0);
    b.needs_reset();
    assert!(
        matches!(pin!(devices.next_failure()).poll(&mut cx), Poll::Ready(err) if err.address == b.location)
    );
    assert_eq!(b.config(COMMAND) & BUS_MASTER, 0);
    assert!(pin!(devices.next_failure()).poll(&mut cx).is_pending());
}
