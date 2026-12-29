//! Discover PCI functions and give each driver exclusive access to its device.
//!
//! Both paths probe the supplied segment-zero bus range in address order.
//!
//! ```text
//! configuration reads  -> scan      -> Identity (copyable inventory)
//! PciRoot              -> enumerate -> Found    -> claim -> Function
//! ```
//!
//! Use [`scan`] when the platform can read configuration space but cannot
//! safely run a driver. [`Identity`] carries no authority to write to the
//! device. With a [`PciRoot`], [`enumerate`] yields one [`Found`] per
//! function. [`driver::start`] chooses a driver before [`Found::claim`]
//! changes the device configuration.
//!
//! # Register and DMA access
//!
//! Claiming turns off bus mastering and probes the firmware-assigned base
//! address registers (BARs). The driver can then take typed MMIO ranges
//! with [`Function::registers`] and configure MSI-X with [`Function::interrupt`].
//! Enabling bus mastering requires a separate [`Function::start_dma`] call.
//! The [VirtIO transport](crate::virtio) handles that step for its drivers.

pub mod driver;

use alloc::vec::Vec;
use core::{
    array, fmt, iter,
    ops::{Range, RangeInclusive},
    ptr::NonNull,
};

use kernel_interrupts::IrqSignal;
pub use pci_types::PciAddress as Address;
use pci_types::{CommandRegister as Command, MAX_BARS, StatusRegister};
use safe_mmio::{UniqueMmioPointer, field, fields::ReadPureWrite};
use thiserror::Error;

use crate::{Dma, Platform};

/// Vendor and device numbers, in configuration register order.
pub type DeviceId = (u16, u16);

/// Exclusive authority to enumerate claimable functions on this platform.
/// For a read-only inventory, use [`scan`] without constructing a root.
pub struct PciRoot {
    platform: &'static dyn Platform,
    buses: RangeInclusive<u8>,
}

impl PciRoot {
    /// Reserve the platform's PCI functions on an inclusive range of buses.
    ///
    /// Construction performs no configuration reads or BAR validation.
    ///
    /// # Safety
    ///
    /// Call at most once for the platform's devices. No other owner may
    /// drive them or move their registers. Each firmware-assigned BAR must
    /// cover only that device's registers. The configuration backend must
    /// support probing every bus in `buses`.
    pub unsafe fn new(platform: &'static dyn Platform, buses: RangeInclusive<u8>) -> Self {
        Self { platform, buses }
    }
}

// Offsets of configuration registers.
const ID: u8 = 0x00;
const COMMAND_STATUS: u8 = 0x04;
const HEADER: u8 = 0x0C;
const FIRST_BAR: u8 = 0x10;
const CAPABILITIES: u8 = 0x34;

// Fields of `HEADER`.
const HEADER_TYPE: u32 = 0x7F << 16;
const MULTIPLE_FUNCTIONS: u32 = 1 << 23;

// The lowest bits of a BAR. Without `BAR_PREFETCH`, they're `BAR_32` or
// `BAR_64` for memory; anything else is I/O ports, or reserved.
const BAR_FLAGS: u32 = 0xF;
const BAR_PREFETCH: u32 = 0b1000;
const BAR_32: u32 = 0b000;
const BAR_64: u32 = 0b100;

const MSI: u8 = 0x05;
const MSI_ENABLE: u32 = 1 << 16;

/// The MSI-X capability.
const MSIX: u8 = 0x11;
// Bits of its first register.
const MSIX_ENABLE: u32 = 1 << 31;
const MSIX_MASK_ALL: u32 = 1 << 30;

/// Capabilities come after the 64-byte header and are at least 4 bytes each,
/// so a longer list must be a loop.
const MAX_CAPABILITIES: usize = (256 - 64) / 4;

/// Failure to reserve PCI registers or configure an interrupt.
#[derive(Debug, Error)]
pub enum Error {
    /// The requested register range cannot be mapped exclusively as the requested type.
    #[error("the registers at {offset:#x} in BAR {bar} are missing, misaligned or already taken")]
    Registers {
        /// Zero-based index of the base address register.
        bar: u8,
        /// Byte offset from the start of the BAR.
        offset: u64,
    },
    /// The function has no usable MSI-X capability.
    #[error("no MSI-X support")]
    NoMsix,
    /// The platform could not allocate another interrupt.
    #[error("no interrupt vector left")]
    NoVector,
}

/// What a device writes to memory, and where, to raise an interrupt.
#[derive(Clone, Copy, Debug)]
pub struct Message {
    /// Bus address of the interrupt controller's message register.
    pub address: u64,
    /// Value the device writes to select the allocated interrupt.
    pub data: u32,
}

/// The result of a read-only probe. This carries no right to claim a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Segment, bus, device and function of this observation.
    pub address: Address,
    /// PCI vendor ID from the low half of configuration word zero.
    pub vendor: u16,
    /// Vendor-assigned device ID from the high half of configuration word zero.
    pub device: u16,
}

impl Identity {
    /// Log the address and vendor/device pair at `Info` on the `pci` target.
    pub fn report(self) {
        log::info!(target: "pci", "pci: {self}");
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            address,
            vendor,
            device,
        } = self;
        write!(f, "{address} {vendor:04x}:{device:04x}")
    }
}

/// Probe segment zero through configuration reads alone.
///
/// The iterator calls `read` lazily with a PCI address and a byte offset.
/// Return the 32-bit configuration word, with vendor ID `0xffff` for an
/// absent function. A missing function zero or a single-function header
/// rules out the other seven functions in that slot.
///
/// # Examples
///
/// Simulate one QEMU EDU card at slot 2 on bus 7.
///
/// ```
/// use kernel_devices::pci::{Address, scan};
///
/// let card = Address::new(0, 7, 2, 0);
/// let mut inventory = scan(7..=7, |address, offset| match offset {
///     0 if address == card => 0x11e8_1234,
///     0 => u32::MAX,
///     0x0c => 0, // Single-function header.
///     _ => unreachable!(),
/// });
/// let id = inventory.next().unwrap();
/// assert_eq!(id.address, card);
/// assert_eq!((id.vendor, id.device), (0x1234, 0x11e8));
/// assert!(inventory.next().is_none());
/// ```
pub fn scan(
    buses: RangeInclusive<u8>,
    read: impl Fn(Address, u8) -> u32 + Copy,
) -> impl Iterator<Item = Identity> {
    let probe = move |address| {
        let id = read(address, ID);
        let vendor = id as u16;
        (vendor != u16::MAX).then_some(Identity {
            address,
            vendor,
            device: (id >> 16) as u16,
        })
    };
    buses
        .flat_map(|bus| (0..32).map(move |slot| (bus, slot)))
        .filter_map(move |(bus, slot)| probe(Address::new(0, bus, slot, 0)))
        .flat_map(move |first| {
            let address = first.address;
            let count = if read(address, HEADER) & MULTIPLE_FUNCTIONS != 0 {
                8
            } else {
                1
            };
            iter::once(first).chain((1..count).filter_map(move |function| {
                probe(Address::new(0, address.bus(), address.device(), function))
            }))
        })
}

/// A function that no driver has claimed.
pub struct Found {
    identity: Identity,
    platform: &'static dyn Platform,
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.identity.fmt(f)
    }
}

/// Find functions only on the buses assigned to this segment-zero root.
///
/// Consumes the root. Dropping the iterator leaves undiscovered functions
/// untouched. Pass it to [`driver::start`] to finish discovery before the
/// first claim.
///
/// ```compile_fail,E0382
/// use kernel_devices::pci::{PciRoot, enumerate};
///
/// fn scan_twice(root: PciRoot) {
///     let first = enumerate(root);
///     let second = enumerate(root); // The first call consumed the root.
/// }
/// ```
pub fn enumerate(root: PciRoot) -> impl Iterator<Item = Found> {
    let PciRoot { platform, buses } = root;
    scan(buses, move |address, offset| {
        platform.config_read(address, offset)
    })
    .map(move |identity| Found { identity, platform })
}

impl Found {
    /// Vendor and device IDs captured during enumeration.
    /// Use [`Function::id`] to check the live values after claiming.
    pub fn id(&self) -> DeviceId {
        (self.identity.vendor, self.identity.device)
    }

    /// Take exclusive ownership and disable bus mastering and legacy interrupts.
    ///
    /// For an endpoint, temporarily disable memory decoding while measuring
    /// its BARs. Restore the BAR values and enable memory decoding for MMIO.
    /// Bus mastering stays off until [`Function::start_dma`].
    ///
    /// ```compile_fail,E0382
    /// use kernel_devices::pci::Found;
    ///
    /// fn claim_twice(found: Found) {
    ///     let first = found.claim();
    ///     let second = found.claim(); // A claim consumes the discovery result.
    /// }
    /// ```
    pub fn claim(self) -> Function {
        let mut function = Function {
            address: self.identity.address,
            platform: self.platform,
            bars: [const { None }; MAX_BARS],
            taken: Vec::new(),
        };
        // Finding out the BARs' sizes changes them for a moment, so the
        // function can't be in memory meanwhile.
        function.change_command(|command| {
            command.difference(Command::BUS_MASTER_ENABLE | Command::MEMORY_ENABLE)
                | Command::INTERRUPT_DISABLE
        });
        // Bridges have other registers in most BARs' places.
        if function.config(HEADER) & HEADER_TYPE == 0 {
            // The upper half of a 64-bit BAR takes the next one's place, and
            // could pass for a BAR over the kernel's own memory.
            let mut is_upper_half = false;
            function.bars = array::from_fn(|index| {
                let at = FIRST_BAR + index as u8 * 4;
                let is_bar = !is_upper_half;
                is_upper_half = is_bar && function.config(at) & BAR_FLAGS & !BAR_PREFETCH == BAR_64;
                is_bar.then(|| function.probe_bar(index as u8)).flatten()
            });
        }
        function.change_command(|command| command | Command::MEMORY_ENABLE);
        function
    }
}

/// A function that belongs to a driver.
pub struct Function {
    address: Address,
    platform: &'static dyn Platform,
    /// The memory each BAR covers.
    bars: [Option<Range<u64>>; MAX_BARS],
    /// The registers handed out.
    taken: Vec<Range<u64>>,
}

/// An entry of the MSI-X table.
#[repr(C)]
struct MsixEntry {
    address: [ReadPureWrite<u32>; 2],
    data: ReadPureWrite<u32>,
    /// Bit 0 masks the entry.
    control: ReadPureWrite<u32>,
}

impl Function {
    /// The claimed function's vendor and device numbers.
    pub fn id(&self) -> DeviceId {
        let id = self.config(ID);
        (id as u16, (id >> 16) as u16)
    }

    /// Read the 32-bit configuration word containing byte `offset`.
    pub fn config(&self, offset: u8) -> u32 {
        self.platform.config_read(self.address, offset)
    }

    /// Walk the conventional PCI capability list in device order.
    ///
    /// Yields (capability ID, byte offset) pairs. The walk is bounded even
    /// if malformed pointers form a cycle. Check the length of each
    /// capability before reading its payload.
    pub fn capabilities(&self) -> impl Iterator<Item = (u8, u8)> {
        // A pointer's two lowest bits are reserved.
        let offset = |pointer: u32| Some(pointer as u8 & !3).filter(|&offset| offset >= 0x40);
        let status = StatusRegister::new((self.config(COMMAND_STATUS) >> 16) as u16);
        let first = status
            .has_capability_list()
            .then(|| offset(self.config(CAPABILITIES)))
            .flatten();
        iter::successors(first, move |&at| offset(self.config(at) >> 8))
            .take(MAX_CAPABILITIES)
            .map(|at| (self.config(at) as u8, at))
    }

    /// Takes the registers laid out as `T` at `offset` in BAR `bar`. They
    /// can only be taken once by physical range. Different ranges can
    /// still control the same device state.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Registers`] if the range is outside a memory BAR,
    /// overflows, overlaps an earlier reservation, or cannot be mapped with
    /// the required alignment. Dropping the handle does not free the range.
    ///
    /// # Safety
    ///
    /// The caller must ensure that accesses have the intended register
    /// semantics and cannot redirect DMA or interrupts to unrelated memory.
    /// Keep exclusive control of any aliases, including alternative PCI
    /// capabilities. Do not retain a handle that can interfere with a
    /// subsequent driver when handing off the function.
    ///
    /// ```compile_fail,E0133
    /// use kernel_devices::pci::{Function, Registers};
    /// fn raw<T: Registers>(function: &mut Function) {
    ///     let _ = function.registers::<T>(0, 0);
    /// }
    /// ```
    pub unsafe fn registers<T: Registers>(
        &mut self,
        bar: u8,
        offset: u64,
    ) -> Result<UniqueMmioPointer<'static, T>, Error> {
        let (range, registers) = self
            .find_registers(bar, offset)
            .ok_or(Error::Registers { bar, offset })?;
        self.taken.push(range);
        // SAFETY: `find_registers` checked that they're mapped, aligned and
        // in this function's memory, which nothing moves. `Found` is unique
        // and `taken` rules out overlaps, so nothing else accesses them.
        // Being `Registers`, `T` is valid whatever they hold.
        Ok(unsafe { UniqueMmioPointer::new(registers) })
    }

    fn find_registers<T>(&self, bar: u8, offset: u64) -> Option<(Range<u64>, NonNull<T>)> {
        let memory = self.bars.get(usize::from(bar))?.as_ref()?;
        let start = memory.start.checked_add(offset)?;
        let end = start.checked_add(size_of::<T>() as u64)?;
        let free = self
            .taken
            .iter()
            .all(|taken| end <= taken.start || taken.end <= start);
        (end <= memory.end && free)
            .then(|| self.platform.map(start..end))
            .flatten()
            .map(NonNull::cast::<T>)
            .filter(|registers| registers.is_aligned())
            .map(|registers| (start..end, registers))
    }

    /// The memory that BAR `index` covers, or `None` if it's not a memory
    /// BAR, or has no address. Only for `claim`, with the function out of
    /// memory.
    fn probe_bar(&self, index: u8) -> Option<Range<u64>> {
        let at = FIRST_BAR + index * 4;
        let low = self.config(at);
        let has_high = match low & BAR_FLAGS & !BAR_PREFETCH {
            BAR_32 => false,
            BAR_64 if usize::from(index) + 1 < MAX_BARS => true,
            _ => return None,
        };
        let high = if has_high { self.config(at + 4) } else { 0 };

        // Written with ones, a BAR reads back zeros in the bits below its
        // size, apart from its flags.
        let probe = |at, value| {
            // SAFETY: The function isn't in memory until `claim` is done.
            unsafe { self.platform.config_write(self.address, at, u32::MAX) };
            let mask = self.config(at);
            // SAFETY: As above, and this is the value it had.
            unsafe { self.platform.config_write(self.address, at, value) };
            mask
        };
        let low_mask = probe(at, low);
        let high_mask = if has_high {
            probe(at + 4, high)
        } else {
            u32::MAX
        };

        let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low & !BAR_FLAGS);
        let start = join(high, low);
        let size = (!join(high_mask, low_mask)).wrapping_add(1);
        (start != 0)
            .then(|| start.checked_add(size))
            .flatten()
            .map(|end| start..end)
    }

    /// Program MSI-X entry zero and mask the remaining table entries.
    ///
    /// Reserves the table as MMIO and disables conventional MSI before
    /// changing it. Keep the returned [`Interrupt`] to service the signal.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoMsix`] for a missing or truncated capability,
    /// [`Error::Registers`] for an inaccessible table or [`Error::NoVector`]
    /// if the platform runs out of interrupts. Entries already reserved
    /// remain taken on failure.
    pub fn interrupt(&mut self) -> Result<Interrupt, Error> {
        let (_, capability) = self
            .capabilities()
            // It's 12 bytes long.
            .find(|&(id, at)| id == MSIX && at <= 0xFF - 11)
            .ok_or(Error::NoMsix)?;
        let control = self.config(capability);
        // The table's offset, with its BAR in the lowest three bits.
        let table = self.config(capability + 4);
        let last = (control >> 16) & 0x7FF;
        let mut entries = (0..=last)
            // SAFETY: The MSI-X capability identifies the table. We only
            // program the platform's interrupt and keep all handles local.
            .map(|entry| unsafe {
                self.registers::<MsixEntry>(
                    (table & 7) as u8,
                    u64::from(table & !7) + u64::from(entry) * size_of::<MsixEntry>() as u64,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (message, signal) = self.platform.interrupt().ok_or(Error::NoVector)?;

        // Firmware may have left either mode enabled. Disable MSI first,
        // then mask the whole table while changing message addresses.
        if let Some((_, at)) = self.capabilities().find(|&(id, _)| id == MSI) {
            let disabled = self.config(at) & !MSI_ENABLE;
            // SAFETY: Only clears MSI Enable.
            unsafe { self.platform.config_write(self.address, at, disabled) };
        }
        // SAFETY: Masking prevents delivery while we update the table.
        unsafe {
            self.platform
                .config_write(self.address, capability, control | MSIX_MASK_ALL)
        };
        for entry in &mut entries {
            field!(*entry, control).write(1);
        }
        let mut entry = entries[0].reborrow();
        write_address(field!(entry, address), message.address);
        field!(entry, data).write(message.data);
        field!(entry, control).write(0);
        let control = (control & !MSIX_MASK_ALL) | MSIX_ENABLE;
        // SAFETY: This only turns on MSI-X. The one entry that isn't masked
        // holds an interrupt's message, not the address of any memory.
        unsafe {
            self.platform
                .config_write(self.address, capability, control)
        };
        Ok(Interrupt(signal))
    }

    /// Obtain the DMA allocator for this function. This does not enable
    /// bus mastering.
    pub fn dma(&self) -> Dma {
        self.platform.dma()
    }

    pub(crate) fn dma_write_barrier(&self) {
        self.platform.dma_write_barrier();
    }

    /// Enable bus mastering for DMA and message-signalled interrupts.
    ///
    /// # Safety
    ///
    /// Every address the function can use must refer to memory it may access,
    /// including addresses left by a previous owner. Keep those allocations
    /// valid until the device returns them or [`Function::stop_dma`] confirms
    /// that DMA has stopped. Dropping `Function` alone does not stop DMA.
    pub unsafe fn start_dma(&mut self) {
        self.change_command(|command| command | Command::BUS_MASTER_ENABLE);
    }

    /// Disable bus mastering and read the command register back.
    ///
    /// A `false` result means the function may still access memory. Retain
    /// its DMA allocations until it is safe to reclaim them.
    pub fn stop_dma(&mut self) -> bool {
        self.change_command(|command| command.difference(Command::BUS_MASTER_ENABLE));
        // On PCI, the answer to a read can't overtake what the function
        // wrote before it, so once this returns, those writes have landed.
        !self.command().contains(Command::BUS_MASTER_ENABLE)
    }

    fn command(&self) -> Command {
        Command::from_bits_retain(self.config(COMMAND_STATUS) as u16)
    }

    /// Changes the command register. Private, since it can start DMA.
    fn change_command(&mut self, change: impl FnOnce(Command) -> Command) {
        // Write zeros in the status half. Replaying the bits we read would
        // clear any write-one-to-clear errors the device has reported.
        let command = u32::from(change(self.command()).bits());
        // SAFETY: This doesn't move the function in memory, and only
        // `start_dma`, whose caller has answered for it, turns on DMA.
        unsafe {
            self.platform
                .config_write(self.address, COMMAND_STATUS, command)
        };
    }
}

/// A register layout suitable for [`Function::registers`].
///
/// # Safety
///
/// Every bit pattern the device can produce must be valid for this type.
/// Use a stable layout such as `#[repr(C)]` with volatile register fields.
/// The driver must separately verify the meaning of the registers it maps.
pub unsafe trait Registers {}

// SAFETY: It's all integers.
unsafe impl Registers for MsixEntry {}

/// Writes a 64-bit address to a pair of 32-bit registers, the lower half
/// first. Not every device takes it in one access.
pub fn write_address(registers: UniqueMmioPointer<'_, [ReadPureWrite<u32>; 2]>, address: u64) {
    let [mut low, mut high] = registers.split();
    low.write(address as u32);
    high.write((address >> 32) as u32);
}

/// The single consumer of a function's MSI-X signal.
pub struct Interrupt(&'static IrqSignal);

impl Interrupt {
    /// Call `service` immediately and again on each wakeup until it fails.
    ///
    /// Several interrupts can coalesce into one pending signal. Recheck
    /// device state and drain all available work on each call. An interrupt
    /// arriving during a call leaves the signal pending for another pass.
    ///
    /// # Cancellation safety
    ///
    /// Dropping the future stops polling. Calling `serve` again checks the
    /// device immediately. Dropping the [`Interrupt`] clears the registered
    /// waker but does not disable the hardware or recycle the vector.
    pub async fn serve<E>(&mut self, mut service: impl FnMut() -> Result<(), E>) -> E {
        loop {
            if let Err(error) = service() {
                return error;
            }
            self.0.wait().await;
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        self.0.clear_waker();
    }
}
