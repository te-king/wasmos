//! The kernel's Embassy time driver. Only the bootstrap CPU supplies ticks.
//! The nominal frequency is 100 Hz on QEMU, without hardware calibration.
//! Use tick counts for deadlines, including the guest sleep ABI.
//!
//! Poll timers with Embassy executor wakers on any CPU. Each task provides
//! storage for its earliest deadline. The interrupt handler only advances
//! the clock and signals its single consumer, which dispatches due tasks.
#![no_std]

use core::{
    convert::Infallible,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Waker,
};
use embassy_futures::select::{Either, select};
pub use embassy_time::TICK_HZ;
use embassy_time::{Instant, Timer as Alarm};
use embassy_time_driver::Driver;
use embassy_time_queue_utils::queue_integrated::Queue;
use kernel_interrupts::{IrqContext, IrqSignal};
use spin::Mutex;

struct TimeDriver {
    ticks: AtomicU64,
    signal: IrqSignal,
    // A task's timer item can only belong to one integrated queue. All
    // executors share this driver and only task code takes the lock.
    waiting: Mutex<Queue>,
}

embassy_time_driver::time_driver_impl!(static DRIVER: TimeDriver = TimeDriver::new());

impl TimeDriver {
    const fn new() -> Self {
        Self {
            ticks: AtomicU64::new(0),
            signal: IrqSignal::new(),
            waiting: Mutex::new(Queue::new()),
        }
    }

    fn advance(&self) {
        self.ticks.fetch_add(1, Ordering::Release);
        self.signal.raise();
    }

    async fn dispatch(&self) -> Infallible {
        loop {
            self.signal.wait().await;
            // Embassy wakes tasks under the lock. The kernel's __pender
            // only signals the owning CPU and must never poll inline.
            self.waiting.lock().next_expiration(self.now());
        }
    }
}

impl Driver for TimeDriver {
    fn now(&self) -> u64 {
        self.ticks.load(Ordering::Acquire)
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        let mut waiting = self.waiting.lock();
        // Check under the lock so a tick served during registration isn't lost.
        if at <= self.now() {
            drop(waiting);
            waker.wake_by_ref();
        } else {
            // The periodic interrupt already supplies the next tick.
            waiting.schedule_wake(at, waker);
        }
    }
}

/// Called by the platform timer interrupt handler.
pub fn tick(_ctx: &IrqContext<'_>) {
    DRIVER.advance();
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
        match select(work(&TIMER), DRIVER.dispatch()).await {
            Either::First(output) => output,
            Either::Second(never) => match never {},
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
    fn sleep(&self, periods: u64) -> impl Future<Output = ()> {
        Timer::sleep(self, periods)
    }

    fn within(&self, periods: u64, done: impl Fn() -> bool) -> impl Future<Output = bool> {
        Timer::within(self, periods, done)
    }
}

#[cfg(test)]
mod tests;
