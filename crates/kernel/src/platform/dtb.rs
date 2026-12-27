//! QEMU virt puts its primary devices directly below the root. A nested
//! bus would require translating its ranges before using any address.

use core::mem::offset_of;
use fdt::{
    Fdt, FdtHeader, helpers::UnalignedFallibleNode as Node, nodes::AsNode, properties::Compatible,
};

use super::{Ecam, virt::Virt};

fn cell(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(offset..)?.first_chunk()?))
}

pub(super) fn parse<'a>(
    base: usize,
    read: impl Fn(usize, usize) -> Option<&'a [u8]>,
) -> Option<(Virt, Option<Ecam>)> {
    let header = read(base, size_of::<FdtHeader>())?;
    let total = cell(header, offset_of!(FdtHeader, total_size))?;
    // fdt adds block offsets and sizes in u32. Reject overflow first.
    for (offset, size) in [
        (
            offset_of!(FdtHeader, structs_offset),
            offset_of!(FdtHeader, structs_size),
        ),
        (
            offset_of!(FdtHeader, strings_offset),
            offset_of!(FdtHeader, strings_size),
        ),
    ] {
        let start = cell(header, offset)?;
        if (start as usize) < header.len() || start.checked_add(cell(header, size)?)? > total {
            return None;
        }
    }
    let tree = Fdt::new_unaligned_fallible(read(base, total as usize)?).ok()?;
    let root = tree.root().ok()?;
    let cells = root.cell_sizes().ok()?;
    if !(1..=2).contains(&cells.address_cells) || !(1..=2).contains(&cells.size_cells) {
        return None;
    }
    let (mut uart, mut gic, mut ppi, mut window) = (None, None, None, None);
    for child in root.as_node().children().ok()?.iter() {
        let node = child.ok()?;
        if let Some(status) = node.raw_property("status").ok()?
            && !matches!(status.value, b"okay\0" | b"ok\0")
        {
            continue;
        }
        let Some(compatible) = node.property::<Compatible>().ok()? else {
            continue;
        };
        for name in compatible {
            match name {
                "arm,pl011" if uart.is_none() => uart = Some(bank(node, 0, 4096)?),
                "arm,cortex-a15-gic" | "arm,gic-400" => {
                    gic = Some((bank(node, 0, 4096)?, bank(node, 1, 8192)?));
                }
                "arm,armv8-timer" => {
                    // The third interrupt is the virtual timer. The GIC
                    // binding encodes each interrupt as type, index, flags.
                    let irqs = node.raw_property("interrupts").ok()??.value;
                    let (specifiers, []) = irqs.as_chunks::<12>() else {
                        return None;
                    };
                    let irq = specifiers.get(2)?;
                    if cell(irq, 0)? != 1 {
                        return None;
                    }
                    ppi = Some(cell(irq, 4)?);
                }
                "pci-host-ecam-generic" => window = ecam(node),
                _ => {}
            }
        }
    }
    let (dist, cpu) = gic?;
    Some((Virt::new(uart?, dist, cpu, ppi?)?, window))
}

fn bank(node: Node<'_>, index: usize, minimum: u64) -> Option<usize> {
    let reg = node.reg().ok()??.iter::<u64, u64>().nth(index)?.ok()?;
    (reg.len >= minimum).then_some(reg.address as usize)
}

fn ecam(node: Node<'_>) -> Option<Ecam> {
    if let Some(domain) = node.raw_property("linux,pci-domain").ok()?
        && cell(domain.value, 0)? != 0
    {
        return None;
    }
    let range = node.raw_property("bus-range").ok()??.value;
    let last = u8::try_from(cell(range, 4)?).ok()?;
    if range.len() != 8 || cell(range, 0)? != 0 {
        return None;
    }
    Ecam::new(bank(node, 0, (u64::from(last) + 1) << 20)?, 0, last)
}
