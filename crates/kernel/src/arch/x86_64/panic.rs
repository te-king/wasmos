#[cfg(not(test))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    crate::logging::log_panic(format_args!(
        "Kernel panic at: {info:?}\n{}\n",
        wasmos_abi::boot::FAILED
    ));
    super::fail()
}
