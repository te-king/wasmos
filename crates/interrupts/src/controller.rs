//! Cross-platform interrupt controller and linear EOI abstractions.

use core::{fmt::Debug, marker::PhantomData};

/// Hardware interrupt controller abstraction (e.g. x86_64 LAPIC, AArch64 GIC,
/// RISC-V PLIC/CLINT).
pub trait InterruptController {
    /// Architecture-specific interrupt line or vector identifier.
    type Line: Copy + Eq + Debug;
    /// Architecture-specific target processor address for IPIs.
    type Destination: Copy + Debug;

    /// Acknowledges completion of `line` so the controller can deliver further
    /// interrupts.
    ///
    /// # Safety
    /// `line` must be an interrupt currently in service on this processor
    /// (never a spurious interrupt).
    unsafe fn end_of_interrupt(&self, line: Self::Line);
}

/// Linear-style token representing an acknowledged interrupt that still needs
/// end-of-interrupt (EOI) completion.
///
/// Marked `#[must_use]` and `!Send + !Sync` so handlers cannot accidentally
/// drop it without calling [`PendingEoi::complete`], and spurious handlers
/// simply never receive one.
#[must_use = "an acknowledged interrupt must be completed with PendingEoi::complete"]
pub struct PendingEoi<'irq, C: InterruptController> {
    line: C::Line,
    _local: PhantomData<(&'irq (), *mut ())>,
}

impl<'irq, C: InterruptController> PendingEoi<'irq, C> {
    /// Creates a [`PendingEoi`] token for an interrupt that the controller has
    /// just delivered.
    ///
    /// # Safety
    /// The caller must be inside the handler for `line`, and `line` must
    /// require an EOI (i.e. not be a spurious interrupt).
    #[inline]
    pub const unsafe fn new(line: C::Line) -> Self {
        Self {
            line,
            _local: PhantomData,
        }
    }

    /// Returns the interrupt line associated with this token.
    #[inline]
    pub const fn line(&self) -> C::Line {
        self.line
    }

    /// Consumes the token and issues EOI to `controller`.
    #[inline]
    pub fn complete(self, controller: &C) {
        // SAFETY: `PendingEoi` is only constructed for an in-service,
        // non-spurious interrupt on this processor, and consuming `self`
        // ensures EOI is issued at most once.
        unsafe { controller.end_of_interrupt(self.line) };
    }
}
