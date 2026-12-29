//! Step the BSP and AP independently to exercise shutdown order.
extern crate std;

use super::*;
use alloc::{boxed::Box, sync::Arc};
use core::{
    cell::Cell,
    future::{pending, ready},
    pin::pin,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    task::{Context, Poll, Waker},
};
use std::task::Wake;

const AP: CpuId = CpuId::nth(2);

fn start(mailbox: &Mailbox) -> core::pin::Pin<Box<impl Future + '_>> {
    let mut service = Box::pin(mailbox.take_worker().unwrap().serve());
    assert!(
        service
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(mailbox.try_open_running());
    service
}

fn fault() -> drivers::Error {
    kernel_devices::pci::driver::Binding {
        driver: "test",
        address: Default::default(),
    }
    .error(core::fmt::Error)
}

fn spawn(
    mailbox: &Mailbox,
    guest: impl Future<Output = GuestResult> + Send + 'static,
) -> Result<Option<Remote>, Error> {
    Remote::spawn(AP, mailbox, guest).map(Some)
}

#[test]
fn startup_error_keeps_the_first_device_and_cause_without_log_replay() {
    let cause = fault();
    let expected = alloc::format!(
        "PCI driver startup failed: test at {}: {}",
        cause.binding.address,
        cause.source
    );
    assert_eq!(alloc::format!("{}", Error::Driver(cause)), expected);
}

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

#[test]
fn queued_guest_never_runs_after_device_failure_and_shutdown_waits_for_drop() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let failed = Cell::new(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(dropped.clone());
    let mut run = pin!(supervise(
        async || core::future::poll_fn(|_| {
            if failed.take() {
                Poll::Ready(fault())
            } else {
                Poll::Pending
            }
        })
        .await,
        pending(),
        || spawn(&mailbox, async move {
            let _guard = guard;
            panic!("cancelled job started")
        }),
        pending(),
        pending(),
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    failed.set(true);
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(!dropped.load(SeqCst));
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(dropped.load(SeqCst));
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Err(Error::Service(_)))
    ));
}

struct Alarm(AtomicBool);

impl Wake for Alarm {
    fn wake(self: Arc<Self>) {
        self.0.store(true, SeqCst);
    }
}

#[test]
fn cancellation_wakes_sleeping_worker_and_acknowledgement_wakes_bsp() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let (fail, failed) = oneshot::channel::<()>();
    let mut run = pin!(supervise(
        async || pending().await,
        async {
            failed.await.unwrap();
            Err(kernel_wasm::Error::new("trap"))
        },
        || spawn(&mailbox, pending()),
        pending(),
        pending(),
    ));
    let bsp = Arc::new(Alarm(AtomicBool::new(false)));
    let ap = Arc::new(Alarm(AtomicBool::new(false)));
    let bsp_waker = Waker::from(bsp.clone());
    let ap_waker = Waker::from(ap.clone());
    let mut here = Context::from_waker(&bsp_waker);
    let mut there = Context::from_waker(&ap_waker);
    assert!(run.as_mut().poll(&mut here).is_pending());
    assert!(worker.as_mut().poll(&mut there).is_pending());
    fail.send(()).unwrap();
    assert!(bsp.0.swap(false, SeqCst));
    assert!(run.as_mut().poll(&mut here).is_pending());
    assert!(ap.0.swap(false, SeqCst));
    assert!(worker.as_mut().poll(&mut there).is_pending());
    assert!(bsp.0.load(SeqCst));
    assert!(matches!(
        run.poll(&mut here),
        Poll::Ready(Err(Error::Guest {
            cpu: CpuId::BSP,
            ..
        }))
    ));
}

struct Host;
impl kernel_wasm::Host for Host {
    fn print(&self, _: &str) {}
    async fn sleep(&self, _: u64) {
        pending().await
    }
}

fn guest(body: &str) -> impl Future<Output = GuestResult> + Send + 'static {
    let wasm = wat::parse_str(alloc::format!(r#"(module (func (export "main") {body}))"#)).unwrap();
    async move { kernel_wasm::run(&wasm, &Host).await }
}

#[test]
fn remote_trap_stops_fuel_yielding_local_guest_and_tick_check() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let mut run = pin!(supervise(
        async || pending().await,
        guest("(loop br 0)"),
        || spawn(&mailbox, guest("unreachable")),
        pending(),
        async { panic!("completed job must not be drained again") },
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Err(Error::Guest { cpu: AP, .. }))
    ));
}

#[test]
fn local_trap_cancels_fuel_yielding_remote_guest() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let mut run = pin!(supervise(
        async || pending().await,
        async {
            embassy_futures::yield_now().await;
            guest("unreachable").await
        },
        || spawn(&mailbox, guest("(loop br 0)")),
        pending(),
        pending(),
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Err(Error::Guest {
            cpu: CpuId::BSP,
            ..
        }))
    ));
}

#[test]
fn pending_device_fault_prevents_submission() {
    let run = pin!(supervise(
        async || fault(),
        async { panic!("local guest started") },
        || panic!("remote guest submitted"),
        pending(),
        pending(),
    ));
    assert!(matches!(
        run.poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(Error::Service(_)))
    ));
}

#[test]
#[should_panic(expected = "cpu 2: guest shutdown timed out")]
fn unresponsive_worker_forces_fatal_shutdown() {
    let mailbox = Mailbox::default();
    let _stalled = start(&mailbox);
    let run = pin!(supervise(
        async || pending().await,
        ready(Err(kernel_wasm::Error::new("trap"))),
        || spawn(&mailbox, pending()),
        pending(),
        ready(()),
    ));
    let _ = run.poll(&mut Context::from_waker(Waker::noop()));
}

#[test]
fn later_fault_during_shutdown_preserves_first_cause_and_deadline() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let faults = Cell::new(0);
    let started = Cell::new(false);
    let mut run = pin!(supervise(
        async || {
            if faults.get() == 2 {
                return pending().await;
            }
            let mut error = fault();
            if faults.get() == 0 {
                embassy_futures::yield_now().await;
                error.binding.driver = "first";
            }
            faults.set(faults.get() + 1);
            error
        },
        pending(),
        || spawn(&mailbox, pending()),
        pending(),
        async {
            assert!(!started.replace(true));
            pending().await
        },
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(!started.get());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(started.get());
    assert_eq!(faults.get(), 2);
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(
        matches!(run.poll(&mut cx), Poll::Ready(Err(Error::Service(err))) if err.binding.driver == "first")
    );
}

#[test]
fn completed_remote_guest_is_not_joined_twice_on_late_failure() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let mut run = pin!(supervise(
        async || pending().await,
        async {
            embassy_futures::yield_now().await;
            embassy_futures::yield_now().await;
            Err(kernel_wasm::Error::new("late trap"))
        },
        || spawn(&mailbox, ready(Ok(()))),
        pending(),
        async { panic!("completed guest needs no deadline") },
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Err(Error::Guest {
            cpu: CpuId::BSP,
            ..
        }))
    ));
}

#[test]
fn a_failed_local_device_check_cancels_and_joins_the_remote_guest() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let mut run = pin!(supervise(
        async || pending().await,
        pending(),
        || spawn(&mailbox, pending()),
        async {
            embassy_futures::yield_now().await;
            Err(fault())
        },
        pending(),
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(
        matches!(run.poll(&mut cx), Poll::Ready(Err(Error::Service(err))) if err.binding.driver == "test")
    );
}

#[test]
fn completion_identifies_the_joined_guest_even_with_sparse_cpu_ids() {
    let mailbox = Mailbox::default();
    let mut worker = start(&mailbox);
    let mut cx = Context::from_waker(Waker::noop());
    let mut run = pin!(supervise(
        async || pending().await,
        ready(Ok(())),
        || spawn(&mailbox, ready(Ok(()))),
        ready(Ok(())),
        pending(),
    ));
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(worker.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(run.poll(&mut cx), Poll::Ready(Ok(Some(AP)))));
    let single = pin!(supervise(
        async || pending().await,
        ready(Ok(())),
        || Ok(None),
        ready(Ok(())),
        pending(),
    ));
    assert!(matches!(single.poll(&mut cx), Poll::Ready(Ok(None))));
}

#[test]
fn boot_record_reports_only_guests_that_joined() {
    let mut completed = Completed {
        ready: alloc::vec![CpuId::BSP, AP, CpuId::nth(3)],
        remote: None,
    };
    assert_eq!(
        alloc::format!("{completed}"),
        "\x1ewasmos/1 ready=0,2,3 guests=0 status=ok"
    );
    completed.remote = Some(AP);
    assert_eq!(
        alloc::format!("{completed}"),
        "\x1ewasmos/1 ready=0,2,3 guests=0,2 status=ok"
    );
}
