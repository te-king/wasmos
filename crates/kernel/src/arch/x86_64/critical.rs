//! Platform implementation for crates using `critical-section` (including
//! Embassy Sync). These sections exclude all CPUs, unlike the local interrupt
//! masking in kernel_interrupts::without_interrupts.

use core::{
    hint::spin_loop,
    sync::atomic::{AtomicU64, Ordering},
};

use critical_section::RawRestoreState;
#[cfg(debug_assertions)]
use kernel_interrupts::IrqMutex;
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
                Err(_) => {
                    // During the debug boot test, acknowledge a real failed
                    // acquisition before the AP is allowed to release.
                    #[cfg(debug_assertions)]
                    if PROBE_WAITER.load(Ordering::Acquire) == cpu {
                        PROBE_WAITER.store(0, Ordering::Release);
                    }
                    spin_loop();
                }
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
        let mutex = IrqMutex::new(0);
        let enabled = interrupts::are_enabled();
        mutex.with(|value| {
            assert!(!interrupts::are_enabled());
            *value += 1;
            // A panic while logging must be able to fall back immediately.
            assert!(mutex.try_with(|_| ()).is_none());
            assert!(!interrupts::are_enabled());
        });
        assert_eq!(interrupts::are_enabled(), enabled);
        assert_eq!(
            mutex.try_with(|value| {
                assert!(!interrupts::are_enabled());
                *value
            }),
            Some(1)
        );
        assert_eq!(interrupts::are_enabled(), enabled);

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

// Only the BSP can acknowledge the probe. Another CPU contending during
// startup must not accidentally end the test.
#[cfg(debug_assertions)]
static PROBE_WAITER: AtomicU64 = AtomicU64::new(0);

/// Hold the global section on an AP until the BSP has actually contended.
/// No future is polled or awaited under the lock.
#[cfg(debug_assertions)]
pub(super) async fn check_contention(ap: crate::arch::CpuId) {
    use core::sync::atomic::AtomicBool;
    static LOCK: IrqMutex<()> = IrqMutex::new(());
    static INSIDE: AtomicBool = AtomicBool::new(false);
    // A broken handshake should fail the boot with a diagnostic. The BSP
    // timer cannot tick while that processor is waiting for the lock.
    const ATTEMPTS: usize = 10_000_000;

    let bsp = GsBase::read().as_u64();
    let job = crate::work::spawn_on(ap, async move {
        let cpu = GsBase::read().as_u64();
        assert_ne!(cpu, bsp);
        critical_section::with(|_| {
            INSIDE.store(true, Ordering::Release);
            LOCK.with(|_| {
                PROBE_WAITER.store(bsp, Ordering::Release);
                for _ in 0..ATTEMPTS {
                    if PROBE_WAITER.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    spin_loop();
                }
                assert_eq!(
                    PROBE_WAITER.load(Ordering::Acquire),
                    0,
                    "BSP never contended"
                );
            });
            critical_section::with(|_| assert_eq!(OWNER.load(Ordering::Relaxed), cpu));
            assert!(!interrupts::are_enabled());
            INSIDE.store(false, Ordering::Release);
        });
        assert!(interrupts::are_enabled());
    })
    .expect("the started processor has an open mailbox");

    for _ in 0..ATTEMPTS {
        if PROBE_WAITER.load(Ordering::Acquire) == bsp {
            break;
        }
        embassy_futures::yield_now().await;
    }
    assert_eq!(
        PROBE_WAITER.load(Ordering::Acquire),
        bsp,
        "AP never acquired"
    );
    // The AP holds both locks until this CPU contends for the global
    // section. A failed try must restore this CPU's interrupt state.
    assert!(LOCK.try_with(|_| ()).is_none());
    assert!(interrupts::are_enabled());
    critical_section::with(|_| {
        assert!(LOCK.try_with(|_| ()).is_some());
        assert!(!INSIDE.load(Ordering::Acquire));
        assert_eq!(OWNER.load(Ordering::Relaxed), bsp);
        assert!(!interrupts::are_enabled());
    });
    assert!(interrupts::are_enabled());
    job.await.expect("critical-section test job cancelled");
    crate::logln!("smp: critical-section contention passed on cpu {ap}");
}
