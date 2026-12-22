#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![no_main]
#![no_std]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use futures_util::{
    StreamExt,
    future::{OptionFuture, join4},
    stream,
};
use kernel_devices::{
    Configured, Delay, Device, DmaAllocator, DmaError, IrqSource, MmioError, MmioRegion, Ready,
    Reset, Trigger,
};
use kernel_interrupts::{IrqLine, IrqSlot};
use thiserror::Error;

mod arch;
mod executor;
mod guest;
mod host;
mod log;
mod sync;
mod timer;
mod work;

use arch::{CpuId, Dma};
use timer::Timer;

const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

/// Where the kernel runs a second shell, if that processor has started.
const SECOND_SHELL: CpuId = CpuId::nth(1);

/// Why the kernel proper failed.
#[derive(Debug, Error)]
pub enum Error {
    /// A guest failed, trapping or failing to load.
    #[error("cpu {cpu}: guest: {error}")]
    Guest { cpu: CpuId, error: wasmi::Error },
}

/// The kernel proper, on the bootstrap processor, once the boot sequence
/// has started the timer and the other processors.
pub async fn kernel_main(timer: &'static Timer) -> Result<(), Error> {
    // A second shell on another processor shows guests running there too.
    let there: OptionFuture<_> = work::spawn_on(SECOND_SHELL, guest::run(WSHELL, timer)).into();
    let (here, (), (), there) = join4(
        guest::run(WSHELL, timer),
        tick_task(timer),
        device_smoke_test(timer),
        there,
    )
    .await;
    here.map_err(|error| Error::Guest {
        cpu: CpuId::BSP,
        error,
    })?;
    there.transpose().map_err(|error| Error::Guest {
        cpu: SECOND_SHELL,
        error,
    })?;
    Ok(())
}

async fn tick_task(timer: &Timer) {
    let seen: Vec<u64> = stream::iter(0..3)
        .then(|_| async {
            timer.next_tick().await;
            timer::now()
        })
        .collect()
        .await;
    logln!("timer: ticks {seen:?}");
}

struct SmokeIrq {
    masked: AtomicBool,
}

static SMOKE_IRQ_SLOT: IrqSlot<u8> = IrqSlot::new();

// SAFETY: This software-only source never generates interrupts, so masking,
// routing and draining cannot race with a hardware delivery.
unsafe impl IrqSource<u8> for SmokeIrq {
    fn trigger(&self) -> Trigger {
        Trigger::Level
    }

    fn mask(&self) {
        self.masked.store(true, Ordering::SeqCst);
    }

    fn bind(&self, _: u8) {
        assert!(self.masked.load(Ordering::SeqCst));
    }

    fn unmask(&self) {
        self.masked.store(false, Ordering::SeqCst);
    }

    fn try_drain(&self) -> bool {
        self.masked.load(Ordering::SeqCst)
    }
}

fn smoke_irq() -> Box<SmokeIrq> {
    Box::new(SmokeIrq {
        masked: AtomicBool::new(true),
    })
}

fn release_smoke_irq(_: u8, _: bool) {}

fn smoke_irq_line() -> IrqLine<u8> {
    // SAFETY: This software-only source never generates interrupts, and the
    // smoke test exclusively uses this synthetic line and static slot.
    unsafe { IrqLine::new(0, smoke_irq(), &SMOKE_IRQ_SLOT, release_smoke_irq) }
}

async fn device_smoke_test(delay: &(impl Delay + Sync)) {
    // Verify DMA allocation, move-based in-flight ownership, and reclaim.
    // SAFETY: This test uses a software-only device whose address space is
    // the CPU's, and never starts hardware DMA.
    let allocator = unsafe { Dma::new(u64::MAX) };
    // SAFETY: No allocation can have a non-null address in this range.
    let inaccessible = unsafe { Dma::new(0) };
    assert!(matches!(
        inaccessible.allocate(64, 64),
        Err(DmaError::AddressNotAccessible)
    ));
    let mut dma = allocator.allocate(64, 64).expect("dma allocate");
    assert_eq!(dma.len(), 64);
    assert_eq!(dma.addr().as_u64() % 64, 0);
    dma.as_mut_slice()[0] = 0xAB;
    // SAFETY: This software-only test never notifies a device.
    let in_flight = unsafe { dma.into_in_flight() };
    let dma_addr = in_flight.addr();
    // SAFETY: No hardware transfer was started on this scratch buffer.
    let dma = unsafe { in_flight.reclaim() };
    assert_eq!(dma.as_slice()[0], 0xAB);

    // Verify affine MMIO splitting, typed register access, and bounds/alignment checks.
    let mut scratch = [0u32; 4];
    // SAFETY: `scratch` is exclusively owned, 4-byte aligned, and stays live
    // for the entire lifetime of `region` and its split halves.
    let region = unsafe {
        MmioRegion::new(
            NonNull::new(scratch.as_mut_ptr().cast::<u8>()).unwrap(),
            core::mem::size_of_val(&scratch),
        )
    };
    let (mut left, mut right) = region.split_at(8).expect("mmio split");
    assert!(matches!(
        left.ro::<u32>(8),
        Err(MmioError::OutOfBounds { .. })
    ));
    assert!(matches!(
        left.ro::<u32>(2),
        Err(MmioError::Misaligned { .. })
    ));
    // SAFETY: These registers are ordinary scratch memory, with no hardware
    // side effects, and all accesses use its native u32 width.
    unsafe {
        left.rw::<u32>(0).unwrap().write(0x10);
        assert_eq!(left.rw::<u32>(0).unwrap().modify(|v| v | 0x05), 0x15);
        assert_eq!(left.ro::<u32>(0).unwrap().read(), 0x15);
        right.wo::<u32>(0).unwrap().write(0b1010);
        assert_eq!(right.w1c::<u32>(0).unwrap().take_pending(), 0b1010);
    }

    // Verify IRQ source ownership, reuse, and typestate transitions.
    let irq = smoke_irq_line();
    let vec = irq.line();
    let dev: Device<_, Reset> = Device::new(irq);
    let dev: Device<_, Configured> = dev.transition();
    let dev: Device<_, Ready> = dev.transition();
    assert_eq!(dev.hardware().line(), vec);
    drop(dev);
    for _ in 0..32 {
        let irq = smoke_irq_line();
        assert_eq!(irq.line(), vec);
    }
    let done = AtomicBool::new(true);
    assert!(delay.within(2, || done.swap(false, Ordering::SeqCst)).await);
    logln!("devices: dma={:#x} irq=isolated ok", dma_addr.as_u64());
}
