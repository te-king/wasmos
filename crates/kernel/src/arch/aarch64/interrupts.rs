//! Poll the GIC between executor batches. IRQs remain masked throughout
//! because the firmware's exception vectors are still installed.

use aarch64_cpu::{
    asm::{barrier, wfi},
    generic_timer::{El1VirtualTimer, GenericTimer},
};
use arm_gic::{IntId, InterruptGroup::Group0, gicv2::GicV2};

/// The BSP owns both the timer and its interrupt for the entire run.
pub(super) struct Interrupts {
    gic: GicV2<'static>,
    timer: El1VirtualTimer,
    timer_irq: IntId,
    period: u32,
}

impl Interrupts {
    pub(super) fn start(
        mut gic: GicV2<'static>,
        mut timer: El1VirtualTimer,
        timer_irq: IntId,
    ) -> Self {
        gic.enable_all_interrupts(false);
        gic.setup();
        gic.set_interrupt_priority(timer_irq, 0x80);
        gic.enable_interrupt(timer_irq, true)
            .expect("virtual timer PPI");

        let period = timer.frequency_hz().div_ceil(kernel_time::TICK_HZ as u32);
        timer.countdown_set(period);
        timer.enable(true);
        Self {
            gic,
            timer,
            timer_irq,
            period,
        }
    }

    pub(super) fn after_poll(&mut self, pending: bool) {
        // A pending IRQ wakes WFI even with DAIF.I set. Ready work skips
        // sleep, but must still give the timer a chance to advance.
        debug_assert!(!kernel_interrupts::interrupts_enabled());
        if !pending {
            barrier::dsb(barrier::SY);
            wfi();
        }
        let Some(id) = self.gic.get_and_acknowledge_interrupt(Group0) else {
            return;
        };
        // SAFETY: The GIC acknowledged this IRQ with interrupts masked.
        // End it once, after rearming the level-triggered timer.
        unsafe {
            kernel_interrupts::handle(
                || self.gic.end_interrupt(id, Group0),
                |ctx| {
                    if id == self.timer_irq {
                        self.timer.countdown_set(self.period);
                        barrier::isb(barrier::SY);
                        kernel_time::tick(ctx);
                    }
                },
            )
        }
    }
}
