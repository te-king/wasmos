//! Board descriptions contain data only. Architecture code takes ownership
//! of the devices after firmware exit. Each target supports one board layout.

use crate::boot::BootServices;

mod firmware;
use firmware::Tables;

#[cfg(target_arch = "x86_64")]
mod pc {
    pub(crate) struct Pc {
        pub uart16550: u16,
    }

    // Both i440FX and Q35 expose COM1.
    impl Pc {
        pub(super) const DEFAULT: Self = Self {
            uart16550: driver_uart16550::COM1,
        };
    }

    #[test]
    fn pc_uses_the_first_serial_port() {
        assert_eq!(Pc::DEFAULT.uart16550, 0x3f8);
    }
}

#[cfg(any(target_arch = "aarch64", test))]
mod virt;

#[cfg(target_arch = "x86_64")]
pub(crate) use pc::Pc as Hardware;
#[cfg(target_arch = "aarch64")]
pub(crate) use virt::Virt as Hardware;

pub(crate) struct Platform {
    pub hardware: &'static Hardware,
    pub tables: Tables,
}

/// UEFI advertises which descriptions are available. Until we parse
/// them, only the supported board layout supplies device addresses.
pub(crate) fn discover(_firmware: &BootServices) -> Platform {
    Platform {
        hardware: &Hardware::DEFAULT,
        tables: uefi::system::with_config_table(Tables::scan),
    }
}
