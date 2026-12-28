#![no_main]
wlib::entry!(main);
fn main() {
    wlib::println!("Hello, world!");
    wlib::sleep(50_000);
    wlib::println!("Slept for 50000 ticks");
}
