use super::*;
use alloc::{sync::Arc, task::Wake};
use core::{cell::Cell, pin::pin, task::Context};
use kernel_interrupts::TaskContext;

// Embassy links one global clock. Serialize tests that use it, keeping
// time monotonic across tests and discarding any outstanding registrations.
static SERIAL: Mutex<()> = Mutex::new(());
static TIMER: Timer = Timer(());

fn setup() -> spin::MutexGuard<'static, ()> {
    let guard = SERIAL.lock();
    DRIVER.waiting.lock().clear();
    guard
}

fn advance(count: usize) {
    // SAFETY: A host test runs in task context.
    let task = unsafe { TaskContext::new() };
    for _ in 0..count {
        DRIVER.advance(&task);
    }
    // Service coalesced IRQs with a single poll.
    assert!(
        pin!(DRIVER.dispatch())
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    DRIVER.signal.clear_waker();
}

#[derive(Default)]
struct Counter(AtomicU64);

impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        assert!(DRIVER.waiting.try_lock().is_some(), "wake under queue lock");
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Counter {
    fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[test]
fn full_periods_and_coalesced_ticks() {
    let _guard = setup();
    let mut cx = Context::from_waker(Waker::noop());
    let mut sleep = pin!(TIMER.sleep(2));
    assert!(sleep.as_mut().poll(&mut cx).is_pending());
    advance(2);
    assert!(sleep.as_mut().poll(&mut cx).is_pending());
    advance(1);
    assert!(sleep.poll(&mut cx).is_ready());
}

#[test]
fn cancelled_earlier_alarm_cannot_strand_a_shared_task() {
    let _guard = setup();
    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut later = pin!(TIMER.sleep(2));
    assert!(later.as_mut().poll(&mut cx).is_pending());
    assert!(pin!(TIMER.next_tick()).poll(&mut cx).is_pending());
    assert_eq!(DRIVER.waiting.lock().len(), 1);
    advance(1);
    assert_eq!(counter.count(), 1);
    assert!(later.as_mut().poll(&mut cx).is_pending());
    advance(2);
    assert_eq!(counter.count(), 2);
    assert!(later.poll(&mut cx).is_ready());
}

#[test]
fn expired_first_poll_requests_an_immediate_repoll() {
    let _guard = setup();
    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut sleep = pin!(TIMER.next_tick());
    advance(1);
    // Embassy always yields once, even if the deadline already passed.
    assert!(sleep.as_mut().poll(&mut cx).is_pending());
    assert_eq!(counter.count(), 1);
    assert!(sleep.poll(&mut cx).is_ready());
}

#[test]
fn independent_wakers_and_direct_embassy_timers() {
    let _guard = setup();
    let a = Arc::new(Counter::default());
    let b = Arc::new(Counter::default());
    let mut first = pin!(Alarm::after_ticks(1));
    let mut second = pin!(TIMER.sleep(1));
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(&a.clone().into()))
            .is_pending()
    );
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&b.clone().into()))
            .is_pending()
    );
    advance(1);
    assert_eq!((a.count(), b.count()), (1, 0));
    advance(1);
    assert_eq!((a.count(), b.count()), (1, 1));
}

#[test]
fn within_checks_now_and_at_deadline() {
    let _guard = setup();
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(
        pin!(TIMER.within(1, || true)).poll(&mut cx),
        core::task::Poll::Ready(true)
    );
    let done = Cell::new(false);
    let mut success = pin!(kernel_devices::Timer::within(&TIMER, 1, || done.get()));
    let mut timeout = pin!(TIMER.within(1, || false));
    for _ in 0..2 {
        assert!(success.as_mut().poll(&mut cx).is_pending());
        assert!(timeout.as_mut().poll(&mut cx).is_pending());
        advance(1);
    }
    done.set(true);
    assert_eq!(success.poll(&mut cx), core::task::Poll::Ready(true));
    assert_eq!(timeout.poll(&mut cx), core::task::Poll::Ready(false));
}

#[test]
fn extreme_guest_duration_does_not_wrap() {
    let _guard = setup();
    let mut sleep = pin!(TIMER.sleep(u64::MAX));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(sleep.as_mut().poll(&mut cx).is_pending());
    advance(3);
    assert!(sleep.poll(&mut cx).is_pending());
    assert_eq!(DRIVER.waiting.lock()[0].0, u64::MAX);
}

#[test]
fn only_one_service_can_own_the_irq_signal() {
    let _guard = setup();
    let clock = Clock::take().unwrap();
    assert!(Clock::take().is_none());
    let mut service = pin!(clock.serve(async |timer| timer.next_tick().await));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    // SAFETY: A host test runs in task context.
    DRIVER.advance(&unsafe { TaskContext::new() });
    assert!(service.poll(&mut cx).is_ready());
}

#[test]
fn more_than_128_tasks_can_share_a_deadline_without_eviction() {
    let _guard = setup();
    let counters: Vec<_> = (0..129).map(|_| Arc::new(Counter::default())).collect();
    let deadline = now() + 2;
    for counter in &counters {
        DRIVER.schedule_wake(deadline, &counter.clone().into());
    }
    advance(1);
    assert!(counters.iter().all(|c| c.count() == 0));
    advance(1);
    assert!(counters.iter().all(|c| c.count() == 1));
}
