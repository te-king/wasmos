//! Check every page, including the partial pages at either end of a BAR
//! or DMA buffer. The caller probes with the required access permission.

use crate::platform::{ReadOnlyReason, SPIS};
use core::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Memory {
    Device,
    Ram,
}

pub(super) fn mapped(
    range: Range<u64>,
    memory: Memory,
    mut translate: impl FnMut(u64) -> u64,
) -> bool {
    const FRAME: u64 = 0x000f_ffff_ffff_f000;
    if range.start == 0 || range.is_empty() || range.end > 1 << 52 {
        return false;
    }
    (range.start & FRAME..range.end).step_by(4096).all(|page| {
        let par = translate(page);
        // PAR_EL1 reports a fault in bit 0 and the MAIR byte in [63:56].
        let attr = par >> 56;
        let correct_type = match memory {
            Memory::Device => matches!(attr, 0 | 4 | 8 | 12),
            Memory::Ram => attr == 0xff, // ArmVirtPkg's normal write-back RAM
        };
        par & 1 == 0 && par & FRAME == page && correct_type
    })
}

/// Do not touch the interrupt controller until both firmware and the
/// live ECAM mapping allow us to claim functions.
pub(super) fn activate<F, T>(
    frame: Result<F, ReadOnlyReason>,
    writable: impl FnOnce() -> bool,
    enable: impl FnOnce(F) -> Option<T>,
) -> Result<T, ReadOnlyReason> {
    let frame = frame?;
    if !writable() {
        return Err(ReadOnlyReason::Ecam);
    }
    enable(frame).ok_or(ReadOnlyReason::Controller)
}

#[test]
fn read_only_hosts_never_program_msi() {
    use ReadOnlyReason::*;
    assert_eq!(
        activate(Err::<(), _>(Dma), || unreachable!(), |_| unreachable!()),
        Err::<(), _>(Dma)
    );
    assert_eq!(
        activate(Ok(()), || false, |_| unreachable!()),
        Err::<(), _>(Ecam)
    );
    assert_eq!(activate(Ok(()), || true, |_| None::<()>), Err(Controller));
    assert_eq!(activate(Ok(42), || true, Some), Ok(42));
}

/// MSI_TYPER encodes the first absolute SPI ID and count in ten-bit
/// fields. MADT can supply these instead. IDs 1020 and above are special.
pub(super) fn spi_range(
    typer: impl FnOnce() -> u32,
    spi_override: Option<(u16, u16)>,
    irqs: u32,
) -> Option<Range<u32>> {
    let (first, count) = match spi_override {
        Some((first, count)) => (u32::from(first), u32::from(count)),
        None => {
            let value = typer();
            ((value >> 16) & 0x3ff, value & 0x3ff)
        }
    };
    let end = first + count;
    (first >= SPIS.start && count != 0 && end <= irqs.min(SPIS.end)).then_some(first..end)
}

#[test]
fn every_page_must_be_readable_device_memory_at_the_same_address() {
    let window = 0x40_1010_0000..0x40_1020_0000;
    let mut pages = 0;
    assert!(mapped(window.clone(), Memory::Device, |page| {
        assert_eq!(page, 0x40_1010_0000 + pages * 4096);
        pages += 1;
        // Device-nGnRE with other PAR_EL1 metadata below bit 12.
        page | (4 << 56) | 0xb00
    }));
    assert_eq!(pages, 256);

    // A hole, an alias or a normal-memory mapping in the middle is unsafe
    // even when both ends of the window look right.
    for bad in [1, 0x1000, 0xff << 56] {
        assert!(!mapped(window.clone(), Memory::Device, |page| {
            if page == 0x40_1018_0000 {
                page | bad
            } else {
                page
            }
        }));
    }
}

#[test]
fn dma_checks_both_partial_pages_and_requires_write_back_ram() {
    let buffer = 0x4fff..0x5001;
    let ram = |page| page | (0xffu64 << 56);
    assert!(mapped(buffer.clone(), Memory::Ram, ram));
    for bad in [0x4000, 0x5000] {
        for par in [1, bad, ram(bad + 4096)] {
            assert!(!mapped(buffer.clone(), Memory::Ram, |page| {
                if page == bad { par } else { ram(page) }
            }));
        }
    }
    for invalid in [0..1, 1..1, (1 << 52)..(1 << 52) + 1] {
        assert!(!mapped(invalid, Memory::Ram, |_| unreachable!()));
    }
}

#[test]
fn msi_spis_must_fit_the_distributor_and_exclude_private_and_special_ids() {
    let typer = || (80 << 16) | 64;
    assert_eq!(spi_range(typer, None, 256), Some(80..144));
    assert_eq!(
        spi_range(|| unreachable!(), Some((32, 2)), 64),
        Some(32..34)
    );
    assert_eq!(spi_range(typer, None, 143), None);
    for invalid in [(31, 1), (32, 0), (1019, 2)] {
        assert_eq!(spi_range(typer, Some(invalid), 1024), None);
    }
}
