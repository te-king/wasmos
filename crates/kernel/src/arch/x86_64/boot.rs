//! The boot sequence as a chain of typestates.
//!
//! Each stage is a token that only the previous stage can produce, so the
//! steps can only run in order:
//!
//! ```text
//! BootServices --exit + stack switch--> Heap<Bsp>
//! Heap<R> --init_cpu()--> Interrupts<R>
//! Interrupts<Bsp> --start_clock()--> Clock, and the PciRoot
//! ```
//!
//! Code that needs a stage asks for its token. For example, `smp::discover`
//! takes `&BootServices`, so it can't run once `exit` has consumed it.
//!
//! A token's role says which processor it's on. The bootstrap processor
//! ([`Bsp`]) comes from the firmware. Application processors ([`Ap`]) are
//! only started once it has a clock, so they begin at `Heap`, made by the
//! trampoline with their id, and have no way to reach `Clock`.

use alloc::boxed::Box;

use driver_uart16550 as uart;
use kernel_devices::pci::PciRoot;
use x86_64::instructions::interrupts;

use super::{
    cpu::{self, CpuId, Local},
    gdt,
    int::{self, WakeTarget},
    pci::Pci,
    smp, stack,
};
use crate::{boot::BootServices, platform::Hardware};

/// Boot services have been exited. The serial reservation and the full heap are up.
pub struct Heap<R>(R);

/// This processor has its own descriptor table and task state segment, its
/// per-CPU block (the token holds the proof, a [`Local`]), and interrupts
/// configured and enabled.
pub struct Interrupts<R>(R, Local);

/// The bootstrap processor, which the firmware runs the kernel on.
pub struct Bsp(());

/// An application processor, started by the bootstrap processor.
pub struct Ap(CpuId);

/// Which processor a stage is on.
pub trait Role {
    fn id(&self) -> CpuId;
}

impl Role for Bsp {
    fn id(&self) -> CpuId {
        CpuId::BSP
    }
}

impl Role for Ap {
    fn id(&self) -> CpuId {
        self.0
    }
}

/// This processor's local APIC timer drives the kernel's clock
/// ([`kernel_time`]). Only the bootstrap processor gets here.
pub struct Clock {
    local: Local,
    pub(super) service: kernel_time::Clock,
}

/// Collect MP services data before exit. Only the continuation on the
/// new stack may construct the bootstrap processor's heap token.
pub(crate) fn start(firmware: BootServices) -> ! {
    let startup = smp::prepare(&firmware);
    firmware.exit(move |top, _| stack::run_on(top, move || super::bsp_main(Heap(Bsp(())), startup)))
}

/// # Safety
/// Call once after firmware exit, with interrupts masked and exclusive
/// access to the legacy PICs and the selected PC serial port.
pub(crate) unsafe fn early_init(board: &Hardware) {
    // SAFETY: The firmware no longer drives the PICs or the serial port.
    unsafe { int::disable_legacy_pic() };
    // SAFETY: The caller hands us exclusive access to the serial port.
    let port = unsafe { uart::Uart::reserve(board.uart16550) };
    crate::console::reserve(port, board.uart_irq);
}

impl Heap<Ap> {
    /// The first stage on an application processor, which is only started
    /// after the bootstrap processor has exited boot services.
    ///
    /// # Safety
    /// Must be called once, on an application processor that has just
    /// entered the kernel, with the id the bootstrap processor gave it.
    pub unsafe fn application_processor(id: CpuId) -> Self {
        Heap(Ap(id))
    }
}

impl<R: Role> Heap<R> {
    /// Brings this processor online: its own descriptor table and task
    /// state segment, its per-CPU block, then the interrupt table, its local
    /// APIC (with the timer stopped) and interrupts.
    ///
    /// The order matters: the interrupt table's gates name the new table's
    /// selectors and interrupt stacks, and its handlers need the per-CPU
    /// block.
    pub fn init_cpu(self) -> Interrupts<R> {
        let id = self.0.id();
        // SAFETY: The heap is up, this is 64-bit ring 0 with interrupts
        // disabled (by `exit`, or the trampoline), and no interrupt table
        // naming the old selectors is loaded until below.
        unsafe { gdt::load_own() };
        // SAFETY: The heap is up, and consuming `Heap` means this runs once.
        let local = unsafe { cpu::init(id, int::local_apic()) };
        int::INTERRUPT_TABLE.load();
        // SAFETY: The interrupt table is loaded before any source of
        // interrupts is enabled.
        unsafe { int::install_local_apic(local) };
        interrupts::enable();
        #[cfg(debug_assertions)]
        super::critical::check();
        log::info!("cpu {id}: online");
        Interrupts(self.0, local)
    }
}

impl<R> Interrupts<R> {
    /// This processor's proof of its per-CPU block.
    pub fn local(&self) -> Local {
        self.1
    }
}

impl Interrupts<Bsp> {
    /// Starts this processor's local APIC timer as the kernel's clock. Every
    /// timer interrupt counts as a tick, so only the bootstrap processor
    /// runs its timer.
    ///
    /// Since this happens once, it also gives out the only [`PciRoot`],
    /// whose devices interrupt this processor.
    pub fn start_clock(self) -> (Clock, PciRoot) {
        // SAFETY: Interrupts are set up on this processor, so the timer
        // handler has its interrupt table entry and per-CPU block.
        unsafe { int::start_timer(self.1) };
        let pci = Box::leak(Box::new(Pci {
            target: WakeTarget::current(self.1),
            // SAFETY: The BSP owns both config ports after firmware exit.
            // This is the only handle and all CPUs run in kernel mode.
            config: unsafe { driver_pci_config::ConfigPorts::open() },
        }));
        // SAFETY: Consuming the token means this runs once. The firmware has
        // placed the devices, and left them alone since `exit`.
        let root = unsafe { PciRoot::new(pci, 0..=u8::MAX) };
        (
            Clock {
                local: self.1,
                service: kernel_time::Clock::take().expect("only the BSP starts the clock"),
            },
            root,
        )
    }
}

impl Clock {
    /// This processor's proof of its per-CPU block.
    pub(super) fn local(&self) -> Local {
        self.local
    }
}
