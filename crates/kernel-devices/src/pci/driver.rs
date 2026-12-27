//! Bind compiled-in PCI drivers to the functions discovered at boot.

use alloc::{boxed::Box, vec::Vec};
use core::{fmt::Arguments, pin::Pin};

use embassy_futures::select::select_slice;

use super::{Address, Found, Function};
use crate::Timer;

/// A line of diagnostic output, consumed synchronously.
pub type Log = fn(Arguments<'_>);

/// One implementation per driver. Matching is read-only. Only the selected
/// driver gets a claimed function and may start its device.
pub trait Driver {
    const NAME: &'static str;
    type Error: core::error::Error + 'static;

    fn supports(found: &Found) -> bool;

    fn run(
        function: Function,
        timer: &impl Timer,
        log: Log,
    ) -> impl Future<Output = Result<(), Self::Error>>;
}

/// Keep the address as well as the cause when several devices use one driver.
#[derive(Debug, thiserror::Error)]
#[error("{driver} at {address}: {source}")]
pub struct Error {
    pub address: Address,
    pub driver: &'static str,
    #[source]
    pub source: Box<dyn core::error::Error>,
}

type Task<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;

/// A table entry erases the concrete driver's future type. Allocate only
/// for matched functions, never for each candidate during enumeration.
pub struct Registration<T> {
    name: &'static str,
    supports: fn(&Found) -> bool,
    start: fn(Found, &T, Log) -> Task<'_>,
}

impl<T: Timer> Registration<T> {
    pub const fn new<D: Driver>() -> Self {
        Self {
            name: D::NAME,
            supports: D::supports,
            start: |found, timer, log| {
                Box::pin(async move {
                    let address = found.address;
                    D::run(found.claim(), timer, log)
                        .await
                        .map_err(|source| Error {
                            address,
                            driver: D::NAME,
                            source: Box::new(source),
                        })
                })
            },
        }
    }
}

/// Select the first matching registration for each function. Finish scanning
/// before any claims can change configuration space. Unmatched functions
/// stay untouched. Run all matches concurrently on the calling executor.
pub async fn run<T: Timer>(
    devices: impl IntoIterator<Item = Found>,
    drivers: &[Registration<T>],
    timer: &T,
    log: Log,
) -> Result<(), Error> {
    let mut tasks = Vec::new();
    for found in devices {
        log(format_args!("pci: {found}"));
        if let Some(driver) = drivers.iter().find(|d| (d.supports)(&found)) {
            log(format_args!("pci: {} -> {}", found.address, driver.name));
            tasks.push((driver.start)(found, timer, log));
        }
    }

    // Keep serving the other devices if one fails. Moving a pinned box
    // only moves the pointer. Never poll a completed task again.
    let mut outcome = Ok(());
    while !tasks.is_empty() {
        let (result, index) = select_slice(Pin::new(tasks.as_mut_slice())).await;
        drop(tasks.swap_remove(index));
        outcome = outcome.and(result);
    }
    outcome
}
