//! The standard library for wasmos guests.

use wasmos_abi as abi;

/// Raw host imports. Prefer the safe wrappers in the crate root.
pub mod sys {
    #[link(wasm_import_module = "host")]
    unsafe extern "C" {
        /// Writes `len` bytes of UTF-8 text starting at `ptr` to the kernel
        /// log. The kernel traps the guest if the range is out of bounds or
        /// isn't valid UTF-8, or if `len` exceeds `wasmos_abi::MAX_PRINT_BYTES`.
        pub fn wasmos_print(ptr: *const u8, len: usize);

        /// Returns once at least `ticks` full timer periods have passed.
        pub fn wasmos_sleep(ticks: u64);
    }
}

// Import and export attributes need string literals, so check them against
// the ABI.
const _: () = assert!(matches!(abi::MODULE.as_bytes(), b"host"));
const _: () = assert!(matches!(abi::PRINT.as_bytes(), b"wasmos_print"));
const _: () = assert!(matches!(abi::SLEEP.as_bytes(), b"wasmos_sleep"));
const _: () = assert!(matches!(abi::ENTRY.as_bytes(), b"main"));

/// Makes `main`, a `fn()`, the guest's entry point: the function the kernel
/// calls to run it, exported as `wasmos_abi::ENTRY` with the C ABI.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(export_name = "main")]
        pub extern "C" fn __wasmos_entry() {
            $main()
        }
    };
}

/// Writes `text` to the kernel log.
pub fn print(mut text: &str) {
    while !text.is_empty() {
        let (piece, rest) = text.split_at(text.floor_char_boundary(abi::MAX_PRINT_BYTES));
        text = rest;
        // SAFETY: `piece` is valid UTF-8 and its `len` bytes at `ptr` stay valid
        // for the call, which is all the host reads.
        unsafe { sys::wasmos_print(piece.as_ptr(), piece.len()) }
    }
}

/// Returns once at least `ticks` full timer periods (about 10 ms each under
/// QEMU, not calibrated) have passed.
pub fn sleep(ticks: u64) {
    // SAFETY: The host function takes any number of ticks.
    unsafe { sys::wasmos_sleep(ticks) }
}

/// Formats its arguments and writes them to the kernel log.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::print(&::std::format!($($arg)*))
    };
}

/// Like [`print!`], followed by a newline.
#[macro_export]
macro_rules! println {
    () => {
        $crate::print("\n")
    };
    ($($arg:tt)*) => {
        $crate::print(&::std::format!("{}\n", ::std::format_args!($($arg)*)))
    };
}
