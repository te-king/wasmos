//! Architecture-specific interrupt masking and idle primitives.

#[cfg(target_arch = "x86_64")]
#[path = "x86_64.rs"]
mod imp;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64.rs"]
mod imp;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("kernel-interrupts only supports x86_64 and aarch64");

pub use imp::{disable_interrupts, enable_interrupts, interrupts_enabled, wait_for_interrupt};
