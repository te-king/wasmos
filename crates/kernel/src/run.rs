//! The BSP owns a guest run through cancellation and remote acknowledgement.

use embassy_futures::select::{Either, Either3, select, select3};
use futures_channel::oneshot;
use futures_util::future::try_join3;
use kernel_runtime::{JoinHandle, Mailbox};

use crate::{CpuId, Error, drivers};

/// Created only after both guest joins and the smoke checks succeed.
/// Shared shutdown code emits the record after the clock and devices stop.
pub(super) struct Completed {
    pub ready: alloc::vec::Vec<CpuId>,
    pub remote: Option<CpuId>,
}

impl core::fmt::Display for Completed {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Report the actual join, independently of the CPU placement policy.
        let guests: &[_] = match self.remote {
            Some(cpu) => &[CpuId::BSP, cpu],
            None => &[CpuId::BSP],
        };
        wasmos_abi::boot::Success {
            ready: &self.ready,
            guests,
        }
        .fmt(f)
    }
}

type GuestResult = Result<(), kernel_wasm::Error>;

/// Keep cancellation independent of the FIFO. Dropping the sender also
/// interrupts a pending guest if the owner itself is dropped.
pub(super) struct Remote {
    cpu: CpuId,
    cancel: oneshot::Sender<()>,
    done: JoinHandle<GuestResult>,
}

impl Remote {
    pub(super) fn spawn(
        cpu: CpuId,
        mailbox: &Mailbox,
        guest: impl Future<Output = GuestResult> + Send + 'static,
    ) -> Result<Self, Error> {
        let (cancel, cancelled) = oneshot::channel();
        let done = mailbox
            .spawn(async move {
                // Cancellation wins before the first guest poll as well as
                // between slices. Drop the guest before the worker replies.
                match select(cancelled, guest).await {
                    Either::First(_) => Ok(()),
                    Either::Second(result) => result,
                }
            })
            .ok_or(Error::Cancelled { cpu })?;
        Ok(Self { cpu, cancel, done })
    }

    async fn join(slot: &mut Option<Self>) -> Result<Option<CpuId>, Error> {
        let Some(job) = slot else { return Ok(None) };
        let cpu = job.cpu;
        let result = (&mut job.done).await;
        // A later failure must never poll a completed receiver again.
        *slot = None;
        result
            .map_err(|_| Error::Cancelled { cpu })?
            .map_err(|error| Error::Guest { cpu, error })?;
        Ok(Some(cpu))
    }
}

/// Check devices before submitting work. On failure the losing local
/// futures are dropped, but the BSP keeps the outstanding AP handle.
pub(super) async fn supervise(
    mut failure: impl AsyncFnMut() -> drivers::Error,
    local: impl Future<Output = GuestResult>,
    spawn: impl FnOnce() -> Result<Option<Remote>, Error>,
    check: impl Future<Output = Result<(), drivers::Error>>,
    timeout: impl Future<Output = ()>,
) -> Result<Option<CpuId>, Error> {
    let mut remote = None;
    let work = async {
        remote = spawn()?;
        let (_, joined, _) = try_join3(
            async {
                local.await.map_err(|error| Error::Guest {
                    cpu: CpuId::BSP,
                    error,
                })
            },
            Remote::join(&mut remote),
            async { check.await.map_err(Error::Service) },
        )
        .await?;
        Ok(joined)
    };
    let cause = match select(failure(), work).await {
        Either::First(err) => Error::Service(err),
        Either::Second(Err(err)) => err,
        Either::Second(Ok(joined)) => return Ok(joined),
    };

    if let Error::Service(err) = &cause {
        log::error!(target: "pci", "pci: {err}");
    }
    if let Some(mut job) = remote {
        let _ = job.cancel.send(());
        // Start the deadline only now. Later device faults cannot extend
        // it or replace the original error. Keep healthy devices running.
        let mut deadline = core::pin::pin!(timeout);
        loop {
            match select3(&mut job.done, deadline.as_mut(), failure()).await {
                Either3::First(_) => break,
                Either3::Second(()) => {
                    // The kernel panic handlers terminate without unwinding.
                    panic!("{cause}. cpu {}: guest shutdown timed out", job.cpu);
                }
                Either3::Third(err) => {
                    log::error!(target: "pci", "PCI device failed during shutdown: {err}")
                }
            }
        }
    }
    Err(cause)
}

#[cfg(test)]
mod tests;
