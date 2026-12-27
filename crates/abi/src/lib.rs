//! The interfaces between the wasmos kernel and its wasm guests.
//!
//! The kernel defines these host functions and the guest library imports
//! them. Guests declare imports with attributes, which need string literals,
//! so `wlib` checks its literals against these constants with [`same`].
#![no_std]

pub mod boot;

/// The wasm import module the host functions live in.
pub const MODULE: &str = "host";

/// `wasmos_print(ptr: i32, len: i32)`: writes `len` bytes of UTF-8 text,
/// starting at `ptr` in the guest's `memory` export, to the kernel log.
pub const PRINT: &str = "wasmos_print";

/// Maximum byte length of one raw print import. Larger requests trap.
pub const MAX_PRINT_BYTES: usize = 4096;

/// `wasmos_sleep(ticks: i64)`: returns once at least `ticks` full timer
/// periods (about 10 ms each under QEMU, not calibrated) have passed. The
/// guest is suspended meanwhile, so the rest of the kernel runs.
pub const SLEEP: &str = "wasmos_sleep";

/// The function every guest exports and the kernel calls to run it:
/// `main()`, taking and returning nothing.
pub const ENTRY: &str = "main";

/// Compares two strings at compile time, for checking import attributes.
pub const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}
