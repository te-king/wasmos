//! Discovery and startup of the platform's processors.
//!
//! Everything needed to start the application processors is gathered by
//! [`prepare`] while boot services are available: the processors, which are
//! enumerated through UEFI's MP Services protocol, their IPI destinations,
//! and the [`Trampoline`] page they start in. [`Startup::start`] starts them
//! once boot services are exited, with INIT and startup IPIs.

use alloc::vec::Vec;
use core::fmt;

use thiserror::Error;
use uefi::{
    boot,
    proto::pi::mp::{MpServices, ProcessorInformation},
};

use super::{
    boot::{Ap, Heap},
    cpu::{CpuId, Local},
    int::{self, Ipi, IpiDestination},
    trampoline::{Armed, Trampoline},
};
use crate::boot::BootServices;
use crate::work;
use kernel_time::Timer;

/// How long to wait for a processor to enter the kernel, in timer periods.
/// It takes well under one; this is about a second.
const START_TIMEOUT: u64 = 100;

/// Owned MP Services records in logical CPU order, with the BSP first.
pub struct Processors(Vec<ProcessorInformation>);

/// The processors found at boot, and what's needed to start them.
pub struct Startup {
    pub processors: Processors,
    /// The page the application processors start in and the ones to start,
    /// or `None` if there are none.
    launch: Option<(Trampoline, Vec<Target>)>,
}

/// An application processor to start.
#[derive(Clone, Copy)]
struct Target {
    id: CpuId,
    apic_id: u64,
    dest: IpiDestination,
}

/// Why the application processors can't be started.
#[derive(Debug, Error)]
pub enum PrepareError {
    #[error("MP Services unavailable: {0:?}")]
    Firmware(#[from] uefi::Error),
    #[error("firmware reported {0} bootstrap processors")]
    BspCount(usize),
    /// The local APIC can't address the processor in its current mode.
    #[error("cpu {id}: apic {apic_id} can't be addressed")]
    Unaddressable { id: CpuId, apic_id: u64 },
    #[error("no page below 1 MiB for the trampoline: {0:?}")]
    Trampoline(uefi::Error),
}

/// The handoff and the first executor poll have separate deadlines.
#[derive(Debug, Error)]
pub enum Timeout {
    #[error("cpu {id}: apic {apic_id} trampoline arrival timed out")]
    Arrival { id: CpuId, apic_id: u64 },
    #[error("cpu {id}: apic {apic_id} mailbox worker timed out")]
    Worker { id: CpuId, apic_id: u64 },
}

impl Processors {
    /// Include disabled and unhealthy slots when sizing the per-CPU runtime.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    fn iter(&self) -> impl Iterator<Item = (CpuId, &ProcessorInformation)> {
        (0..).map(CpuId::nth).zip(&self.0)
    }

    /// Each line gets a separate record, regardless of the number of CPUs.
    pub fn report(&self, mut line: impl FnMut(fmt::Arguments<'_>)) {
        let total = self.len();
        let plural = if total == 1 { "" } else { "s" };
        let enabled = self.iter().filter(|(_, cpu)| cpu.is_enabled()).count();
        line(format_args!(
            "smp: {total} processor{plural}, {enabled} enabled"
        ));
        for (id, cpu) in self.iter() {
            let role = if id == CpuId::BSP { " (bsp)" } else { "" };
            let loc = &cpu.location;
            line(format_args!(
                "smp: cpu {id}{role}: apic {}, package {} core {} thread {}{}{}",
                cpu.processor_id,
                loc.package,
                loc.core,
                loc.thread,
                if cpu.is_enabled() { "" } else { ", disabled" },
                if cpu.is_healthy() { "" } else { ", unhealthy" },
            ));
        }
    }
}

/// Finds the processors, and reserves the trampoline if there are
/// application processors to start.
pub fn prepare(firmware: &BootServices) -> Result<Startup, PrepareError> {
    let processors = discover(firmware)?;
    let targets = processors
        .iter()
        .skip(1)
        .filter(|(_, ap)| ap.is_enabled() && ap.is_healthy())
        .map(|(id, ap)| {
            let apic_id = ap.processor_id;
            int::ipi_destination(apic_id)
                .map(|dest| Target { id, apic_id, dest })
                .ok_or(PrepareError::Unaddressable { id, apic_id })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let launch = (!targets.is_empty())
        .then(|| Trampoline::reserve(firmware))
        .transpose()
        .map_err(PrepareError::Trampoline)?
        .map(|trampoline| (trampoline, targets));
    Ok(Startup { processors, launch })
}

/// Enumerates the processors through UEFI's MP Services protocol.
///
/// Needs boot services, hence the token. The protocol is closed again before
/// this returns.
fn discover(_: &BootServices) -> Result<Processors, PrepareError> {
    let handle = boot::get_handle_for_protocol::<MpServices>()?;
    let mp = boot::open_protocol_exclusive::<MpServices>(handle)?;

    let count = mp.get_number_of_processors()?;
    let mut infos = (0..count.total)
        .map(|index| mp.get_processor_info(index))
        .collect::<uefi::Result<Vec<_>>>()?;

    bsp_first(&mut infos, ProcessorInformation::is_bsp)?;
    Ok(Processors(infos))
}

/// Move the sole BSP to logical CPU 0 without reordering any APs.
fn bsp_first<T>(cpus: &mut [T], is_bsp: impl Fn(&T) -> bool) -> Result<(), PrepareError> {
    let mut bsps = cpus.iter().enumerate().filter(|(_, cpu)| is_bsp(cpu));
    let (index, _) = bsps.next().ok_or(PrepareError::BspCount(0))?;
    let extra = bsps.count();
    if extra != 0 {
        return Err(PrepareError::BspCount(1 + extra));
    }
    cpus[..=index].rotate_right(1);
    Ok(())
}

impl Startup {
    /// Starts the application processors, one at a time, each running
    /// `main` with its first boot stage. Only record an AP once it has
    /// polled its mailbox worker. Disabled slots can leave gaps.
    ///
    /// Needs the timer, since the delays between IPIs are timed in ticks.
    pub async fn start(
        self,
        local: Local,
        timer: &Timer,
        main: fn(Heap<Ap>) -> !,
    ) -> Result<Vec<CpuId>, Timeout> {
        let mut ready = alloc::vec![CpuId::BSP];
        let Some((trampoline, targets)) = self.launch else {
            return Ok(ready);
        };
        let mut trampoline = trampoline.arm(main);
        for target in targets {
            trampoline = start_one(local, timer, trampoline, target).await?;
            // Arrival releases the shared trampoline. CPU initialization
            // and the first poll on the new executor still lie ahead.
            if !work::wait_for_worker(target.id, timer).await {
                return Err(Timeout::Worker {
                    id: target.id,
                    apic_id: target.apic_id,
                });
            }
            ready.push(target.id);
        }
        #[cfg(debug_assertions)]
        if let Some(&ap) = ready.get(1) {
            super::critical::check_contention(ap).await;
        }
        Ok(ready)
    }
}

/// Starts one processor with the INIT, startup, startup IPI sequence, and
/// gives the trampoline back once the processor has let go of it.
async fn start_one(
    local: Local,
    timer: &Timer,
    trampoline: Armed,
    Target { id, apic_id, dest }: Target,
) -> Result<Armed, Timeout> {
    let launch = trampoline.launch(id);

    // SAFETY: `dest` is an application processor that the kernel hasn't
    // started, so it is parked by the firmware, running nothing of ours.
    unsafe { int::send_ipi(local, dest, Ipi::Init) };
    // Intel asks for 10 ms here, about one timer period.
    timer.sleep(1).await;
    // Intel's sequence sends a second startup IPI in case the first is
    // missed. A processor that has already started ignores it.
    for periods in [1, START_TIMEOUT] {
        // SAFETY: `launch` put the trampoline in the page at `vector`.
        unsafe { int::send_ipi(local, dest, Ipi::Startup(launch.vector())) };
        if timer.within(periods, || launch.arrived()).await {
            break;
        }
    }
    launch.land().ok_or(Timeout::Arrival { id, apic_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_inventory_emits_one_complete_record_per_cpu() {
        let cpus = Processors(
            (0..24)
                .map(|id| {
                    let mut cpu = ProcessorInformation::default();
                    cpu.processor_id = id;
                    cpu
                })
                .collect(),
        );
        let mut records = Vec::new();
        cpus.report(|line| {
            let record = kernel_log::Record::new(log::Level::Info, "smp", format_args!("{line}\n"));
            assert!(!record.truncated);
            records.push(record.message);
        });
        assert_eq!(records.len(), 25);
        assert_eq!(records[0].as_str(), "smp: 24 processors, 0 enabled\n");
        assert!(records[1].starts_with("smp: cpu 0 (bsp):"));
        assert!(records[24].starts_with("smp: cpu 23: apic 23,"));
    }

    #[test]
    fn bsp_is_first_and_aps_keep_firmware_order() {
        for index in 0..4 {
            let mut cpus = [8, 3, 17, 2];
            let bsp = cpus[index];
            let aps: Vec<_> = cpus.iter().copied().filter(|&id| id != bsp).collect();
            bsp_first(&mut cpus, |&id| id == bsp).unwrap();
            assert_eq!(cpus[0], bsp);
            assert_eq!(cpus[1..], aps);
        }
    }

    #[test]
    fn exactly_one_bsp_is_required() {
        for (mut cpus, expected) in [
            (alloc::vec![], 0),
            (alloc::vec![false, false], 0),
            (alloc::vec![false, true, true, true], 3),
        ] {
            assert!(matches!(
                bsp_first(&mut cpus, |&bsp| bsp),
                Err(PrepareError::BspCount(count)) if count == expected
            ));
        }
    }
}
