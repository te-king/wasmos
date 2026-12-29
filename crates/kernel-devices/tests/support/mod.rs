// The same simulated hardware backs the integration tests and rustdoc examples.
use std::{
    ops::{Range, RangeInclusive},
    ptr::NonNull,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use kernel_devices::{
    Dma, Platform, Timer,
    pci::{self, Address, Function, Message, PciRoot},
};
use kernel_interrupts::IrqSignal;

pub(super) const COMMAND: usize = 0x04;
pub(super) const MEMORY_SPACE: u32 = 1 << 1;
pub(super) const BUS_MASTER: u32 = 1 << 2;
pub(super) const INTERRUPT_DISABLE: u32 = 1 << 10;
pub(super) const HAS_CAPABILITIES: u32 = 1 << 20;

/// What the 64-bit BAR 0 covers. Its upper half, 0x10, would pass for a
/// 32-bit BAR.
pub(super) const MEMORY: u64 = 0x10_0000_0000;
pub(super) const MEMORY_LEN: u64 = 0x1000;

pub(super) const MESSAGE: Message = Message {
    address: 0x1_FEE0_1000,
    data: 48,
};

/// A machine with one configurable PCI function.
pub(super) struct Fake {
    root_taken: AtomicBool,
    pub(super) location: Address,
    buses: RangeInclusive<u8>,
    pub(super) config: Mutex<[u32; 64]>,
    pub(super) memory: [AtomicU32; MEMORY_LEN as usize / 4],
    pub(super) signal: &'static IrqSignal,
    pub(super) reset_pending: AtomicBool,
}

impl Fake {
    /// The function's configuration: BAR 0, and then `extra` registers, by
    /// offset.
    pub(super) fn new(extra: &[(usize, u32)]) -> &'static Self {
        Self::at(Address::default(), extra)
    }

    pub(super) fn at(location: Address, extra: &[(usize, u32)]) -> &'static Self {
        Self::on_buses(location, extra, 0..=u8::MAX)
    }

    pub(super) fn on_buses(
        location: Address,
        extra: &[(usize, u32)],
        buses: RangeInclusive<u8>,
    ) -> &'static Self {
        let mut config = [0; 64];
        config[0] = 0x1044_1AF4;
        // As the firmware may leave it: running.
        config[COMMAND / 4] = HAS_CAPABILITIES | MEMORY_SPACE | BUS_MASTER;
        config[0x10 / 4] = MEMORY as u32 | 0b1100;
        config[0x14 / 4] = (MEMORY >> 32) as u32;
        for &(offset, value) in extra {
            config[offset / 4] = value;
        }
        Box::leak(Box::new(Fake {
            root_taken: AtomicBool::new(false),
            location,
            buses,
            config: Mutex::new(config),
            memory: [const { AtomicU32::new(0) }; _],
            signal: Box::leak(Box::new(IrqSignal::new())),
            reset_pending: AtomicBool::new(false),
        }))
    }

    pub(super) fn root(&'static self) -> PciRoot {
        assert!(!self.root_taken.swap(true, Ordering::Relaxed));
        // SAFETY: One root per simulated machine, with fixed BARs and bus range.
        unsafe { PciRoot::new(self, self.buses.clone()) }
    }

    pub(super) fn claim(&'static self) -> Function {
        pci::enumerate(self.root()).next().unwrap().claim()
    }

    pub(super) fn config(&self, offset: usize) -> u32 {
        self.config.lock().unwrap()[offset / 4]
    }

    pub(super) fn word(&self, index: usize) -> u32 {
        self.memory[index].load(Ordering::Relaxed)
    }
}

// SAFETY: The one function's registers are `memory`, which is leaked. It
// uses process addresses for DMA and signals only its own interrupt.
unsafe impl Platform for Fake {
    fn config_read(&self, address: Address, offset: u8) -> u32 {
        assert!(
            self.buses.contains(&address.bus()),
            "outside the host window: {address}"
        );
        if address == self.location {
            return self.config(offset.into());
        }
        // A nonzero function needs a multifunction header at function zero.
        if self.location.function() != 0
            && address == Address::new(0, self.location.bus(), self.location.device(), 0)
        {
            return match offset {
                0 => 0x1234_8086,
                0x0c => 1 << 23,
                _ => 0,
            };
        }
        u32::MAX
    }

    unsafe fn config_write(&self, address: Address, offset: u8, value: u32) {
        assert_eq!(address, self.location);
        let mut config = self.config.lock().unwrap();
        let index = usize::from(offset / 4);
        if offset == 0x04 {
            assert_eq!(value >> 16, 0, "write-one-to-clear status bits");
        }
        let is_bar = (0x10..0x28).contains(&offset);
        assert!(
            !is_bar || config[COMMAND / 4] & MEMORY_SPACE == 0,
            "a BAR changed while the function was in memory"
        );
        if offset == 0x88 && value & (1 << 31) != 0 {
            assert_eq!(config[0x98 / 4] & (1 << 16), 0, "MSI still enabled");
            assert_ne!(config[index] & (1 << 30), 0, "table was never masked");
        }
        if offset == 0x04 && value & BUS_MASTER == 0 && self.reset_pending.load(Ordering::Relaxed) {
            // Emulate a device still reporting DRIVER_OK at the final check.
            self.memory[5].store(4, Ordering::Relaxed);
        }
        config[index] = match offset {
            0x04 => (config[index] & 0xFFFF_0000) | (value & 0xFFFF),
            0x10 => (value & !(MEMORY_LEN as u32 - 1)) | 0b1100,
            _ => value,
        };
    }

    fn map(&self, physical: Range<u64>) -> Option<NonNull<u8>> {
        let inside = MEMORY <= physical.start && physical.end <= MEMORY + MEMORY_LEN;
        assert!(inside, "mapped {physical:#x?}, which isn't the function's");
        let offset = (physical.start - MEMORY) as usize;
        NonNull::new(
            self.memory
                .as_ptr()
                .cast_mut()
                .cast::<u8>()
                .wrapping_add(offset),
        )
    }

    fn dma(&self) -> Dma {
        // SAFETY: The fake uses process addresses only while the queue owns them.
        unsafe { Dma::new(|start, _| Some(start.expose_provenance() as u64)) }
    }

    fn interrupt(&self) -> Option<(Message, &'static IrqSignal)> {
        Some((MESSAGE, self.signal))
    }
}

pub(super) struct Now;

impl Timer for Now {
    async fn within(&self, _: u64, done: impl Fn() -> bool) -> bool {
        done()
    }
}

/// One descriptor, with unusable alternatives before both usable capabilities.
pub(super) fn rng() -> &'static Fake {
    rng_at(Address::default())
}

pub(super) fn rng_at(location: Address) -> &'static Fake {
    let capabilities = &[
        (0x34, 0x40),
        (0x40, 0x0110_5009),
        (0x44, 1),
        (0x4C, 56),
        (0x50, 0x0110_6009),
        (0x5C, 56),
        (0x60, 0x0214_7409),
        (0x68, 0x100),
        (0x6C, 2),
        (0x70, 4),
        (0x74, 0x0214_8809),
        (0x7C, 0x100),
        (0x80, 8),
        (0x84, 4),
        (0x88, 0x9811),
        (0x8C, 0x200),
        (0x98, 0x0001_0005),
    ];
    let fake = Fake::at(location, capabilities);
    fake.memory[1].store(1, Ordering::Relaxed); // VERSION_1
    fake.memory[4].store(0xFFFF, Ordering::Relaxed); // no config vector yet
    fake.memory[6].store(1, Ordering::Relaxed); // queue size
    fake.memory[7].store(1 << 16, Ordering::Relaxed); // notify index
    fake.memory[0x104 / 4].store(1, Ordering::Relaxed);
    fake
}
