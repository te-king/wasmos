//! Per-CPU executor loops and work for other processors.
//!
//! Each application processor has a mailbox of jobs, which its executor
//! runs one at a time ([`serve`]). [`spawn_on`] hands a future to one of
//! them, and gives back a [`JoinHandle`] to await its output.

use core::convert::Infallible;

use kernel_runtime::{Executor, JoinHandle, Mailbox, Runtime};
use spin::Once;

use crate::arch::{self, CpuId, WakeTarget};

static RUNTIME: Once<Runtime<WakeTarget>> = Once::new();

/// Set up wake routing and closed mailboxes before the BSP starts polling.
pub fn init(count: usize) {
    RUNTIME.call_once(|| Runtime::new(count));
}

/// Run this CPU's executor. The architecture handles interrupts and the
/// final readiness check after every batch, even when a task woke itself.
/// Only the owner can poll the executor. The hook borrows it read-only.
pub fn run(
    target: WakeTarget,
    mut after_poll: impl FnMut(&Executor),
    root: impl Future<Output = Infallible> + 'static,
) -> ! {
    let mut executor = RUNTIME.get().expect("runtime initialized").start(
        target.cpu().index(),
        target,
        async move { match root.await {} },
    );
    loop {
        executor.poll();
        after_poll(&executor);
    }
}

// SAFETY: This is the binary's only definition of Embassy's Rust ABI
// callback. The opaque context is a logical CPU index, never a pointer
// to dereference. Interrupts and remote CPUs can signal but never poll.
#[unsafe(export_name = "__pender")]
fn pend(context: *mut ()) {
    if let Some(target) = RUNTIME.get().and_then(|runtime| runtime.pend(context)) {
        arch::wake(target);
    }
}

/// Opens `cpu`'s mailbox, once it has started: from then on, its jobs are
/// waiting for [`serve`] on it.
///
/// # Panics
/// If [`init`] hasn't made a mailbox for `cpu`.
#[cfg(target_arch = "x86_64")]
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
#[cfg(target_arch = "x86_64")]
pub async fn serve(cpu: CpuId) -> Infallible {
    mailbox(cpu)
        .expect("no mailbox for this processor")
        .take_worker()
        .expect("only one worker per processor")
        .serve()
        .await
}

fn mailbox(cpu: CpuId) -> Option<&'static Mailbox> {
    RUNTIME.get()?.mailbox(cpu.index())
}
