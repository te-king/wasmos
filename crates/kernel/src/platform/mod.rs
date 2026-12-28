//! Discovery copies device descriptions out of firmware. Only architecture
//! code takes ownership of devices, after boot services have stopped.

use crate::boot::BootServices;
use driver_pci_config::Ecam;
use uefi::{boot::MemoryType, mem::memory_map::MemoryMap};

mod acpi;
mod firmware;
use firmware::Tables;

#[cfg(target_arch = "x86_64")]
mod pc {
    use super::acpi::Acpi;
    use ::acpi::sdt::spcr::SpcrInterfaceType;

    pub(crate) struct Pc {
        pub uart16550: u16,
        pub uart_irq: Option<u32>,
    }

    impl Pc {
        pub(super) const DEFAULT: Self = Self {
            uart16550: driver_uart16550::COM1,
            uart_irq: None,
        };

        pub(super) fn from_acpi(tables: &Acpi<'_>) -> Option<Self> {
            // Only standard PC serial ports, never arbitrary firmware I/O.
            match tables.console()? {
                (SpcrInterfaceType::Full16550, 1, port @ (0x3f8 | 0x2f8)) => Some(Self {
                    uart16550: port as u16,
                    uart_irq: tables.madt.and_then(|m| route(m, port as u16)),
                }),
                _ => None,
            }
        }
    }

    /// QEMU PC and q35 wire COM1/2 directly to ISA IRQ 4/3. Refuse
    /// overrides and unfamiliar controllers instead of guessing a route.
    pub(super) fn route(madt: &[u8], port: u16) -> Option<u32> {
        use super::acpi::word;
        use ::acpi::sdt::madt::{InterruptSourceOverrideEntry, IoApicEntry, Madt};
        use core::mem::offset_of;
        let pin = match port {
            0x3f8 => 4,
            0x2f8 => 3,
            _ => return None,
        };
        let mut entries = madt.get(size_of::<Madt>()..)?;
        let mut found = false;
        while !entries.is_empty() {
            let len = *entries.get(1)? as usize;
            if len < 2 {
                return None;
            }
            let (entry, rest) = entries.split_at_checked(len)?;
            entries = rest;
            match entry[0] {
                1 => {
                    if found
                        || len != size_of::<IoApicEntry>()
                        || word(entry, offset_of!(IoApicEntry, io_apic_address))? != 0xfec0_0000
                        || word(entry, offset_of!(IoApicEntry, global_system_interrupt_base))? != 0
                    {
                        return None;
                    }
                    found = true;
                }
                2 if len != size_of::<InterruptSourceOverrideEntry>()
                    || entry[3] == pin
                    || word(entry, 4)? == u32::from(pin) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        found.then_some(pin.into())
    }

    #[test]
    fn pc_route_requires_a_known_controller_and_an_unshared_isa_pin() {
        let mut madt = [0u8; 66];
        madt[44..56].copy_from_slice(&[1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(route(&madt[..56], 0x3f8), Some(4));
        assert_eq!(route(&madt[..56], 0x2f8), Some(3));
        assert_eq!(route(&madt[..55], 0x3f8), None);
        assert_eq!(route(&madt, 0x3f8), None);
        madt[56..].copy_from_slice(&[2, 10, 0, 4, 8, 0, 0, 0, 0, 0]);
        assert_eq!(route(&madt, 0x3f8), None);
        madt[59] = 1;
        madt[60] = 4;
        assert_eq!(route(&madt, 0x3f8), None);
    }
    #[test]
    fn pc_uses_the_first_serial_port() {
        assert_eq!(Pc::DEFAULT.uart16550, 0x3f8);
    }
}

#[cfg(any(target_arch = "aarch64", test))]
mod dtb;
#[cfg(any(target_arch = "aarch64", test))]
mod virt;

#[cfg(target_arch = "x86_64")]
pub(crate) use pc::Pc as Hardware;
#[cfg(target_arch = "aarch64")]
pub(crate) use virt::{AFFINITY, MsiFrame, Virt as Hardware};

pub(crate) struct Platform {
    pub hardware: Hardware,
    pub source: &'static str,
    pub tables: Tables,
    pub ecam: Option<Ecam>,
}

pub(crate) fn discover(_firmware: &BootServices) -> Platform {
    // Drop this temporary UEFI allocation before taking the final exit map.
    let map = uefi::boot::memory_map(MemoryType::LOADER_DATA).ok();
    uefi::system::with_config_table(|entries| {
        let tables = Tables::scan(entries);
        let read = |base, len| {
            map.as_ref()?
                .entries()
                .any(|d| firmware::contains(d, base, len))
                .then(|| {
                    // SAFETY: Trusted UEFI publishes immutable, initialized tables
                    // in identity-mapped RAM. Each requested range fits within a
                    // firmware data descriptor and is borrowed only during discovery.
                    unsafe { core::slice::from_raw_parts(base as *const u8, len) }
                })
        };
        let acpi = firmware::rsdps(entries)
            .find_map(|base| acpi::Acpi::parse(base, read))
            .unwrap_or_default();
        if let Some(hardware) = Hardware::from_acpi(&acpi) {
            return Platform {
                hardware,
                source: "ACPI",
                tables,
                ecam: acpi.ecam,
            };
        }
        #[cfg(target_arch = "aarch64")]
        if let Some((hardware, ecam)) =
            firmware::dtb(entries).and_then(|base| dtb::parse(base, read))
        {
            return Platform {
                hardware,
                source: "DTB",
                tables,
                ecam,
            };
        }
        Platform {
            #[cfg(target_arch = "aarch64")]
            hardware: Hardware::DEFAULT,
            #[cfg(target_arch = "x86_64")]
            hardware: Hardware {
                uart_irq: acpi
                    .madt
                    .and_then(|m| pc::route(m, Hardware::DEFAULT.uart16550)),
                ..Hardware::DEFAULT
            },
            source: "board",
            tables,
            ecam: acpi.ecam,
        }
    })
}

#[cfg(test)]
mod tests;
