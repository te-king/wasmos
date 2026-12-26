//! Drives a queue against a fake device, which only knows what a real one
//! would: the addresses of the rings.

use std::{
    future::Future,
    pin::pin,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use virtqueue::{Broken, Device, Dma, DmaError, FillError, Queue, Rings, Running};

const SIZE: u16 = 4;

fn dma() -> Dma {
    // SAFETY: The fake device is this process, so it sees the same addresses.
    unsafe { Dma::new(|start, _| Some(start.expose_provenance() as u64)) }
}

fn at<T>(address: u64) -> *mut T {
    ptr::with_exposed_provenance_mut(address as usize)
}

/// The device's end of the queue, shared between the queue and the test.
#[derive(Clone, Default)]
struct Fake(Arc<Shared>);

#[derive(Default)]
struct Shared {
    rings: Mutex<Option<Rings>>,
    taken: AtomicU16,
    returned: AtomicU16,
    notified: AtomicUsize,
    stopped: AtomicBool,
    wont_stop: AtomicBool,
}

// SAFETY: The tests only have it access memory before the queue is dropped,
// or after `stop` has returned false.
unsafe impl Device for Fake {
    unsafe fn start(&mut self, rings: Rings) {
        *self.0.rings.lock().unwrap() = Some(rings);
    }

    fn notify(&mut self) {
        self.0.notified.fetch_add(1, Ordering::Relaxed);
    }

    /// First fills every buffer it can, as a real device might, which Miri
    /// would report if the memory had been freed already.
    fn stop(&mut self) -> bool {
        while let Some(taken) = self.take() {
            taken.write(b"!");
        }
        self.0.stopped.store(true, Ordering::Relaxed);
        !self.0.wont_stop.load(Ordering::Relaxed)
    }
}

/// A buffer the device has taken.
#[derive(Clone, Copy)]
struct Taken {
    id: u16,
    address: u64,
    len: u32,
}

impl Taken {
    fn write(self, bytes: &[u8]) {
        assert!(bytes.len() <= self.len as usize);
        // SAFETY: The queue keeps the buffer until it's returned.
        unsafe { at::<u8>(self.address).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    }
}

impl Fake {
    /// Takes the next available buffer.
    fn take(&self) -> Option<Taken> {
        let rings = self.0.rings.lock().unwrap();
        let rings = rings.as_ref().unwrap();
        let next = self.0.taken.load(Ordering::Relaxed);
        // SAFETY: The offsets are from the virtio specification, and the
        // queue's memory lives as long as the device runs.
        unsafe {
            let index = AtomicU16::from_ptr(at(rings.available + 2)).load(Ordering::Acquire);
            (index != next).then(|| {
                self.0.taken.store(next.wrapping_add(1), Ordering::Relaxed);
                let id = at::<u16>(rings.available + 4 + u64::from(next % rings.size) * 2).read();
                let descriptor = rings.descriptors + u64::from(id) * 16;
                assert_eq!(at::<u16>(descriptor + 12).read(), 2, "device-writable");
                Taken {
                    id,
                    address: at::<u64>(descriptor).read(),
                    len: at::<u32>(descriptor + 8).read(),
                }
            })
        }
    }

    /// Returns a buffer, saying that `len` bytes were written.
    fn give_back(&self, id: u32, len: u32) {
        let rings = self.0.rings.lock().unwrap();
        let rings = rings.as_ref().unwrap();
        let next = self.0.returned.fetch_add(1, Ordering::Relaxed);
        // SAFETY: As for `take`.
        unsafe {
            let entry = rings.used + 4 + u64::from(next % rings.size) * 8;
            at::<u32>(entry).write(id);
            at::<u32>(entry + 4).write(len);
            AtomicU16::from_ptr(at(rings.used + 2)).store(next.wrapping_add(1), Ordering::Release);
        }
    }
}

fn start() -> (Fake, Running<Fake>) {
    let fake = Fake::default();
    let queue = Queue::new(dma(), SIZE).unwrap();
    // SAFETY: Fake accepts this size and uses process addresses for all DMA.
    let running = unsafe { Running::start(fake.clone(), queue) };
    (fake, running)
}

#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn requests_finish_in_any_order_and_wake_their_tasks() {
    let (fake, running) = start();
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);

    let mut first = pin!(running.fill(dma().buffer(8).unwrap()).unwrap());
    let mut second = pin!(running.fill(dma().buffer(8).unwrap()).unwrap());
    assert_eq!(fake.0.notified.load(Ordering::Relaxed), 2);
    assert!(first.as_mut().poll(&mut cx).is_pending());

    let (a, b) = (fake.take().unwrap(), fake.take().unwrap());
    b.write(b"second");
    fake.give_back(b.id.into(), 6);
    running.finish().unwrap();
    assert!(!woken.0.load(Ordering::Relaxed));
    let Poll::Ready(filled) = second.as_mut().poll(&mut cx) else {
        panic!("second should have finished");
    };
    assert_eq!(filled.bytes(), b"second");

    a.write(b"1st");
    fake.give_back(a.id.into(), 3);
    running.finish().unwrap();
    assert!(woken.0.load(Ordering::Relaxed));
    let Poll::Ready(filled) = first.as_mut().poll(&mut cx) else {
        panic!("first should have finished");
    };
    assert_eq!(filled.bytes(), b"1st");
}

#[test]
fn a_dropped_request_keeps_its_buffer_until_the_device_is_done() {
    let (fake, running) = start();
    drop(running.fill(dma().buffer(8).unwrap()).unwrap());
    let taken = fake.take().unwrap();

    // Its descriptor isn't reused while the device has it.
    let others: Vec<_> = (1..SIZE)
        .map(|_| running.fill(dma().buffer(8).unwrap()).unwrap())
        .collect();
    let Err(FillError::Full(buffer)) = running.fill(dma().buffer(8).unwrap()) else {
        panic!("the abandoned descriptor was reused");
    };

    // Miri would report this write if the buffer had been freed.
    taken.write(b"late");
    fake.give_back(taken.id.into(), 4);
    running.finish().unwrap();
    drop(running.fill(buffer).unwrap());
    drop(others);
}

#[test]
fn indices_wrap_around() {
    let (fake, running) = start();
    let mut cx = Context::from_waker(Waker::noop());
    let mut buffer = dma().buffer(1).unwrap();
    let rounds = if cfg!(miri) { 10 } else { 70_000_u32 };
    for round in 0..rounds {
        let mut request = pin!(running.fill(buffer).unwrap());
        let taken = fake.take().unwrap();
        taken.write(&[round as u8]);
        fake.give_back(taken.id.into(), 1);
        running.finish().unwrap();
        let Poll::Ready(filled) = request.as_mut().poll(&mut cx) else {
            panic!("round {round} didn't finish");
        };
        assert_eq!(filled.bytes(), [round as u8]);
        buffer = filled.into_buffer();
    }
}

#[test]
fn a_broken_device_is_an_error() {
    let broken = |give_back: fn(&Fake, Taken)| {
        let (fake, running) = start();
        let _request = running.fill(dma().buffer(8).unwrap()).unwrap();
        let taken = fake.take().unwrap();
        give_back(&fake, taken);
        running.finish().unwrap_err()
    };
    let too_long = Broken::TooLong {
        len: 9,
        capacity: 8,
    };
    assert_eq!(broken(|fake, t| fake.give_back(t.id.into(), 9)), too_long);
    assert_eq!(
        broken(|fake, _| fake.give_back(99, 0)),
        Broken::UnknownBuffer(99)
    );
    let twice = |fake: &Fake, t: Taken| {
        fake.give_back(t.id.into(), 0);
        fake.give_back(t.id.into(), 0);
    };
    assert_eq!(broken(twice), Broken::UnknownBuffer(0));
    let too_many = |fake: &Fake, t: Taken| {
        (0..=SIZE).for_each(|_| fake.give_back(t.id.into(), 0));
    };
    assert_eq!(broken(too_many), Broken::TooMany);
}

#[test]
fn the_device_stops_before_its_memory_is_freed() {
    let (fake, running) = start();
    std::mem::forget(running.fill(dma().buffer(8).unwrap()).unwrap());
    drop(running);
    assert!(fake.0.stopped.load(Ordering::Relaxed));
}

// Leaks on purpose, so Miri needs `-Zmiri-ignore-leaks`.
#[test]
fn a_device_that_wont_stop_keeps_its_memory() {
    let (fake, running) = start();
    fake.0.wont_stop.store(true, Ordering::Relaxed);
    drop(running.fill(dma().buffer(8).unwrap()).unwrap());
    let taken = fake.take().unwrap();
    drop(running);
    taken.write(b"still");
    fake.give_back(taken.id.into(), 5);
}

#[test]
fn dma_must_reach_the_padding_after_the_used_ring() {
    // With one descriptor, the available ring starts at 16 and the used
    // ring at 24. Its event field ends at 38, followed by two padding bytes.
    // SAFETY: Every accepted range has the same address in the fake device.
    let short =
        unsafe { Dma::new(|start, len| (len <= 38).then(|| start.expose_provenance() as u64)) };
    assert!(matches!(Queue::new(short, 1), Err(DmaError::Unreachable)));
}

#[test]
fn unusable_memory_is_an_error() {
    // SAFETY: It never returns an address.
    let unreachable = unsafe { Dma::new(|_, _| None) };
    assert_eq!(unreachable.buffer(8).unwrap_err(), DmaError::Unreachable);
    assert_eq!(dma().buffer(0).unwrap_err(), DmaError::Length);
}

#[test]
fn waker_callbacks_can_reenter_the_queue() {
    use std::task::{RawWaker, RawWakerVTable};

    struct Probe {
        queue: Running<Fake>,
        calls: AtomicUsize,
    }

    fn check(data: *const ()) {
        // SAFETY: Every waker points to the same leaked, thread-safe probe.
        let probe = unsafe { &*data.cast::<Probe>() };
        assert_eq!(probe.queue.capacity(), SIZE);
        probe.queue.finish().unwrap();
        probe.calls.fetch_add(1, Ordering::Relaxed);
    }
    fn clone(data: *const ()) -> RawWaker {
        check(data);
        RawWaker::new(data, &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, check, check, check);

    let (fake, queue) = start();
    let probe: &'static Probe = Box::leak(Box::new(Probe {
        queue,
        calls: AtomicUsize::new(0),
    }));
    // SAFETY: The probe lives forever, so all callbacks may use it without
    // reference counting. No callback mutates non-synchronised state.
    let waker = unsafe { Waker::new(ptr::from_ref(probe).cast(), &VTABLE) };
    let mut cx = Context::from_waker(&waker);
    let mut request = Box::pin(probe.queue.fill(dma().buffer(1).unwrap()).unwrap());
    assert!(request.as_mut().poll(&mut cx).is_pending());
    assert!(request.as_mut().poll(&mut cx).is_pending());
    drop(request);
    assert_eq!(probe.calls.load(Ordering::Relaxed), 4);

    // Fill the rest of the queue. Cloning the waiter's waker calls finish
    // just as the semaphore is about to register it. Returning the first
    // abandoned slot must neither deadlock nor lose the wakeup.
    for _ in 1..SIZE {
        drop(probe.queue.fill(dma().buffer(1).unwrap()).unwrap());
    }
    let taken = fake.take().unwrap();
    fake.give_back(taken.id.into(), 1);
    let waiting = pin!(probe.queue.fill_wait(dma().buffer(1).unwrap()));
    assert!(matches!(waiting.poll(&mut cx), Poll::Ready(Ok(_))));
}

fn restricted_queue() -> (Fake, Running<Fake>) {
    // SAFETY: Identity mapping for the rings and all buffers except those
    // of length 17. Checking the length catches partial-range validation.
    let restricted =
        unsafe { Dma::new(|start, len| (len != 17).then(|| start.expose_provenance() as u64)) };
    let fake = Fake::default();
    let queue = Queue::new(restricted, 1).unwrap();
    // SAFETY: Fake supports one slot. Every address the restricted mapper
    // accepts is a process address, just as for the unrestricted fake.
    (fake.clone(), unsafe { Running::start(fake, queue) })
}

#[test]
fn unreachable_foreign_buffer_is_returned_to_the_caller() {
    let (_, running) = restricted_queue();
    let buffer = dma().buffer(17).unwrap();
    let original = buffer.bytes().as_ptr();
    let Err(FillError::Unreachable(returned)) = running.fill(buffer) else {
        panic!("the receiving device cannot reach this buffer");
    };
    assert_eq!(returned.bytes().as_ptr(), original);
    assert_eq!(returned.bytes().len(), 17);
}

#[test]
fn rejected_mapping_leaves_the_queue_idle_and_reusable() {
    let (fake, running) = restricted_queue();
    assert!(matches!(
        running.fill(dma().buffer(17).unwrap()),
        Err(FillError::Unreachable(_))
    ));
    assert_eq!(fake.0.notified.load(Ordering::Relaxed), 0);
    assert!(fake.take().is_none());

    let _request = running.fill(dma().buffer(16).unwrap()).unwrap();
    assert_eq!(fake.0.notified.load(Ordering::Relaxed), 1);
    assert_eq!(fake.take().unwrap().id, 0);
}

#[test]
fn descriptor_uses_the_receivers_address_space() {
    // SAFETY: The source device sees process memory through a window
    // starting at 4 GiB. Only the identity-mapped receiver performs DMA.
    let source = unsafe {
        Dma::new(|start, len| {
            let bus = (start.expose_provenance() as u64).checked_add(1 << 32)?;
            bus.checked_add(len as u64)?;
            Some(bus)
        })
    };
    let buffer = source.buffer(8).unwrap();
    let expected = buffer.bytes().as_ptr().addr() as u64;
    let (fake, running) = start();
    let request = pin!(running.fill(buffer).unwrap());
    let taken = fake.take().unwrap();
    assert_eq!(taken.address, expected);
    taken.write(b"mapped");
    fake.give_back(taken.id.into(), 6);
    running.finish().unwrap();
    let Poll::Ready(filled) = request.poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("request still pending");
    };
    assert_eq!(filled.bytes(), b"mapped");
}

#[test]
fn a_waiter_wakes_only_when_both_sides_release_the_slot() {
    for release in ["consume", "drop done", "abandon"] {
        let (fake, running) = restricted_queue();
        let mut first = Some(Box::pin(running.fill(running.buffer(1).unwrap()).unwrap()));
        let taken = fake.take().unwrap();
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiting = pin!(running.fill_wait(running.buffer(1).unwrap()));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        if release == "abandon" {
            drop(first.take());
            assert!(!woken.0.load(Ordering::Relaxed));
        }
        taken.write(b"a");
        fake.give_back(taken.id.into(), 1);
        running.finish().unwrap();
        if let Some(mut request) = first {
            assert!(!woken.0.load(Ordering::Relaxed));
            if release == "consume" {
                assert!(request.as_mut().poll(&mut cx).is_ready());
            }
            drop(request);
        }
        assert!(woken.0.load(Ordering::Relaxed), "{release}");
        assert_eq!(fake.0.notified.load(Ordering::Relaxed), 1);
        assert!(matches!(waiting.poll(&mut cx), Poll::Ready(Ok(_))));
        assert_eq!(fake.0.notified.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn cancelling_a_waiter_before_or_after_wakeup_passes_capacity_on() {
    for cancel_after_wake in [false, true] {
        let (fake, running) = restricted_queue();
        drop(running.fill(running.buffer(1).unwrap()).unwrap());
        let taken = fake.take().unwrap();
        let mut waiters: Vec<_> = (0..3)
            .map(|_| {
                let woken = Arc::new(Woken::default());
                let mut wait = Box::pin(running.fill_wait(running.buffer(1).unwrap()));
                assert!(
                    wait.as_mut()
                        .poll(&mut Context::from_waker(&woken.clone().into()))
                        .is_pending()
                );
                (wait, woken)
            })
            .collect();
        let (first, flag) = waiters.remove(0);
        let mut first = Some(first);
        if !cancel_after_wake {
            drop(first.take());
        }
        fake.give_back(taken.id.into(), 1);
        running.finish().unwrap();
        assert_eq!(flag.0.load(Ordering::Relaxed), cancel_after_wake);
        drop(first);
        assert!(!waiters[1].1.0.load(Ordering::Relaxed));
        for (mut waiter, flag) in waiters {
            assert!(flag.0.load(Ordering::Relaxed));
            // A new nonblocking request cannot jump ahead of a notified waiter.
            assert!(matches!(
                running.fill(running.buffer(1).unwrap()),
                Err(FillError::Full(_))
            ));
            let Poll::Ready(Ok(request)) = waiter
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("notified waiter did not obtain its slot");
            };
            drop(request);
            let taken = fake.take().unwrap();
            fake.give_back(taken.id.into(), 1);
            running.finish().unwrap();
        }
        assert_eq!(fake.0.notified.load(Ordering::Relaxed), 3);
        assert!(running.fill(running.buffer(1).unwrap()).is_ok());
    }
}

#[test]
fn waiting_submission_rejects_unreachable_memory_even_when_full() {
    let (fake, running) = restricted_queue();
    let _busy = running.fill(running.buffer(1).unwrap()).unwrap();
    let wait = pin!(running.fill_wait(dma().buffer(17).unwrap()));
    assert!(matches!(
        wait.poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(FillError::Unreachable(_)))
    ));
    assert_eq!(fake.0.notified.load(Ordering::Relaxed), 1);
}
