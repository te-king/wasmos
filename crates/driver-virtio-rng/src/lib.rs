//! Random numbers, from a virtio entropy device.

#![no_std]

use core::pin::pin;

use futures_util::future::{Either, select};
use kernel_devices::{
    Timer,
    pci::{Found, Function},
    virtio,
};
use thiserror::Error;
use virtqueue::{Broken, Buffer, DmaError, FillError, Running};

/// Virtio's number for entropy devices.
const KIND: u16 = 4;
/// How many requests can be under way at once.
const QUEUE_SIZE: u16 = 8;

/// Why there are no random numbers.
#[derive(Debug, Error)]
pub enum Error {
    #[error("not a modern virtio entropy device")]
    WrongDevice,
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

impl From<FillError> for Error {
    fn from(error: FillError) -> Self {
        match error {
            FillError::Full(buffer) => Self::Full(buffer),
            FillError::Unreachable(_) => Self::Dma(DmaError::Unreachable),
        }
    }
}

/// Whether this driver is for `found`.
pub fn supports(found: &Found) -> bool {
    virtio::is(found, KIND)
}

/// Runs `work` with the entropy device `function`, serving its interrupts
/// meanwhile, and returns what `work` returns. On exit the driver attempts
/// to stop the device, retaining DMA memory if shutdown cannot be confirmed.
pub async fn serve<T>(
    function: Function,
    timer: &impl Timer,
    work: impl AsyncFnOnce(&Entropy) -> T,
) -> Result<T, Error> {
    if !virtio::is_claimed(&function, KIND) {
        return Err(Error::WrongDevice);
    }
    let (prepared, mut interrupt) = virtio::Reset::new(function, timer)
        .await?
        .negotiate()?
        .queue(QUEUE_SIZE)?;
    let entropy = Entropy(prepared.start());
    let work = pin!(work(&entropy));
    let service = pin!(interrupt.serve(|| entropy.0.finish()));
    match select(work, service).await {
        Either::Left((output, _)) => Ok(output),
        Either::Right((broken, _)) => Err(broken.into()),
    }
}

/// A running entropy device.
pub struct Entropy(Running<virtio::Stopped>);

impl Entropy {
    /// The maximum number of simultaneous requests.
    pub fn capacity(&self) -> u16 {
        self.0.capacity()
    }

    /// Returns `N` random bytes. It fails with [`Error::Full`] rather than
    /// wait if the device already has as many requests as it can take.
    pub async fn random<const N: usize>(&self) -> Result<[u8; N], Error> {
        let mut random = [0; N];
        let mut rest = &mut random[..];
        if N == 0 {
            return Ok(random);
        }
        // Reuse a bounded allocation across short completions. The last
        // completion can contain more bytes than the caller still needs.
        let mut buffer = self.0.buffer(N.min(4096))?;
        while !rest.is_empty() {
            let filled = self.0.fill(buffer)?.await;
            let bytes = filled.bytes();
            if bytes.is_empty() {
                return Err(Error::Empty);
            }
            let count = bytes.len().min(rest.len());
            let (now, later) = rest.split_at_mut(count);
            now.copy_from_slice(&bytes[..count]);
            buffer = filled.into_buffer();
            rest = later;
        }
        Ok(random)
    }
}
