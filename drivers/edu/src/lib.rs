//! QEMU EDU PCI card. Exercise the identification and liveness registers
//! without enabling interrupts or bus mastering.
//! <https://www.qemu.org/docs/master/specs/edu.html>
#![no_std]

use kernel_devices::{
    Timer,
    pci::{self, Found, Function, driver::Driver},
};
use safe_mmio::{
    UniqueMmioPointer, field,
    fields::{ReadPure, ReadPureWrite},
};

const ID: (u16, u16) = (0x1234, 0x11e8);

#[repr(C)]
struct Registers {
    identification: ReadPure<u32>,
    liveness: ReadPureWrite<u32>,
}

// SAFETY: All bit patterns are valid for the two 32-bit registers.
unsafe impl pci::Registers for Registers {}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not an EDU device")]
    WrongDevice,
    #[error(transparent)]
    Pci(#[from] pci::Error),
    #[error("invalid identification register {0:#010x}")]
    Identification(u32),
    #[error("liveness check failed")]
    Liveness,
}

pub struct Edu {
    regs: UniqueMmioPointer<'static, Registers>,
    version: (u8, u8),
}

impl kernel_devices::pci::driver::PciDriver for Edu {
    fn supports(found: &Found) -> bool {
        found.id() == ID
    }
}

impl Driver for Edu {
    const NAME: &'static str = "edu";
    type Error = Error;

    type Resources = Function;
    type Interface = ();

    fn interface(&self) -> Self::Interface {}

    async fn start(mut function: Function, _: &impl Timer) -> Result<Self, Error> {
        if function.id() != ID {
            return Err(Error::WrongDevice);
        }
        // SAFETY: On EDU the first eight bytes of BAR 0 contain only the
        // identification and liveness registers. Neither controls DMA or IRQs.
        let mut regs = unsafe { function.registers::<Registers>(0, 0)? };
        let id = field!(regs, identification).read();
        if id as u16 != 0xed {
            return Err(Error::Identification(id));
        }
        Ok(Self {
            regs,
            version: ((id >> 24) as u8, (id >> 16) as u8),
        })
    }
}

impl Edu {
    pub fn version(&self) -> (u8, u8) {
        self.version
    }

    /// Check that the liveness register inverts every bit written to it.
    pub fn check_liveness(&mut self) -> Result<(), Error> {
        let mut live = field!(self.regs, liveness);
        for value in [0x55aa_33cc, 0xaa55_cc33] {
            live.write(value);
            if live.read() != !value {
                return Err(Error::Liveness);
            }
        }
        Ok(())
    }
}
