use super::{
    Ecam,
    acpi::Acpi,
    dtb, firmware,
    virt::{ReadOnlyReason, UartRoute, Virt},
};
use alloc::vec::Vec;
use uefi::boot::{MemoryDescriptor, MemoryType};
use vm_fdt::FdtWriter;

#[test]
fn firmware_reads_must_fit_one_data_descriptor() {
    let mut d = MemoryDescriptor {
        ty: MemoryType::ACPI_RECLAIM,
        phys_start: 0x1000,
        page_count: 1,
        ..Default::default()
    };
    assert!(firmware::contains(&d, 0x1ff0, 16));
    for (base, len) in [
        (0, 1),
        (0xfff, 2),
        (0x1ff0, 17),
        (usize::MAX, 8),
        (0x1000, 0),
    ] {
        assert!(!firmware::contains(&d, base, len));
    }
    for ty in [
        MemoryType::CONVENTIONAL,
        MemoryType::MMIO,
        MemoryType::RESERVED,
    ] {
        d.ty = ty;
        assert!(!firmware::contains(&d, 0x1000, 1));
    }
}

fn fix_sum(bytes: &mut [u8], offset: usize) {
    bytes[offset] = 0;
    bytes[offset] = bytes.iter().fold(0u8, |sum, byte| sum.wrapping_sub(*byte));
}

// Small physical memory image. Use wire offsets independent of the parser.
fn image() -> [u8; 1024] {
    let mut data = [0u8; 1024];
    data[..8].copy_from_slice(b"RSD PTR ");
    data[15] = 2;
    data[20] = 36;
    data[24..32].copy_from_slice(&64u64.to_le_bytes());
    fix_sum(&mut data[..20], 8);
    fix_sum(&mut data[..36], 32);

    let mut table = |base: usize, len: usize, sig: &[u8; 4], fill: fn(&mut [u8])| {
        let t = &mut data[base..base + len];
        t[..4].copy_from_slice(sig);
        t[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        fill(t);
        fix_sum(t, 9);
    };
    table(64, 68, b"XSDT", |t| {
        for (ptr, addr) in t[36..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([160u64, 256, 448, 576])
        {
            ptr.copy_from_slice(&addr.to_le_bytes());
        }
    });
    table(160, 80, b"SPCR", |t| {
        t[36] = 3;
        t[52] = 8;
        t[54..58].copy_from_slice(&33u32.to_le_bytes());
        t[44..52].copy_from_slice(&0x0901_0000u64.to_le_bytes());
    });
    table(256, 172, b"APIC", |t| {
        let cpu = &mut t[44..124];
        cpu[..2].copy_from_slice(&[11, 80]);
        cpu[12] = 1;
        cpu[32..40].copy_from_slice(&0x0803_0000u64.to_le_bytes());
        let dist = &mut t[124..];
        dist[..2].copy_from_slice(&[12, 24]);
        dist[8..16].copy_from_slice(&0x0802_0000u64.to_le_bytes());
        dist[20] = 2;
        let frame = &mut t[148..];
        frame[..2].copy_from_slice(&[13, 24]);
        frame[8..16].copy_from_slice(&0x0804_0000u64.to_le_bytes());
        frame[16] = 1; // Override MSI_TYPER.
        frame[20] = 16;
        frame[22] = 96;
    });
    table(448, 96, b"GTDT", |t| t[64] = 26);
    table(576, 60, b"MCFG", |t| {
        t[44..52].copy_from_slice(&0x40_1000_0000u64.to_le_bytes());
        t[55] = 255;
    });
    data
}

fn acpi(bytes: &[u8]) -> Option<Acpi<'_>> {
    Acpi::parse(0, |base, len| bytes.get(base..)?.get(..len))
}

fn tree() -> Vec<u8> {
    tree_with_msi(0x123, true)
}

fn tree_with_msi(parent: u32, coherent: bool) -> Vec<u8> {
    tree_with_irq(parent, coherent, &[0, 1, 4])
}

fn tree_with_irq(parent: u32, coherent: bool, irq: &[u32]) -> Vec<u8> {
    let mut f = FdtWriter::new().unwrap();
    let root = f.begin_node("").unwrap();
    f.property_u32("interrupt-parent", 7).unwrap();
    f.property_u32("#address-cells", 2).unwrap();
    f.property_u32("#size-cells", 2).unwrap();
    for (name, compatible, regs) in [
        ("serial@9010000", "arm,pl011", &[0x0901_0000, 4096][..]),
        (
            "intc@8020000",
            "arm,gic-400",
            &[0x0802_0000, 4096, 0x0803_0000, 8192],
        ),
        (
            "pci@4010000000",
            "pci-host-ecam-generic",
            &[0x40_1000_0000, 1 << 28],
        ),
    ] {
        let n = f.begin_node(name).unwrap();
        f.property_string("compatible", compatible).unwrap();
        f.property_array_u64("reg", regs).unwrap();
        if name.starts_with("pci") {
            f.property_array_u32("bus-range", &[0, 255]).unwrap();
            f.property_array_u32("msi-map", &[0, parent, 0, 65536])
                .unwrap();
            if coherent {
                f.property_null("dma-coherent").unwrap();
            }
        }
        if name.starts_with("serial") {
            f.property_array_u32("interrupts", irq).unwrap();
        }
        if name.starts_with("intc") {
            f.property_u32("phandle", 7).unwrap();
            f.property_u32("#address-cells", 2).unwrap();
            f.property_u32("#size-cells", 2).unwrap();
            f.property_null("ranges").unwrap();
            let frame = f.begin_node("v2m@8040000").unwrap();
            f.property_string("compatible", "arm,gic-v2m-frame")
                .unwrap();
            f.property_null("msi-controller").unwrap();
            f.property_u32("phandle", 0x123).unwrap();
            f.property_array_u64("reg", &[0x0804_0000, 4096]).unwrap();
            f.end_node(frame).unwrap();
        }
        f.end_node(n).unwrap();
    }
    let psci = f.begin_node("psci").unwrap();
    f.property_string("compatible", "arm,psci-0.2").unwrap();
    f.property_string("method", "hvc").unwrap();
    f.end_node(psci).unwrap();
    let cpus = f.begin_node("cpus").unwrap();
    f.property_u32("#address-cells", 2).unwrap();
    f.property_u32("#size-cells", 0).unwrap();
    for (name, id, status) in [
        ("cpu@101", 0x101, "disabled"),
        ("cpu@102", 0x102, "fail"),
        ("cpu@0", 0, "okay"),
    ] {
        let cpu = f.begin_node(name).unwrap();
        f.property_string("device_type", "cpu").unwrap();
        f.property_string("enable-method", "psci").unwrap();
        f.property_string("status", status).unwrap();
        f.property_u64("reg", id).unwrap();
        f.end_node(cpu).unwrap();
    }
    f.end_node(cpus).unwrap();
    let timer = f.begin_node("timer").unwrap();
    f.property_string("compatible", "arm,armv8-timer").unwrap();
    f.property_array_u32("interrupts", &[1, 13, 4, 1, 14, 4, 1, 10, 4])
        .unwrap();
    f.end_node(timer).unwrap();
    f.end_node(root).unwrap();
    f.finish().unwrap()
}

fn dtb(data: &[u8]) -> Option<(Virt, Option<Ecam>)> {
    dtb::parse(0, |base, len| data.get(base..)?.get(..len))
}

#[test]
fn both_formats_supply_nondefault_devices_and_high_ecam() {
    let bytes = image();
    let tables = acpi(&bytes).unwrap();
    let (board, window) = dtb(&tree()).unwrap();
    let acpi_board = Virt::from_acpi(&tables).unwrap();
    assert_eq!(acpi_board.pci_route.unwrap().spi_override, Some((96, 16)));
    assert_eq!(board.pci_route.unwrap().spi_override, None);
    for hw in [acpi_board, board] {
        assert_eq!(
            hw.pci_route.unwrap().registers.base().addr().get(),
            0x0804_0000
        );
        assert_eq!(hw.uart_irq, UartRoute::new(33));
        assert_eq!(hw.pl011.base().addr().get(), 0x0901_0000);
        assert_eq!(hw.gic_distributor.base().addr().get(), 0x0802_0000);
        assert_eq!(hw.gic_cpu_interface.base().addr().get(), 0x0803_0000);
        assert_eq!(hw.virtual_timer_ppi, 10);
    }
    assert_eq!(window, Ecam::new(0x40_1000_0000, 0, 255));
    assert_eq!(tables.ecam, window);
}

#[test]
fn invalid_checksums_and_short_reads_never_supply_devices() {
    for offset in [8, 32, 64 + 9, 160 + 9, 256 + 9, 448 + 9] {
        let mut bytes = image();
        bytes[offset] ^= 1;
        assert!(acpi(&bytes).as_ref().and_then(Virt::from_acpi).is_none());
    }
    assert!(acpi(&image()[..35]).is_none());
    assert!(acpi(&image()[..132]).is_some());
    assert!(acpi(&image()[..131]).is_none());
    assert!(acpi(&image()[..635]).unwrap().ecam.is_none());
}

#[test]
fn invalid_madt_entries_and_non_ppi_timers_are_rejected() {
    for (offset, value) in [(45, 0), (45, 1), (45, 255), (56, 0), (144, 3)] {
        let mut bytes = image();
        bytes[256 + offset] = value;
        fix_sum(&mut bytes[256..428], 9);
        assert!(Virt::from_acpi(&acpi(&bytes).unwrap()).is_none());
    }
    for irq in [15, 32] {
        let mut bytes = image();
        bytes[448 + 64] = irq;
        fix_sum(&mut bytes[448..544], 9);
        assert!(Virt::from_acpi(&acpi(&bytes).unwrap()).is_none());
    }
}

#[test]
fn malformed_tree_offsets_and_truncation_fail_cleanly() {
    let mut blob = tree();
    assert!(dtb(&blob[..blob.len() - 1]).is_none());
    let structure = u32::from_be_bytes(blob[8..12].try_into().unwrap()) as usize;
    // BEGIN_NODE and empty root name precede the first property header.
    blob[structure + 16..structure + 20].fill(0xff);
    assert!(dtb(&blob).is_none());
    blob[12..16].fill(0xff);
    assert!(dtb(&blob).is_none());
}

#[test]
fn invalid_or_aliasing_register_banks_are_rejected() {
    for uart in [0x0800_0000, 0x0801_1000, 0x0900_0001, 0x4000_0000] {
        assert!(Virt::new(uart, 0x0800_0000, 0x0801_0000, 11).is_none());
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn legacy_rsdt_redirects_only_to_a_standard_pc_serial_port() {
    use super::pc::Pc;
    let mut bytes = image();
    bytes[15] = 0;
    bytes[16..20].copy_from_slice(&64u32.to_le_bytes());
    fix_sum(&mut bytes[..20], 8);
    bytes[64..68].copy_from_slice(b"RSDT");
    bytes[68] = 40;
    fix_sum(&mut bytes[64..104], 9);
    for (space, port, expected) in [
        (1, 0x2f8u64, Some(0x2f8)),
        (0, 0x3f8, None),
        (1, 0xcf8, None),
        (1, 0x1_03f8, None),
    ] {
        bytes[160 + 36] = 0;
        bytes[160 + 40] = space;
        bytes[160 + 44..160 + 52].copy_from_slice(&port.to_le_bytes());
        fix_sum(&mut bytes[160..240], 9);
        let pc = Pc::from_acpi(&acpi(&bytes).unwrap());
        assert_eq!(pc.map(|pc| pc.uart16550), expected);
    }
}

#[test]
fn broken_optional_mcfg_does_not_discard_working_devices() {
    let mut bytes = image();
    bytes[576 + 52] = 1;
    fix_sum(&mut bytes[576..636], 9);
    let tables = acpi(&bytes).unwrap();
    assert!(tables.ecam.is_none());
    assert!(Virt::from_acpi(&tables).is_some());
}

#[test]
fn unsupported_msi_routing_preserves_read_only_enumeration() {
    for (blob, reason) in [
        (tree_with_msi(42, true), ReadOnlyReason::Routing),
        (tree_with_msi(0x123, false), ReadOnlyReason::Dma),
    ] {
        let (board, window) = dtb(&blob).unwrap();
        assert_eq!(board.pci_route.err(), Some(reason));
        assert!(window.is_some());
    }
    for base in [
        0x0802_0000u64,
        0x0803_1000,
        0x0901_0000,
        0x0804_0001,
        0x4000_0000,
    ] {
        let mut bytes = image();
        bytes[412..420].copy_from_slice(&base.to_le_bytes());
        fix_sum(&mut bytes[256..428], 9);
        let tables = acpi(&bytes).unwrap();
        assert_eq!(
            Virt::from_acpi(&tables).unwrap().pci_route.err(),
            Some(ReadOnlyReason::Routing)
        );
        assert!(tables.ecam.is_some());
    }
}

#[test]
fn acpi_io_remapping_disables_direct_dma() {
    let mut bytes = image();
    bytes[64 + 4] = 76;
    bytes[132..140].copy_from_slice(&700u64.to_le_bytes());
    bytes[700..704].copy_from_slice(b"IORT");
    fix_sum(&mut bytes[64..140], 9);
    let tables = acpi(&bytes).unwrap();
    assert!(tables.ecam.is_some());
    assert_eq!(
        Virt::from_acpi(&tables).unwrap().pci_route.err(),
        Some(ReadOnlyReason::Dma)
    );

    // IORT with a coherent root complex and an interrupt translation
    // group is normal even without an SMMU.
    let table = &mut bytes[700..828];
    table[4] = 128;
    table[36] = 2;
    table[40] = 48;
    table[49] = 24;
    table[72] = 2;
    table[73] = 56;
    table[88] = 1;
    for (node, coherent, supported) in [(0, 1, true), (4, 1, false), (0, 0, false)] {
        bytes[748] = node;
        bytes[788] = coherent;
        fix_sum(&mut bytes[700..828], 9);
        let tables = acpi(&bytes).unwrap();
        assert_eq!(
            Virt::from_acpi(&tables).unwrap().pci_route.err(),
            (!supported).then_some(ReadOnlyReason::Dma)
        );
    }
}

#[test]
fn device_tree_starts_only_usable_cpus_with_psci_hvc() {
    let mut blob = tree();
    let (board, _) = dtb(&blob).unwrap();
    assert_eq!(board.processors.secondaries(0), [0x101]);
    let method = blob.windows(4).position(|w| w == b"hvc\0").unwrap();
    blob[method..method + 3].copy_from_slice(b"smc");
    assert!(dtb(&blob).unwrap().0.processors.secondaries(0).is_empty());
}

#[test]
fn madt_needs_a_valid_psci_conduit_and_enabled_cpus() {
    let mut data = [0; 1280];
    data[..1024].copy_from_slice(&image());
    // Add the FADT to XSDT and move the MADT to fit a second GICC.
    data[68] = 76;
    data[108..116].copy_from_slice(&768u64.to_le_bytes());
    data[132..140].copy_from_slice(&1024u64.to_le_bytes());
    fix_sum(&mut data[64..140], 9);
    data[1024..1028].copy_from_slice(b"FACP");
    data[1028] = 132;
    data.copy_within(256..428, 768);
    data.copy_within(300..380, 940);
    data[772] = 252;
    data[1008..1016].copy_from_slice(&0x100u64.to_le_bytes());
    for (flags, enabled, expect_ap) in [(3, 1, true), (1, 1, false), (2, 1, false), (3, 0, false)] {
        data[1024 + 129] = flags;
        fix_sum(&mut data[1024..1156], 9);
        data[952] = enabled;
        fix_sum(&mut data[768..1020], 9);
        let board = Virt::from_acpi(&acpi(&data).unwrap()).unwrap();
        assert_eq!(board.processors.secondaries(0) == [0x100], expect_ap);
    }
}

#[test]
fn secondary_affinities_are_unique_bounded_and_exclude_the_boot_cpu() {
    let mut list = super::virt::Processors::default();
    list.add(7).unwrap();
    list.add(0x1_0000_0000).unwrap();
    assert!(list.secondaries(0).is_empty());
    assert!(list.add(7).is_none());
    assert!(list.add(1 << 24).is_none());
    assert!(list.add(1 << 40).is_none());
    for id in 0..6 {
        list.add(id).unwrap();
    }
    assert!(list.add(6).is_none());
    assert_eq!(list.secondaries(2), [7, 0x1_0000_0000, 0, 1, 3, 4, 5]);
}

#[test]
fn arm_uart_checks_absolute_ids_before_programming_the_relative_spi() {
    assert!(UartRoute::new(31).is_none());
    assert!(UartRoute::new(1020).is_none());
    let route = UartRoute::new(33).unwrap();
    assert_eq!(route.spi(33, |_| false), None);
    assert_eq!(route.spi(34, |id| (32..48).contains(&id)), None);
    assert_eq!(route.spi(34, |_| false), Some(1));
    assert_eq!(UartRoute::new(32).unwrap().spi(64, |_| false), Some(0));
}

#[test]
fn missing_or_invalid_serial_irq_keeps_the_emergency_uart() {
    for (kind, irq) in [(0, 33u32), (8, 27), (8, 1020)] {
        let mut bytes = image();
        bytes[160 + 52] = kind;
        bytes[160 + 54..160 + 58].copy_from_slice(&irq.to_le_bytes());
        fix_sum(&mut bytes[160..240], 9);
        let board = Virt::from_acpi(&acpi(&bytes).unwrap()).unwrap();
        assert!(board.uart_irq.is_none());
        assert_eq!(board.pl011.base().addr().get(), 0x0901_0000);
    }

    for irq in [[0, 1, 1], [1, 1, 4], [0, 988, 4], [0, u32::MAX, 4]] {
        let bytes = tree_with_irq(0x123, true, &irq);
        assert!(dtb(&bytes).unwrap().0.uart_irq.is_none());
    }
}

#[test]
fn madt_rejects_malformed_tails_after_valid_controllers() {
    let bytes = image();
    let mut tables = acpi(&bytes).unwrap();
    let madt = tables.madt.unwrap();
    // CPU and distributor are already present. The MSI frame is optional.
    tables.madt = Some(&madt[..148]);
    assert_eq!(
        Virt::from_acpi(&tables).unwrap().pci_route.err(),
        Some(ReadOnlyReason::NoFrame)
    );
    for end in 149..madt.len() {
        tables.madt = Some(&madt[..end]);
        assert!(Virt::from_acpi(&tables).is_none());
    }
}

#[test]
fn madt_checks_lengths_even_for_unknown_entries() {
    use super::acpi::walk_madt;
    let mut madt = [0; 48];
    madt[44..].copy_from_slice(&[255, 2, 254, 2]);
    let mut types = Vec::new();
    walk_madt(&madt, |entry| {
        types.push(entry[0]);
        Some(())
    })
    .unwrap();
    assert_eq!(types, [255, 254]);
    assert!(walk_madt(&madt[..43], |_| Some(())).is_none());
    for len in [0, 1, 3, 255] {
        madt[47] = len;
        assert!(walk_madt(&madt, |_| Some(())).is_none());
    }
}
