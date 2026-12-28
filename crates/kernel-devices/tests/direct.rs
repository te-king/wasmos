use core::{cell::Cell, future::pending};
use embassy_futures::block_on;
use kernel_devices::{
    Timer,
    driver::{Driver, STARTUP_TICKS, StartupTimeout, bind},
};
use std::rc::Rc;
struct Deadline;
impl Timer for Deadline {
    async fn within(&self, periods: u64, _: impl Fn() -> bool) -> bool {
        assert_eq!(periods, STARTUP_TICKS);
        false
    }
}

struct Direct(Rc<Cell<bool>>);
impl Drop for Direct {
    fn drop(&mut self) {
        self.0.set(true);
    }
}
impl Driver for Direct {
    const NAME: &'static str = "direct";
    type Resources = Rc<Cell<bool>>;
    type Interface = u8;
    type Error = core::fmt::Error;
    async fn start(resource: Self::Resources, _: &impl Timer) -> Result<Self, Self::Error> {
        Ok(Self(resource))
    }
    fn interface(&self) -> u8 {
        assert!(self.0.get());
        42
    }
}
#[test]
fn direct_binding_publishes_after_check() {
    let checked = Rc::new(Cell::new(false));
    let (_, value) = block_on(bind::<Direct>(checked, &Deadline, async |device| {
        device.0.set(true);
        Ok(())
    }))
    .unwrap();
    assert_eq!(value, 42);
}
#[test]
fn cancelled_check_drops_the_owner_without_publishing() {
    let dropped = Rc::new(Cell::new(false));
    let error = block_on(bind::<Direct>(dropped.clone(), &Deadline, async |_| {
        pending().await
    }))
    .err()
    .unwrap();
    assert!(error.is::<StartupTimeout>());
    assert!(dropped.get());
}
