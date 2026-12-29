//! QEMU virt puts its primary devices directly below the root. A nested
//! bus would require translating its ranges before using any address.

use core::mem::offset_of;
use fdt::{
    Fdt, FdtHeader, helpers::UnalignedFallibleNode as Node, nodes::AsNode, properties::Compatible,
};

use super::{
    Ecam,
    virt::{Processors, ReadOnlyReason, SPIS, UartRoute, Virt},
};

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
    let mut psci = false;
    let mut uart_irq = None;
    let mut controller = None;
    let mut frame = None;
    let mut parent = Err(ReadOnlyReason::Routing);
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
                "arm,psci-0.2" | "arm,psci-1.0" => {
                    psci = node
                        .raw_property("method")
                        .ok()?
                        .is_some_and(|p| p.value == b"hvc\0");
                }
                "arm,pl011" if uart.is_none() => {
                    uart = Some(bank(node, 0, 4096)?);
                    uart_irq = serial_irq(node, root.as_node());
                }
                "arm,cortex-a15-gic" | "arm,gic-400" => {
                    controller = node
                        .raw_property("phandle")
                        .ok()
                        .flatten()
                        .and_then(|p| cell(p.value, 0));
                    frame = msi_frame(node);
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
                "pci-host-ecam-generic" => {
                    window = ecam(node);
                    parent = if direct_dma(node).is_some() {
                        msi_parent(node).ok_or(ReadOnlyReason::Routing)
                    } else {
                        Err(ReadOnlyReason::Dma)
                    };
                }
                _ => {}
            }
        }
    }
    let (dist, cpu) = gic?;
    let mut board = Virt::new(uart?, dist, cpu, ppi?)?;
    if let Some((parent, irq)) = uart_irq
        && Some(parent) == controller
    {
        board.uart_irq = UartRoute::new(irq);
    }
    if psci {
        board.processors = processors(root.as_node()).unwrap_or_default();
    }
    board.pci_route = parent.and_then(|parent| {
        let (phandle, base) = frame.ok_or(ReadOnlyReason::NoFrame)?;
        if parent != phandle {
            return Err(ReadOnlyReason::Routing);
        }
        board.msi_frame(base, None).ok_or(ReadOnlyReason::Routing)
    });
    Some((board, window))
}

fn serial_irq(node: Node<'_>, root: Node<'_>) -> Option<(u32, u32)> {
    let parent = node
        .raw_property("interrupt-parent")
        .ok()?
        .or(root.raw_property("interrupt-parent").ok()?)?;
    let irq = node.raw_property("interrupts").ok()??.value;
    // GIC binding: one SPI, relative index, active high level.
    if irq.len() != 12 || cell(irq, 0)? != 0 || cell(irq, 8)? != 4 {
        return None;
    }
    let id = cell(irq, 4)?.checked_add(SPIS.start)?;
    let parent = cell(parent.value, 0)?;
    (parent != 0).then_some((parent, id))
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

// The virt GIC has one MSI frame with an identity-translated reg.
fn msi_frame(gic: Node<'_>) -> Option<(u32, usize)> {
    if !gic.raw_property("ranges").ok()??.value.is_empty()
        || cell(gic.raw_property("#address-cells").ok()??.value, 0)? != 2
        || cell(gic.raw_property("#size-cells").ok()??.value, 0)? != 2
    {
        return None;
    }
    for child in gic.children().ok()?.iter() {
        let node = child.ok()?;
        if node
            .property::<Compatible>()
            .ok()?
            .is_some_and(|c| c.compatible_with("arm,gic-v2m-frame"))
            && node.raw_property("msi-controller").ok()?.is_some()
            && node.raw_property("arm,msi-base-spi").ok()?.is_none()
            && node.raw_property("arm,msi-num-spis").ok()?.is_none()
            && node
                .raw_property("status")
                .ok()?
                .is_none_or(|v| matches!(v.value, b"okay\0" | b"ok\0"))
        {
            let handle = cell(node.raw_property("phandle").ok()??.value, 0)?;
            if handle != 0 && handle != u32::MAX {
                return Some((handle, bank(node, 0, 4096)?));
            }
        }
    }
    None
}

fn direct_dma(node: Node<'_>) -> Option<()> {
    node.raw_property("dma-coherent").ok()??;
    for name in ["iommu-map", "iommus", "dma-ranges"] {
        if node.raw_property(name).ok()?.is_some() {
            return None;
        }
    }
    Some(())
}

// Only one MSI parent covering all requester IDs.
fn msi_parent(node: Node<'_>) -> Option<u32> {
    if node.raw_property("msi-map-mask").ok()?.is_some() {
        return None;
    }
    if let Some(map) = node.raw_property("msi-map").ok()? {
        let data = map.value;
        if data.len() != 16
            || cell(data, 0)? != 0
            || cell(data, 8)? != 0
            || cell(data, 12)? != 65536
        {
            return None;
        }
        cell(data, 4)
    } else {
        cell(node.raw_property("msi-parent").ok()??.value, 0)
    }
}

fn processors(root: Node<'_>) -> Option<Processors> {
    let cpus = root.children().ok()?.find("cpus").ok()??;
    let width = cell(cpus.raw_property("#address-cells").ok()??.value, 0)?;
    if cell(cpus.raw_property("#size-cells").ok()??.value, 0)? != 0 {
        return None;
    }
    let mut list = Processors::default();
    for child in cpus.children().ok()?.iter() {
        let cpu = child.ok()?;
        if cpu.name().ok()?.name != "cpu" {
            continue;
        }
        if cpu
            .raw_property("status")
            .ok()?
            .is_some_and(|status| !matches!(status.value, b"okay\0" | b"ok\0" | b"disabled\0"))
        {
            continue;
        }
        // With PSCI, "disabled" means an offline CPU that can be started.
        if cpu.raw_property("enable-method").ok()??.value != b"psci\0" {
            return None;
        }
        let reg = cpu.raw_property("reg").ok()??.value;
        list.add(match width {
            1 => u64::from(u32::from_be_bytes(reg.try_into().ok()?)),
            2 => u64::from_be_bytes(reg.try_into().ok()?),
            _ => return None,
        })?;
    }
    Some(list)
}
