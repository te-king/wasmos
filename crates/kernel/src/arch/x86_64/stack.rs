use core::{arch::asm, mem::ManuallyDrop};
use x86_64::VirtAddr;

pub(super) use crate::memory::stack::{KERNEL_SIZE, Top, leak};

impl Top {
    pub(super) fn into_addr(self) -> VirtAddr {
        VirtAddr::from_ptr(self.into_ptr())
    }
}

/// Runs `f` on `stack`, leaving the current one for good.
///
/// Whatever the current stack holds stays where it is, so references into
/// it remain valid for as long as `f` runs.
pub fn run_on<F: FnOnce() -> !>(stack: Top, f: F) -> ! {
    /// Moves the closure onto the new stack and calls it.
    extern "sysv64" fn enter<F: FnOnce() -> !>(f: *mut F) -> ! {
        // SAFETY: `run_on` passes its closure, which it never touches again,
        // and whose memory stays valid (see above).
        let f = unsafe { f.read() };
        f()
    }

    let mut f = ManuallyDrop::new(f);
    // SAFETY: `Top` guarantees an unused, 16-byte aligned stack that outlives
    // the kernel, so `enter` starts with the alignment the ABI expects once
    // `call` has pushed its return address. `enter` never returns, and `f`
    // is moved out exactly once.
    unsafe {
        asm!(
            "mov rsp, {top}",
            "call {enter}",
            "ud2",
            top = in(reg) stack.into_addr().as_u64(),
            enter = sym enter::<F>,
            in("rdi") (&raw mut f).cast::<F>(),
            options(noreturn),
        )
    }
}
