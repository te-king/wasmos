//! Check the firmware page tables before using physical memory for DMA or MMIO.
use core::ops::Range;
use x86_64::{
    VirtAddr,
    registers::control::{Cr3, Cr4, Cr4Flags},
};

/// Whether physical memory is mapped at the same virtual addresses, as it
/// should be by the firmware's page tables.
pub(super) fn is_identity_mapped(physical: &Range<u64>) -> bool {
    mapped(physical, translate)
}

fn mapped(physical: &Range<u64>, mut translate: impl FnMut(u64) -> Option<(u64, u64)>) -> bool {
    let mut address = physical.start;
    while address < physical.end {
        match translate(address) {
            Some((physical, page_size)) if physical == address => {
                address = (address & !(page_size - 1)) + page_size;
            }
            _ => return false,
        }
    }
    true
}

/// The physical address that `address` is mapped to, and the size of the
/// page it's in.
fn translate(address: u64) -> Option<(u64, u64)> {
    VirtAddr::try_new(address).ok()?;
    let levels = if Cr4::read().contains(Cr4Flags::L5_PAGING) {
        5
    } else {
        4
    };
    let table = Cr3::read_raw().0.start_address().as_u64();
    translate_writable(address, levels, table, |entry| {
        // SAFETY: The firmware identity maps the live page tables. The CPU
        // may set accessed and dirty bits, hence the volatile read.
        unsafe { (entry as *const u64).read_volatile() }
    })
}

/// Both MMIO and DMA allocations require writable identity mappings.
fn translate_writable(
    address: u64,
    levels: u32,
    mut table: u64,
    mut read: impl FnMut(u64) -> u64,
) -> Option<(u64, u64)> {
    const WRITABLE: u64 = 2;
    const PRESENT: u64 = 1;
    const LARGE: u64 = 1 << 7;
    const FRAME: u64 = 0x000F_FFFF_FFFF_F000;

    for level in (0..levels).rev() {
        let shift = 12 + 9 * level;
        let index = (address >> shift) & 0x1FF;
        let entry = read(table + index * 8);
        if entry & (PRESENT | WRITABLE) != PRESENT | WRITABLE {
            return None;
        }
        if level == 0 || (level <= 2 && entry & LARGE != 0) {
            let page_size = 1 << shift;
            let page = entry & FRAME & !(page_size - 1);
            return Some((page | (address & (page_size - 1)), page_size));
        }
        table = entry & FRAME;
    }
    None
}

#[test]
fn every_level_must_be_writable() {
    for levels in [4, 5] {
        for read_only in 0..levels {
            let mut level = levels;
            assert_eq!(
                translate_writable(0, levels, 0, |_| {
                    level -= 1;
                    if level == read_only { 1 } else { 3 }
                }),
                None
            );
        }
        assert_eq!(translate_writable(0, levels, 0, |_| 3), Some((0, 4096)));
    }
}

#[test]
fn ioapic_requires_a_writable_identity_mapping() {
    let page = 0xfec0_0000..0xfec0_1000;
    assert!(!mapped(&page, |_| None));
    assert!(!mapped(&page, |va| Some((va + 4096, 4096))));
    assert!(!mapped(&page, |va| translate_writable(va, 4, 0, |_| 1)));
    assert!(mapped(&page, |va| Some((va, 4096))));
}
