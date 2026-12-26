use std::{
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll, Wake, Waker},
    thread,
};

use embassy_futures::yield_now;
use kernel_runtime::Mailbox;

#[derive(Default)]
struct Count(AtomicUsize);

impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }
}

fn counter() -> (Arc<Count>, Waker) {
    let count = Arc::new(Count::default());
    (count.clone(), count.into())
}

#[test]
fn startup_and_completion_before_first_join_poll() {
    let mailbox = Mailbox::default();
    assert!(mailbox.spawn(async { 1 }).is_none());
    mailbox.open();
    let mut job = pin!(mailbox.spawn(async { String::from("done") }).unwrap());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(pin!(mailbox.serve()).poll(&mut cx).is_pending());
    assert_eq!(job.as_mut().poll(&mut cx), Poll::Ready("done".into()));
}

#[test]
fn idle_worker_and_replaced_join_waiter_are_woken() {
    let mailbox = Mailbox::default();
    let (worker, w) = counter();
    let mut cx = Context::from_waker(&w);
    let mut service = pin!(mailbox.serve());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    mailbox.open();
    let mut job = pin!(mailbox.spawn(async { 42 }).unwrap());
    assert_eq!(worker.0.load(SeqCst), 1);

    let (caller, w) = counter();
    assert!(
        job.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(job.as_mut().poll(&mut Context::from_waker(&w)).is_pending());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(caller.0.load(SeqCst), 1);
    assert_eq!(job.poll(&mut cx), Poll::Ready(42));
}

#[test]
fn burst_survives_coalescing_and_detached_jobs_run_in_order() {
    let mailbox = Mailbox::default();
    mailbox.open();
    let count = Arc::new(AtomicUsize::new(0));
    for expected in 0..512 {
        let count = count.clone();
        drop(
            mailbox
                .spawn(async move {
                    assert_eq!(count.fetch_add(1, SeqCst), expected);
                })
                .unwrap(),
        );
    }
    assert!(
        pin!(mailbox.serve())
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(count.load(SeqCst), 512);
}

#[test]
fn pending_job_can_enqueue_without_being_overtaken() {
    let mailbox = Arc::new(Mailbox::default());
    mailbox.open();
    let sender = mailbox.clone();
    let mut first = pin!(
        mailbox
            .spawn(async move {
                let nested = sender.spawn(async { 3 }).unwrap();
                yield_now().await;
                (1, nested)
            })
            .unwrap()
    );
    let mut second = pin!(mailbox.spawn(async { 2 }).unwrap());
    let mut service = pin!(mailbox.serve());
    let (worker, w) = counter();
    let mut cx = Context::from_waker(&w);
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(worker.0.load(SeqCst), 1);
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready((1, nested)) = first.as_mut().poll(&mut cx) else {
        panic!("first job didn't finish");
    };
    assert_eq!(second.poll(&mut cx), Poll::Ready(2));
    assert_eq!(pin!(nested).poll(&mut cx), Poll::Ready(3));
}

#[test]
fn concurrent_producers_receive_their_own_results() {
    let mailbox = Mailbox::default();
    mailbox.open();
    thread::scope(|scope| {
        let producers: Vec<_> = (0..4)
            .map(|id| {
                let mailbox = &mailbox;
                scope.spawn(move || {
                    (0..64)
                        .map(|n| mailbox.spawn(async move { (id, n) }).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut service = pin!(mailbox.serve());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(service.as_mut().poll(&mut cx).is_pending());
        for (id, producer) in producers.into_iter().enumerate() {
            let jobs = producer.join().unwrap();
            assert!(service.as_mut().poll(&mut cx).is_pending());
            for (n, job) in jobs.into_iter().enumerate() {
                assert_eq!(pin!(job).poll(&mut cx), Poll::Ready((id, n)));
            }
        }
    });
}
