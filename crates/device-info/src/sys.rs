cfg_if::cfg_if! {
    if #[cfg(target_os = "android")] {
        mod android;
        pub(crate) use android::*;
    } else if #[cfg(target_os = "ios")] {
        mod apple;
        mod ios;
        pub(crate) use ios::*;
    } else if #[cfg(target_os = "macos")] {
        mod apple;
        mod macos;
        pub(crate) use macos::*;
    } else if #[cfg(target_os = "windows")] {
        mod windows;
        pub(crate) use windows::*;
    } else if #[cfg(all(target_os = "linux", not(target_env = "ohos")))] {
        mod linux;
        pub(crate) use linux::*;
    } else {
        pub(crate) fn get() -> crate::DeviceInfo {
            crate::DeviceInfo::default()
        }
    }
}
