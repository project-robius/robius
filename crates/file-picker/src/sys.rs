cfg_if::cfg_if! {
    if #[cfg(target_os = "android")] {
        mod android;
        pub(crate) use android::*;
    } else if #[cfg(target_os = "ios")] {
        mod ios;
        mod new_file;
        mod security_scope;
        pub(crate) use ios::*;
        pub(crate) use security_scope::{from_bookmark, to_bookmark, ScopedAccess};
    } else if #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))] {
        mod desktop;
        mod new_file;
        #[cfg(target_os = "macos")]
        mod security_scope;
        pub(crate) use desktop::*;
        #[cfg(target_os = "macos")]
        pub(crate) use security_scope::{from_bookmark, to_bookmark, ScopedAccess};
    } else {
        mod unsupported;
        pub(crate) use unsupported::*;
    }
}
