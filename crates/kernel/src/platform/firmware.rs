//! Inspect the configuration directory while boot services are live.
//! No firmware pointers or borrows survive the scan.

use core::fmt;
use uefi::{Guid, guid, table::cfg::ConfigTableEntry as Entry};

// EFI_DTB_TABLE_GUID, UEFI configuration table for a flattened device tree.
const DTB: Guid = guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0");

#[derive(Debug, PartialEq, Eq)]
enum Acpi {
    V1,
    V2,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Tables {
    acpi: Option<Acpi>,
    device_tree: bool,
}

impl Tables {
    pub(super) fn scan(entries: &[Entry]) -> Self {
        let present = |guid| {
            entries
                .iter()
                .any(|e| e.guid == guid && !e.address.is_null())
        };
        let acpi = if present(Entry::ACPI2_GUID) {
            Some(Acpi::V2)
        } else if present(Entry::ACPI_GUID) {
            Some(Acpi::V1)
        } else {
            None
        };
        Self {
            acpi,
            device_tree: present(DTB),
        }
    }
}

impl fmt::Display for Tables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let acpi = match self.acpi {
            Some(Acpi::V2) => "2+",
            Some(Acpi::V1) => "1",
            None => "none",
        };
        write!(f, "acpi={acpi} dtb={}", self.device_tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ptr;

    fn entry(guid: Guid) -> Entry {
        Entry {
            guid,
            address: ptr::without_provenance(0x1000),
        }
    }

    #[test]
    fn modern_acpi_wins_in_either_order_and_keeps_the_device_tree() {
        let mut entries = [
            entry(Entry::ACPI_GUID),
            entry(DTB),
            entry(Entry::ACPI2_GUID),
        ];
        let both = Tables {
            acpi: Some(Acpi::V2),
            device_tree: true,
        };
        assert_eq!(Tables::scan(&entries), both);
        entries.reverse();
        assert_eq!(Tables::scan(&entries), both);
    }

    #[test]
    fn null_entries_do_not_hide_legacy_acpi() {
        let null = |guid| Entry {
            guid,
            address: ptr::null(),
        };
        let entries = [null(Entry::ACPI2_GUID), entry(Entry::ACPI_GUID), null(DTB)];
        assert_eq!(
            Tables::scan(&entries),
            Tables {
                acpi: Some(Acpi::V1),
                device_tree: false
            }
        );
    }

    #[test]
    fn device_tree_can_stand_alone() {
        assert_eq!(
            Tables::scan(&[entry(DTB)]),
            Tables {
                acpi: None,
                device_tree: true
            }
        );
    }

    #[test]
    fn missing_and_unrelated_tables_are_normal() {
        assert_eq!(Tables::scan(&[]), Tables::default());
        assert_eq!(
            Tables::scan(&[entry(Entry::SMBIOS_GUID)]),
            Tables::default()
        );
    }
}
