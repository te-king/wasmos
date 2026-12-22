//! Owned device interrupt sources and their handler slots.

use alloc::{boxed::Box, sync::Arc};
use core::fmt::Debug;

use crate::{
    Context, InterruptController, IrqContext, IrqMutex, IrqSignal, PendingEoi, signal::Wait,
};

/// How a device interrupt is delivered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trigger {
    /// An interrupt represents an edge or message.
    Edge,
    /// The interrupt remains asserted until the device is serviced.
    Level,
}

/// Exclusive control of one device interrupt source and its delivery route.
///
/// # Safety
/// Implementations must exclusively control the source and route. When passed
/// to `IrqLine::new`, the source must be masked, with no pending deliveries
/// from an earlier route. The trigger mode must not change while bound.
/// Methods and destruction must be bounded, non-panicking and safe in
/// interrupt context. Masking must prevent new deliveries from being
/// generated after it completes. `bind` must leave the source masked and route
/// it only to the supplied line. `try_drain` may run concurrently with a late
/// handler's `mask`. It may return `true` only when all deliveries accepted
/// before masking, including handlers running or waiting on any processor,
/// have completed and no more deliveries can arrive until the source is
/// unmasked. If this cannot be established it must return `false`, without
/// waiting for a handler. Destruction must not restart delivery.
pub unsafe trait IrqSource<L>: Send + Sync {
    /// The source's trigger mode.
    fn trigger(&self) -> Trigger;
    /// Masks the source and completes any required hardware synchronization.
    fn mask(&self);
    /// Routes the masked source to `line`, without enabling delivery.
    ///
    /// # Safety
    /// The caller must exclusively own the line and its installed handler.
    /// The source must be masked with no deliveries pending from an old route.
    unsafe fn bind(&self, line: L);
    /// Unmasks the source.
    ///
    /// # Safety
    /// The source must be bound to an owned line and its device ready to
    /// handle interrupts. A level source's condition must be cleared first.
    unsafe fn unmask(&self);
    /// Attempts to prove that all earlier deliveries have completed.
    fn try_drain(&self) -> bool;
}

struct Binding<L> {
    line: L,
    source: Arc<dyn IrqSource<L>>,
    closing: bool,
}

/// Static handler state for one interrupt line.
pub struct IrqSlot<L> {
    binding: IrqMutex<Option<Binding<L>>>,
    signal: IrqSignal,
}

impl<L: Copy + Eq + Debug + Send + 'static> IrqSlot<L> {
    /// Creates an unbound slot.
    pub const fn new() -> Self {
        Self {
            binding: IrqMutex::new(None),
            signal: IrqSignal::new(),
        }
    }

    /// Masks a level source before signalling and completing its interrupt.
    ///
    /// A closing source is never signalled, even if a late delivery arrives.
    pub fn handle<C: InterruptController<Line = L>>(
        &self,
        ctx: &IrqContext<'_>,
        eoi: PendingEoi<'_, C>,
    ) {
        self.dispatch(ctx, || eoi.complete());
    }

    fn dispatch(&self, _ctx: &impl Context, complete: impl FnOnce()) {
        let binding = self.binding.lock();
        let waker = if let Some(binding) = binding.as_ref() {
            if binding.closing || binding.source.trigger() == Trigger::Level {
                binding.source.mask();
            }
            if !binding.closing {
                self.signal.record()
            } else {
                None
            }
        } else {
            None
        };
        complete();
        drop(binding);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<L: Copy + Eq + Debug + Send + 'static> Default for IrqSlot<L> {
    fn default() -> Self {
        Self::new()
    }
}

/// Exclusive ownership of a device source and its allocated interrupt line.
///
/// A new line is masked; the driver enables it only after the device is ready.
/// A level interrupt masks itself before EOI and must be re-enabled after the
/// driver has cleared the device condition. Dropping the handle masks the
/// source and releases the line only if draining succeeds. Otherwise the line
/// and source are permanently retired.
pub struct IrqLine<L: Copy + Eq + Debug + Send + 'static> {
    line: L,
    source: Arc<dyn IrqSource<L>>,
    slot: &'static IrqSlot<L>,
    release: fn(L, bool),
}

impl<L: Copy + Eq + Debug + Send + 'static> IrqLine<L> {
    /// Installs a masked source in an exclusively allocated slot.
    ///
    /// # Safety
    /// The caller must exclusively own `line` and `slot`, whose handler must
    /// call `slot.handle` for this line. No other source or IPI may deliver to
    /// the line until `release` makes it available again. The source must be
    /// masked, with no pending deliveries from an earlier route. `release`
    /// must make the line reusable only when its second argument is `true`.
    pub unsafe fn new(
        line: L,
        source: Box<dyn IrqSource<L>>,
        slot: &'static IrqSlot<L>,
        release: fn(L, bool),
    ) -> Self {
        let source: Arc<dyn IrqSource<L>> = Arc::from(source);
        source.mask();
        {
            let mut binding = slot.binding.lock();
            assert!(binding.is_none());
            slot.signal.reset();
            *binding = Some(Binding {
                line,
                source: Arc::clone(&source),
                closing: false,
            });
            // SAFETY: The caller guarantees ownership and a drained source.
            unsafe { source.bind(line) };
        }
        Self {
            line,
            source,
            slot,
            release,
        }
    }

    /// Returns the interrupt line or vector identifier.
    pub const fn line(&self) -> L {
        self.line
    }

    /// Enables delivery after device setup or servicing.
    ///
    /// # Safety
    /// The device must be ready to handle interrupts. For a level source,
    /// its interrupt condition must have been serviced and cleared first.
    pub unsafe fn unmask(&mut self) {
        let binding = self.slot.binding.lock();
        debug_assert!(
            binding
                .as_ref()
                .is_some_and(|b| b.line == self.line && !b.closing)
        );
        // SAFETY: This handle owns the binding; the caller guarantees that
        // the device is ready and any level condition has been cleared.
        unsafe { self.source.unmask() };
    }

    /// Waits for this line, with at most one waiter.
    pub fn wait(&mut self) -> Wait<'_> {
        self.slot.signal.wait()
    }
}

impl<L: Copy + Eq + Debug + Send + 'static> Drop for IrqLine<L> {
    fn drop(&mut self) {
        {
            let mut binding = self.slot.binding.lock();
            self.source.mask();
            binding.as_mut().expect("owned irq binding").closing = true;
        }
        let drained = self.source.try_drain();
        {
            let mut binding = self.slot.binding.lock();
            self.slot.signal.reset();
            if drained {
                *binding = None;
            }
        }
        (self.release)(self.line, drained);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TaskContext;
    use core::{
        future::Future,
        pin::Pin,
        task::{Context as PollContext, Poll, Waker},
    };
    use std::{
        sync::{Mutex, mpsc},
        task::Wake,
        thread,
        vec::Vec,
    };

    struct Source {
        events: Arc<Mutex<Vec<&'static str>>>,
        trigger: Trigger,
        drained: bool,
    }

    // SAFETY: This mock never routes hardware interrupts; tests explicitly
    // emulate deliveries, and successful drains have no outstanding delivery.
    unsafe impl IrqSource<u8> for Source {
        fn trigger(&self) -> Trigger {
            self.trigger
        }

        fn mask(&self) {
            self.events.lock().unwrap().push("mask");
        }

        unsafe fn bind(&self, _: u8) {
            self.events.lock().unwrap().push("bind");
        }

        unsafe fn unmask(&self) {
            self.events.lock().unwrap().push("unmask");
        }

        fn try_drain(&self) -> bool {
            self.events.lock().unwrap().push("drain");
            self.drained
        }
    }

    fn reusable(_: u8, drained: bool) {
        assert!(drained);
    }

    fn retired(_: u8, drained: bool) {
        assert!(!drained);
    }

    fn pending(slot: &IrqSlot<u8>) -> bool {
        let mut wait = slot.signal.wait();
        let mut cx = PollContext::from_waker(Waker::noop());
        Pin::new(&mut wait).poll(&mut cx) == Poll::Ready(())
    }

    #[test]
    fn level_is_masked_before_eoi_and_reuse_starts_clean() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let slot = Box::leak(Box::new(IrqSlot::new()));
        let source = Box::new(Source {
            events: Arc::clone(&events),
            trigger: Trigger::Level,
            drained: true,
        });
        // SAFETY: This test exclusively owns the slot and emulates its route.
        let mut line = unsafe { IrqLine::new(48, source, slot, reusable) };
        assert_eq!(&*events.lock().unwrap(), &["mask", "bind"]);
        // SAFETY: The mock device is ready and has no asserted condition.
        unsafe { line.unmask() };
        // SAFETY: This test runs in task context.
        let ctx = unsafe { TaskContext::new() };
        slot.dispatch(&ctx, || events.lock().unwrap().push("eoi"));
        assert_eq!(
            &*events.lock().unwrap(),
            &["mask", "bind", "unmask", "mask", "eoi"]
        );
        drop(line);
        assert_eq!(
            &*events.lock().unwrap(),
            &["mask", "bind", "unmask", "mask", "eoi", "mask", "drain"]
        );
        let source = Box::new(Source {
            events: Arc::clone(&events),
            trigger: Trigger::Edge,
            drained: true,
        });
        // SAFETY: The previous mock source was drained and the slot released.
        let line = unsafe { IrqLine::new(48, source, slot, reusable) };
        assert!(!pending(slot));
        drop(line);
    }

    #[test]
    fn failed_drain_retires_and_ignores_late_delivery() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let slot = Box::leak(Box::new(IrqSlot::new()));
        let source = Box::new(Source {
            events: Arc::clone(&events),
            trigger: Trigger::Edge,
            drained: false,
        });
        // SAFETY: This test exclusively owns the slot and emulates its route.
        let line = unsafe { IrqLine::new(49, source, slot, retired) };
        // SAFETY: This test runs in task context.
        let ctx = unsafe { TaskContext::new() };
        slot.dispatch(&ctx, || events.lock().unwrap().push("eoi"));
        assert!(pending(slot));
        drop(line);
        slot.dispatch(&ctx, || events.lock().unwrap().push("late eoi"));
        assert!(!pending(slot));
        assert!(slot.binding.lock().as_ref().unwrap().closing);
        assert_eq!(
            &*events.lock().unwrap(),
            &["mask", "bind", "eoi", "mask", "drain", "mask", "late eoi"]
        );
    }

    #[test]
    fn wake_can_drop_and_rebind_without_signalling_new_owner() {
        struct Rebind {
            line: Mutex<Option<IrqLine<u8>>>,
            slot: &'static IrqSlot<u8>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Wake for Rebind {
            fn wake(self: Arc<Self>) {
                drop(self.line.lock().unwrap().take());
                assert_eq!(self.events.lock().unwrap().last(), Some(&"drain"));
                let source = Box::new(Source {
                    events: Arc::clone(&self.events),
                    trigger: Trigger::Edge,
                    drained: true,
                });
                // SAFETY: The previous source is drained and its slot released.
                let line = unsafe { IrqLine::new(48, source, self.slot, reusable) };
                assert!(!pending(self.slot));
                *self.line.lock().unwrap() = Some(line);
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let slot = Box::leak(Box::new(IrqSlot::new()));
        let source = Box::new(Source {
            events: Arc::clone(&events),
            trigger: Trigger::Edge,
            drained: true,
        });
        // SAFETY: This test exclusively owns the slot and emulates its route.
        let line = unsafe { IrqLine::new(48, source, slot, reusable) };
        let state = Arc::new(Rebind {
            line: Mutex::new(Some(line)),
            slot,
            events: Arc::clone(&events),
        });
        let waker = Waker::from(Arc::clone(&state));
        {
            let mut line = state.line.lock().unwrap();
            let mut wait = line.as_mut().unwrap().wait();
            let mut cx = PollContext::from_waker(&waker);
            assert_eq!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending);
        }
        // SAFETY: This test runs in task context.
        let ctx = unsafe { TaskContext::new() };
        slot.dispatch(&ctx, || events.lock().unwrap().push("eoi"));
        assert!(state.line.lock().unwrap().is_some());
        assert_eq!(
            &*events.lock().unwrap(),
            &["mask", "bind", "eoi", "mask", "drain", "mask", "bind"]
        );
    }

    #[test]
    fn teardown_waits_for_in_progress_handler() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let slot: &'static IrqSlot<u8> = Box::leak(Box::new(IrqSlot::new()));
        let source = Box::new(Source {
            events: Arc::clone(&events),
            trigger: Trigger::Edge,
            drained: true,
        });
        // SAFETY: This test exclusively owns the slot and emulates its route.
        let line = unsafe { IrqLine::new(50, source, slot, reusable) };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let handler_events = Arc::clone(&events);
        let handler = thread::spawn(move || {
            // SAFETY: This thread runs in task context.
            let ctx = unsafe { TaskContext::new() };
            slot.dispatch(&ctx, || {
                entered_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                handler_events.lock().unwrap().push("eoi");
            });
        });
        entered_rx.recv().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let teardown = thread::spawn(move || {
            started_tx.send(()).unwrap();
            drop(line);
        });
        started_rx.recv().unwrap();
        finish_tx.send(()).unwrap();
        handler.join().unwrap();
        teardown.join().unwrap();
        assert_eq!(
            &*events.lock().unwrap(),
            &["mask", "bind", "eoi", "mask", "drain"]
        );
        assert!(!pending(slot));
    }
}
