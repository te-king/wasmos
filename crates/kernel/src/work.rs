//! Work for other processors.
//!
//! Each application processor has a mailbox of jobs, which its executor
//! runs one at a time ([`serve`]). [`spawn_on`] hands a future to one of
//! them, and gives back a [`JoinHandle`] to await its output.

use alloc::boxed::Box;
use core::convert::Infallible;

use kernel_runtime::{JoinHandle, Mailbox};
use spin::Once;

use crate::arch::CpuId;

/// Every processor's mailbox, by id.
static MAILBOXES: Once<Box<[Mailbox]>> = Once::new();

/// Makes a closed mailbox for each of `count` processors.
pub fn init(count: usize) {
    MAILBOXES.call_once(|| (0..count).map(|_| Mailbox::default()).collect());
}

/// Opens `cpu`'s mailbox, once it has started: from then on, its jobs are
/// waiting for [`serve`] on it.
///
/// # Panics
/// If [`init`] hasn't made a mailbox for `cpu`.
pub fn open(cpu: CpuId) {
    mailbox(cpu).expect("no mailbox for this processor").open();
}

/// Runs `future` on processor `cpu`, after the jobs already handed to it.
/// Returns a handle to await its output, or `None` if the mailbox is closed.
pub fn spawn_on<T: Send + 'static>(
    cpu: CpuId,
    future: impl Future<Output = T> + Send + 'static,
) -> Option<JoinHandle<T>> {
    mailbox(cpu)?.spawn(future)
}

/// Runs the jobs handed to processor `cpu`, one at a time, forever. It's
/// the root future of an application processor's executor.
///
/// # Panics
/// If the mailbox is missing or its worker was already claimed.
pub async fn serve(cpu: CpuId) -> Infallible {
    mailbox(cpu)
        .expect("no mailbox for this processor")
        .take_worker()
        .expect("only one worker per processor")
        .serve()
        .await
}

fn mailbox(cpu: CpuId) -> Option<&'static Mailbox> {
    MAILBOXES.get()?.get(cpu.index())
}
