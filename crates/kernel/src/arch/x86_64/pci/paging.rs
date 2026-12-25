//! Both MMIO and DMA allocations require writable identity mappings.
pub(crate) fn translate_writable(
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
