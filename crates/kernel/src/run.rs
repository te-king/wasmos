//! The BSP owns a guest run through cancellation and remote acknowledgement.

use embassy_futures::select::{Either, Either3, select, select3};
use futures_channel::oneshot;
use futures_util::future::try_join3;
use kernel_runtime::{JoinHandle, Mailbox};

use crate::{CpuId, Error, drivers};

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

    async fn join(slot: &mut Option<Self>) -> Result<(), Error> {
        let Some(job) = slot else { return Ok(()) };
        let cpu = job.cpu;
        let result = (&mut job.done).await;
        // A later failure must never poll a completed receiver again.
        *slot = None;
        result
            .map_err(|_| Error::Cancelled { cpu })?
            .map_err(|error| Error::Guest { cpu, error })
    }
}

/// Check devices before submitting work. On failure the losing local
/// futures are dropped, but the BSP keeps the outstanding AP handle.
pub(super) async fn supervise(
    mut failure: impl AsyncFnMut() -> drivers::Error,
    local: impl Future<Output = GuestResult>,
    spawn: impl FnOnce() -> Result<Option<Remote>, Error>,
    check: impl Future<Output = ()>,
    timeout: impl Future<Output = ()>,
) -> Result<(), Error> {
    let mut remote = None;
    let work = async {
        remote = spawn()?;
        try_join3(
            async {
                local.await.map_err(|error| Error::Guest {
                    cpu: CpuId::BSP,
                    error,
                })
            },
            Remote::join(&mut remote),
            async {
                check.await;
                Ok(())
            },
        )
        .await?;
        Ok(())
    };
    let cause = match select(failure(), work).await {
        Either::First(err) => Error::Service(err),
        Either::Second(Err(err)) => err,
        Either::Second(Ok(())) => return Ok(()),
    };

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
                Either3::Third(err) => crate::logln!("PCI device failed during shutdown: {err}"),
            }
        }
    }
    Err(cause)
}

#[cfg(test)]
mod tests;
