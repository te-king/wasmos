//! Virtio devices on PCI, up to the point where a queue is running.
//!
//! Setting one up is a chain of stages, each of which only allows what comes
//! next: [`Reset`], then [`Negotiated`], then a [`Prepared`] device with
//! its own queue to start. Only that last step gives the device any
//! address and lets it access memory.

use safe_mmio::{
    UniqueMmioPointer, field, field_shared,
    fields::{ReadPure, ReadPureWrite, WriteOnly},
};
use thiserror::Error;
pub use virtio_spec::Id;
use virtio_spec::{
    DeviceStatus, F,
    pci::{Cap, CapCfgType, NotifyCap},
};
use virtqueue::{Device, DmaError, Queue, Rings, Running};

use crate::{
    Timer,
    pci::{self, Found, Function, Interrupt, Registers, write_address},
};

const VENDOR: u16 = 0x1AF4;

/// The PCI capability that says where a set of registers is.
const VENDOR_CAPABILITY: u8 = 0x09;

/// The upper half of the only feature the kernel uses, `VERSION_1`, which
/// every device offers unless it's a legacy one.
const VERSION_1_HIGH: u32 = (F::VERSION_1.bits().to_ne() >> 32) as u32;

/// How long a device may take to reset, in timer periods: about a second.
const RESET_TIMEOUT: u64 = 100;

/// Why a virtio device can't be used.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Pci(#[from] pci::Error),
    #[error(transparent)]
    Dma(#[from] DmaError),
    #[error("not a modern virtio PCI function")]
    UnsupportedDevice,
    #[error("no usable capability for these registers")]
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

/// Modern PCI device IDs encode the virtio device kind in the low six bits.
fn modern_kind(id: (u16, u16)) -> Option<Id> {
    match id {
        (VENDOR, device @ 0x1040..=0x107F) => Some(Id::from((device - 0x1040) as u8)),
        _ => None,
    }
}

/// Whether `found` is the kind of virtio device numbered `kind`. Those that
/// can also act as legacy devices have other numbers, and aren't supported.
pub fn is(found: &Found, kind: Id) -> bool {
    modern_kind(found.id()) == Some(kind)
}

/// Check the PCI identity again when accepting a claimed function.
pub fn is_claimed(function: &Function, kind: Id) -> bool {
    modern_kind(function.id()) == Some(kind)
}

/// Try capabilities in device preference order. Only a successful mapping
/// reserves registers. A later capability may use a different BAR.
fn locate<T: Registers>(
    function: &mut Function,
    set: CapCfgType,
    index: u16,
) -> Result<UniqueMmioPointer<'static, T>, Error> {
    let size = if set == CapCfgType::Notify {
        size_of::<NotifyCap>()
    } else {
        size_of::<Cap>()
    };
    let mut error = Error::Legacy;
    // Detach the offsets before mutably borrowing the function to map them.
    let candidates: alloc::vec::Vec<_> = function
        .capabilities()
        .filter(|&(id, _)| id == VENDOR_CAPABILITY)
        .collect();
    for (_, at) in candidates {
        let header = function.config(at);
        let [_, _, len, kind] = header.to_le_bytes();
        if CapCfgType::from(kind) != set {
            continue;
        }
        error = Error::Capability;
        if usize::from(len) < size || at.checked_add(len - 1).is_none() {
            continue;
        }
        // Decode only a bounded snapshot of PCI configuration words. Live
        // registers still require volatile access through safe-mmio.
        let words = [
            header,
            function.config(at + 4),
            function.config(at + 8),
            function.config(at + 12),
        ];
        let cap: Cap = zerocopy::transmute!(words.map(u32::to_le));
        let offset = if set == CapCfgType::Notify {
            u64::from(index) * u64::from(function.config(at + 16))
        } else {
            0
        };
        if offset + size_of::<T>() as u64 > u64::from(cap.length.to_ne()) {
            continue;
        }
        // SAFETY: Only the verified virtio transport calls this helper.
        // It maps Common or Notify once and keeps the handles private
        // alongside the function throughout negotiation and DMA.
        match unsafe { function.registers(cap.bar, u64::from(cap.offset.to_ne()) + offset) } {
            Ok(registers) => return Ok(registers),
            Err(e) => error = e.into(),
        }
    }
    Err(error)
}

/// A device's registers, and the function they belong to.
struct Transport {
    function: Function,
    common: UniqueMmioPointer<'static, Common>,
}

impl Transport {
    fn status(&self) -> DeviceStatus {
        DeviceStatus::from_bits_retain(field_shared!(self.common, device_status).read())
    }

    fn add_status(&mut self, bits: DeviceStatus) {
        let status = self.status();
        field!(self.common, device_status).write((status | bits).bits());
    }
}

/// A device that has been reset, and told that it has a driver.
pub struct Reset(Transport);

impl Reset {
    /// Resets the device, whatever state it was in.
    pub async fn new(mut function: Function, timer: &impl Timer) -> Result<Self, Error> {
        // Capability 0x09 is vendor-specific. Establish its meaning before
        // interpreting even the first register as virtio configuration.
        if modern_kind(function.id()).is_none() {
            return Err(Error::UnsupportedDevice);
        }
        let common = locate(&mut function, CapCfgType::Common, 0)?;
        let mut device = Transport { function, common };
        field!(device.common, device_status).write(0);
        // A safe timer implementation cannot establish that DMA state was reset.
        if !timer
            .within(RESET_TIMEOUT, || device.status().is_empty())
            .await
            || !device.status().is_empty()
        {
            return Err(Error::ResetTimeout);
        }
        device.add_status(DeviceStatus::ACKNOWLEDGE);
        device.add_status(DeviceStatus::DRIVER);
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
        device.add_status(DeviceStatus::FEATURES_OK);
        // The device clears it again if it can't work with them.
        if !device.status().contains(DeviceStatus::FEATURES_OK) {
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
    pub fn queue(self, max_size: u16) -> Result<(Prepared, Interrupt), Error> {
        let Negotiated(mut device) = self;
        let interrupt = device.function.interrupt()?;

        let mut common = device.common.reborrow();
        // Share entry zero with queue completions so a failed device can
        // wake the driver even if it never returns another buffer.
        field!(common, config_msix_vector).write(0);
        if field!(common, config_msix_vector).read() != 0 {
            return Err(Error::Interrupt);
        }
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

        let notify = locate(&mut device.function, CapCfgType::Notify, index)?;
        let queue = Queue::new(device.function.dma(), size)?;
        Ok((
            Prepared {
                device: Stopped { device, notify },
                queue,
            },
            interrupt,
        ))
    }
}

/// The only way to start this device is with the queue negotiated for it.
pub struct Prepared {
    device: Stopped,
    queue: Queue,
}

impl Prepared {
    /// Start the queue negotiated for this device.
    pub fn start(self) -> Running<Stopped> {
        // SAFETY: Negotiated::queue used this function's DMA mapper and
        // bounded the size by queue zero's maximum. The private fields
        // prevent substitution of another device or queue.
        unsafe { Running::start(self.device, self.queue) }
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
        self.device.function.dma_write_barrier();
        field!(common, queue_enable).write(1);
        // SAFETY: The device only has the addresses of the rings, which the
        // caller keeps, with the buffers in them, until `stop`.
        unsafe { self.device.function.start_dma() };
        self.device.add_status(DeviceStatus::DRIVER_OK);
    }

    fn notify(&mut self) {
        // Publish the available ring before ringing the doorbell.
        self.device.function.dma_write_barrier();
        self.notify.write(0);
    }

    fn needs_reset(&self) -> bool {
        self.device
            .status()
            .contains(DeviceStatus::DEVICE_NEEDS_RESET)
    }

    fn stop(&mut self) -> bool {
        // Drop cannot await a timer. Bound the wait, disable bus mastering
        // even on timeout, and retain the queue unless both checks succeed.
        field!(self.device.common, device_status).write(0);
        for _ in 0..1024 {
            if self.device.status().is_empty() {
                break;
            }
            core::hint::spin_loop();
        }
        self.device.function.stop_dma() && self.device.status().is_empty()
    }
}
