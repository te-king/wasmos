//! Kernel stacks.
//!
//! A stack is only reachable through its [`Top`], which isn't `Copy`, so
//! each stack has one user: a processor running on it or an interrupt stack
//! table slot.

use alloc::boxed::Box;

/// The stack every processor runs the kernel on. Running a guest takes
/// about 340 KiB of it, in debug and release builds alike.
pub const KERNEL_SIZE: usize = 1024 * 1024;

/// `SIZE` bytes of stack, aligned as the ABI expects.
#[repr(C, align(16))]
struct Stack<const SIZE: usize>([u8; SIZE]);

/// The top of a stack that nothing has used yet, where its stack pointer
/// starts: stacks grow down. Owning it means owning the stack.
pub struct Top(*mut u8);

impl Top {
    pub fn into_ptr(self) -> *mut u8 {
        self.0
    }
}

/// Allocates a stack of `SIZE` bytes that is never freed.
///
/// Nothing guards its bottom yet, so overflowing it corrupts whatever the
/// heap put below. A guard page needs the kernel to own the page tables,
/// since the firmware maps its own read-only.
pub fn leak<const SIZE: usize>() -> Top {
    let stack = Box::leak(Box::<Stack<SIZE>>::new_uninit());
    Top(stack.as_mut_ptr().wrapping_add(1).cast())
}

#[test]
fn kernel_stacks_are_separate_and_abi_aligned() {
    let first = leak::<KERNEL_SIZE>().into_ptr().addr();
    let second = leak::<KERNEL_SIZE>().into_ptr().addr();
    assert!(first.is_multiple_of(16));
    assert!(second.is_multiple_of(16));
    assert!(first.abs_diff(second) >= KERNEL_SIZE);
}
