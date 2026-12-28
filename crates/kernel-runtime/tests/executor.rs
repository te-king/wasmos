use std::{
    cell::Cell,
    future::poll_fn,
    rc::Rc,
    sync::{LazyLock, mpsc},
    task::Poll,
    thread,
};

use embassy_futures::yield_now;
use kernel_runtime::Runtime;

// Each test owns distinct CPU slots. Use different target numbers from
// logical indices to catch a wake routed to the wrong interrupt destination.
static RUNTIME: LazyLock<Runtime<usize>> = LazyLock::new(|| Runtime::new(7));

// SAFETY: The sole Embassy callback for this test binary. Like the kernel,
// it only signals the executor, even when called synchronously during poll.
#[unsafe(export_name = "__pender")]
fn pend(context: *mut ()) {
    assert_eq!(RUNTIME.pend(context), Some(10 + context.addr()));
}

#[test]
fn wake_during_poll_keeps_local_root_runnable() {
    let done = Rc::new(Cell::new(false));
    let flag = done.clone();
    let mut cpu = RUNTIME.start(0, 10, async move {
        yield_now().await;
        flag.set(true);
    });
    assert!(cpu.is_pending());
    cpu.poll();
    assert!(!done.get());
    assert!(cpu.is_pending());
    cpu.poll();
    assert!(done.get());
    assert!(!cpu.is_pending());
}

#[test]
fn remote_wakes_coalesce_and_a_stale_waker_cannot_repoll_the_root() {
    let (send, recv) = mpsc::channel();
    let polls = Rc::new(Cell::new(0));
    let count = polls.clone();
    let mut cpu = RUNTIME.start(
        1,
        11,
        poll_fn(move |cx| {
            count.set(count.get() + 1);
            if count.get() == 1 {
                send.send(cx.waker().clone()).unwrap();
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        }),
    );
    cpu.poll();
    assert!(!cpu.is_pending());
    let waker = recv.try_recv().unwrap();
    let remote = waker.clone();
    thread::spawn(move || {
        remote.wake_by_ref();
        remote.wake();
    })
    .join()
    .unwrap();
    assert!(cpu.is_pending());
    assert_eq!(polls.get(), 1);
    cpu.poll();
    assert!(!cpu.is_pending());
    assert_eq!(polls.get(), 2);
    waker.wake();
    cpu.poll();
    assert_eq!(polls.get(), 2);
    assert!(!cpu.is_pending());
}

#[test]
fn idle_worker_wakes_and_completion_resumes_only_the_submitter() {
    let mailbox = RUNTIME.mailbox(2).unwrap();
    let worker = mailbox.take_worker().unwrap();
    let mut ap = RUNTIME.start(2, 12, async move { match worker.serve().await {} });
    ap.poll();
    assert!(!ap.is_pending());
    assert!(mailbox.try_open_running());

    let done = Rc::new(Cell::new(false));
    let flag = done.clone();
    let mut bsp = RUNTIME.start(3, 13, async move {
        let job = mailbox.spawn(async { 42 }).unwrap();
        assert_eq!(job.await, Ok(42));
        flag.set(true);
    });
    bsp.poll();
    assert!(ap.is_pending());
    assert!(!bsp.is_pending());
    ap.poll();
    assert!(!ap.is_pending());
    assert!(bsp.is_pending());
    assert!(!done.get());
    bsp.poll();
    assert!(done.get());
    assert!(!bsp.is_pending());
}

#[test]
fn unknown_and_unstarted_processors_have_no_wake_target() {
    assert_eq!(RUNTIME.pend(std::ptr::without_provenance_mut(4)), None);
    assert_eq!(RUNTIME.pend(std::ptr::without_provenance_mut(7)), None);
    assert!(RUNTIME.mailbox(7).is_none());
}

#[test]
#[should_panic(expected = "executor already started")]
fn duplicate_executor_cannot_replace_a_live_target() {
    let _first = RUNTIME.start(5, 15, async {});
    let _second = RUNTIME.start(5, 16, async {});
}

#[test]
fn remote_wake_before_poll_returns_pending_is_preserved() {
    let mut first = true;
    let mut cpu = RUNTIME.start(
        6,
        16,
        poll_fn(move |cx| {
            if !first {
                return Poll::Ready(());
            }
            first = false;
            let waker = cx.waker().clone();
            thread::spawn(move || waker.wake()).join().unwrap();
            Poll::Pending
        }),
    );
    cpu.poll();
    assert!(cpu.is_pending());
    cpu.poll();
    assert!(!cpu.is_pending());
}
