//! Architecture-specific interrupt masking and idle primitives.

#[cfg(all(target_arch = "x86_64", not(test)))]
#[path = "x86_64.rs"]
mod imp;

#[cfg(all(target_arch = "aarch64", not(test)))]
#[path = "aarch64.rs"]
mod imp;

#[cfg(all(any(target_arch = "riscv64", target_arch = "riscv32"), not(test)))]
#[path = "riscv.rs"]
mod imp;

#[cfg(test)]
#[path = "test.rs"]
mod imp;

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "riscv32"
)))]
compile_error!("kernel-interrupts only supports x86_64, aarch64, and riscv32/riscv64");

pub use imp::{disable_interrupts, enable_interrupts, interrupts_enabled, wait_for_interrupt};
