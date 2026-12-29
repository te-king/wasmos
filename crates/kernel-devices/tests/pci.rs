//! Claims a fake PCI function, on the host.

use std::{
    ops::{Range, RangeInclusive},
    pin::pin,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use embedded_io_async::{Error as _, ErrorKind, Read};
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
const INTERRUPT_DISABLE: u32 = 1 << 10;
const HAS_CAPABILITIES: u32 = 1 << 20;

/// What the 64-bit BAR 0 covers. Its upper half, 0x10, would pass for a
/// 32-bit BAR.
const MEMORY: u64 = 0x10_0000_0000;
const MEMORY_LEN: u64 = 0x1000;

const MESSAGE: Message = Message {
    address: 0x1_FEE0_1000,
    data: 48,
};

/// A machine with one configurable PCI function.
struct Fake {
    location: Address,
    buses: RangeInclusive<u8>,
    config: Mutex<[u32; 64]>,
    memory: [AtomicU32; MEMORY_LEN as usize / 4],
    signal: &'static IrqSignal,
    reset_pending: AtomicBool,
}

impl Fake {
    /// The function's configuration: BAR 0, and then `extra` registers, by
    /// offset.
    fn new(extra: &[(usize, u32)]) -> &'static Self {
        Self::at(Address::default(), extra)
    }

    fn at(location: Address, extra: &[(usize, u32)]) -> &'static Self {
        Self::on_buses(location, extra, 0..=u8::MAX)
    }

    fn on_buses(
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
            location,
            buses,
            config: Mutex::new(config),
            memory: [const { AtomicU32::new(0) }; _],
            signal: Box::leak(Box::new(IrqSignal::new())),
            reset_pending: AtomicBool::new(false),
        }))
    }

    fn claim(&'static self) -> Function {
        // SAFETY: Each test makes one root for its own machine.
        let root = unsafe { PciRoot::new(self, self.buses.clone()) };
        pci::enumerate(root).next().unwrap().claim()
    }

    fn config(&self, offset: usize) -> u32 {
        self.config.lock().unwrap()[offset / 4]
    }

    fn word(&self, index: usize) -> u32 {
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
fn read_only_scan_respects_the_bus_range_and_function_zero() {
    let reads = std::cell::Cell::new(0);
    let functions: Vec<_> = pci::scan(7..=8, |addr, offset| {
        assert_eq!(addr.segment(), 0);
        assert!((7..=8).contains(&addr.bus()));
        reads.set(reads.get() + 1);
        match (addr.bus(), addr.device(), addr.function(), offset) {
            (7, 0, 0, 0) => 0x0008_1b36,
            (7, 0, 0, 12) => 0,
            (8, 31, 0, 0) => 0x1001_1af4,
            (8, 31, 0, 12) => 1 << 23,
            (8, 31, 7, 0) => 0x1044_1af4,
            // The vendor alone marks an absent function.
            (_, _, 0, 0) | (8, 31, _, 0) => 0x0000_ffff,
            _ => panic!("unexpected read of {addr} at {offset:#x}"),
        }
    })
    .map(|id| id.to_string())
    .collect();
    assert_eq!(
        functions,
        [
            "0000:07:00.0 1b36:0008",
            "0000:08:1f.0 1af4:1001",
            "0000:08:1f.7 1af4:1044",
        ]
    );
    // One ID per slot, two headers and seven extra functions.
    assert_eq!(reads.get(), 2 * 32 + 2 + 7);
}

#[test]
fn claimable_and_read_only_scans_respect_the_same_nonzero_window() {
    let buses = 0x42..=0x43;
    let fake = Fake::on_buses(Address::new(0, 0x43, 31, 7), &[], buses.clone());
    let expected: Vec<_> = pci::scan(buses.clone(), |a, o| fake.config_read(a, o))
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        expected,
        ["0000:43:1f.0 8086:1234", "0000:43:1f.7 1af4:1044"]
    );
    // SAFETY: The read-only scan is complete and this fake has no other root.
    let root = unsafe { PciRoot::new(fake, buses) };
    let found: Vec<_> = pci::enumerate(root).map(|f| f.to_string()).collect();
    assert_eq!(found, expected);
}

#[test]
fn enumeration_and_claim_preserve_the_last_multifunction_address() {
    let fake = Fake::at(pci_types::PciAddress::new(0, 0xff, 31, 7), &[]);
    // SAFETY: This is the only root for this machine.
    let root = unsafe { PciRoot::new(fake, fake.buses.clone()) };
    let mut found = pci::enumerate(root);
    assert_eq!(found.next().unwrap().to_string(), "0000:ff:1f.0 8086:1234");
    let last = found.next().unwrap();
    assert_eq!(last.to_string(), "0000:ff:1f.7 1af4:1044");
    assert!(found.next().is_none());

    let function = last.claim();
    assert_eq!(function.id(), (0x1af4, 0x1044));
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
}

#[test]
fn claiming_preserves_other_command_bits_and_never_writes_status_ones() {
    // Include an unnamed command bit and a write-one-to-clear status bit.
    let preserved = (1 << 15) | (1 << 6) | HAS_CAPABILITIES | (1 << 31);
    let fake = Fake::new(&[(COMMAND, preserved | BUS_MASTER)]);
    let _function = fake.claim();
    assert_eq!(
        fake.config(COMMAND),
        preserved | MEMORY_SPACE | INTERRUPT_DISABLE
    );
}

#[test]
fn toggling_dma_changes_only_the_bus_master_bit() {
    let fake = Fake::new(&[(COMMAND, HAS_CAPABILITIES | (1 << 6) | (1 << 31))]);
    let mut function = fake.claim();
    let before = fake.config(COMMAND);
    assert_eq!(before & BUS_MASTER, 0);
    // SAFETY: The fake has no DMA addresses and never initiates a transfer.
    unsafe { function.start_dma() };
    assert_eq!(fake.config(COMMAND), before | BUS_MASTER);
    assert!(function.stop_dma());
    assert_eq!(fake.config(COMMAND), before);
}

#[test]
fn claiming_stops_dma_and_leaves_the_bars_as_they_were() {
    let fake = Fake::new(&[]);
    // SAFETY: This is the only root for this machine.
    let root = unsafe { PciRoot::new(fake, fake.buses.clone()) };
    let mut found = pci::enumerate(root);
    let _function = found.next().unwrap().claim();
    assert!(found.next().is_none());
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    assert_ne!(fake.config(COMMAND) & MEMORY_SPACE, 0);
    assert_eq!(fake.config(0x10), MEMORY as u32 | 0b1100);
    assert_eq!(fake.config(0x14), (MEMORY >> 32) as u32);
}

#[test]
fn registers_are_the_functions_own_and_taken_once() {
    let fake = Fake::new(&[]);
    let mut function = fake.claim();
    // SAFETY: This fake exposes plain storage and is never handed off.
    let mut last = unsafe { function.registers::<Word>(0, MEMORY_LEN - 4) }.unwrap();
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
            // SAFETY: No returned handle is accessed or retained.
            unsafe { function.registers::<Word>(bar, offset) }.is_err(),
            "BAR {bar}, offset {offset:#x}"
        );
    }
}

#[test]
fn only_the_status_capability_bit_enables_the_list() {
    // Command bit 4 and neighboring status bits must not enable the pointer.
    let other = (1 << 4) | (1 << 19) | (1 << 21);
    for status in [0, HAS_CAPABILITIES] {
        let fake = Fake::new(&[(COMMAND, other | status), (0x34, 0x43), (0x40, 0x11)]);
        let function = fake.claim();
        let expected = (status != 0).then_some((0x11, 0x40));
        assert_eq!(function.capabilities().next(), expected);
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
    // SAFETY: Only test for rejection, without accessing the table.
    assert!(unsafe { function.registers::<Word>(0, 0) }.is_err());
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

/// One descriptor, with unusable alternatives before both usable capabilities.
fn rng() -> &'static Fake {
    rng_at(Address::default())
}

fn rng_at(location: Address) -> &'static Fake {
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

#[test]
fn a_timer_cannot_certify_reset() {
    struct Early(&'static Fake);
    impl Timer for Early {
        async fn within(&self, _: u64, _: impl Fn() -> bool) -> bool {
            self.0.memory[5].store(4, Ordering::Relaxed);
            true
        }
    }
    let fake = rng();
    let timer = Early(fake);
    let reset = pin!(virtio::Reset::new(fake.claim(), &timer));
    assert!(matches!(
        reset.poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(virtio::Error::ResetTimeout))
    ));
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
}

#[test]
fn transport_rejects_unrelated_and_legacy_ids_before_reset() {
    // All have plausible virtio capabilities. Call the transport directly
    // so the RNG driver's stricter device check cannot mask a failure.
    for id in [0x1044_1234, 0x1005_1AF4, 0x103F_1AF4, 0x1080_1AF4] {
        let fake = rng();
        fake.config.lock().unwrap()[0] = id;
        fake.memory[5].store(0x55, Ordering::Relaxed);
        let reset = pin!(virtio::Reset::new(fake.claim(), &Now));
        assert!(matches!(
            reset.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(virtio::Error::UnsupportedDevice))
        ));
        assert_eq!(fake.word(5), 0x55, "status changed for {id:#x}");
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    }
}

async fn with_test_entropy_reader<T>(
    function: Function,
    timer: &impl Timer,
    work: impl AsyncFnOnce(&driver_virtio_rng::Entropy) -> T,
) -> Result<T, driver_virtio_rng::Error> {
    use kernel_devices::pci::driver::Driver;
    driver_virtio_rng::VirtioRng::start(function, timer)
        .await?
        .with_entropy(work)
        .await
}

#[test]
fn wrong_device_is_rejected_before_setup() {
    let fake = rng();
    fake.config.lock().unwrap()[0] = 0x1042_1AF4;
    let run = pin!(with_test_entropy_reader(fake.claim(), &Now, async |_| ()));
    assert!(matches!(
        run.poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(driver_virtio_rng::Error::WrongDevice))
    ));
    assert_eq!(fake.word(4), 0xFFFF);
}

impl Fake {
    fn address(&self, i: usize) -> usize {
        (u64::from(self.word(i)) | (u64::from(self.word(i + 1)) << 32)) as usize
    }

    fn needs_reset(&self) {
        self.memory[5].fetch_or(1 << 6, Ordering::Relaxed);
        self.interrupt_driver();
    }

    fn interrupt_driver(&self) {
        self.signal.raise();
    }
}

async fn read_pair(
    entropy: &driver_virtio_rng::Entropy,
) -> Result<([u8; 2], [u8; 2]), driver_virtio_rng::Error> {
    let (mut first, mut second) = (entropy, entropy);
    let (mut a, mut b) = ([0; 2], [0; 2]);
    let (left, right) =
        embassy_futures::join::join(first.read_exact(&mut a), second.read_exact(&mut b)).await;
    left?;
    right?;
    Ok((a, b))
}

#[test]
fn config_interrupt_cancels_active_and_waiting_reads_and_stops_dma() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(fake.claim(), &Now, read_pair));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert_eq!(fake.word(4) & 0xFFFF, 0);
    assert_eq!(fake.config(0x98) & (1 << 16), 0);
    assert_ne!(fake.config(COMMAND) & BUS_MASTER, 0);
    assert_eq!(fake.word(0x104 / 4), 0);
    fake.needs_reset();
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Err(driver_virtio_rng::Error::Broken(
            virtqueue::Broken::NeedsReset
        )))
    ));
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    assert_eq!(fake.word(5), 0);
}

/// Complete the oldest available descriptor and signal its interrupt.
///
/// # Safety
/// The fake must be running with live, identity-mapped rings.
unsafe fn complete(fake: &Fake, bytes: &[u8], capacity: u32) -> usize {
    use std::{ptr::with_exposed_provenance_mut as at, sync::atomic::AtomicU16};
    use virtio_spec::virtq::{Desc, UsedElem};

    let size = fake.word(6) as u16;
    let available = fake.address(10);
    let used = fake.address(12);
    // SAFETY: The fake consumes in order. Acquire the next published
    // descriptor before accessing its buffer, then publish one used entry.
    let buffer = unsafe {
        let index = AtomicU16::from_ptr(at(used + 2));
        let next = u16::from_le(index.load(Ordering::Relaxed));
        let end = AtomicU16::from_ptr(at(available + 2)).load(Ordering::Acquire);
        assert_ne!(next, u16::from_le(end), "no pending request");
        let slot = usize::from(next % size);
        let id = u16::from_le(at::<u16>(available + 4).add(slot).read());
        assert!(id < size);
        let desc = at::<Desc>(fake.address(8)).add(usize::from(id)).read();
        assert_eq!(desc.len.to_ne(), capacity);
        assert!(bytes.len() <= capacity as usize);
        let buffer = desc.addr.to_ne() as usize;
        at::<u8>(buffer).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        at::<UsedElem>(used + 4).add(slot).write(UsedElem {
            id: u32::from(id).into(),
            len: (bytes.len() as u32).into(),
        });
        index.store(next.wrapping_add(1).to_le(), Ordering::Release);
        buffer
    };
    fake.interrupt_driver();
    buffer
}

struct WakeFlag(AtomicBool);
impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn joined_exact_reads_share_one_slot_or_use_two_at_once() {
    for slots in [1, 2] {
        let fake = rng();
        fake.memory[6].store(slots, Ordering::Relaxed);
        let mut run = pin!(with_test_entropy_reader(fake.claim(), &Now, read_pair));
        let flag = Arc::new(WakeFlag(AtomicBool::new(true)));
        let waker = Waker::from(flag.clone());
        let mut poll = || {
            assert!(flag.0.swap(false, Ordering::Relaxed), "missing wake");
            run.as_mut().poll(&mut Context::from_waker(&waker))
        };
        assert!(poll().is_pending());
        // SAFETY: The running fake owns the rings until the work finishes.
        let first = unsafe { complete(fake, b"a", 2) };
        if slots == 1 {
            // The waiting reader gets the slot before the short read retries.
            assert!(poll().is_pending()); // service the interrupt
            assert!(poll().is_pending()); // submit the second read
        }
        // With two slots, both reads were submitted on the initial poll.
        // SAFETY: The fake still owns the live rings.
        unsafe { complete(fake, b"bc", 2) };
        assert!(poll().is_pending()); // service the interrupt
        assert!(poll().is_pending()); // consume the second result
        if slots == 1 {
            assert!(poll().is_pending()); // the second reader woke the first
        }
        // SAFETY: The short read resubmitted its original buffer.
        assert_eq!(unsafe { complete(fake, b"d", 2) }, first);
        assert!(poll().is_pending());
        assert!(matches!(poll(), Poll::Ready(Ok(Ok((a, b)))) if a == *b"ad" && b == *b"bc"));
    }
}

#[test]
fn embedded_reader_returns_short_reads_and_reuses_dma_for_exact_reads() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(
        fake.claim(),
        &Now,
        async |mut reader| {
            assert_eq!(reader.read(&mut []).await.unwrap(), 0);
            reader.read_exact(&mut []).await.unwrap();
            let mut dst = [0xFF; 4];
            assert_eq!(reader.read(&mut dst).await.unwrap(), 1);
            assert_eq!(dst, [b'a', 0xFF, 0xFF, 0xFF]);
            reader.read_exact(&mut dst[1..]).await.unwrap();
            dst
        }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    let mut previous = None;
    for (bytes, capacity) in [(b"a".as_slice(), 4), (b"b", 3), (b"cd", 3)] {
        assert!(run.as_mut().poll(&mut cx).is_pending());
        // SAFETY: The pending read has the only slot.
        let buffer = unsafe { complete(fake, bytes, capacity) };
        if capacity == 3 {
            assert_eq!(*previous.get_or_insert(buffer), buffer);
        }
        // Service the interrupt before polling the reader again.
        assert!(run.as_mut().poll(&mut cx).is_pending());
    }
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Ok([b'a', b'b', b'c', b'd']))
    ));
}

#[test]
fn read_waits_for_a_cancelled_request_without_exposing_the_callers_slice() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(
        fake.claim(),
        &Now,
        async |mut reader| {
            let mut dst = [0; 4];
            {
                let first = pin!(reader.read(&mut dst));
                assert!(
                    first
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            dst.fill(0xAB);
            // Cancel a waiter too. It must not reserve the next free slot.
            assert!(embassy_futures::poll_once(reader.read_exact(&mut [0; 1])).is_pending());
            assert_eq!(reader.read(&mut []).await.unwrap(), 0);
            reader.read_exact(&mut []).await.unwrap();
            let count = reader.read(&mut dst).await.unwrap();
            (count, dst)
        }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    // SAFETY: Cancelling did not release the device's only descriptor.
    unsafe { complete(fake, b"late", 4) };
    assert!(run.as_mut().poll(&mut cx).is_pending()); // service the interrupt
    assert!(run.as_mut().poll(&mut cx).is_pending()); // submit the second read
    // SAFETY: Only the second read is now in flight.
    unsafe { complete(fake, b"ok", 4) };
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Ok((2, [b'o', b'k', 0xAB, 0xAB])))
    ));
}

#[test]
fn read_exact_waits_behind_another_reader_and_handles_short_completions() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(
        fake.claim(),
        &Now,
        async |mut reader| {
            let mut other = reader;
            let mut a = [0; 1];
            let mut b = [0; 2];
            {
                let mut first = pin!(reader.read(&mut a));
                let mut second = pin!(other.read_exact(&mut b));
                {
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(first.as_mut().poll(&mut cx).is_pending());
                    assert!(second.as_mut().poll(&mut cx).is_pending());
                }
                assert_eq!(first.await.unwrap(), 1);
                second.await.unwrap();
            }
            (a, b)
        }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    for (byte, capacity) in [(b'a', 1), (b'b', 2), (b'c', 2)] {
        assert!(run.as_mut().poll(&mut cx).is_pending());
        // SAFETY: Each poll submits the next read on the single-slot device.
        unsafe { complete(fake, &[byte], capacity) };
        assert!(run.as_mut().poll(&mut cx).is_pending());
    }
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Ok(([b'a'], [b'b', b'c'])))
    ));
}

#[test]
fn empty_device_completion_is_an_error_not_end_of_stream() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(
        fake.claim(),
        &Now,
        async |mut reader| { reader.read(&mut [0; 1]).await.unwrap_err().kind() }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    // SAFETY: The pending read has the only slot.
    unsafe { complete(fake, &[], 1) };
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Ok(ErrorKind::InvalidData))
    ));
}

#[test]
fn one_slot_reuses_the_buffer_and_truncates_the_last_completion() {
    let fake = rng();
    let mut run = pin!(with_test_entropy_reader(
        fake.claim(),
        &Now,
        async |mut reader| {
            assert_eq!(reader.capacity(), 1);
            let mut bytes = [0; 3];
            reader.read_exact(&mut bytes).await.unwrap();
            bytes
        }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    let mut first = None;
    for (index, bytes) in [b"a".as_slice(), b"b", b"cde"].into_iter().enumerate() {
        // SAFETY: The pending request has the only slot.
        let buffer = unsafe { complete(fake, bytes, 3) };
        assert_eq!(*first.get_or_insert(buffer), buffer);
        assert!(run.as_mut().poll(&mut cx).is_pending());
        if index < 2 {
            assert!(run.as_mut().poll(&mut cx).is_pending());
        }
    }
    assert!(matches!(
        run.poll(&mut cx),
        Poll::Ready(Ok([b'a', b'b', b'c']))
    ));
}

#[test]
fn unconfirmed_reset_retains_the_rings_even_when_bus_mastering_stops() {
    let fake = rng();
    let reset = pin!(virtio::Reset::new(fake.claim(), &Now));
    let Poll::Ready(Ok(reset)) = reset.poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("fake reset failed");
    };
    let (prepared, _interrupt) = reset.negotiate().unwrap().queue(8).unwrap();
    let running = prepared.start();
    let desc = fake.address(8);
    fake.reset_pending.store(true, Ordering::Relaxed);
    drop(running);
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    // SAFETY: With reset still pending the transport must retain the rings.
    // Miri detects a premature free here.
    assert_eq!(
        unsafe { std::ptr::with_exposed_provenance::<u64>(desc).read() },
        0
    );
}

mod binding {
    mod reader;
    mod service;

    use super::*;
    use kernel_devices::pci::driver::{self, Diagnostic, Driver, Registration};
    use std::cell::Cell;

    // Each test polls its own devices synchronously on one test thread.
    thread_local! {
        static RECORDS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn capture() {
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, r: &log::Record) {
                RECORDS.with_borrow_mut(|events| {
                    events.push(format!("{} {} {}", r.level(), r.target(), r.args()))
                });
            }
            fn flush(&self) {}
        }
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Info);
        });
        RECORDS.with_borrow_mut(Vec::clear);
    }

    fn records() -> Vec<String> {
        RECORDS.with_borrow(Clone::clone)
    }

    // Mirror the supervisor's service-first ordering for local test work.
    async fn drive<P: Unpin, R>(
        mut devices: driver::Devices<P>,
        work: impl Future<Output = R>,
    ) -> Result<R, driver::Error> {
        use embassy_futures::select::{Either, select};
        match select(devices.next_failure(), work).await {
            Either::First(err) => Err(err),
            Either::Second(result) => Ok(result),
        }
    }

    // Advance only when the test asks. Wakes and repeated polls must
    // never restart a driver's budget.
    #[derive(Default)]
    struct Clock(Cell<u64>);

    impl Timer for Clock {
        async fn within(&self, periods: u64, done: impl Fn() -> bool) -> bool {
            let end = self.0.get() + periods;
            while self.0.get() < end {
                if done() {
                    return true;
                }
                embassy_futures::yield_now().await;
            }
            done()
        }
    }

    fn discover(fake: &'static Fake) -> pci::Found {
        // SAFETY: Each call below uses a fresh fake with its own registers.
        let root = unsafe { PciRoot::new(fake, fake.buses.clone()) };
        pci::enumerate(root).next().unwrap()
    }

    #[test]
    fn no_match_leaves_firmware_configuration_intact() {
        for drivers in [
            &[][..],
            &[Registration::<Now>::new::<driver_edu::Edu, ()>()],
        ] {
            let fake = Fake::new(&[]);
            let before = *fake.config.lock().unwrap();
            let run = pin!(driver::start([discover(fake)], drivers, &Now));
            assert!(matches!(
                run.poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(_))
            ));
            assert_eq!(*fake.config.lock().unwrap(), before);
        }
    }

    #[test]
    fn matching_uses_the_snapshot_but_startup_checks_the_live_id() {
        use driver_virtio_rng::{Error, VirtioRng};
        let fake = rng();
        let found = discover(fake);
        fake.config.lock().unwrap()[0] = 0x1042_1af4;
        let drivers = [Registration::<Now>::new::<VirtioRng, ()>()];
        let start = pin!(driver::start([found], &drivers, &Now));
        let Poll::Ready(Err(err)) = start.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("changed device should fail binding");
        };
        assert!(matches!(
            err.source.downcast_ref::<Error>(),
            Some(Error::WrongDevice)
        ));
        assert_eq!(fake.word(4), 0xffff);
    }

    struct ReadOnce;

    impl Diagnostic<driver_virtio_rng::VirtioRng> for ReadOnce {
        async fn check(
            device: &mut driver_virtio_rng::VirtioRng,
            _: Address,
        ) -> Result<(), driver_virtio_rng::Error> {
            device
                .with_entropy(async |mut rng| rng.read_exact(&mut [0; 1]).await)
                .await??;
            Ok(())
        }
    }

    // Competes with both real drivers. It must never run on the EDU card,
    // even if its higher-priority driver fails after claiming the device.
    struct Probe;

    impl kernel_devices::pci::driver::PciDriver for Probe {
        fn supports(_: pci::DeviceId) -> bool {
            true
        }
    }

    impl Driver for Probe {
        const NAME: &'static str = "probe";
        type Error = core::convert::Infallible;

        type Resources = Function;
        type Interface = ();

        fn interface(&self) -> Self::Interface {}

        async fn start(function: Function, _: &impl Timer) -> Result<Self, Self::Error> {
            assert_eq!(function.id(), (0x1af4, 0x1044));
            embassy_futures::yield_now().await;
            Ok(Self)
        }
    }

    #[test]
    fn first_match_wins_and_all_matching_devices_start() {
        let a = Fake::new(&[]);
        let b = Fake::at(Address::new(0, 0, 2, 0), &[]);
        let drivers = [
            Registration::<_>::new::<driver_edu::Edu, ()>(),
            Registration::<_>::new::<Probe, ()>(),
            Registration::<_>::new::<driver_virtio_rng::VirtioRng, ReadOnce>(),
        ];
        let clock = Clock::default();
        let mut run = pin!(driver::start([discover(a), discover(b)], &drivers, &clock));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        for fake in [a, b] {
            assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        }
        // Both probes become ready on the deadline. Completion wins.
        // The real RNG driver would fail on these incomplete fake devices.
        clock.0.set(driver::STARTUP_TICKS);
        assert!(matches!(run.poll(&mut cx), Poll::Ready(Ok(_))));
    }

    #[test]
    fn edu_rejects_a_register_that_does_not_invert_writes() {
        let fake = Fake::new(&[(0, 0x11e8_1234)]);
        fake.memory[0].store(0x0100_00ed, Ordering::Relaxed);
        // Unlike a real card our memory just echoes writes.
        let start = pin!(driver_edu::Edu::start(fake.claim(), &Now));
        let Poll::Ready(Ok(mut edu)) = start.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("identification alone should start the card");
        };
        assert_eq!(edu.version(), (1, 0));
        assert_eq!(fake.word(1), 0, "startup ran the liveness check");
        assert!(matches!(
            edu.check_liveness(),
            Err(driver_edu::Error::Liveness)
        ));
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    }

    #[test]
    fn a_failed_binding_does_not_retry_or_skip_other_devices() {
        let bad = Fake::at(Address::new(0, 1, 3, 0), &[(0, 0x11e8_1234)]);
        let good = Fake::new(&[]);
        let drivers = [
            Registration::<_>::new::<driver_edu::Edu, ()>(),
            Registration::<_>::new::<Probe, ()>(),
        ];
        let clock = Clock::default();
        let mut run = pin!(driver::start(
            [discover(bad), discover(good)],
            &drivers,
            &clock
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_eq!(good.config(COMMAND) & BUS_MASTER, 0);
        let Poll::Ready(Err(err)) = run.poll(&mut cx) else {
            panic!("expected driver failure")
        };
        assert_eq!(err.binding.address, bad.location);
        assert_eq!(err.binding.driver, "edu");
        assert!(matches!(
            err.source.downcast_ref::<driver_edu::Error>(),
            Some(driver_edu::Error::Identification(0))
        ));
    }

    #[test]
    fn reports_each_failure_and_returns_the_first() {
        capture();
        let first = Fake::at(Address::new(0, 0, 2, 0), &[(0, 0x11e8_1234)]);
        let second = Fake::at(Address::new(0, 0, 3, 0), &[(0, 0x11e8_1234)]);
        let drivers = [Registration::<_>::new::<driver_edu::Edu, ()>()];
        let run = pin!(driver::start(
            [discover(first), discover(second)],
            &drivers,
            &Now
        ));
        let Poll::Ready(Err(err)) = run.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("expected both devices to fail")
        };
        assert_eq!(err.binding.address, first.location);
        let log = records();
        assert_eq!(log.len(), 6);
        for device in [first, second] {
            assert!(log.contains(&format!("INFO pci pci: {} 1234:11e8", device.location)));
            assert!(log.contains(&format!("INFO pci pci: {} -> edu", device.location)));
            let expected = format!(
                "ERROR pci pci: edu at {}: invalid identification register",
                device.location
            );
            assert_eq!(
                log.iter().filter(|line| line.contains(&expected)).count(),
                1
            );
        }
    }

    #[test]
    fn joined_reads_share_one_startup_deadline_even_after_partial_progress() {
        use driver_virtio_rng::{Error, VirtioRng};

        struct ReadPair;
        impl Diagnostic<VirtioRng> for ReadPair {
            async fn check(device: &mut VirtioRng, _: Address) -> Result<(), Error> {
                device.with_entropy(read_pair).await??;
                Ok(())
            }
        }

        let stalled = rng();
        let drivers = [Registration::<_>::new::<VirtioRng, ReadPair>()];
        let clock = Clock::default();
        let mut run = pin!(driver::start([discover(stalled)], &drivers, &clock));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_ne!(stalled.config(COMMAND) & BUS_MASTER, 0);
        clock.0.set(driver::STARTUP_TICKS - 1);
        // SAFETY: The first read holds the only descriptor. After a short
        // completion it waits behind the second read until startup expires.
        unsafe { complete(stalled, &[42], 2) };
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        clock.0.set(driver::STARTUP_TICKS);
        let Poll::Ready(Err(err)) = run.poll(&mut cx) else {
            panic!("expected a timeout")
        };
        assert_eq!(err.binding.address, stalled.location);
        assert_eq!(err.binding.driver, "virtio-rng");
        assert!(err.source.is::<driver::StartupTimeout>());
        assert_eq!(stalled.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(stalled.word(5), 0);
    }

    #[test]
    fn reports_failure_before_stalled_rng_times_out() {
        capture();
        let bad = Fake::at(Address::new(0, 0, 2, 0), &[(0, 0x11e8_1234)]);
        let stalled = rng();
        let drivers = [
            Registration::<_>::new::<driver_edu::Edu, ()>(),
            Registration::<_>::new::<driver_virtio_rng::VirtioRng, ReadOnce>(),
        ];
        let clock = Clock::default();
        let mut run = pin!(driver::start(
            [discover(stalled), discover(bad)],
            &drivers,
            &clock
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_ne!(stalled.config(COMMAND) & BUS_MASTER, 0);
        assert!(
            records()
                .iter()
                .any(|line| line.contains("edu at 0000:00:02.0: invalid identification register"))
        );
        clock.0.set(driver::STARTUP_TICKS - 1);
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_ne!(stalled.config(COMMAND) & BUS_MASTER, 0);
        clock.0.set(driver::STARTUP_TICKS);
        let Poll::Ready(Err(err)) = run.poll(&mut cx) else {
            panic!("stalled device kept boot waiting")
        };
        assert_eq!(err.binding.address, bad.location);
        assert!(err.source.is::<driver_edu::Error>());
        let log = records();
        assert_eq!(
            log.iter()
                .filter(|line| line.contains("virtio-rng at 0000:00:00.0: startup timed out"))
                .count(),
            1
        );
    }

    #[test]
    fn entering_diagnostics_does_not_restart_the_deadline() {
        struct Stall;
        impl Diagnostic<Probe> for Stall {
            async fn check(_: &mut Probe, _: Address) -> Result<(), core::convert::Infallible> {
                std::future::pending().await
            }
        }

        let clock = Clock::default();
        let drivers = [Registration::<_>::new::<Probe, Stall>()];
        let fake = Fake::new(&[]);
        let mut start = pin!(driver::start([discover(fake)], &drivers, &clock));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(start.as_mut().poll(&mut cx).is_pending());
        // Probe yields once, so only the last tick is left for Stall.
        clock.0.set(driver::STARTUP_TICKS - 1);
        assert!(start.as_mut().poll(&mut cx).is_pending());
        clock.0.set(driver::STARTUP_TICKS);
        let Poll::Ready(Err(err)) = start.poll(&mut cx) else {
            panic!("diagnostics got a second budget");
        };
        assert!(err.source.is::<driver::StartupTimeout>());
    }

    #[test]
    fn failed_diagnostic_preserves_the_cause_and_stops_dma() {
        let fake = rng();
        let clock = Clock::default();
        let drivers = [Registration::<_>::new::<
            driver_virtio_rng::VirtioRng,
            ReadOnce,
        >()];
        let mut start = pin!(driver::start([discover(fake)], &drivers, &clock));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(start.as_mut().poll(&mut cx).is_pending());
        // SAFETY: ReadOnce has submitted the sole one-byte request.
        unsafe { complete(fake, &[], 1) };
        assert!(start.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Err(err)) = start.poll(&mut cx) else {
            panic!("empty entropy should fail the diagnostic");
        };
        assert_eq!(err.binding.address, fake.location);
        assert!(matches!(
            err.source.downcast_ref::<driver_virtio_rng::Error>(),
            Some(driver_virtio_rng::Error::Empty)
        ));
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(fake.word(5), 0);
    }

    #[test]
    fn checked_rng_stays_live_until_work_finishes() {
        let fake = rng();
        let clock = Clock::default();
        let drivers = [Registration::<_>::new::<
            driver_virtio_rng::VirtioRng,
            ReadOnce,
        >()];
        let mut start = pin!(driver::start([discover(fake)], &drivers, &clock));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(start.as_mut().poll(&mut cx).is_pending());
        // SAFETY: ReadOnce has submitted the sole one-byte request.
        unsafe { complete(fake, &[0x42], 1) };
        // Service the interrupt, then poll the woken diagnostic.
        assert!(start.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(devices)) = start.poll(&mut cx) else {
            panic!("diagnostic did not complete");
        };
        let mut run = pin!(drive(devices, async {
            embassy_futures::yield_now().await;
            assert_ne!(fake.config(COMMAND) & BUS_MASTER, 0);
            42
        }));
        assert!(run.as_mut().poll(&mut cx).is_pending());
        clock.0.set(driver::STARTUP_TICKS + 1);
        assert!(matches!(run.poll(&mut cx), Poll::Ready(Ok(42))));
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(fake.word(5), 0);
    }

    fn start_without_checks(fake: &'static Fake) -> driver::Devices {
        let drivers = [Registration::<_>::new::<driver_virtio_rng::VirtioRng, ()>()];
        let start = pin!(driver::start([discover(fake)], &drivers, &Now));
        let Poll::Ready(Ok(devices)) = start.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("starting without diagnostics must not wait for entropy");
        };
        assert_ne!(fake.config(COMMAND) & BUS_MASTER, 0);
        devices
    }

    #[test]
    fn cancelling_service_stops_dma() {
        let fake = rng();
        {
            let devices = start_without_checks(fake);
            let run = pin!(drive(devices, std::future::pending::<()>()));
            assert!(
                run.poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_ne!(fake.config(COMMAND) & BUS_MASTER, 0);
        }
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(fake.word(5), 0);
    }

    #[test]
    fn interrupt_after_startup_fails_service_and_stops_dma() {
        let fake = rng();
        let devices = start_without_checks(fake);
        let mut run = pin!(drive(devices, std::future::pending::<()>()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        fake.needs_reset();
        let Poll::Ready(Err(err)) = run.poll(&mut cx) else {
            panic!("expected a runtime failure");
        };
        assert_eq!(err.binding.driver, "virtio-rng");
        assert_eq!(err.binding.address, fake.location);
        assert!(matches!(
            err.source.downcast_ref::<driver_virtio_rng::Error>(),
            Some(driver_virtio_rng::Error::Broken(
                virtqueue::Broken::NeedsReset
            ))
        ));
        assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(fake.word(5), 0);
    }

    #[test]
    fn failed_startup_stops_already_running_devices() {
        let good = rng();
        let bad = Fake::at(Address::new(0, 0, 3, 0), &[(0, 0x11e8_1234)]);
        let drivers = [
            Registration::<_>::new::<driver_virtio_rng::VirtioRng, ()>(),
            Registration::<_>::new::<driver_edu::Edu, ()>(),
        ];
        let start = pin!(driver::start(
            [discover(good), discover(bad)],
            &drivers,
            &Now
        ));
        let Poll::Ready(Err(err)) = start.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("expected the second device to fail");
        };
        assert_eq!(err.binding.address, bad.location);
        assert_ne!(good.address(8), 0, "the RNG never started");
        assert_eq!(good.config(COMMAND) & BUS_MASTER, 0);
        assert_eq!(good.word(5), 0);
    }
}
