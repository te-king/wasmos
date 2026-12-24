//! Claims a fake PCI function, on the host.

use std::{
    ops::Range,
    pin::pin,
    ptr::NonNull,
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll, Waker},
};

use kernel_devices::{
    Dma, Platform, Timer,
    pci::{self, Address, Function, Message, PciRoot, Registers},
    virtio,
};
use kernel_interrupts::IrqSignal;
use safe_mmio::{field, fields::ReadPureWrite};

const COMMAND: usize = 0x04;
const MEMORY_SPACE: u32 = 1 << 1;
const BUS_MASTER: u32 = 1 << 2;
const HAS_CAPABILITIES: u32 = 1 << 20;

/// What the 64-bit BAR 0 covers. Its upper half, 0x10, would pass for a
/// 32-bit BAR.
const MEMORY: u64 = 0x10_0000_0000;
const MEMORY_LEN: u64 = 0x1000;

const MESSAGE: Message = Message {
    address: 0x1_FEE0_1000,
    data: 48,
};

/// A machine with one function, 00:00.0.
struct Fake {
    config: Mutex<[u32; 64]>,
    memory: [AtomicU32; MEMORY_LEN as usize / 4],
    signal: &'static IrqSignal,
}

impl Fake {
    /// The function's configuration: BAR 0, and then `extra` registers, by
    /// offset.
    fn new(extra: &[(usize, u32)]) -> &'static Self {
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
            config: Mutex::new(config),
            memory: [const { AtomicU32::new(0) }; _],
            signal: Box::leak(Box::new(IrqSignal::new())),
        }))
    }

    fn claim(&'static self) -> Function {
        // SAFETY: Each test makes one root for its own machine.
        let root = unsafe { PciRoot::new(self) };
        let mut found: Vec<_> = pci::enumerate(root).collect();
        assert_eq!(found.len(), 1);
        found.remove(0).claim()
    }

    fn config(&self, offset: usize) -> u32 {
        self.config.lock().unwrap()[offset / 4]
    }

    fn word(&self, index: usize) -> u32 {
        self.memory[index].load(Ordering::Relaxed)
    }
}

// SAFETY: The one function's registers are `memory`, which is leaked. It
// never accesses memory, or raises interrupts.
unsafe impl Platform for Fake {
    fn config_read(&self, address: Address, offset: u8) -> u32 {
        match (address.bus, address.device, address.function) {
            (0, 0, 0) => self.config(offset.into()),
            _ => u32::MAX,
        }
    }

    unsafe fn config_write(&self, _: Address, offset: u8, value: u32) {
        let mut config = self.config.lock().unwrap();
        let index = usize::from(offset / 4);
        let is_bar = (0x10..0x28).contains(&offset);
        assert!(
            !is_bar || config[COMMAND / 4] & MEMORY_SPACE == 0,
            "a BAR changed while the function was in memory"
        );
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
        // SAFETY: Nothing uses the addresses.
        unsafe { Dma::new(|start, _| Some(start.expose_provenance() as u64)) }
    }

    fn interrupt(&self) -> Option<(Message, &'static IrqSignal)> {
        Some((MESSAGE, self.signal))
    }
}

struct Now;

impl Timer for Now {
    async fn within(&self, _: u64, done: impl Fn() -> bool) -> bool {
        done()
    }
}

#[repr(C)]
struct Word {
    value: ReadPureWrite<u32>,
}

// SAFETY: It's an integer.
unsafe impl Registers for Word {}

#[test]
fn claiming_stops_dma_and_leaves_the_bars_as_they_were() {
    let fake = Fake::new(&[]);
    let _function = fake.claim();
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    assert_ne!(fake.config(COMMAND) & MEMORY_SPACE, 0);
    assert_eq!(fake.config(0x10), MEMORY as u32 | 0b1100);
    assert_eq!(fake.config(0x14), (MEMORY >> 32) as u32);
}

#[test]
fn registers_are_the_functions_own_and_taken_once() {
    let fake = Fake::new(&[]);
    let mut function = fake.claim();
    let mut last = function.registers::<Word>(0, MEMORY_LEN - 4).unwrap();
    field!(last, value).write(7);
    assert_eq!(fake.word(MEMORY_LEN as usize / 4 - 1), 7);

    // Taken, past the end, overflowing, misaligned, the upper half of BAR 0,
    // and no BAR at all.
    for (bar, offset) in [
        (0, MEMORY_LEN - 4),
        (0, MEMORY_LEN),
        (0, u64::MAX),
        (0, 2),
        (1, 0),
        (2, 0),
        (6, 0),
    ] {
        assert!(
            function.registers::<Word>(bar, offset).is_err(),
            "BAR {bar}, offset {offset:#x}"
        );
    }
}

#[test]
fn a_looping_capability_list_ends() {
    let fake = Fake::new(&[(0x34, 0x40), (0x40, 0x4005)]);
    assert!(fake.claim().capabilities().count() < 256);
}

#[test]
fn only_the_first_msix_entry_is_unmasked() {
    // Three entries, at the start of BAR 0.
    let fake = Fake::new(&[(0x34, 0x40), (0x40, (2 << 16) | 0x11), (0x44, 0)]);
    let mut function = fake.claim();
    let _interrupt = function.interrupt().unwrap();
    let entry = [0, 1, 2, 3].map(|index| fake.word(index));
    assert_eq!(entry, [0xFEE0_1000, 1, MESSAGE.data, 0]);
    assert_eq!([fake.word(7), fake.word(11)], [1, 1]);
    assert_eq!(fake.config(0x40) >> 30, 0b10, "enabled, and not all masked");
    // The device has no use for the table, and a driver could redirect it.
    assert!(function.registers::<Word>(0, 0).is_err());
}

#[test]
fn a_virtio_capability_must_hold_its_registers() {
    let reset = |capability: u32, len: u32| {
        let fake = Fake::new(&[(0x34, 0x40), (0x40, capability), (0x4C, len)]);
        let reset = pin!(virtio::Reset::new(fake.claim(), &Now));
        match reset.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.map(drop),
            Poll::Pending => unreachable!("nothing waits"),
        }
    };
    // The common registers' capability, with its own length in its third
    // byte. They're 56 bytes long.
    assert!(reset(0x0110_0009, 56).is_ok());
    assert!(matches!(
        reset(0x010F_0009, 56),
        Err(virtio::Error::Capability)
    ));
    assert!(matches!(
        reset(0x0110_0009, 55),
        Err(virtio::Error::Capability)
    ));
}
