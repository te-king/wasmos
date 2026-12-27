extern crate std;

use super::*;
use core::{cell::Cell, future::poll_fn, pin::pin, sync::atomic::AtomicUsize, task::Poll};
use embassy_futures::{join::join, poll_once};
use kernel_runtime::{Executor, Runtime};
use std::{rc::Rc, sync::LazyLock, vec::Vec};

// One global clock and queue. Serialize time advances and give each root
// its own permanent executor slot, including the 129 simultaneous sleepers.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RUNTIME: LazyLock<Runtime<()>> = LazyLock::new(|| Runtime::new(256));
static TIMER: Timer = Timer(());

// SAFETY: The only Embassy callback in this binary. Like the kernel it
// signals the owning executor without polling it or taking the queue lock.
#[unsafe(export_name = "__pender")]
fn pend(context: *mut ()) {
    RUNTIME.pend(context).unwrap();
}

struct Task {
    cpu: Executor,
    done: Rc<Cell<bool>>,
}

impl Task {
    fn start(future: impl Future<Output = ()> + 'static) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        let done = Rc::new(Cell::new(false));
        let flag = done.clone();
        let cpu = RUNTIME.start(index, (), async move {
            future.await;
            flag.set(true);
        });
        Self { cpu, done }
    }

    // Only poll after a real wake. Manually polling a sleeping task could
    // hide a missed deadline or a wake routed to the wrong executor.
    fn poll(&mut self) -> Poll<()> {
        assert!(self.cpu.is_pending());
        self.cpu.poll();
        if self.done.get() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

fn advance(count: usize) {
    for _ in 0..count {
        DRIVER.advance();
    }
    // Only the IRQ consumer uses a dummy waker. Timers run on real tasks.
    assert!(poll_once(DRIVER.dispatch()).is_pending());
    DRIVER.signal.clear_waker();
}

#[test]
fn full_periods_and_coalesced_ticks() {
    let _guard = SERIAL.lock().unwrap();
    let mut sleep = Task::start(TIMER.sleep(2));
    assert!(sleep.poll().is_pending());
    advance(2);
    assert!(!sleep.cpu.is_pending());
    advance(1);
    assert!(sleep.poll().is_ready());
}

#[test]
fn device_sleep_wakes_only_at_the_deadline() {
    let _guard = SERIAL.lock().unwrap();
    let mut task = Task::start(kernel_devices::Timer::sleep(&TIMER, 3));
    assert!(task.poll().is_pending());
    advance(1);
    assert!(!task.cpu.is_pending());
    advance(3);
    assert!(task.poll().is_ready());
}

#[test]
fn cancelled_earlier_alarm_cannot_strand_a_shared_task() {
    let _guard = SERIAL.lock().unwrap();
    let mut task = Task::start(async {
        let mut later = pin!(TIMER.sleep(2));
        poll_fn(|cx| {
            assert!(later.as_mut().poll(cx).is_pending());
            // Drop the earlier sleep as soon as it has been registered.
            assert!(pin!(TIMER.next_tick()).poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        later.await;
    });
    assert!(task.poll().is_pending());
    advance(1);
    assert!(task.poll().is_pending());
    advance(1);
    assert!(!task.cpu.is_pending());
    advance(1);
    assert!(task.poll().is_ready());
}

#[test]
fn expired_first_poll_requests_an_immediate_repoll() {
    let _guard = SERIAL.lock().unwrap();
    let mut sleep = Task::start(TIMER.next_tick());
    advance(1);
    // Embassy always yields once, even if the deadline already passed.
    assert!(sleep.poll().is_pending());
    assert!(sleep.poll().is_ready());
}

#[test]
fn independent_wakers_and_direct_embassy_timers() {
    let _guard = SERIAL.lock().unwrap();
    let mut first = Task::start(Alarm::after_ticks(1));
    let mut second = Task::start(TIMER.sleep(1));
    assert!(first.poll().is_pending());
    assert!(second.poll().is_pending());
    advance(1);
    assert!(first.poll().is_ready());
    assert!(!second.cpu.is_pending());
    advance(1);
    assert!(second.poll().is_ready());
}

#[test]
fn within_checks_now_and_at_deadline() {
    let _guard = SERIAL.lock().unwrap();
    let end = now() + 2;
    let mut task = Task::start(async move {
        assert!(TIMER.within(1, || true).await);
        assert_eq!(now(), end - 2);
        let success = kernel_devices::Timer::within(&TIMER, 1, || now() == end);
        let timeout = TIMER.within(1, || false);
        assert_eq!(join(success, timeout).await, (true, false));
    });
    assert!(task.poll().is_pending());
    advance(1);
    assert!(task.poll().is_pending());
    advance(1);
    assert!(task.poll().is_ready());
}

#[test]
fn extreme_guest_duration_does_not_wrap() {
    let _guard = SERIAL.lock().unwrap();
    assert_eq!(deadline(u64::MAX), u64::MAX);
    static CANCEL: IrqSignal = IrqSignal::new();
    let mut task = Task::start(async {
        let result = select(TIMER.sleep(u64::MAX), CANCEL.wait()).await;
        assert!(matches!(result, Either::Second(())));
        // Embassy removes never-expiring entries during dispatch. The
        // same task must still be able to register a finite sleep.
        TIMER.next_tick().await;
    });
    assert!(task.poll().is_pending());
    advance(3);
    assert!(!task.cpu.is_pending());
    CANCEL.raise();
    assert!(task.poll().is_pending());
    advance(1);
    assert!(task.poll().is_ready());
}

#[test]
fn only_one_service_can_own_the_irq_signal() {
    let _guard = SERIAL.lock().unwrap();
    let clock = Clock::take().unwrap();
    assert!(Clock::take().is_none());
    static STOP: IrqSignal = IrqSignal::new();
    let mut bsp = Task::start(clock.serve(async |_| STOP.wait().await));
    let mut ap = Task::start(TIMER.next_tick());
    assert!(bsp.poll().is_pending());
    assert!(ap.poll().is_pending());
    DRIVER.advance();
    assert!(!ap.cpu.is_pending());
    assert!(bsp.poll().is_pending());
    assert!(ap.poll().is_ready());
    STOP.raise();
    assert!(bsp.poll().is_ready());
}

#[test]
fn more_than_128_tasks_can_share_a_deadline_without_eviction() {
    let _guard = SERIAL.lock().unwrap();
    let mut tasks: Vec<_> = (0..129).map(|_| Task::start(TIMER.sleep(1))).collect();
    for task in &mut tasks {
        assert!(task.poll().is_pending());
    }
    advance(1);
    assert!(tasks.iter().all(|task| !task.cpu.is_pending()));
    advance(1);
    for task in &mut tasks {
        assert!(task.poll().is_ready());
    }
}
