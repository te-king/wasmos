//! Inspect the configuration directory while boot services are live.
//! No firmware pointers or borrows survive the scan.

use core::fmt;
use uefi::{
    Guid,
    boot::{MemoryDescriptor, MemoryType, PAGE_SIZE},
    guid,
    table::cfg::ConfigTableEntry as Entry,
};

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

fn find(entries: &[Entry], guid: Guid) -> Option<usize> {
    entries
        .iter()
        .find(|e| e.guid == guid && !e.address.is_null())
        .map(|e| e.address.addr())
}

#[cfg(target_arch = "aarch64")]
pub(super) fn dtb(entries: &[Entry]) -> Option<usize> {
    find(entries, DTB)
}

/// Limit individual reads to 16 MiB, including malformed length fields.
/// Firmware data must fit in a single descriptor, even across page boundaries.
pub(super) fn contains(d: &MemoryDescriptor, base: usize, len: usize) -> bool {
    if !matches!(
        d.ty,
        MemoryType::ACPI_RECLAIM
            | MemoryType::ACPI_NON_VOLATILE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::RUNTIME_SERVICES_DATA
            | MemoryType::LOADER_DATA
    ) || base == 0
        || len == 0
        || len > 16 * 1024 * 1024
        || base < d.phys_start as usize
    {
        return false;
    }
    let end = d
        .page_count
        .checked_mul(PAGE_SIZE as u64)
        .and_then(|size| d.phys_start.checked_add(size));
    matches!((base.checked_add(len), end), (Some(limit), Some(end)) if limit <= end as usize)
}

// A broken extended root should not mask a valid legacy one.
pub(super) fn rsdps(entries: &[Entry]) -> impl Iterator<Item = usize> {
    [Entry::ACPI2_GUID, Entry::ACPI_GUID]
        .into_iter()
        .filter_map(|guid| find(entries, guid))
}

impl Tables {
    pub(super) fn scan(entries: &[Entry]) -> Self {
        let present = |guid| find(entries, guid).is_some();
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
