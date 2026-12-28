//! One Embassy executor per processor. The platform supplies the interrupt
//! used to wake a halted processor and the final check before sleeping.

use alloc::boxed::Box;
use core::{
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use embassy_executor::raw;
use embassy_sync::once_lock::OnceLock;

use crate::Mailbox;

/// Shared routing table. Each processor starts its own executor, so its
/// root future can keep processor-local state across awaits. The platform
/// must route Embassy's single `__pender` callback to [`Self::pend`] on
/// the same runtime that starts the executors.
pub struct Runtime<T> {
    processors: Box<[Processor<T>]>,
}

struct Processor<T> {
    target: OnceLock<T>,
    pending: AtomicBool,
    mailbox: Mailbox,
}

impl<T: Copy> Runtime<T> {
    /// Allocate closed mailboxes and wake slots before starting any CPU.
    pub fn new(count: usize) -> Self {
        Self {
            processors: (0..count)
                .map(|_| Processor {
                    target: OnceLock::new(),
                    pending: AtomicBool::new(false),
                    mailbox: Mailbox::default(),
                })
                .collect(),
        }
    }

    /// Look up a mailbox. Submissions require a polled worker and BSP admission.
    pub fn mailbox(&self, index: usize) -> Option<&Mailbox> {
        Some(&self.processors.get(index)?.mailbox)
    }

    /// Start this processor's root task. Embassy requires permanent storage
    /// for the executor and task because wakers can outlive the future.
    /// Dynamic jobs reuse the mailbox worker's task.
    ///
    /// # Panics
    /// If the index is invalid or the processor already has an executor.
    pub fn start(
        &'static self,
        index: usize,
        target: T,
        root: impl Future<Output = ()> + 'static,
    ) -> Executor {
        let cpu = &self.processors[index];
        // Publish the target before spawn, which calls the pender inline.
        // Only registration needs the platform critical section. Interrupt
        // handlers use the lock-free try_get path.
        assert!(cpu.target.init(target).is_ok(), "executor already started");

        // Embassy passes the index back unchanged. It is never dereferenced.
        let context = ptr::without_provenance_mut(index);
        let raw = Box::leak(Box::new(raw::Executor::new(context)));
        let task = Box::leak(Box::new(raw::TaskStorage::new()));
        raw.spawner()
            .spawn(task.spawn(|| root).expect("fresh task storage"));
        Executor {
            raw,
            pending: &cpu.pending,
        }
    }

    /// Call from the platform's `__pender` with Embassy's opaque context.
    /// Publish readiness before returning the target to interrupt. This
    /// path can run in an interrupt handler or during a poll on any CPU.
    pub fn pend(&self, context: *mut ()) -> Option<T> {
        let cpu = self.processors.get(context.addr())?;
        let target = *cpu.target.try_get()?;
        cpu.pending.store(true, Ordering::Release);
        Some(target)
    }
}

/// The sole poller on the creating processor. Embassy's raw executor is
/// neither Send nor Sync, so this handle cannot migrate.
#[must_use = "the root task only runs when its executor is polled"]
pub struct Executor {
    raw: &'static raw::Executor,
    pending: &'static AtomicBool,
}

impl Executor {
    /// Run one batch. Clear the flag first so a wake during a poll requests
    /// another batch, even if the task wakes itself synchronously.
    pub fn poll(&mut self) {
        if self.pending.swap(false, Ordering::Acquire) {
            // SAFETY: Only this handle can poll the private executor and
            // the exclusive borrow rules out reentry. The pender only signals.
            unsafe { self.raw.poll() };
        }
    }

    /// Check with interrupts masked immediately before enabling and halting.
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}
