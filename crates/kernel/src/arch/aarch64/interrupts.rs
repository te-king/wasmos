//! Poll the GIC between executor batches. IRQs remain masked throughout
//! because the firmware's exception vectors are still installed.

use super::pci::Pci;
use aarch64_cpu::{
    asm::{barrier, wfe, wfi},
    generic_timer::{El1VirtualTimer, GenericTimer},
};
use arm_gic::{IntId, InterruptGroup::Group0, gicv2::GicV2};
use kernel_devices::pci::PciRoot;

/// The BSP owns both the timer and its interrupt for the entire run.
pub(super) struct Interrupts {
    gic: GicV2<'static>,
    timer: El1VirtualTimer,
    timer_irq: IntId,
    period: u32,
    #[cfg(debug_assertions)]
    reported_msi: bool,
    pci: Option<&'static Pci>,
}

impl Interrupts {
    /// # Safety
    /// The caller must meet the host ownership and mapping requirements of Pci::open.
    pub(super) unsafe fn start(
        mut gic: GicV2<'static>,
        mut timer: El1VirtualTimer,
        timer_irq: IntId,
        window: Option<driver_pci_config::Ecam>,
        frame: Option<crate::platform::MsiFrame>,
    ) -> (Self, Option<PciRoot>) {
        gic.enable_all_interrupts(false);
        gic.setup();
        gic.set_interrupt_priority(timer_irq, 0x80);
        gic.enable_interrupt(timer_irq, true)
            .expect("virtual timer PPI");

        // SAFETY: The caller transfers exclusive control of the PCI host.
        let (pci, root) = unsafe { Pci::open(window, frame, &mut gic) }.unzip();
        let period = timer.frequency_hz().div_ceil(kernel_time::TICK_HZ as u32);
        timer.countdown_set(period);
        timer.enable(true);
        (
            Self {
                pci,
                gic,
                timer,
                timer_irq,
                period,
                #[cfg(debug_assertions)]
                reported_msi: false,
            },
            root,
        )
    }

    pub(super) fn after_poll(&mut self, pending: bool, smp: bool) {
        // Pending IRQs wake both waits with DAIF.I set. Only SMP needs
        // to wake on SEV too. Ready work must still let the GIC run.
        debug_assert!(!kernel_interrupts::interrupts_enabled());
        if !pending {
            barrier::dsb(barrier::SY);
            if smp {
                wfe();
            } else {
                wfi();
            }
        }
        let Some(id) = self.gic.get_and_acknowledge_interrupt(Group0) else {
            return;
        };
        let signal = self.pci.and_then(|pci| pci.signal(id));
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
                    } else if let Some(signal) = signal {
                        signal.raise();
                    }
                },
            )
        }
        // A fast device can complete before its driver waits. Verify real
        // interrupt delivery independently of successful entropy reads.
        #[cfg(debug_assertions)]
        if signal.is_some() && !self.reported_msi {
            self.reported_msi = true;
            crate::logln!("pci: delivered MSI-X on SPI {}", u32::from(id));
        }
    }
}
