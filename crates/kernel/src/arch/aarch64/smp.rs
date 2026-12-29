//! QEMU virt starts secondary CPUs at EL1 with the MMU off. PSCI passes
//! the physical address of one permanent handoff in x0. Only the BSP
//! owns the interrupt controller and clock.

use aarch64_cpu::{
    asm::{barrier, wfe},
    registers::{
        CPACR_EL1, CurrentEL, MAIR_EL1, Read, SCTLR_EL1, TCR_EL1, TTBR0_EL1, TTBR1_EL1, VBAR_EL1,
    },
};
use alloc::{boxed::Box, vec::Vec};
use core::{
    arch::{asm, naked_asm},
    mem::offset_of,
};
use kernel_time::Timer;
use smccc::{Hvc, psci};

use super::{CpuId, WakeTarget, affinity};
use crate::{memory::stack, work};

#[repr(C, align(64))]
struct Handoff {
    stack: usize,
    mair: u64,
    tcr: u64,
    ttbr0: u64,
    ttbr1: u64,
    cpacr: u64,
    vbar: u64,
    sctlr: u64,
    affinity: u64,
    cpu: CpuId,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StartError {
    #[error("cpu {cpu}: PSCI CPU_ON({target:#x}): {source}")]
    CpuOn {
        cpu: CpuId,
        target: u64,
        source: psci::Error,
    },
    #[error("cpu {cpu}: mailbox worker timed out (MPIDR {target:#x})")]
    Worker { cpu: CpuId, target: u64 },
    #[cfg(debug_assertions)]
    #[error("cpu {cpu}: mailbox and timer check {reason} (MPIDR {target:#x})")]
    Probe {
        cpu: CpuId,
        target: u64,
        reason: &'static str,
    },
}

/// Bring up one CPU at a time. Each handoff and stack stays reserved
/// even after a timeout, since PSCI may still transfer control to it.
pub(super) async fn start(targets: &[u64], timer: &Timer) -> Result<Vec<CpuId>, StartError> {
    let mut ready = alloc::vec![CpuId::BSP];
    if targets.is_empty() {
        return Ok(ready);
    }
    assert_eq!(CurrentEL.read(CurrentEL::EL), 1, "PSCI HVC requires EL1");
    for (index, &target) in targets.iter().enumerate() {
        let cpu = CpuId::nth(index as u32 + 1);
        let handoff: &'static Handoff = Box::leak(Box::new(Handoff {
            stack: stack::leak::<{ stack::KERNEL_SIZE }>()
                .into_ptr()
                .expose_provenance(),
            mair: MAIR_EL1.get(),
            tcr: TCR_EL1.get(),
            ttbr0: TTBR0_EL1.get(),
            ttbr1: TTBR1_EL1.get(),
            cpacr: CPACR_EL1.get(),
            vbar: VBAR_EL1.get(),
            sctlr: SCTLR_EL1.get(),
            affinity: target,
            cpu,
        }));
        let context = core::ptr::from_ref(handoff).expose_provenance();
        // The first loads on the new CPU bypass its cache. Clean the
        // handoff to the point of coherency before issuing CPU_ON.
        let ctr: u64;
        // SAFETY: CTR_EL0 is readable at EL1 on virt. DminLine gives
        // log2 of the smallest data cache line in 32-bit words.
        unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
        let stride = 4 << ((ctr >> 16) & 15);
        let end = context + size_of::<Handoff>();
        for address in (context & !(stride - 1)..end).step_by(stride) {
            // SAFETY: The hit address lies on a mapped page of the handoff.
            unsafe { asm!("dc cvac, {}", in(reg) address, options(nostack)) };
        }
        barrier::dsb(barrier::SY);
        // The firmware's identity mappings cover the image and heap.
        psci::cpu_on::<Hvc>(target, trampoline as *const () as u64, context as u64).map_err(
            |source| StartError::CpuOn {
                cpu,
                target,
                source,
            },
        )?;
        if !work::wait_for_worker(cpu, timer).await {
            return Err(StartError::Worker { cpu, target });
        }
        #[cfg(debug_assertions)]
        {
            // Exercise every mailbox, including CPUs without a guest.
            // The BSP dispatches the timer and the AP resumes the job.
            use embassy_futures::select::{Either, select};

            let failed = |reason| StartError::Probe {
                cpu,
                target,
                reason,
            };
            let tick = timer.next_tick();
            let job = work::spawn_on(cpu, async move {
                tick.await;
                affinity()
            })
            .ok_or_else(|| failed("could not start"))?;
            // A dropped join handle detaches the job. A timeout must end boot.
            match select(job, timer.sleep(100)).await {
                Either::First(Ok(id)) if id == target => {}
                Either::First(Ok(_)) => return Err(failed("ran on the wrong CPU")),
                Either::First(Err(_)) => return Err(failed("cancelled")),
                Either::Second(()) => return Err(failed("timed out")),
            }
            log::info!("smp: mailbox and timer passed on cpu {cpu}");
        }
        ready.push(cpu);
    }
    #[cfg(debug_assertions)]
    super::critical::check_contention(ready[1]).await;
    Ok(ready)
}

/// # Safety
/// PSCI enters once with a valid physical handoff and an unused stack.
/// The BSP's EL1 mappings remain installed for the entire boot.
#[unsafe(naked)]
unsafe extern "C" fn trampoline(_context: *const Handoff) -> ! {
    naked_asm!(
        "msr daifset, #0xf",
        "msr spsel, #1",
        "ldr x1, [x0, #{mair}]",
        "msr mair_el1, x1",
        "ldr x1, [x0, #{tcr}]",
        "msr tcr_el1, x1",
        "ldr x1, [x0, #{ttbr0}]",
        "msr ttbr0_el1, x1",
        "ldr x1, [x0, #{ttbr1}]",
        "msr ttbr1_el1, x1",
        "ldr x1, [x0, #{cpacr}]",
        "msr cpacr_el1, x1",
        "ldr x1, [x0, #{vbar}]",
        "msr vbar_el1, x1",
        "ldr x1, [x0, #{stack}]",
        "mov sp, x1",
        "ldr x1, [x0, #{sctlr}]",
        "isb",
        "tlbi vmalle1",
        "dsb sy",
        "isb",
        "msr sctlr_el1, x1",
        "isb",
        "b {entry}",
        stack = const offset_of!(Handoff, stack),
        mair = const offset_of!(Handoff, mair),
        tcr = const offset_of!(Handoff, tcr),
        ttbr0 = const offset_of!(Handoff, ttbr0),
        ttbr1 = const offset_of!(Handoff, ttbr1),
        cpacr = const offset_of!(Handoff, cpacr),
        vbar = const offset_of!(Handoff, vbar),
        sctlr = const offset_of!(Handoff, sctlr),
        entry = sym ap_main,
    )
}

extern "C" fn ap_main(handoff: &'static Handoff) -> ! {
    let cpu = handoff.cpu;
    assert_eq!(affinity(), handoff.affinity, "PSCI started the wrong CPU");
    #[cfg(debug_assertions)]
    {
        super::exception::check(cpu);
        super::critical::check();
    }
    work::run(
        WakeTarget {
            cpu,
            affinity: handoff.affinity,
        },
        |executor| {
            if !executor.is_pending() {
                barrier::dsb(barrier::ISH);
                wfe();
            }
        },
        async move {
            log::info!("cpu {cpu}: online (aarch64)");
            work::serve(cpu).await
        },
    )
}
