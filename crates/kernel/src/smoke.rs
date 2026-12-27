//! Embedded guest and clock check for the default boot smoke test.

use crate::{log, logln};
use kernel_time::Timer;

pub(super) const WSHELL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WSHELL"));

/// Each shell gets the kernel log and the shared tick clock.
struct Services<'a>(&'a Timer);

impl kernel_wasm::Host for Services<'_> {
    fn print(&self, text: &str) {
        log!("{text}");
    }

    async fn sleep(&self, ticks: u64) {
        self.0.sleep(ticks).await;
    }
}

pub(super) async fn shell(
    program: kernel_wasm::Program,
    timer: &Timer,
) -> Result<(), kernel_wasm::Error> {
    program.run(&Services(timer)).await
}

pub(super) async fn tick_task(timer: &Timer) {
    let mut seen = [0; 3];
    for tick in &mut seen {
        timer.next_tick().await;
        *tick = kernel_time::now();
    }
    logln!("timer: ticks {seen:?}");
}
