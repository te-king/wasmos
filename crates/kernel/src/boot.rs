//! Shared UEFI handoff. Only the entry point can give the bootstrap
//! processor access to boot services, and exiting consumes that access.

use core::{marker::PhantomData, ptr::NonNull};

use uefi::{
    Status,
    boot::{MemoryAttribute, MemoryDescriptor, MemoryType, PAGE_SIZE},
    mem::memory_map::MemoryMap,
};

use crate::{
    arch, log, logln,
    memory::{self, stack},
    platform,
};

/// Borrow this token for firmware discovery. Close protocols before returning.
/// Like CPU-local state, it cannot be sent to another processor.
pub(crate) struct BootServices(PhantomData<*mut ()>);

#[uefi::entry]
fn main() -> Status {
    log::init();
    let firmware = BootServices(PhantomData);
    ::log::info!("wasmos: entering UEFI boot");
    arch::start(firmware)
}

impl BootServices {
    /// Leave firmware once. The architecture must switch to the supplied
    /// stack before running kernel work. OVMF's 128 KiB stack is too small
    /// for a guest, and the allocator may own the pages just below it.
    pub(crate) fn exit(
        self,
        enter: impl FnOnce(stack::Top, &platform::Platform) -> ! + 'static,
    ) -> ! {
        let platform = platform::discover(&self);
        log::firmware(&self);
        // SAFETY: Architecture preparation closes its protocols and retains
        // no boot-services allocations that require firmware cleanup. The
        // continuation cannot borrow this token or return to the firmware.
        let map =
            unsafe { uefi::boot::exit_boot_services(Some(MemoryType::RUNTIME_SERVICES_DATA)) };
        arch::disable_interrupts();

        // SAFETY: Only the bootstrap processor runs. Firmware has released
        // the hardware and interrupts are masked until the kernel takes over.
        let (console, emergency) = unsafe { arch::early_init(&platform.hardware) };
        logln!("platform: UEFI {}", platform.tables);

        logln!("platform: devices={}", platform.source);
        if let Some(ecam) = &platform.ecam {
            let buses = ecam.buses();
            logln!(
                "platform: ECAM {:#x} buses {}-{}",
                ecam.range().start,
                buses.start(),
                buses.end()
            );
        }

        log::install(console, emergency);

        for (base, size) in map.entries().filter_map(free_region) {
            // SAFETY: Both targets retain the firmware's identity mappings.
            // The final map's conventional regions are disjoint, and nothing
            // has claimed them since exit. The map itself is runtime data.
            unsafe { memory::claim(base, size) };
        }
        enter(stack::leak::<{ stack::KERNEL_SIZE }>(), &platform)
    }
}

/// Only whole, conventional pages outside the firmware's runtime regions
/// are candidates. Check both the byte count and the end of the range.
fn free_region(region: &MemoryDescriptor) -> Option<(NonNull<u8>, usize)> {
    if region.ty != MemoryType::CONVENTIONAL
        || region.att.contains(MemoryAttribute::RUNTIME)
        || region.page_count == 0
        || !region.phys_start.is_multiple_of(PAGE_SIZE as u64)
    {
        return None;
    }
    let start = usize::try_from(region.phys_start).ok()?;
    let size = usize::try_from(region.page_count)
        .ok()?
        .checked_mul(PAGE_SIZE)?;
    start.checked_add(size)?;
    Some((NonNull::new(start as *mut u8)?, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conventional(start: u64, pages: u64) -> MemoryDescriptor {
        MemoryDescriptor {
            ty: MemoryType::CONVENTIONAL,
            phys_start: start,
            page_count: pages,
            ..MemoryDescriptor::default()
        }
    }

    #[test]
    fn heap_uses_physical_addresses_and_uefi_page_units() {
        let mut region = conventional(0x1_0000_0000, 3);
        region.virt_start = 0x2000;
        let (base, size) = free_region(&region).unwrap();
        assert_eq!(base.addr().get(), 0x1_0000_0000);
        assert_eq!(size, 3 * 4096);
    }

    #[test]
    fn firmware_and_device_memory_stay_out_of_the_heap() {
        for ty in [
            MemoryType::RESERVED,
            MemoryType::LOADER_CODE,
            MemoryType::LOADER_DATA,
            MemoryType::BOOT_SERVICES_DATA,
            MemoryType::RUNTIME_SERVICES_DATA,
            MemoryType::ACPI_RECLAIM,
            MemoryType::ACPI_NON_VOLATILE,
            MemoryType::MMIO,
        ] {
            let region = MemoryDescriptor {
                ty,
                ..conventional(0x1000, 1)
            };
            assert!(free_region(&region).is_none(), "{ty:?}");
        }
        let mut runtime = conventional(0x1000, 1);
        runtime.att = MemoryAttribute::RUNTIME;
        assert!(free_region(&runtime).is_none());
    }

    #[test]
    fn unusable_ranges_never_reach_the_allocator() {
        for region in [
            conventional(0, 2),
            conventional(0x1001, 1),
            conventional(0x1000, 0),
            conventional(0x1000, u64::MAX / 4096 + 2),
            conventional(u64::MAX - 4095, 1),
        ] {
            assert!(free_region(&region).is_none(), "{region:?}");
        }
    }
}
