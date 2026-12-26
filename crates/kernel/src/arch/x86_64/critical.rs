//! Platform implementation for crates using `critical-section` (including
//! Embassy Sync). These sections exclude all CPUs, unlike the local interrupt
//! masking in kernel_interrupts::without_interrupts.

use core::{
    hint::spin_loop,
    sync::atomic::{AtomicU64, Ordering},
};

use critical_section::RawRestoreState;
use x86_64::{instructions::interrupts, registers::model_specific::GsBase};

struct Global;
critical_section::set_impl!(Global);

static OWNER: AtomicU64 = AtomicU64::new(0);
const NESTED: u8 = 0;
const MASKED: u8 = 1;
const ENABLED: u8 = 2;

// SAFETY: Each online CPU has a distinct nonzero GS base for its entire
// lifetime (cpu::init). Before BSP initialization no AP runs, and the AP
// trampoline clears GS until initialization. Masking interrupts prevents
// preemption on this CPU. Only the outermost call takes and releases the
// shared lock, with acquire/release ordering. As with the other kernel
// locks, NMI and fault handlers must not enter these sections.
unsafe impl critical_section::Impl for Global {
    unsafe fn acquire() -> RawRestoreState {
        let enabled = interrupts::are_enabled();
        interrupts::disable();
        let cpu = GsBase::read().as_u64();
        assert_ne!(cpu, 0, "critical section before CPU initialization");
        loop {
            match OWNER.compare_exchange(0, cpu, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => return if enabled { ENABLED } else { MASKED },
                Err(owner) if owner == cpu => return NESTED,
                Err(_) => spin_loop(),
            }
        }
    }

    unsafe fn release(state: RawRestoreState) {
        if state != NESTED {
            OWNER.store(0, Ordering::Release);
            if state == ENABLED {
                interrupts::enable();
            }
        }
    }
}

/// Exercise the platform hooks on every CPU during debug boots. The mailbox
/// uses its own spinlocks, so normal jobs need never call these hooks.
#[cfg(debug_assertions)]
pub(super) fn check() {
    let cpu = GsBase::read().as_u64();
    let check_nested = || {
        critical_section::with(|_| {
            assert!(!interrupts::are_enabled());
            critical_section::with(|_| assert_eq!(OWNER.load(Ordering::Relaxed), cpu));
            assert_eq!(OWNER.load(Ordering::Relaxed), cpu);
            assert!(!interrupts::are_enabled());
        });
    };
    interrupts::without_interrupts(|| {
        check_nested();
        assert!(!interrupts::are_enabled());
    });
    check_nested();
    assert!(interrupts::are_enabled());
}
