cfg_if::cfg_if! {
    if #[cfg(any(target_os = "ios", target_os = "macos"))] {
        mod apple;
        pub(crate) use apple::{on_app_exit, opens_this_app, register};
    } else if #[cfg(target_os = "android")] {
        mod android;
        pub(crate) use android::{on_app_exit, opens_this_app, register};
    } else if #[cfg(target_os = "windows")] {
        mod windows;
        pub(crate) use windows::{on_app_exit, opens_this_app, register};
    } else if #[cfg(all(target_os = "linux", not(target_env = "ohos")))] {
        mod linux;
        pub(crate) use linux::{on_app_exit, opens_this_app, register};
    } else {
        mod unsupported;
        pub(crate) use unsupported::{on_app_exit, opens_this_app, register};
    }
}
