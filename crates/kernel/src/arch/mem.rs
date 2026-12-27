use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::{self, NonNull},
};

use kernel_interrupts::IrqMutex;
use talc::{DefaultBinning, base::Talc, source::Claim};
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned, MemoryType};

/// UEFI memory map pages are always 4 KiB, whatever the architecture.
pub const PAGE_SIZE: usize = 4096;

/// Size of the heap available from the start, before boot services are
/// exited and the rest of memory is added by [`install_memory_map`].
const EARLY_HEAP_SIZE: usize = 1024 * 1024;

/// Backs the heap until the memory map is installed. Being a static, it's
/// part of the kernel image, which the firmware loads as loader data, so it
/// survives exiting boot services and never overlaps the conventional memory
/// claimed later.
static mut EARLY_HEAP: [u8; EARLY_HEAP_SIZE] = [0; EARLY_HEAP_SIZE];

/// The allocator claims `EARLY_HEAP` the first time it runs out of memory,
/// so it can be used from the very start of the kernel.
#[global_allocator]
static ALLOCATOR: Allocator =
    // SAFETY: Nothing else refers to `EARLY_HEAP`, so the allocator has it
    // to itself for the life of the kernel.
    Allocator(IrqMutex::new(Talc::new(unsafe {
        Claim::array(&raw mut EARLY_HEAP)
    })));

/// The kernel's allocator. Its lock holds off interrupts, so a handler can
/// allocate and free too.
struct Allocator(IrqMutex<Talc<Claim, DefaultBinning>>);

// SAFETY: Talc returns blocks that fit their layout and don't overlap, and
// the lock gives it one caller at a time.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller guarantees `layout` isn't zero-sized.
        self.0
            .with(|talc| unsafe { talc.allocate(layout) })
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The caller guarantees `ptr` is a live block of ours with
        // this layout.
        self.0.with(|talc| unsafe { talc.deallocate(ptr, layout) });
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: As for `dealloc`, and the caller guarantees `new_size`
        // makes a valid layout that isn't zero-sized.
        let in_place = self
            .0
            .with(|talc| unsafe { talc.try_realloc_in_place(ptr, layout, new_size) });
        if in_place {
            return ptr;
        }
        // SAFETY: The caller guarantees the new layout is valid, and `alloc`
        // and `dealloc` have the same obligations as this. The blocks are
        // both live, so they don't overlap. The copy is made without the
        // lock, since it can be long.
        unsafe {
            let new = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
            if !new.is_null() {
                new.copy_from_nonoverlapping(ptr, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
            new
        }
    }
}

/// Gives the allocator every free region in `memory_map`.
///
/// # Safety
/// `memory_map` must be the one returned by exiting boot services, so that
/// its conventional regions are free, and nothing may have used them since.
pub unsafe fn install_memory_map(memory_map: MemoryMapOwned) {
    free_regions(&memory_map).for_each(|(base, size)| {
        // SAFETY: The caller guarantees the conventional regions are free,
        // so nothing else uses this memory while the allocator owns it.
        ALLOCATOR
            .0
            .with(|talc| unsafe { talc.claim(base, size) })
            .unwrap();
    });
}

/// The start and size of each region in `memory_map` that the allocator can
/// have: conventional memory, except a region at address 0, where a
/// pointer would be null.
fn free_regions(memory_map: &MemoryMapOwned) -> impl Iterator<Item = (*mut u8, usize)> + '_ {
    memory_map
        .entries()
        .filter(|region| region.ty == MemoryType::CONVENTIONAL && region.phys_start != 0)
        .map(|region| {
            (
                region.phys_start as *mut u8,
                region.page_count as usize * PAGE_SIZE,
            )
        })
}
