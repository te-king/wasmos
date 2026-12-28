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
use kernel_runtime::{JoinError, JoinHandle, Mailbox};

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

#[test]
fn startup_and_completion_before_first_join_poll() {
    let mailbox = Mailbox::default();
    assert!(mailbox.spawn(async { 1 }).is_none());
    let mut service = start(&mailbox);
    let mut job = pin!(mailbox.spawn(async { String::from("done") }).unwrap());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(job.as_mut().poll(&mut cx), Poll::Ready(Ok("done".into())));
}

#[test]
fn closing_a_handle_leaves_its_job_and_later_jobs_runnable() {
    let mailbox = Mailbox::default();
    let mut service = start(&mailbox);
    let calls = Arc::new(AtomicUsize::new(0));
    let ran = calls.clone();
    let mut first: JoinHandle<usize> = mailbox
        .spawn(async move { ran.fetch_add(1, SeqCst) })
        .unwrap();
    let mut second = mailbox.spawn(async move { calls.load(SeqCst) }).unwrap();

    assert_eq!(first.try_recv(), Ok(None));
    first.close();
    assert_eq!(first.try_recv(), Err(JoinError));

    let mut cx = Context::from_waker(Waker::noop());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(second.try_recv(), Ok(Some(1)));
}

#[test]
fn idle_worker_and_replaced_join_waiter_are_woken() {
    let mailbox = Mailbox::default();
    let (worker, w) = counter();
    let mut cx = Context::from_waker(&w);
    let mut service = pin!(mailbox.take_worker().unwrap().serve());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert!(mailbox.try_open_running());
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
    assert_eq!(job.poll(&mut cx), Poll::Ready(Ok(42)));
}

#[test]
fn burst_survives_coalescing_and_detached_jobs_run_in_order() {
    let mailbox = Mailbox::default();
    let mut service = start(&mailbox);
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
        service
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(count.load(SeqCst), 512);
}

#[test]
fn pending_job_can_enqueue_without_being_overtaken() {
    let mailbox = Arc::new(Mailbox::default());
    let mut service = start(&mailbox);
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
    let (worker, w) = counter();
    let mut cx = Context::from_waker(&w);
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(worker.0.load(SeqCst), 1);
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(Ok((1, nested))) = first.as_mut().poll(&mut cx) else {
        panic!("first job didn't finish");
    };
    assert_eq!(second.poll(&mut cx), Poll::Ready(Ok(2)));
    assert_eq!(pin!(nested).poll(&mut cx), Poll::Ready(Ok(3)));
}

#[test]
fn concurrent_producers_receive_their_own_results() {
    let mailbox = Mailbox::default();
    let mut service = start(&mailbox);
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
        let mut cx = Context::from_waker(Waker::noop());
        assert!(service.as_mut().poll(&mut cx).is_pending());
        for (id, producer) in producers.into_iter().enumerate() {
            let jobs = producer.join().unwrap();
            assert!(service.as_mut().poll(&mut cx).is_pending());
            for (n, job) in jobs.into_iter().enumerate() {
                assert_eq!(pin!(job).poll(&mut cx), Poll::Ready(Ok((id, n))));
            }
        }
    });
}

#[test]
fn only_one_worker_can_be_claimed_even_after_shutdown() {
    let mailbox = Mailbox::default();
    let mut service = start(&mailbox);
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = pin!(mailbox.spawn(yield_now()).unwrap());
    let mut second = pin!(mailbox.spawn(async { 2 }).unwrap());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert!(mailbox.take_worker().is_none());
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    drop(service);
    assert_eq!(second.poll(&mut cx), Poll::Ready(Ok(2)));
    assert!(mailbox.take_worker().is_none());
}

#[test]
fn shutdown_wakes_running_and_queued_joiners_and_rejects_more_work() {
    let mailbox = Mailbox::default();
    let mut service = start(&mailbox);
    let mut running = pin!(mailbox.spawn(yield_now()).unwrap());
    let mut queued = pin!(mailbox.spawn(async { panic!("queued job ran") }).unwrap());
    assert!(
        service
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let (calls, waker) = counter();
    let mut cx = Context::from_waker(&waker);
    assert!(running.as_mut().poll(&mut cx).is_pending());
    assert!(queued.as_mut().poll(&mut cx).is_pending());
    drop(service);
    assert_eq!(calls.0.load(SeqCst), 2);
    assert_eq!(running.poll(&mut cx), Poll::Ready(Err(JoinError)));
    assert_eq!(queued.poll(&mut cx), Poll::Ready(Err(JoinError)));
    assert!(!mailbox.try_open_running());
    assert!(mailbox.spawn(async {}).is_none());
}

#[test]
fn dropping_an_unpolled_service_permanently_closes_admission() {
    let mailbox = Mailbox::default();
    let service = mailbox.take_worker().unwrap().serve();
    assert!(!mailbox.try_open_running());
    assert!(mailbox.spawn(async {}).is_none());
    drop(service);
    assert!(!mailbox.try_open_running());
    assert!(mailbox.take_worker().is_none());
    assert!(mailbox.spawn(async {}).is_none());
}

#[test]
fn shutdown_drops_jobs_outside_the_queue_lock() {
    struct Reenter(Arc<Mailbox>);
    impl Drop for Reenter {
        fn drop(&mut self) {
            assert!(self.0.spawn(async {}).is_none());
        }
    }
    let mailbox = Arc::new(Mailbox::default());
    let worker = start(&mailbox);
    let guard = Reenter(mailbox.clone());
    let job = mailbox.spawn(async move { drop(guard) }).unwrap();
    drop(worker);
    assert_eq!(
        pin!(job).poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(JoinError))
    );
}

#[test]
fn submission_racing_worker_drop_never_strands_a_handle() {
    let mailbox = Mailbox::default();
    let worker = start(&mailbox);
    let start = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let producer = scope.spawn(|| {
            let mut handles = vec![mailbox.spawn(async {}).unwrap()];
            start.wait();
            for _ in 0..64 {
                if let Some(job) = mailbox.spawn(async {}) {
                    handles.push(job);
                }
            }
            handles
        });
        start.wait();
        drop(worker);
        let mut cx = Context::from_waker(Waker::noop());
        for job in producer.join().unwrap() {
            assert_eq!(pin!(job).poll(&mut cx), Poll::Ready(Err(JoinError)));
        }
        assert!(mailbox.spawn(async {}).is_none());
    });
}

#[test]
fn opening_for_cpu_startup_requires_a_polled_worker() {
    let mailbox = Mailbox::default();
    assert!(!mailbox.try_open_running());
    let mut service = Box::pin(mailbox.take_worker().unwrap().serve());
    assert!(!mailbox.try_open_running());
    assert!(mailbox.spawn(async {}).is_none());

    let mut cx = Context::from_waker(Waker::noop());
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert!(mailbox.spawn(async {}).is_none());
    assert!(mailbox.try_open_running());
    assert!(mailbox.try_open_running());
    let job = mailbox.spawn(async { 42 }).unwrap();
    assert!(service.as_mut().poll(&mut cx).is_pending());
    assert_eq!(pin!(job).poll(&mut cx), Poll::Ready(Ok(42)));

    drop(service);
    assert!(!mailbox.try_open_running());
    assert!(mailbox.spawn(async {}).is_none());
}

#[test]
fn a_worker_arriving_after_the_bsp_stops_waiting_cannot_admit_jobs() {
    let mailbox = Mailbox::default();
    assert!(!mailbox.try_open_running());
    let mut service = pin!(mailbox.take_worker().unwrap().serve());
    assert!(
        service
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    // Only the BSP can admit work, and it has already timed out.
    assert!(mailbox.spawn(async {}).is_none());
}
