cfg_if::cfg_if! {
    if #[cfg(target_os = "macos")] {
        mod macos;
        pub(crate) use macos::*;
    } else if #[cfg(target_os = "windows")] {
        mod windows;
        pub(crate) use windows::*;
    } else if #[cfg(all(target_os = "linux", not(target_env = "ohos")))] {
        mod linux;
        pub(crate) use linux::*;
    } else {
        mod unsupported;
        pub(crate) use unsupported::*;
    }
}
