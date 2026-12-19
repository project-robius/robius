//! Picks this platform's backend. Every backend has the items `unsupported.rs` documents,
//! with the same signatures and meanings.

cfg_if::cfg_if! {
    if #[cfg(target_os = "android")] {
        mod android;
        pub(crate) use android::*;
    } else if #[cfg(any(target_os = "ios", target_os = "macos"))] {
        mod apple;
        pub(crate) use apple::*;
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
