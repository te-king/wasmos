//! Execution context markers for compile-time IRQ safety.

use core::marker::PhantomData;

/// Zero-sized proof that code is currently executing inside an interrupt
/// handler on this processor.
///
/// This marker identifies interrupt context but does not currently restrict
/// blocking APIs, which do not require a [`TaskContext`].
#[derive(Clone, Copy)]
pub struct IrqContext<'irq> {
    _local: PhantomData<(&'irq (), *mut ())>,
}

/// Handles an interrupt: runs `body` in interrupt context, then acknowledges
/// the interrupt with `end_of_interrupt`.
///
/// `body` can't keep its [`IrqContext`], whose lifetime ends with the call,
/// and the acknowledgement can't be forgotten or repeated.
///
/// # Safety
/// Must be called from an interrupt handler, with interrupts disabled, for
/// an interrupt the controller expects to be acknowledged. A spurious
/// interrupt isn't one.
#[inline]
pub unsafe fn handle(end_of_interrupt: impl FnOnce(), body: impl FnOnce(&IrqContext<'_>)) {
    body(&IrqContext {
        _local: PhantomData,
    });
    end_of_interrupt();
}

/// Zero-sized proof that code is executing in normal task/executor context
/// (outside an interrupt handler).
#[derive(Clone, Copy)]
pub struct TaskContext {
    _local: PhantomData<*mut ()>,
}

impl TaskContext {
    /// Constructs a [`TaskContext`].
    ///
    /// # Safety
    /// Caller must not be executing inside an interrupt or exception handler.
    #[inline]
    pub const unsafe fn new() -> Self {
        Self {
            _local: PhantomData,
        }
    }
}
