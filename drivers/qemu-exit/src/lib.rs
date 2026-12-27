//! QEMU's isa-debug-exit device, shared by the runner and the kernel.
#![no_std]

/// Base port reserved by the runner for a 32-bit write.
pub const PORT: u16 = 0xf4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitCode {
    Success = 0x10,
    Failed = 0x11,
}

impl ExitCode {
    /// Process status observed by the runner.
    pub const fn status(self) -> i32 {
        ((self as i32) << 1) | 1
    }

    /// Requests emulator termination. Returns if the device is absent.
    ///
    /// # Safety
    /// The caller must have I/O privileges and reserve the four bytes at
    /// [`PORT`] for the debug-exit device.
    #[cfg(all(target_arch = "x86_64", target_os = "uefi"))]
    pub unsafe fn exit(self) {
        // SAFETY: The caller owns the configured debug-exit port.
        unsafe { x86_64::instructions::port::Port::new(PORT).write(self as u32) }
    }
}

#[test]
fn runner_status_codes() {
    assert_eq!(ExitCode::Success.status(), 33);
    assert_eq!(ExitCode::Failed.status(), 35);
}
