cfg_if::cfg_if! {
    if #[cfg(target_os = "macos")] {
        mod macos;
        pub(crate) use macos::{has_dock_icon, TrayIcon};
    } else if #[cfg(target_os = "windows")] {
        mod windows;
        pub(crate) use windows::TrayIcon;
    } else if #[cfg(all(target_os = "linux", not(target_env = "ohos")))] {
        mod linux;
        pub(crate) use linux::TrayIcon;
    } else {
        mod unsupported;
        pub(crate) use unsupported::TrayIcon;
    }
}
