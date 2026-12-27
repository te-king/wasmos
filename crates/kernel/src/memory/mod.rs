//! Kernel heap and stack allocation shared by all architectures.

pub(crate) mod stack;

use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::{self, NonNull},
};

use kernel_interrupts::IrqMutex;
use talc::{DefaultBinning, base::Talc, source::Claim};

/// Size of the heap available from the start, before boot services are
/// exited and the rest of memory is added by [`claim`].
const EARLY_HEAP_SIZE: usize = 1024 * 1024;

/// Backs the heap until the memory map is installed. Being a static, it's
/// part of the kernel image, which the firmware loads as loader data, so it
/// survives exiting boot services and never overlaps the conventional memory
/// claimed later.
static mut EARLY_HEAP: [u8; EARLY_HEAP_SIZE] = [0; EARLY_HEAP_SIZE];

/// The allocator claims `EARLY_HEAP` the first time it runs out of memory,
/// so it can be used from the very start of the kernel.
// The host test harness must never mask CPU interrupts to allocate.
#[cfg_attr(not(test), global_allocator)]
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

/// Add a free, writable region to the kernel heap.
///
/// # Safety
/// The region must be exclusively available to the allocator and stay
/// mapped at this address for the lifetime of the kernel.
pub(crate) unsafe fn claim(base: NonNull<u8>, size: usize) {
    // SAFETY: The caller transfers exclusive ownership of the region.
    ALLOCATOR
        .0
        .with(|talc| unsafe { talc.claim(base.as_ptr(), size) })
        .expect("cannot add region to kernel heap");
}
