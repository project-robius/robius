#![doc = include_str!("../README.md")]

mod names;
#[cfg(any(target_os = "windows", all(target_os = "linux", not(target_env = "ohos"))))]
mod pc;
mod sys;

/// What a device's model and operating system are.
///
/// A part is `None` if the device doesn't tell it, e.g., the model of a PC that somebody built from parts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DeviceInfo {
    /// The name that people know the model by, e.g., "iPhone 17 Pro", "Samsung Galaxy S25",
    /// "MacBook Pro (14-inch, M5 Pro)", or "Lenovo ThinkPad X1 Carbon Gen 10".
    ///
    /// It starts with the brand, except for Apple's. If a device only knows its [`model_code`](Self::model_code),
    /// this is the brand and that code, e.g., "Nothing A065".
    pub model_name: Option<String>,
    /// What the maker calls the model in its own systems, e.g., "iPhone18,1", "SM-S931B", "Mac17,9", or "21CBCTO1WW".
    ///
    /// Many models have no such code, and then this is their name, e.g., "Pixel 9".
    pub model_code: Option<String>,
    /// The company that made the device, e.g., "Apple", "Samsung", or "Dell".
    pub manufacturer: Option<String>,
    /// "macOS", "iOS", "iPadOS", "Android", "Windows", or the name of the Linux distribution, e.g., "Ubuntu".
    pub os_name: Option<String>,
    /// The version that people know the operating system by, e.g., "27.2" for iOS, "16" for Android,
    /// "11" for Windows, or "24.04" for Ubuntu.
    pub os_version: Option<String>,
}

/// Gets the model and the operating system of the device that the app runs on.
///
/// Any thread can call this. It asks the system again each time, so keep the result if you need it often.
pub fn get() -> DeviceInfo {
    sys::get()
}
