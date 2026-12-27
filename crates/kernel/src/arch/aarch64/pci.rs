//! Read-only PCI discovery using ArmVirtPkg's existing stage-1 mappings.

use driver_pci_config::Ecam;

/// AT reports the physical page in PAR_EL1[51:12], a fault in bit 0
/// and the MAIR attribute byte in [63:56]. Accept only Device memory.
/// Check every 4 KiB page, even when the firmware uses larger blocks.
fn mapped(ecam: &Ecam, mut translate: impl FnMut(usize) -> u64) -> bool {
    const FRAME: u64 = 0x000f_ffff_ffff_f000;
    ecam.range().step_by(4096).all(|page| {
        let par = translate(page);
        par & 1 == 0 && par & FRAME == page as u64 && matches!(par >> 56, 0 | 4 | 8 | 12)
    })
}

/// # Safety
/// Only the BSP may call this, with interrupts masked after firmware exit.
/// Firmware must describe the actual virt host bridge, where even missing
/// functions permit configuration reads. No other code may use the window.
#[cfg(target_arch = "aarch64")]
pub(super) unsafe fn enumerate(window: Option<&Ecam>) {
    use crate::logln;
    use aarch64_cpu::registers::{CurrentEL, PAR_EL1, Read};
    use core::arch::asm;

    let Some(ecam) = window else {
        logln!("pci: no ECAM window");
        return;
    };
    let el = CurrentEL.read(CurrentEL::EL);
    let readable = mapped(ecam, |page| {
        // SAFETY: Use the current translation regime. AT probes without
        // loading from the address. No interrupt can overwrite PAR_EL1
        // between the synchronized translation and reading its result.
        unsafe {
            match el {
                1 => asm!("at s1e1r, {}", "isb", in(reg) page, options(nostack, preserves_flags)),
                2 => asm!("at s1e2r, {}", "isb", in(reg) page, options(nostack, preserves_flags)),
                _ => return 1,
            }
        }
        PAR_EL1.get()
    });
    if !readable {
        logln!("pci: skipping ECAM without a readable identity-mapped device window");
        return;
    }
    // SAFETY: All pages passed the translation check and the kernel keeps
    // the same mappings throughout. The caller guarantees exclusive access.
    let read = unsafe { ecam.reader() };
    for identity in kernel_devices::pci::scan(ecam.buses(), read) {
        logln!("pci: {identity}");
    }
}

#[test]
fn every_page_must_be_readable_device_memory_at_the_same_address() {
    let ecam = Ecam::new(0x40_1000_0000, 1, 1).unwrap();
    let mut pages = 0;
    assert!(mapped(&ecam, |page| {
        assert_eq!(page, 0x40_1010_0000 + pages * 4096);
        pages += 1;
        // Device-nGnRE with other PAR_EL1 metadata below bit 12.
        page as u64 | (4 << 56) | 0xb00
    }));
    assert_eq!(pages, 256);

    // A hole, an alias or a normal-memory mapping in the middle is unsafe
    // even when both ends of the window look right.
    for bad in [1, 0x1000, 0xff << 56] {
        assert!(!mapped(&ecam, |page| {
            if page == 0x40_1018_0000 {
                page as u64 | bad
            } else {
                page as u64
            }
        }));
    }
}
