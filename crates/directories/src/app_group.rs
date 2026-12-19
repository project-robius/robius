//! The directory an app shares with its extensions through an app group.

use std::path::PathBuf;

#[cfg(target_vendor = "apple")]
pub fn app_group_dir(group_id: &str) -> Option<PathBuf> {
    apple::app_group_dir(group_id)
}

// No app groups here: an app's processes all share its normal directories.
#[cfg(not(target_vendor = "apple"))]
pub fn app_group_dir(_group_id: &str) -> Option<PathBuf> {
    None
}

// Raw calls, since objc2 needs a newer Rust than this crate supports.
#[cfg(target_vendor = "apple")]
mod apple {
    use std::ffi::{CStr, OsStr};
    use std::fs;
    use std::io;
    use std::mem;
    use std::os::raw::{c_char, c_long, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr;

    pub type CFTypeRef = *const c_void;
    pub type CFIndex = c_long;
    pub type Boolean = u8;
    type Id = *mut c_void;
    type Sel = *mut c_void;

    pub const UTF8_ENCODING: u32 = 0x0800_0100;
    /// Room for any path the file system can hand back.
    const MAX_PATH_LEN: usize = 4096;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    // NSFileManager's framework.
    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithBytes(
            allocator: CFTypeRef,
            bytes: *const u8,
            len: CFIndex,
            encoding: u32,
            is_external: Boolean,
        ) -> CFTypeRef;
        fn CFURLGetFileSystemRepresentation(
            url: CFTypeRef,
            resolve_against_base: Boolean,
            buffer: *mut u8,
            max_len: CFIndex,
        ) -> Boolean;
        pub fn CFRelease(object: CFTypeRef);
    }

    /// A CoreFoundation string, released when it drops.
    pub struct CFString(pub CFTypeRef);

    impl CFString {
        pub fn new(text: &str) -> Option<CFString> {
            let string = unsafe {
                CFStringCreateWithBytes(
                    ptr::null(),
                    text.as_ptr(),
                    text.len() as CFIndex,
                    UTF8_ENCODING,
                    0,
                )
            };
            if string.is_null() {
                None
            } else {
                Some(CFString(string))
            }
        }
    }

    impl Drop for CFString {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }

    pub fn app_group_dir(group_id: &str) -> Option<PathBuf> {
        if group_id.is_empty() {
            return None;
        }
        let group = CFString::new(group_id)?;
        if !entitlement::may_use(group_id, &group) {
            return None;
        }
        let dir = unsafe {
            let pool = objc_autoreleasePoolPush();
            let dir = get_container_dir(&group);
            objc_autoreleasePoolPop(pool);
            dir
        }?;
        let mut entries = fs::read_dir(&dir);
        // The system only promises to create it for a sandboxed app.
        let is_missing =
            entries.as_ref().err().map(io::Error::kind) == Some(io::ErrorKind::NotFound);
        if is_missing && fs::create_dir_all(&dir).is_ok() {
            entries = fs::read_dir(&dir);
        }
        // macOS also hands back the container of a group whose id the app's signature doesn't
        // authorize (e.g. one without the app's team id), but may not let the app in.
        entries.ok().map(|_| dir)
    }

    /// `containerURLForSecurityApplicationGroupIdentifier:`'s answer, as a path.
    ///
    /// Must run in an autorelease pool, which gets what it returns.
    unsafe fn get_container_dir(group: &CFString) -> Option<PathBuf> {
        let send: unsafe extern "C" fn() = objc_msgSend;
        // objc_msgSend has to be called as the method's own type.
        let send_0: unsafe extern "C" fn(Id, Sel) -> Id = mem::transmute(send);
        let send_1: unsafe extern "C" fn(Id, Sel, CFTypeRef) -> Id = mem::transmute(send);
        let class = objc_getClass(b"NSFileManager\0".as_ptr() as *const c_char);
        if class.is_null() {
            return None;
        }
        let manager = send_0(
            class,
            sel_registerName(b"defaultManager\0".as_ptr() as *const c_char),
        );
        if manager.is_null() {
            return None;
        }
        // An NSString and an NSURL are the same objects as their CoreFoundation types.
        let selector = b"containerURLForSecurityApplicationGroupIdentifier:\0";
        let url = send_1(
            manager,
            sel_registerName(selector.as_ptr() as *const c_char),
            group.0,
        );
        if url.is_null() {
            return None;
        }
        get_path(url as CFTypeRef)
    }

    /// The path of the file URL `url`.
    pub unsafe fn get_path(url: CFTypeRef) -> Option<PathBuf> {
        let mut buffer = vec![0u8; MAX_PATH_LEN];
        let len = buffer.len() as CFIndex;
        if CFURLGetFileSystemRepresentation(url, 1, buffer.as_mut_ptr(), len) == 0 {
            return None;
        }
        let path = CStr::from_ptr(buffer.as_ptr() as *const c_char);
        Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    // macOS hands back a group container's URL whether or not the app may use it.
    #[cfg(any(target_os = "macos", all(target_os = "ios", target_env = "macabi")))]
    mod entitlement {
        use std::ffi::CStr;
        use std::fs;
        use std::os::raw::{c_char, c_int, c_ulong, c_void};
        use std::ptr;

        use super::{get_path, Boolean, CFIndex, CFRelease, CFString, CFTypeRef, UTF8_ENCODING};

        /// `kSecCSSigningInformation`, which the team id comes with.
        const SIGNING_INFORMATION: u32 = 1 << 1;
        /// Darwin's major version in macOS 15, which started protecting group containers.
        const CONTAINER_PROTECTION_DARWIN_VERSION: u32 = 24;

        #[repr(C)]
        struct CFRange {
            location: CFIndex,
            length: CFIndex,
        }

        #[link(name = "Security", kind = "framework")]
        extern "C" {
            fn SecTaskCreateFromSelf(allocator: CFTypeRef) -> CFTypeRef;
            fn SecTaskCopyValueForEntitlement(
                task: CFTypeRef,
                entitlement: CFTypeRef,
                error: *mut CFTypeRef,
            ) -> CFTypeRef;
            fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> i32;
            fn SecCodeCopySigningInformation(
                code: CFTypeRef,
                flags: u32,
                information: *mut CFTypeRef,
            ) -> i32;
            fn CMSDecoderCreate(decoder: *mut CFTypeRef) -> i32;
            fn CMSDecoderUpdateMessage(
                decoder: CFTypeRef,
                message: *const c_void,
                len: usize,
            ) -> i32;
            fn CMSDecoderFinalizeMessage(decoder: CFTypeRef) -> i32;
            fn CMSDecoderCopyContent(decoder: CFTypeRef, content: *mut CFTypeRef) -> i32;
            #[allow(non_upper_case_globals)]
            static kSecCodeInfoTeamIdentifier: CFTypeRef;
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFGetTypeID(object: CFTypeRef) -> c_ulong;
            fn CFArrayGetTypeID() -> c_ulong;
            fn CFArrayGetCount(array: CFTypeRef) -> CFIndex;
            fn CFArrayGetValueAtIndex(array: CFTypeRef, index: CFIndex) -> CFTypeRef;
            fn CFArrayContainsValue(array: CFTypeRef, range: CFRange, value: CFTypeRef) -> Boolean;
            fn CFDictionaryGetTypeID() -> c_ulong;
            fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
            fn CFStringGetTypeID() -> c_ulong;
            fn CFStringGetLength(string: CFTypeRef) -> CFIndex;
            fn CFStringGetMaximumSizeForEncoding(len: CFIndex, encoding: u32) -> CFIndex;
            fn CFStringGetCString(
                string: CFTypeRef,
                buffer: *mut c_char,
                size: CFIndex,
                encoding: u32,
            ) -> Boolean;
            fn CFPropertyListCreateWithData(
                allocator: CFTypeRef,
                data: CFTypeRef,
                options: c_ulong,
                format: *mut CFIndex,
                error: *mut CFTypeRef,
            ) -> CFTypeRef;
            fn CFBundleGetMainBundle() -> CFTypeRef;
            fn CFBundleCopyBundleURL(bundle: CFTypeRef) -> CFTypeRef;
        }

        extern "C" {
            fn sysctlbyname(
                name: *const c_char,
                old: *mut c_void,
                old_len: *mut usize,
                new: *mut c_void,
                new_len: usize,
            ) -> c_int;
        }

        /// A CoreFoundation object we own, released when it drops.
        struct Owned(CFTypeRef);

        impl Owned {
            fn new(object: CFTypeRef) -> Option<Owned> {
                if object.is_null() {
                    None
                } else {
                    Some(Owned(object))
                }
            }
        }

        impl Drop for Owned {
            fn drop(&mut self) {
                unsafe { CFRelease(self.0) };
            }
        }

        /// Whether the app may use `group`'s container: its `com.apple.security.application-groups`
        /// entitlement lists the group and, from macOS 15, its signature authorizes it. Otherwise
        /// the system asks the user before letting the app in, and again at each launch, so the
        /// container is left alone.
        pub fn may_use(group_id: &str, group: &CFString) -> bool {
            has_app_group(group) && (!has_container_protection() || is_authorized(group_id))
        }

        fn has_app_group(group: &CFString) -> bool {
            unsafe {
                match copy_entitlement("com.apple.security.application-groups") {
                    Some(groups) => {
                        CFGetTypeID(groups.0) == CFArrayGetTypeID() && {
                            let range = CFRange {
                                location: 0,
                                length: CFArrayGetCount(groups.0),
                            };
                            CFArrayContainsValue(groups.0, range, group.0) != 0
                        }
                    }
                    None => false,
                }
            }
        }

        unsafe fn copy_entitlement(name: &str) -> Option<Owned> {
            let key = CFString::new(name)?;
            let task = Owned::new(SecTaskCreateFromSelf(ptr::null()))?;
            Owned::new(SecTaskCopyValueForEntitlement(
                task.0,
                key.0,
                ptr::null_mut(),
            ))
        }

        /// Whether this is macOS 15 or later, where the system guards group containers. If it
        /// can't tell, it assumes so, which at worst leaves a container unused.
        fn has_container_protection() -> bool {
            // Darwin's version, unlike macOS's, reads the same in Mac Catalyst apps.
            let mut release = [0u8; 32];
            let mut len = release.len();
            let result = unsafe {
                sysctlbyname(
                    b"kern.osrelease\0".as_ptr() as *const c_char,
                    release.as_mut_ptr() as *mut c_void,
                    &mut len,
                    ptr::null_mut(),
                    0,
                )
            };
            if result != 0 {
                return true;
            }
            let digits = release
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let major: Option<u32> = std::str::from_utf8(&release[..digits])
                .ok()
                .and_then(|major| major.parse().ok());
            major.map_or(true, |major| major >= CONTAINER_PROTECTION_DARWIN_VERSION)
        }

        /// Whether the app's signature authorizes `group_id`: it starts with the app's team id, or
        /// the provisioning profile embedded in the app lists it.
        fn is_authorized(group_id: &str) -> bool {
            let team_id = unsafe { get_team_id() };
            let has_team_prefix = team_id.map_or(false, |team_id| {
                !team_id.is_empty() && group_id.starts_with(&format!("{}.", team_id))
            });
            has_team_prefix
                || unsafe { get_profile_groups() }.map_or(false, |groups| {
                    groups.iter().any(|pattern| matches(pattern, group_id))
                })
        }

        /// Whether `pattern`, an app group of a provisioning profile, covers `group_id`. A `*` at
        /// its end, as in `TEAMID.*`, stands for anything.
        fn matches(pattern: &str, group_id: &str) -> bool {
            match pattern.strip_suffix('*') {
                Some(prefix) => group_id.starts_with(prefix),
                None => pattern == group_id,
            }
        }

        /// The team id the app is signed with, or `None` if it's signed ad hoc or not at all.
        unsafe fn get_team_id() -> Option<String> {
            let mut code = ptr::null();
            if SecCodeCopySelf(0, &mut code) != 0 {
                return None;
            }
            let code = Owned::new(code)?;
            let mut information = ptr::null();
            if SecCodeCopySigningInformation(code.0, SIGNING_INFORMATION, &mut information) != 0 {
                return None;
            }
            let information = Owned::new(information)?;
            get_string(CFDictionaryGetValue(
                information.0,
                kSecCodeInfoTeamIdentifier,
            ))
        }

        /// The app groups that the app's embedded provisioning profile lists, if it has one.
        unsafe fn get_profile_groups() -> Option<Vec<String>> {
            let bundle = CFBundleGetMainBundle();
            if bundle.is_null() {
                return None;
            }
            let url = Owned::new(CFBundleCopyBundleURL(bundle))?;
            let path = get_path(url.0)?.join("Contents/embedded.provisionprofile");
            let profile = decode_profile(&fs::read(path).ok()?)?;
            let entitlements = get_value(profile.0, "Entitlements")?;
            let groups = get_value(entitlements, "com.apple.security.application-groups")?;
            if CFGetTypeID(groups) != CFArrayGetTypeID() {
                return None;
            }
            let count = CFArrayGetCount(groups);
            Some(
                (0..count)
                    .filter_map(|index| get_string(CFArrayGetValueAtIndex(groups, index)))
                    .collect(),
            )
        }

        /// The property list a provisioning profile signs, without checking its signature.
        unsafe fn decode_profile(profile: &[u8]) -> Option<Owned> {
            let mut decoder = ptr::null();
            if CMSDecoderCreate(&mut decoder) != 0 {
                return None;
            }
            let decoder = Owned::new(decoder)?;
            let message = profile.as_ptr() as *const c_void;
            if CMSDecoderUpdateMessage(decoder.0, message, profile.len()) != 0
                || CMSDecoderFinalizeMessage(decoder.0) != 0
            {
                return None;
            }
            let mut content = ptr::null();
            if CMSDecoderCopyContent(decoder.0, &mut content) != 0 {
                return None;
            }
            let content = Owned::new(content)?;
            let options = 0; // kCFPropertyListImmutable
            Owned::new(CFPropertyListCreateWithData(
                ptr::null(),
                content.0,
                options,
                ptr::null_mut(),
                ptr::null_mut(),
            ))
        }

        /// The value for `key` in `dictionary`, which `dictionary` keeps.
        unsafe fn get_value(dictionary: CFTypeRef, key: &str) -> Option<CFTypeRef> {
            if CFGetTypeID(dictionary) != CFDictionaryGetTypeID() {
                return None;
            }
            let key = CFString::new(key)?;
            let value = CFDictionaryGetValue(dictionary, key.0);
            if value.is_null() {
                None
            } else {
                Some(value)
            }
        }

        /// `string` as a Rust string, if it's a CoreFoundation string.
        unsafe fn get_string(string: CFTypeRef) -> Option<String> {
            if string.is_null() || CFGetTypeID(string) != CFStringGetTypeID() {
                return None;
            }
            let size = CFStringGetMaximumSizeForEncoding(CFStringGetLength(string), UTF8_ENCODING);
            if size < 0 {
                return None;
            }
            // With room for the 0 that ends it.
            let mut buffer = vec![0u8; size as usize + 1];
            let len = buffer.len() as CFIndex;
            let buffer_ptr = buffer.as_mut_ptr() as *mut c_char;
            if CFStringGetCString(string, buffer_ptr, len, UTF8_ENCODING) == 0 {
                return None;
            }
            let string = CStr::from_ptr(buffer.as_ptr() as *const c_char);
            string.to_str().ok().map(String::from)
        }
    }

    // The OS only hands back the container of a group the app is entitled to, and lets it in.
    #[cfg(not(any(target_os = "macos", all(target_os = "ios", target_env = "macabi"))))]
    mod entitlement {
        use super::CFString;

        pub fn may_use(_group_id: &str, _group: &CFString) -> bool {
            true
        }
    }
}
