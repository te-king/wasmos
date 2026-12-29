//! Only the bootstrap CPU receives IRQs. Transfer the controller and
//! timer to the vector handler once, before clearing DAIF.I.

use super::pci::Pci;
use aarch64_cpu::{
    asm::{barrier, wfe, wfi},
    generic_timer::{El1VirtualTimer, GenericTimer},
};
use arm_gic::{IntId, InterruptGroup::Group0, gicv2::GicV2};
#[cfg(debug_assertions)]
use core::sync::atomic::{AtomicU32, Ordering};
use kernel_devices::pci::PciRoot;
use spin::Mutex;

static BSP: Mutex<Option<Interrupts>> = Mutex::new(None);

#[cfg(debug_assertions)]
static FIRST_MSI: AtomicU32 = AtomicU32::new(0);

/// The BSP owns both the timer and its interrupt for the entire run.
pub(super) struct Interrupts {
    gic: GicV2<'static>,
    timer: El1VirtualTimer,
    timer_irq: IntId,
    uart_irq: Option<IntId>,
    period: u32,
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
        frame: Result<crate::platform::MsiFrame, crate::platform::ReadOnlyReason>,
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
                uart_irq: None,
                period,
            },
            root,
        )
    }

    pub(super) fn enable(self) {
        assert!(!kernel_interrupts::interrupts_enabled());
        assert!(BSP.lock().replace(self).is_none());
        // SAFETY: The BSP has installed the EL1 vectors and published
        // all handler state. The setup lock has been released.
        unsafe { kernel_interrupts::enable_interrupts() };
    }

    fn service(&mut self) {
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
                    } else if self.uart_irq == Some(id) {
                        crate::console::interrupt();
                        barrier::dsb(barrier::SY);
                    } else if let Some(signal) = signal {
                        signal.raise();
                    }
                },
            )
        }
        // Record delivery independently of fast inline completions.
        // Serial output stays in task context.
        #[cfg(debug_assertions)]
        if signal.is_some() {
            let _ =
                FIRST_MSI.compare_exchange(0, u32::from(id), Ordering::Relaxed, Ordering::Relaxed);
        }
    }
}

/// Configure the level-triggered SPI on the BSP, with the handler masked.
pub(crate) fn route_uart(route: crate::platform::UartRoute) -> bool {
    kernel_interrupts::without_interrupts(|| {
        let mut bsp = BSP.lock();
        let Some(state) = bsp.as_mut() else {
            return false;
        };
        if state.uart_irq.is_some() {
            return false;
        }
        let Some(spi) = route.spi(state.gic.typer().num_irqs(), |irq| {
            state.pci.is_some_and(|pci| pci.reserves(irq))
        }) else {
            return false;
        };
        let id = IntId::spi(spi);
        let gic = &mut state.gic;
        let target = gic.current_cpu_target();
        gic.set_trigger(id, arm_gic::Trigger::Level);
        gic.set_targets(id, target);
        gic.set_interrupt_priority(id, 0xa0);
        if gic.enable_interrupt(id, true).is_err() {
            return false;
        }
        state.uart_irq = Some(id);
        true
    })
}

pub(super) fn irq() {
    // The lock gives the handler exclusive access without a static mut.
    // It must never wait for a preempted task or a nested handler.
    BSP.try_lock()
        .expect("reentered GIC handler")
        .as_mut()
        .expect("IRQ before GIC setup")
        .service();
}

pub(super) fn idle(smp: bool, ready: impl FnOnce() -> bool) {
    #[cfg(debug_assertions)]
    {
        let id = FIRST_MSI.load(Ordering::Relaxed);
        if id != 0 && id != u32::MAX {
            FIRST_MSI.store(u32::MAX, Ordering::Relaxed);
            log::info!(target: "pci", "pci: delivered MSI-X on SPI {id}");
        }
    }
    // Check readiness *after* masking. Otherwise an IRQ could post work
    // and return between the check and WFI. A masked pending interrupt
    // wakes either wait, and SMP also needs to wake on remote SEV.
    kernel_interrupts::without_interrupts(|| {
        if !ready() {
            barrier::dsb(barrier::SY);
            if smp {
                wfe();
            } else {
                wfi();
            }
        }
    });
}
