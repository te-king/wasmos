//! Virtio devices on PCI, up to the point where a queue is running.
//!
//! Setting one up is a chain of stages, each of which only allows what comes
//! next: [`Reset`], then [`Negotiated`], then a [`Stopped`] device for
//! `virtqueue::Running` to start. Only that last step gives the device any
//! address and lets it access memory.

use safe_mmio::{
    UniqueMmioPointer, field, field_shared,
    fields::{ReadPure, ReadPureWrite, WriteOnly},
};
use thiserror::Error;
use virtqueue::{Device, DmaError, Queue, Rings};

use crate::{
    Timer,
    pci::{self, Found, Function, Interrupt, Registers, write_address},
};

const VENDOR: u16 = 0x1AF4;

/// The PCI capability that says where a set of registers is.
const VENDOR_CAPABILITY: u8 = 0x09;
// The sets, by the fourth byte of the capability.
const COMMON: u8 = 1;
const NOTIFY: u8 = 2;

// Bits of the device status.
const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;

/// The upper half of the only feature the kernel uses, `VERSION_1`, which
/// every device offers unless it's a legacy one.
const VERSION_1_HIGH: u32 = 1;

/// Stands for no interrupt.
const NO_VECTOR: u16 = 0xFFFF;

/// How long a device may take to reset, in timer periods: about a second.
const RESET_TIMEOUT: u64 = 100;

/// Why a virtio device can't be used.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Pci(#[from] pci::Error),
    #[error(transparent)]
    Dma(#[from] DmaError),
    #[error("one of its capabilities is too short")]
    Capability,
    #[error("it's a legacy virtio device")]
    Legacy,
    #[error("it didn't reset")]
    ResetTimeout,
    #[error("it refused its features")]
    Features,
    #[error("it has no usable queue")]
    NoQueue,
    #[error("it refused its interrupt")]
    Interrupt,
}

/// The registers that every kind of virtio device has.
#[repr(C)]
struct Common {
    device_feature_select: ReadPureWrite<u32>,
    device_feature: ReadPure<u32>,
    driver_feature_select: ReadPureWrite<u32>,
    driver_feature: ReadPureWrite<u32>,
    config_msix_vector: ReadPureWrite<u16>,
    num_queues: ReadPure<u16>,
    device_status: ReadPureWrite<u8>,
    config_generation: ReadPure<u8>,
    // The rest are those of the queue that `queue_select` names.
    queue_select: ReadPureWrite<u16>,
    queue_size: ReadPureWrite<u16>,
    queue_msix_vector: ReadPureWrite<u16>,
    queue_enable: ReadPureWrite<u16>,
    queue_notify_off: ReadPure<u16>,
    queue_descriptors: [ReadPureWrite<u32>; 2],
    queue_available: [ReadPureWrite<u32>; 2],
    queue_used: [ReadPureWrite<u32>; 2],
}

const _: () = assert!(size_of::<Common>() == 56);

// SAFETY: It's all integers.
unsafe impl Registers for Common {}

/// Where a queue is notified.
type Notify = WriteOnly<u16>;

// SAFETY: It's an integer.
unsafe impl Registers for Notify {}

/// Whether `found` is the kind of virtio device numbered `kind`. Those that
/// can also act as legacy devices have other numbers, and aren't supported.
pub fn is(found: &Found, kind: u16) -> bool {
    found.id() == (VENDOR, 0x1040 + kind)
}

/// Where a capability says a set of registers is.
struct Location {
    bar: u8,
    offset: u64,
    len: u64,
    /// Where the capability itself is.
    capability: u8,
}

/// Finds the capability for a set of registers, which must be at least
/// `size` bytes long.
fn locate(function: &Function, set: u8, size: u8) -> Result<Location, Error> {
    let (capability, len) = function
        .capabilities()
        .filter(|&(id, _)| id == VENDOR_CAPABILITY)
        .map(|(_, at)| (at, function.config(at).to_le_bytes()))
        .find_map(|(at, [_, _, len, kind])| (kind == set).then_some((at, len)))
        .ok_or(Error::Legacy)?;
    if len < size || capability.checked_add(size - 1).is_none() {
        return Err(Error::Capability);
    }
    Ok(Location {
        bar: function.config(capability + 4) as u8,
        offset: function.config(capability + 8).into(),
        len: function.config(capability + 12).into(),
        capability,
    })
}

/// A device's registers, and the function they belong to.
struct Transport {
    function: Function,
    common: UniqueMmioPointer<'static, Common>,
}

impl Transport {
    fn status(&self) -> u8 {
        field_shared!(self.common, device_status).read()
    }

    fn add_status(&mut self, bits: u8) {
        let status = self.status();
        field!(self.common, device_status).write(status | bits);
    }
}

/// A device that has been reset, and told that it has a driver.
pub struct Reset(Transport);

impl Reset {
    /// Resets the device, whatever state it was in.
    pub async fn new(mut function: Function, timer: &impl Timer) -> Result<Self, Error> {
        let location = locate(&function, COMMON, 16)?;
        if location.len < size_of::<Common>() as u64 {
            return Err(Error::Capability);
        }
        let common = function.registers(location.bar, location.offset)?;
        let mut device = Transport { function, common };
        field!(device.common, device_status).write(0);
        if !timer.within(RESET_TIMEOUT, || device.status() == 0).await {
            return Err(Error::ResetTimeout);
        }
        device.add_status(ACKNOWLEDGE);
        device.add_status(DRIVER);
        Ok(Reset(device))
    }

    /// Settles which features to use: only that it isn't a legacy device.
    pub fn negotiate(self) -> Result<Negotiated, Error> {
        let Reset(mut device) = self;
        let mut common = device.common.reborrow();
        field!(common, device_feature_select).write(1);
        if field!(common, device_feature).read() & VERSION_1_HIGH == 0 {
            return Err(Error::Legacy);
        }
        for (half, features) in [(0, 0), (1, VERSION_1_HIGH)] {
            field!(common, driver_feature_select).write(half);
            field!(common, driver_feature).write(features);
        }
        device.add_status(FEATURES_OK);
        // The device clears it again if it can't work with them.
        if device.status() & FEATURES_OK == 0 {
            return Err(Error::Features);
        }
        Ok(Negotiated(device))
    }
}

/// A device whose features are settled.
pub struct Negotiated(Transport);

impl Negotiated {
    /// Makes a queue for the device's queue 0, with at most `max_size`
    /// descriptors, and gives it an interrupt.
    pub fn queue(self, max_size: u16) -> Result<(Stopped, Queue, Interrupt), Error> {
        let Negotiated(mut device) = self;
        let interrupt = device.function.interrupt()?;

        let mut common = device.common.reborrow();
        field!(common, config_msix_vector).write(NO_VECTOR);
        field!(common, queue_select).write(0);
        // A device's size should be a power of two already.
        let size = field!(common, queue_size)
            .read()
            .min(max_size)
            .checked_ilog2()
            .map(|log| 1 << log)
            .ok_or(Error::NoQueue)?;
        field!(common, queue_msix_vector).write(0);
        if field!(common, queue_msix_vector).read() != 0 {
            return Err(Error::Interrupt);
        }
        let index = field!(common, queue_notify_off).read();

        let location = locate(&device.function, NOTIFY, 20)?;
        let multiplier = device.function.config(location.capability + 16);
        let offset = u64::from(index) * u64::from(multiplier);
        if offset + size_of::<Notify>() as u64 > location.len {
            return Err(Error::NoQueue);
        }
        let notify = device
            .function
            .registers(location.bar, location.offset + offset)?;
        let queue = Queue::new(device.function.dma(), size)?;
        Ok((Stopped { device, notify }, queue, interrupt))
    }
}

/// A device that's ready to be started on a queue.
pub struct Stopped {
    device: Transport,
    notify: UniqueMmioPointer<'static, Notify>,
}

// SAFETY: The device was reset, so it's only given the rings' addresses, and
// learns the buffers' from those. It can only access memory from when `start`
// turns on DMA until `stop_dma` returns true.
unsafe impl Device for Stopped {
    unsafe fn start(&mut self, rings: Rings) {
        let mut common = self.device.common.reborrow();
        field!(common, queue_size).write(rings.size);
        write_address(field!(common, queue_descriptors), rings.descriptors);
        write_address(field!(common, queue_available), rings.available);
        write_address(field!(common, queue_used), rings.used);
        field!(common, queue_enable).write(1);
        // SAFETY: The device only has the addresses of the rings, which the
        // caller keeps, with the buffers in them, until `stop`.
        unsafe { self.device.function.start_dma() };
        self.device.add_status(DRIVER_OK);
    }

    fn notify(&mut self) {
        // The index of the queue.
        self.notify.write(0);
    }

    fn stop(&mut self) -> bool {
        let stopped = self.device.function.stop_dma();
        field!(self.device.common, device_status).write(0);
        stopped
    }
}
