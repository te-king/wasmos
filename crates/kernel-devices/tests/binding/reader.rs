//! Read after startup through the same service that handled the boot check.
use super::*;
use driver_virtio_rng::{Error, Reader, VirtioRng};

fn start<const N: usize>(devices: [&'static Fake; N]) -> driver::Devices<Option<Reader>> {
    let drivers = [Registration::new::<VirtioRng, ()>()];
    let start = pin!(driver::start(devices.map(discover), &drivers, &Now));
    let Poll::Ready(Ok(devices)) = start.poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("fake RNGs should start without waiting");
    };
    devices
}

#[test]
fn no_device_publishes_no_reader() {
    assert!(start([]).first_interface(Option::as_ref).is_none());
}

#[test]
fn selection_skips_devices_without_the_requested_interface() {
    let devices = start([rng()]);
    assert!(devices.first_interface::<Reader>(|_| None).is_none());
    assert!(devices.first_interface(Option::as_ref).is_some());
}

#[test]
fn lower_address_wins_even_when_it_started_last() {
    let high = rng_at(Address::new(0, 0, 2, 0));
    let low = rng();
    let mut devices = start([high, low]);
    let selected = devices.first_interface(Option::as_ref).unwrap();
    assert_eq!(selected.binding.address, low.location);
    assert_eq!(selected.binding.driver, VirtioRng::NAME);
    let mut reader = selected.handle;
    let mut cx = Context::from_waker(Waker::noop());
    let mut dst = [0; 4];
    {
        let mut read = pin!(reader.read_exact(&mut dst));
        let mut buffer = None;
        for part in [b"te", b"st"] {
            assert!(read.as_mut().poll(&mut cx).is_pending());
            // SAFETY: The selected one-slot RNG has the only pending request.
            let ptr = unsafe { complete(low, part, 4) };
            assert_eq!(*buffer.get_or_insert(ptr), ptr);
            assert!(pin!(devices.next_failure()).poll(&mut cx).is_pending());
        }
        assert!(matches!(read.poll(&mut cx), Poll::Ready(Ok(()))));
    }
    assert_eq!(dst, *b"test");
    high.needs_reset();
    assert!(
        matches!(pin!(devices.next_failure()).poll(&mut cx), Poll::Ready(err)
        if err.binding.address == high.location)
    );
    assert_eq!(high.config(COMMAND) & BUS_MASTER, 0);
    assert_ne!(low.config(COMMAND) & BUS_MASTER, 0);
    assert_eq!(
        devices
            .first_interface(Option::as_ref)
            .unwrap()
            .binding
            .address,
        low.location
    );
    drop(devices);
    assert_eq!(low.config(COMMAND) & BUS_MASTER, 0);
    assert!(matches!(
        pin!(reader.read(&mut dst)).poll(&mut cx),
        Poll::Ready(Err(Error::Stopped))
    ));
}

#[test]
fn cancelling_a_live_read_keeps_dma_off_the_destination_and_retry_makes_progress() {
    let fake = rng();
    let mut devices = start([fake]);
    let mut reader = devices.first_interface(Option::as_ref).unwrap().handle;
    let mut cx = Context::from_waker(Waker::noop());
    let mut dst = [0; 4];
    assert!(pin!(reader.read(&mut dst)).poll(&mut cx).is_pending());
    dst.fill(0xAB);
    {
        let mut retry = pin!(reader.read(&mut dst));
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        // SAFETY: The abandoned request still owns the only descriptor.
        unsafe { complete(fake, b"late", 4) };
        assert!(pin!(devices.next_failure()).poll(&mut cx).is_pending());
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        // SAFETY: The retry has now acquired the freed slot.
        unsafe { complete(fake, b"ok", 4) };
        assert!(pin!(devices.next_failure()).poll(&mut cx).is_pending());
        assert!(matches!(retry.poll(&mut cx), Poll::Ready(Ok(2))));
    }
    assert_eq!(dst, [b'o', b'k', 0xAB, 0xAB]);
}

#[test]
fn service_failure_cancels_the_live_read_and_stops_dma() {
    let fake = rng();
    let devices = start([fake]);
    let mut reader = devices.first_interface(Option::as_ref).unwrap().handle;
    let mut dst = [0xAB; 4];
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut run = pin!(drive(devices, reader.read(&mut dst)));
        assert!(run.as_mut().poll(&mut cx).is_pending());
        fake.needs_reset();
        let Poll::Ready(Err(err)) = run.poll(&mut cx) else {
            panic!("expected a service error")
        };
        assert_eq!(err.binding.address, fake.location);
        assert_eq!(err.binding.driver, VirtioRng::NAME);
        assert!(matches!(
            err.source.downcast_ref::<Error>(),
            Some(Error::Broken(virtqueue::Broken::NeedsReset))
        ));
    }
    assert_eq!(dst, [0xAB; 4]);
    assert_eq!(fake.config(COMMAND) & BUS_MASTER, 0);
    assert!(matches!(
        pin!(reader.read(&mut dst)).poll(&mut cx),
        Poll::Ready(Err(Error::Stopped))
    ));
}
