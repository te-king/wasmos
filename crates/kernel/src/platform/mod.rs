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

    use driver_uart16550::{COM1, COM2};

    /// A direct ISA pin on the single PC IOAPIC verified in the MADT.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct UartRoute(u8);

    impl UartRoute {
        pub(crate) const IOAPIC: u32 = 0xfec0_0000;

        pub(crate) fn pin(self) -> u8 {
            self.0
        }
    }

    pub(crate) struct Pc {
        pub uart16550: u16,
        pub uart_irq: Option<UartRoute>,
    }

    impl Pc {
        pub(super) const DEFAULT: Self = Self {
            uart16550: COM1,
            uart_irq: None,
        };

        pub(super) fn from_acpi(tables: &Acpi<'_>) -> Option<Self> {
            // Only standard PC serial ports, never arbitrary firmware I/O.
            let (SpcrInterfaceType::Full16550, 1, port) = tables.console()? else {
                return None;
            };
            let uart16550 = u16::try_from(port).ok()?;
            let pin = isa_pin(uart16550)?;
            Some(Self {
                uart16550,
                uart_irq: tables.madt.and_then(|m| route(m, pin)),
            })
        }

        pub(super) fn fallback(madt: Option<&[u8]>) -> Self {
            Self {
                uart_irq: madt.and_then(|m| route(m, isa_pin(Self::DEFAULT.uart16550)?)),
                ..Self::DEFAULT
            }
        }
    }

    fn isa_pin(port: u16) -> Option<u8> {
        match port {
            COM1 => Some(4),
            COM2 => Some(3),
            _ => None,
        }
    }

    /// QEMU PC and q35 wire COM1/2 directly to ISA IRQ 4/3. Refuse
    /// overrides and unfamiliar controllers instead of guessing a route.
    fn route(madt: &[u8], pin: u8) -> Option<UartRoute> {
        use super::acpi::{walk_madt, word};
        use ::acpi::sdt::madt::{InterruptSourceOverrideEntry, IoApicEntry};
        use core::mem::offset_of;
        let mut found = false;
        walk_madt(madt, |entry| {
            match entry[0] {
                1 => {
                    if found
                        || entry.len() != size_of::<IoApicEntry>()
                        || word(entry, offset_of!(IoApicEntry, io_apic_address))?
                            != UartRoute::IOAPIC
                        || word(entry, offset_of!(IoApicEntry, global_system_interrupt_base))? != 0
                    {
                        return None;
                    }
                    found = true;
                }
                2 if entry.len() != size_of::<InterruptSourceOverrideEntry>()
                    || entry[3] == pin
                    || word(entry, 4)? == u32::from(pin) =>
                {
                    return None;
                }
                _ => {}
            }
            Some(())
        })?;
        found.then_some(UartRoute(pin))
    }

    #[test]
    fn pc_route_requires_a_known_controller_and_an_unshared_isa_pin() {
        let route = |madt: &[u8], port| route(madt, isa_pin(port)?).map(UartRoute::pin);
        let mut madt = [0u8; 66];
        madt[44..56].copy_from_slice(&[1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(route(&madt[..56], 0x3f8), Some(4));
        assert_eq!(route(&madt[..56], 0x2f8), Some(3));
        assert_eq!(route(&madt[..56], 0xcf8), None);
        assert_eq!(Pc::fallback(Some(&madt[..56])).uart_irq.unwrap().pin(), 4);
        madt[50] ^= 1;
        assert_eq!(route(&madt[..56], COM1), None);
        madt[50] ^= 1;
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
pub(crate) use pc::{Pc as Hardware, UartRoute};
#[cfg(target_arch = "aarch64")]
pub(crate) use virt::{AFFINITY, MsiFrame, UartRoute, Virt as Hardware};
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) use virt::{ReadOnlyReason, SPIS};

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
            hardware: Hardware::fallback(acpi.madt),
            source: "board",
            tables,
            ecam: acpi.ecam,
        }
    })
}

#[cfg(test)]
mod tests;
