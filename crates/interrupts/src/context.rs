//! Execution context markers for compile-time IRQ safety.

use core::marker::PhantomData;

use crate::critical::CriticalSection;

mod sealed {
    pub trait Sealed {}
}

/// Marker trait for execution contexts in which IRQ-safe operations (such as
/// [`IrqMutex::lock`](crate::IrqMutex) or [`IrqSignal::raise`](crate::IrqSignal::raise))
/// may be performed.
pub trait Context: sealed::Sealed {}

/// Zero-sized proof that code is currently executing inside an interrupt
/// handler on this processor.
///
/// This marker identifies interrupt context but does not currently restrict
/// blocking APIs, which do not require a [`TaskContext`].
#[derive(Clone, Copy)]
pub struct IrqContext<'irq> {
    _local: PhantomData<(&'irq (), *mut ())>,
}

impl<'irq> IrqContext<'irq> {
    /// Constructs an [`IrqContext`] upon entering an interrupt handler.
    ///
    /// # Safety
    /// Must only be called from an architecture interrupt/exception trampoline
    /// for the duration `'irq` of that handler.
    #[inline]
    pub const unsafe fn enter() -> Self {
        Self {
            _local: PhantomData,
        }
    }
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

impl sealed::Sealed for IrqContext<'_> {}
impl Context for IrqContext<'_> {}

impl sealed::Sealed for TaskContext {}
impl Context for TaskContext {}

impl sealed::Sealed for CriticalSection<'_> {}
impl Context for CriticalSection<'_> {}
