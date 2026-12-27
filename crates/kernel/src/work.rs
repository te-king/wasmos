//! Per-CPU executor loops and work for other processors.
//!
//! Each application processor has a mailbox of jobs, which its executor
//! runs one at a time ([`serve`]).

use core::convert::Infallible;

use kernel_runtime::{Executor, Mailbox, Runtime};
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

/// The BSP alone admits work. A late AP can start its worker after a
/// timeout, but the mailbox stays closed if the BSP has stopped waiting.
pub async fn wait_for_worker(cpu: CpuId, timer: &kernel_time::Timer) -> bool {
    let mailbox = mailbox(cpu).expect("no mailbox for this processor");
    timer.within(100, || mailbox.try_open_running()).await
}

/// Runs `future` on processor `cpu`, after the jobs already handed to it.
/// Returns a handle to await its output, or `None` if the mailbox is closed.
#[cfg(debug_assertions)]
pub fn spawn_on<T: Send + 'static>(
    cpu: CpuId,
    future: impl Future<Output = T> + Send + 'static,
) -> Option<kernel_runtime::JoinHandle<T>> {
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

/// The BSP uses the mailbox to submit a cancellable guest to a ready AP.
pub fn mailbox(cpu: CpuId) -> Option<&'static Mailbox> {
    RUNTIME.get()?.mailbox(cpu.index())
}
