//! Read firmware tables without an AML interpreter or an infallible
//! physical-memory mapper. Use Rust OSDev's packed layouts for offsets:
//! older firmware often supplies only a prefix of today's structure.

use super::Ecam;
use acpi::{
    rsdp::Rsdp,
    sdt::{
        SdtHeader, Signature,
        mcfg::{Mcfg, McfgEntry},
        spcr::{Spcr, SpcrInterfaceType},
    },
};
use core::mem::{offset_of, size_of};

#[derive(Default)]
pub(super) struct Acpi<'a> {
    pub spcr: Option<&'a [u8]>,
    pub madt: Option<&'a [u8]>,
    pub gtdt: Option<&'a [u8]>,
    pub ecam: Option<Ecam>,
}

fn checksum(bytes: &[u8]) -> bool {
    bytes.iter().copied().fold(0u8, u8::wrapping_add) == 0
}

pub(super) fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

pub(super) fn address(bytes: &[u8], offset: usize) -> Option<usize> {
    Some(usize::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

impl<'a> Acpi<'a> {
    pub(super) fn parse(
        rsdp: usize,
        read: impl Fn(usize, usize) -> Option<&'a [u8]>,
    ) -> Option<Self> {
        let legacy = read(rsdp, 20)?;
        if !legacy.starts_with(b"RSD PTR ") || !checksum(legacy) {
            return None;
        }
        let (root, signature, stride) = match legacy[offset_of!(Rsdp, revision)] {
            0 => (
                word(legacy, offset_of!(Rsdp, rsdt_address))? as usize,
                Signature::RSDT,
                4,
            ),
            2.. => {
                let header = read(rsdp, size_of::<Rsdp>())?;
                let length = word(header, offset_of!(Rsdp, length))? as usize;
                if length < size_of::<Rsdp>() || !checksum(read(rsdp, length)?) {
                    return None;
                }
                (
                    address(header, offset_of!(Rsdp, xsdt_address))?,
                    Signature::XSDT,
                    8,
                )
            }
            _ => return None,
        };
        let table = |base, root: bool| {
            let header = read(base, size_of::<SdtHeader>())?;
            // Avoid mapping and checksumming unrelated tables such as AML.
            if !root && !matches!(header.get(..4)?, b"SPCR" | b"APIC" | b"GTDT" | b"MCFG") {
                return None;
            }
            let length = word(header, offset_of!(SdtHeader, length))? as usize;
            if length < size_of::<SdtHeader>() {
                return None;
            }
            let data = read(base, length)?;
            checksum(data).then_some(data)
        };
        let root = table(root, true)?;
        let pointers = root.get(size_of::<SdtHeader>()..)?;
        if !root.starts_with(signature.as_str().as_bytes())
            || !pointers.len().is_multiple_of(stride)
        {
            return None;
        }
        let mut tables = Self::default();
        for entry in pointers.chunks_exact(stride) {
            let base = if stride == 8 {
                address(entry, 0)?
            } else {
                word(entry, 0)? as usize
            };
            let Some(data) = table(base, false) else {
                continue;
            };
            match data.get(..4)? {
                b"SPCR" => tables.spcr = Some(data),
                b"APIC" => tables.madt = Some(data),
                b"GTDT" => tables.gtdt = Some(data),
                b"MCFG" => tables.ecam = ecam(data),
                _ => {}
            }
        }
        Some(tables)
    }

    pub(super) fn console(&self) -> Option<(SpcrInterfaceType, u8, usize)> {
        let data = self.spcr?;
        Some((
            (*data.get(offset_of!(Spcr, interface_type))?).into(),
            *data.get(offset_of!(Spcr, base_address.address_space))?,
            address(data, offset_of!(Spcr, base_address.address))?,
        ))
    }
}

// The current platform supports one host bridge in segment zero.
fn ecam(data: &[u8]) -> Option<Ecam> {
    let entry = data.get(size_of::<Mcfg>()..)?;
    if entry.len() != size_of::<McfgEntry>() || entry[8..10] != [0, 0] {
        return None;
    }
    Ecam::new(
        address(entry, 0)?,
        entry[offset_of!(McfgEntry, bus_number_start)],
        entry[offset_of!(McfgEntry, bus_number_end)],
    )
}
