//! A queue in use by a device, and the requests made on it.

use alloc::{sync::Arc, task::Wake};
use core::{
    fmt,
    future::{Future, poll_fn},
    mem::ManuallyDrop,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
};

use maitake_sync::{Semaphore, semaphore::Permit};
use spin::Mutex;
use thiserror::Error;

use crate::{
    dma::{Buffer, Dma, DmaError, Filled},
    queue::{Broken, Queue, Release, Rings},
};

/// The device side of a queue: what a transport such as virtio-pci provides.
///
/// # Safety
/// The device may only access the rings given to `start`, and only from then
/// until `stop` returns true. It may only access a buffer described in them
/// until it returns the buffer in the used ring.
pub unsafe trait Device {
    /// Tells the device where its rings are, and lets it run.
    ///
    /// # Safety
    /// The device may access the rings until `stop` returns true, and each
    /// buffer described in them until then or until it returns the buffer.
    unsafe fn start(&mut self, rings: Rings);
    /// Tells the device that buffers are available.
    fn notify(&mut self);

    /// Whether the device has reported a failure instead of completing requests.
    fn needs_reset(&self) -> bool {
        false
    }
    /// Stops the device for good. Returns whether it's certain to have
    /// stopped: if not, the memory it might still access is never freed.
    fn stop(&mut self) -> bool;
}

/// A queue that a device is running on. Dropping it stops the device.
pub struct Running<D: Device> {
    dma: Dma,
    // One permit per free descriptor, including those reserved by waiters.
    // Return it only once both the device and the request are finished.
    slots: Semaphore,
    // Interrupt handlers never touch this, only the tasks they wake, so it
    // doesn't need to hold interrupts off.
    state: Mutex<State<D>>,
}

struct State<D> {
    device: D,
    /// Only dropped once the device has stopped.
    queue: ManuallyDrop<Queue>,
}

/// A rejected submission returns the original buffer to the caller.
#[derive(Debug, Error)]
pub enum FillError {
    #[error("the queue is full")]
    Full(Buffer),
    #[error("the device cannot reach the whole buffer")]
    Unreachable(Buffer),
}

// maitake-sync clones and replaces wakers under its waiter lock. A custom
// waker can re-enter finish() and return a permit, so keep the task's own
// clone/drop callbacks outside that lock. Only contended submissions need
// a forwarding waker.
struct Forward(Waker);

impl Wake for Forward {
    fn wake(self: Arc<Self>) {
        self.0.wake_by_ref();
    }
}

async fn reserve(slots: &Semaphore) -> Permit<'_> {
    if let Ok(permit) = slots.try_acquire(1) {
        return permit;
    }

    let mut previous: Option<Arc<Forward>> = None;
    let mut acquire = pin!(slots.acquire(1));
    poll_fn(|cx| {
        let next = match &previous {
            Some(old) if old.0.will_wake(cx.waker()) => old.clone(),
            _ => Arc::new(Forward(cx.waker().clone())),
        };
        let waker = Waker::from(next.clone());
        let result = acquire.as_mut().poll(&mut Context::from_waker(&waker));
        // Keep the previous waker alive until replacement has finished.
        previous = Some(next);
        result
    })
    .await
    .expect("the queue never closes its semaphore")
}

impl<D: Device> Running<D> {
    /// Starts `device` on `queue`.
    ///
    /// # Safety
    /// The queue must be configured for this device. Its size must be
    /// supported, and the queue's DMA mapper must translate both the rings
    /// and all submitted buffers into this device's address space for the
    /// lifetime of each allocation.
    ///
    /// ```compile_fail,E0133
    /// use virtqueue::{Device, Queue, Running};
    /// fn unpaired<D: Device>(device: D, queue: Queue) {
    ///     Running::start(device, queue);
    /// }
    /// ```
    pub unsafe fn start(device: D, queue: Queue) -> Self {
        // Made first, so that the device is stopped if `start` panics.
        let mut running = Running {
            dma: queue.dma(),
            slots: Semaphore::new(usize::from(queue.rings().size)),
            state: Mutex::new(State {
                device,
                queue: ManuallyDrop::new(queue),
            }),
        };
        let state = running.state.get_mut();
        // SAFETY: The queue owns the rings, and the buffers in them until
        // they're returned. It's only freed once `stop` has returned true.
        unsafe { state.device.start(state.queue.rings()) };
        running
    }

    /// The number of descriptors negotiated for this queue.
    pub fn capacity(&self) -> u16 {
        self.state.lock().queue.rings().size
    }

    /// A zeroed buffer of `len` bytes, which the device can reach.
    pub fn buffer(&self, len: usize) -> Result<Buffer, DmaError> {
        self.dma.buffer(len)
    }

    /// Asks the device to fill `buffer`. It's asked straight away, whether
    /// or not the request is polled.
    pub fn fill(&self, buffer: Buffer) -> Result<Request<'_, D>, FillError> {
        // A buffer can come from another device. Run our mapper before
        // locking or publishing anything to the device.
        let Some(address) = self.dma.address(buffer.region()) else {
            return Err(FillError::Unreachable(buffer));
        };
        let Ok(permit) = self.slots.try_acquire(1) else {
            return Err(FillError::Full(buffer));
        };
        Ok(self.submit(permit, buffer, address))
    }

    /// Wait for a descriptor in FIFO order, then submit the buffer.
    /// Dropping a pending wait cancels the reservation without starting DMA.
    /// An unreachable buffer fails immediately, even when the queue is full.
    pub async fn fill_wait(&self, buffer: Buffer) -> Result<Request<'_, D>, FillError> {
        let Some(address) = self.dma.address(buffer.region()) else {
            return Err(FillError::Unreachable(buffer));
        };
        let permit = reserve(&self.slots).await;
        Ok(self.submit(permit, buffer, address))
    }

    fn submit(&self, permit: Permit<'_>, buffer: Buffer, address: u64) -> Request<'_, D> {
        let mut state = self.state.lock();
        let id = state.queue.submit(buffer, address);
        // The slot now accounts for this permit, even if the future is
        // abandoned. Only a transition to Free returns it to the semaphore.
        permit.forget();
        state.device.notify();
        Request {
            running: self,
            id: Some(id),
        }
    }

    /// Finishes the requests whose buffers the device has given back. Call
    /// it whenever the device says it has.
    pub fn finish(&self) -> Result<(), Broken> {
        if self.state.lock().device.needs_reset() {
            return Err(Broken::NeedsReset);
        }
        loop {
            // Its own statement, so the lock is released before waking.
            let used = self.state.lock().queue.take_used()?;
            match used {
                Some(Release::Free) => self.slots.add_permits(1),
                Some(Release::Retained(Some(waker))) => waker.wake(),
                Some(Release::Retained(None)) => {}
                None => return Ok(()),
            }
        }
    }
}

impl<D: Device> Drop for Running<D> {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if state.device.stop() {
            // SAFETY: Dropped once, here. The device has stopped, so it
            // won't access the memory again.
            unsafe { ManuallyDrop::drop(&mut state.queue) };
        }
    }
}

/// A buffer being filled. Dropping it abandons the request: the queue frees
/// the buffer once the device gives it back.
#[must_use = "dropping a request abandons it"]
pub struct Request<'q, D: Device> {
    running: &'q Running<D>,
    /// Its descriptor, until it has its result.
    id: Option<u16>,
}

impl<D: Device> Future for Request<'_, D> {
    type Output = Filled;

    /// # Panics
    /// If polled again after it was ready.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Filled> {
        let id = self.id.expect("request polled after it finished");
        // Both cloning and dropping a waker may call back into this queue.
        let mut waker = Some(cx.waker().clone());
        let result = self.running.state.lock().queue.poll(id, &mut waker);
        if result.is_ready() {
            self.id = None;
            self.running.slots.add_permits(1);
        }
        result
    }
}

impl<D: Device> Drop for Request<'_, D> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let released = self.running.state.lock().queue.abandon(id);
            match released {
                Release::Free => self.running.slots.add_permits(1),
                Release::Retained(waker) => drop(waker),
            }
        }
    }
}

impl<D: Device> fmt::Debug for Request<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request").field("id", &self.id).finish()
    }
}
