use std::{
    pin::pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Wake, Waker},
    thread,
};

use kernel_interrupts::{IrqSignal, TaskContext};

fn raise(signal: &IrqSignal) {
    // SAFETY: These tests run on ordinary host threads outside interrupt handlers.
    signal.raise(&unsafe { TaskContext::new() });
}

#[derive(Default)]
struct Count(AtomicUsize);

impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }
}

#[test]
fn early_raises_coalesce_and_each_wait_consumes_one_signal() {
    let signal = IrqSignal::new();
    let mut cx = Context::from_waker(Waker::noop());
    raise(&signal);
    raise(&signal);
    assert!(pin!(signal.wait()).poll(&mut cx).is_ready());
    let mut next = pin!(signal.wait());
    assert!(next.as_mut().poll(&mut cx).is_pending());
    raise(&signal);
    assert!(next.poll(&mut cx).is_ready());
}

#[test]
fn remote_raises_wake_only_the_latest_waiter_once() {
    let signal = IrqSignal::new();
    let old = Arc::new(Count::default());
    let new = Arc::new(Count::default());
    let mut wait = pin!(signal.wait());
    for task in [&old, &new] {
        let waker = Waker::from(task.clone());
        assert!(
            wait.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    thread::scope(|scope| {
        scope.spawn(|| {
            raise(&signal);
            raise(&signal);
        });
    });
    assert_eq!(old.0.load(SeqCst), 0);
    assert_eq!(new.0.load(SeqCst), 1);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(wait.poll(&mut cx).is_ready());
    assert!(pin!(signal.wait()).poll(&mut cx).is_pending());
}

#[test]
fn clearing_a_cancelled_wait_releases_the_waker_and_preserves_pending_work() {
    let signal = IrqSignal::new();
    let task = Arc::new(Count::default());
    {
        let waker = Waker::from(task.clone());
        assert!(
            pin!(signal.wait())
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    signal.clear_waker();
    assert_eq!(Arc::strong_count(&task), 1);
    raise(&signal);
    assert_eq!(task.0.load(SeqCst), 0);
    signal.clear_waker();
    assert!(
        pin!(signal.wait())
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    );
}

#[test]
fn raise_during_registration_is_observed_in_the_same_poll() {
    // Replacing the stored waker drops its last reference inside register().
    // This places a raise between the two pending checks deterministically.
    struct RaiseOnDrop(Weak<IrqSignal>);
    impl Wake for RaiseOnDrop {
        fn wake(self: Arc<Self>) {
            panic!("replaced waiter was woken");
        }
    }
    impl Drop for RaiseOnDrop {
        fn drop(&mut self) {
            if let Some(signal) = self.0.upgrade() {
                raise(&signal);
            }
        }
    }

    let signal = Arc::new(IrqSignal::new());
    let mut wait = pin!(signal.wait());
    let old = Waker::from(Arc::new(RaiseOnDrop(Arc::downgrade(&signal))));
    assert!(
        wait.as_mut()
            .poll(&mut Context::from_waker(&old))
            .is_pending()
    );
    drop(old);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(wait.poll(&mut cx).is_ready());
    assert!(pin!(signal.wait()).poll(&mut cx).is_pending());
}
