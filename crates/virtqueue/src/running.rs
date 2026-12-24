//! A queue in use by a device, and the requests made on it.

use core::{
    fmt,
    future::Future,
    mem::ManuallyDrop,
    pin::Pin,
    task::{Context, Poll},
};

use spin::Mutex;
use thiserror::Error;

use crate::{
    dma::{Buffer, DmaError, Filled},
    queue::{Broken, Queue, Rings},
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
    /// Stops the device for good. Returns whether it's certain to have
    /// stopped: if not, the memory it might still access is never freed.
    fn stop(&mut self) -> bool;
}

/// A queue that a device is running on. Dropping it stops the device.
pub struct Running<D: Device> {
    // Interrupt handlers never touch this, only the tasks they wake, so it
    // doesn't need to hold interrupts off.
    state: Mutex<State<D>>,
}

struct State<D> {
    device: D,
    /// Only dropped once the device has stopped.
    queue: ManuallyDrop<Queue>,
}

/// Every descriptor is in use. Holds the buffer that didn't fit.
#[derive(Debug, Error)]
#[error("the queue is full")]
pub struct Full(pub Buffer);

impl<D: Device> Running<D> {
    /// Starts `device` on `queue`.
    pub fn start(device: D, queue: Queue) -> Self {
        // Made first, so that the device is stopped if `start` panics.
        let mut running = Running {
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

    /// A zeroed buffer of `len` bytes, which the device can reach.
    pub fn buffer(&self, len: usize) -> Result<Buffer, DmaError> {
        let dma = self.state.lock().queue.dma();
        dma.buffer(len)
    }

    /// Asks the device to fill `buffer`. It's asked straight away, whether
    /// or not the request is polled.
    pub fn fill(&self, buffer: Buffer) -> Result<Request<'_, D>, Full> {
        let mut state = self.state.lock();
        let id = state.queue.submit(buffer).map_err(Full)?;
        state.device.notify();
        Ok(Request {
            running: self,
            id: Some(id),
        })
    }

    /// Finishes the requests whose buffers the device has given back. Call
    /// it whenever the device says it has.
    pub fn finish(&self) -> Result<(), Broken> {
        loop {
            // Its own statement, so the lock is released before waking.
            let used = self.state.lock().queue.take_used()?;
            match used {
                Some(Some(waker)) => waker.wake(),
                Some(None) => {}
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
        let result = self.running.state.lock().queue.poll(id, cx.waker());
        if result.is_ready() {
            self.id = None;
        }
        result
    }
}

impl<D: Device> Drop for Request<'_, D> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.running.state.lock().queue.abandon(id);
        }
    }
}

impl<D: Device> fmt::Debug for Request<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request").field("id", &self.id).finish()
    }
}
