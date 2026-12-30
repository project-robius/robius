//! Prints the device's model and operating system.

fn main() {
    println!("{:#?}", robius_device_info::get());
}
