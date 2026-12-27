//! Random numbers, from a virtio entropy device.

#![no_std]

extern crate alloc;

use alloc::rc::{Rc, Weak};
use embassy_futures::select::{Either, select};
use embedded_io_async::{ErrorKind, ErrorType, Read, ReadExactError};
use kernel_devices::{
    Timer,
    pci::{Found, Function, Interrupt, driver::Driver},
    virtio,
};
use thiserror::Error;
use virtqueue::{Broken, Buffer, DmaError, FillError, Running};

/// How many requests can be under way at once.
const QUEUE_SIZE: u16 = 8;
/// Limit DMA memory per concurrent read.
const MAX_CHUNK: usize = 4096;

/// Why there are no random numbers.
#[derive(Debug, Error)]
pub enum Error {
    #[error("not a modern virtio entropy device")]
    WrongDevice,
    #[error("entropy device stopped")]
    Stopped,
    #[error(transparent)]
    Virtio(#[from] virtio::Error),
    #[error(transparent)]
    Dma(#[from] DmaError),
    #[error(transparent)]
    Broken(#[from] Broken),
    #[error("the queue is full")]
    Full(Buffer),
    #[error("the device returned an empty buffer")]
    Empty,
}

impl embedded_io_async::Error for Error {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Empty | Self::Broken(_) => ErrorKind::InvalidData,
            Self::WrongDevice => ErrorKind::Unsupported,
            _ => ErrorKind::Other,
        }
    }
}

impl From<FillError> for Error {
    fn from(error: FillError) -> Self {
        match error {
            FillError::Full(buffer) => Self::Full(buffer),
            FillError::Unreachable(_) => Self::Dma(DmaError::Unreachable),
        }
    }
}

pub struct VirtioRng {
    entropy: Rc<Entropy>,
    interrupt: Interrupt,
}

impl Driver for VirtioRng {
    const NAME: &'static str = "virtio-rng";
    type Error = Error;

    fn supports(found: &Found) -> bool {
        virtio::is(found, virtio::Id::Rng)
    }

    async fn start(function: Function, timer: &impl Timer) -> Result<Self, Error> {
        if !virtio::is_claimed(&function, virtio::Id::Rng) {
            return Err(Error::WrongDevice);
        }
        let (prepared, interrupt) = virtio::Reset::new(function, timer)
            .await?
            .negotiate()?
            .queue(QUEUE_SIZE)?;
        Ok(Self {
            entropy: Rc::new(Entropy(prepared.start())),
            interrupt,
        })
    }

    async fn service(&mut self) -> Error {
        self.interrupt
            .serve(|| self.entropy.0.finish())
            .await
            .into()
    }
}

impl VirtioRng {
    /// Service queue completions while a caller borrows the entropy source.
    pub async fn with_entropy<T>(
        &mut self,
        work: impl AsyncFnOnce(&Entropy) -> T,
    ) -> Result<T, Error> {
        let entropy = self.entropy.clone();
        match select(work(&entropy), self.service()).await {
            Either::First(output) => Ok(output),
            Either::Second(err) => Err(err),
        }
    }

    /// Publish a BSP-local reader without keeping the DMA queue alive.
    /// The registered driver remains the only interrupt consumer.
    pub fn reader(&self) -> Reader {
        Reader(Rc::downgrade(&self.entropy))
    }
}

/// A local reader for use alongside the registered device service.
/// An idle handle does not own the queue. The supervisor must cancel a
/// pending read when the service fails, releasing its temporary borrow.
#[derive(Clone)]
pub struct Reader(Weak<Entropy>);

impl ErrorType for Reader {
    type Error = Error;
}

impl Read for Reader {
    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        let queue = self.0.upgrade().ok_or(Error::Stopped)?;
        queue.as_ref().read(dst).await
    }

    async fn read_exact(&mut self, dst: &mut [u8]) -> Result<(), ReadExactError<Error>> {
        // Delegate the whole read so short completions reuse the DMA buffer.
        let queue = self.0.upgrade().ok_or(Error::Stopped)?;
        queue.as_ref().read_exact(dst).await
    }
}

/// A running entropy device. Use [`Entropy::random`] for a fixed-size
/// array or pass a shared reference to an embedded async reader consumer.
///
/// ```
/// use driver_virtio_rng::Entropy;
/// use embedded_io_async::Read;
///
/// async fn sample(mut entropy: &Entropy, dst: &mut [u8]) {
///     entropy.read_exact(dst).await.unwrap();
/// }
/// ```
pub struct Entropy(Running<virtio::Stopped>);

#[derive(Clone, Copy)]
enum Submission {
    Immediate,
    Wait,
}

impl Entropy {
    /// The maximum number of simultaneous requests.
    pub fn capacity(&self) -> u16 {
        self.0.capacity()
    }

    /// Returns `N` random bytes. It fails with [`Error::Full`] rather than
    /// wait if the device already has as many requests as it can take.
    pub async fn random<const N: usize>(&self) -> Result<[u8; N], Error> {
        let mut random = [0; N];
        self.fill_bytes(&mut random, Submission::Immediate).await?;
        Ok(random)
    }

    // Never lend the caller's slice to the device. An abandoned request
    // can outlive the slice and must retain its own DMA allocation.
    async fn chunk(
        &self,
        dst: &mut [u8],
        buffer: Buffer,
        mode: Submission,
    ) -> Result<(usize, Buffer), Error> {
        let request = match mode {
            Submission::Immediate => self.0.fill(buffer)?,
            Submission::Wait => self.0.fill_wait(buffer).await?,
        };
        let filled = request.await;
        let bytes = filled.bytes();
        if bytes.is_empty() {
            return Err(Error::Empty);
        }
        let count = bytes.len().min(dst.len());
        dst[..count].copy_from_slice(&bytes[..count]);
        Ok((count, filled.into_buffer()))
    }

    async fn fill_bytes(&self, mut dst: &mut [u8], mode: Submission) -> Result<(), Error> {
        if dst.is_empty() {
            return Ok(());
        }
        // Reuse the allocation even when each completion is only one byte.
        let mut buffer = self.0.buffer(dst.len().min(MAX_CHUNK))?;
        while !dst.is_empty() {
            let (count, returned) = self.chunk(dst, buffer, mode).await?;
            buffer = returned;
            dst = &mut dst[count..];
        }
        Ok(())
    }
}

impl ErrorType for &Entropy {
    type Error = Error;
}

/// Each nonempty read waits for a free slot and one completion. Cancelling
/// before submission gives up the reservation. After submission the slot
/// remains occupied until the device finishes. Only completed chunks change
/// the destination, so an exact read can leave a partially filled slice.
impl Read for &Entropy {
    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        if dst.is_empty() {
            return Ok(0);
        }
        let buffer = self.0.buffer(dst.len().min(MAX_CHUNK))?;
        let (count, _) = self.chunk(dst, buffer, Submission::Wait).await?;
        Ok(count)
    }

    async fn read_exact(&mut self, dst: &mut [u8]) -> Result<(), ReadExactError<Error>> {
        self.fill_bytes(dst, Submission::Wait)
            .await
            .map_err(ReadExactError::Other)
    }
}
