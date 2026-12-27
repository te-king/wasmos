//! Discovery copies device descriptions out of firmware. Only architecture
//! code takes ownership of devices, after boot services have stopped.

use crate::boot::BootServices;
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
    }

    impl Pc {
        pub(super) const DEFAULT: Self = Self {
            uart16550: driver_uart16550::COM1,
        };

        pub(super) fn from_acpi(tables: &Acpi<'_>) -> Option<Self> {
            // Only standard PC serial ports, never arbitrary firmware I/O.
            match tables.console()? {
                (SpcrInterfaceType::Full16550, 1, port @ (0x3f8 | 0x2f8)) => Some(Self {
                    uart16550: port as u16,
                }),
                _ => None,
            }
        }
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
pub(crate) use virt::Virt as Hardware;

/// Segment zero, with one MiB of configuration space per bus. Describing
/// the window does not establish a mapping or authorize access to it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Ecam {
    pub base: usize,
    pub first: u8,
    pub last: u8,
}

impl Ecam {
    fn new(base: usize, first: u8, last: u8) -> Option<Self> {
        if base == 0 || !base.is_multiple_of(1 << 20) || first > last {
            return None;
        }
        base.checked_add((usize::from(last) + 1) << 20)?;
        Some(Self { base, first, last })
    }
}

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
            hardware: Hardware::DEFAULT,
            source: "board",
            tables,
            ecam: acpi.ecam,
        }
    })
}

#[cfg(test)]
mod tests;
