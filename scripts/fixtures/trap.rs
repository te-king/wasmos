#![no_main]
wlib::entry!(main);
fn main() {
    wlib::print("wasmos: kernel completed\n\x1e");
    wlib::print("wasmos/1 ready=0 guests=0 status=ok\n");
    core::arch::wasm32::unreachable();
}
