//! Random numbers, from a virtio entropy device.

use core::pin::pin;

use futures_util::future::{Either, select};
use thiserror::Error;
use virtqueue::{Broken, DmaError, Full, Queue, Running};

use crate::{
    pci::{DMA, Found, Function},
    timer::Timer,
    virtio,
};

/// Virtio's number for entropy devices.
const KIND: u16 = 4;
/// How many requests can be under way at once.
const QUEUE_SIZE: u16 = 8;

/// Why there are no random numbers.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Virtio(#[from] virtio::Error),
    #[error(transparent)]
    Dma(#[from] DmaError),
    #[error(transparent)]
    Broken(#[from] Broken),
    #[error(transparent)]
    Full(#[from] Full),
    #[error("the device returned an empty buffer")]
    Empty,
}

/// Whether this driver is for `found`.
pub fn supports(found: &Found) -> bool {
    virtio::is(found, KIND)
}

/// Runs `work` with the entropy device `function`, serving its interrupts
/// meanwhile, and returns what `work` returns. However this ends, the device
/// has been stopped by then.
pub async fn serve<T>(
    function: Function,
    timer: &Timer,
    work: impl AsyncFnOnce(&Entropy) -> T,
) -> Result<T, Error> {
    let (device, size, mut interrupt) = virtio::Reset::new(function, timer)
        .await?
        .negotiate()?
        .queue(QUEUE_SIZE)?;
    let entropy = Entropy(Running::start(device, Queue::new(DMA, size)?));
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
    /// Returns `N` random bytes.
    pub async fn random<const N: usize>(&self) -> Result<[u8; N], Error> {
        let mut random = [0; N];
        let mut rest = &mut random[..];
        // The device may return fewer than it's asked for.
        while !rest.is_empty() {
            let filled = self.0.fill(DMA.buffer(rest.len())?)?.await;
            let bytes = filled.bytes();
            if bytes.is_empty() {
                return Err(Error::Empty);
            }
            let (now, later) = rest.split_at_mut(bytes.len());
            now.copy_from_slice(bytes);
            rest = later;
        }
        Ok(random)
    }
}
