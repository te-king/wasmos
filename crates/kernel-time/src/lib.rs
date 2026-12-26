//! The kernel's Embassy time driver. Only the bootstrap CPU supplies ticks.
//! The nominal frequency is 100 Hz on QEMU, without hardware calibration.
//! Use tick counts for deadlines, including the guest sleep ABI.
//!
//! Timer futures run in task context. The interrupt handler only advances
//! the clock and signals its single consumer. That consumer wakes tasks on
//! any CPU, outside the queue lock.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::{
    convert::Infallible,
    pin::pin,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Waker,
};
use embassy_time::{Instant, Timer as Alarm};
use embassy_time_driver::Driver;
use futures_util::future::{Either, select};
use kernel_interrupts::{IrqContext, IrqSignal};
use spin::Mutex;

struct TimeDriver {
    ticks: AtomicU64,
    signal: IrqSignal,
    // Only tasks take this lock. Neither the IRQ nor its waker needs it.
    waiting: Mutex<Vec<(u64, Waker)>>,
}

embassy_time_driver::time_driver_impl!(static DRIVER: TimeDriver = TimeDriver::new());

impl TimeDriver {
    const fn new() -> Self {
        Self {
            ticks: AtomicU64::new(0),
            signal: IrqSignal::new(),
            waiting: Mutex::new(Vec::new()),
        }
    }

    fn advance(&self, ctx: &impl kernel_interrupts::Context) {
        self.ticks.fetch_add(1, Ordering::Release);
        self.signal.raise(ctx);
    }

    async fn dispatch(&self) -> Infallible {
        let mut ready = Vec::new();
        loop {
            self.signal.wait().await;
            let now = self.now();
            ready.extend(self.waiting.lock().extract_if(.., |(at, _)| *at <= now));
            for (_, waker) in ready.drain(..) {
                waker.wake();
            }
        }
    }
}

impl Driver for TimeDriver {
    fn now(&self) -> u64 {
        self.ticks.load(Ordering::Acquire)
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        // Cloning, dropping or waking a waker can re-enter the driver.
        let wake = waker.clone();
        let mut waiting = self.waiting.lock();
        // Check under the lock so a tick served during registration isn't lost.
        if at <= self.now() {
            drop(waiting);
            wake.wake();
        } else if let Some((deadline, _)) = waiting.iter_mut().find(|(_, w)| w.will_wake(&wake)) {
            // Embassy registers tasks, not individual sleeps. When the first
            // expires, polling the task registers its remaining timers again.
            // Cancellation can leave one harmless early wake for the task.
            *deadline = (*deadline).min(at);
        } else {
            waiting.push((at, wake));
        }
    }
}

/// Called by the platform timer interrupt handler.
pub fn tick(ctx: &IrqContext<'_>) {
    DRIVER.advance(ctx);
}

/// Timer ticks since startup.
pub fn now() -> u64 {
    Instant::now().as_ticks()
}

/// The unique consumer of timer interrupts.
pub struct Clock(());

impl Clock {
    /// Claim the service once at platform clock startup.
    pub fn take() -> Option<Self> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        (!TAKEN.swap(true, Ordering::Relaxed)).then_some(Self(()))
    }

    /// Run the timer service until the kernel finishes. The static handle
    /// lets work on other CPUs sleep while this service runs.
    pub async fn serve<T>(self, work: impl AsyncFnOnce(&'static Timer) -> T) -> T {
        static TIMER: Timer = Timer(());
        match select(pin!(work(&TIMER)), pin!(DRIVER.dispatch())).await {
            Either::Left((output, _)) => output,
            Either::Right((never, _)) => match never {},
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        DRIVER.signal.clear_waker();
    }
}

/// A shared handle to the running timer service.
pub struct Timer(());

fn deadline(periods: u64) -> u64 {
    // The current partial period doesn't count. Guests can request any
    // u64, so saturate rather than overflowing into an early completion.
    now().saturating_add(periods).saturating_add(1)
}

impl Timer {
    /// Wait for at least `periods` full timer periods.
    pub fn sleep(&self, periods: u64) -> impl Future<Output = ()> + use<> {
        Alarm::at(Instant::from_ticks(deadline(periods)))
    }

    /// Wait for the next tick.
    pub fn next_tick(&self) -> impl Future<Output = ()> + use<> {
        self.sleep(0)
    }

    /// Check immediately and on each tick, including the deadline.
    pub async fn within(&self, periods: u64, done: impl Fn() -> bool) -> bool {
        let end = deadline(periods);
        loop {
            let current = now();
            if done() {
                return true;
            }
            if current >= end {
                return false;
            }
            Alarm::at(Instant::from_ticks(current + 1)).await;
        }
    }
}

impl kernel_devices::Timer for Timer {
    fn within(&self, periods: u64, done: impl Fn() -> bool) -> impl Future<Output = bool> {
        Timer::within(self, periods, done)
    }
}

#[cfg(test)]
mod tests;
