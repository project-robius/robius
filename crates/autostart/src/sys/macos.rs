//! macOS: an app bundle is a login item (`SMAppService`, macOS 13+). Before that, and for an
//! executable without a bundle, a launch agent in the user's library starts the executable.

use std::{
    env, fs, io,
    path::PathBuf,
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, Ordering},
        Once,
    },
    thread,
};

use block2::RcBlock;
use objc2::{
    ffi::NSInteger,
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_app_kit::NSApplicationDidFinishLaunchingNotification;
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSBundle, NSError, NSHomeDirectory,
    NSNotification, NSNotificationCenter, NSString, NSURL,
};

use crate::{Autostart, Error, Result, Status};

/// What an `SMAppServiceStatus` can be. The others are for one that isn't registered or found.
const STATUS_ENABLED: NSInteger = 1;
const STATUS_REQUIRES_APPROVAL: NSInteger = 2;

// Every macOS has this framework, but only macOS 13+ has the class, so that's looked up by name.
#[link(name = "ServiceManagement", kind = "framework")]
extern "C" {}

extern "C" {
    /// The app's `NSApplication`, once it has one.
    static NSApp: Option<&'static AnyObject>;
}

static WAS_STARTED_AT_LOGIN: AtomicBool = AtomicBool::new(false);
/// Whether we told macOS not to open the app again by itself when the user logs in.
static IS_REOPENING_OFF: AtomicBool = AtomicBool::new(false);

/// Looks at the Apple event that the app is launched with, which says whether it's a login item,
/// and which is only there while AppKit tells the app that it finished launching.
pub(crate) fn watch_launch(autostart: &Autostart) {
    static ONCE: Once = Once::new();
    let autostart = autostart.clone();
    ONCE.call_once(|| {
        let on_launched = RcBlock::new(move |_: NonNull<NSNotification>| {
            if is_login_launch() {
                WAS_STARTED_AT_LOGIN.store(true, Ordering::Release);
            }
            let autostart = autostart.clone();
            let _ = thread::Builder::new()
                .name("robius-autostart".to_owned())
                .spawn(move || {
                    if autostart
                        .get_status()
                        .is_ok_and(|status| status == Status::Enabled)
                    {
                        set_reopening(false);
                    }
                });
        });
        // SAFETY: the block takes what this notification's observers get, and may run on any thread.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidFinishLaunchingNotification),
                None,
                None,
                &on_launched,
            )
        };
        // The center keeps the observer, as we never remove it.
        drop(observer);
    });
}

fn is_login_launch() -> bool {
    const OPEN_APPLICATION: u32 = u32::from_be_bytes(*b"oapp");
    const PROPERTY_DATA: u32 = u32::from_be_bytes(*b"prdt");
    const LAUNCHED_AS_LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");
    let Some(event) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else {
        return false;
    };
    // SAFETY: an event has this property, which is a four-letter code, and this method, which takes
    // one and returns an object or nil.
    let (id, data): (u32, Option<Retained<NSAppleEventDescriptor>>) = unsafe {
        (
            msg_send![&*event, eventID],
            msg_send![&*event, paramDescriptorForKeyword: PROPERTY_DATA],
        )
    };
    id == OPEN_APPLICATION
        && data.is_some_and(|data| data.enumCodeValue() == LAUNCHED_AS_LOGIN_ITEM)
}

pub(crate) fn was_started_at_login() -> bool {
    WAS_STARTED_AT_LOGIN.load(Ordering::Acquire)
}

pub(crate) fn is_supported(autostart: &Autostart) -> bool {
    LoginItem::find().is_some() || LaunchAgent::find(autostart).is_some()
}

pub(crate) fn get_status(autostart: &Autostart) -> Result<Status> {
    let item = LoginItem::find().map(|item| item.get_status());
    // Even if it can be a login item, it may have a launch agent from before macOS 13.
    let agent = LaunchAgent::find(autostart).map(|agent| agent.get_status());
    match (item, agent) {
        (None, None) => Err(Error::Unsupported),
        (Some(Status::Disabled) | None, Some(status)) | (Some(status), _) => Ok(status),
    }
}

pub(crate) fn set_enabled(autostart: &Autostart, is_enabled: bool) -> Result<()> {
    let item = LoginItem::find();
    let agent = LaunchAgent::find(autostart);
    if is_enabled {
        match (&item, &agent) {
            (Some(item), _) => item.register()?,
            (None, Some(agent)) => agent.write()?,
            (None, None) => return Err(Error::Unsupported),
        }
    } else if let Some(item) = &item {
        item.unregister()?;
    }
    if let Some(agent) = agent.filter(|_| !is_enabled || item.is_some()) {
        agent.remove()?;
    }
    set_reopening(!is_enabled);
    Ok(())
}

pub(crate) fn refresh(autostart: &Autostart) -> Result<()> {
    // macOS keeps track of a login item itself.
    if LaunchAgent::find(autostart).is_some_and(|agent| agent.path.exists()) {
        set_enabled(autostart, true)?;
    }
    Ok(())
}

pub(crate) fn open_settings() -> Result<()> {
    let class = AnyClass::get(c"SMAppService").ok_or(Error::Unsupported)?;
    // SAFETY: the class has this method, which takes and returns nothing.
    let () = unsafe { msg_send![class, openSystemSettingsLoginItems] };
    Ok(())
}

/// Says whether macOS may also open the app itself when the user logs in, which it does for apps
/// that were running before. It'd come first then, and the app wouldn't know that it's a login.
fn set_reopening(is_on: bool) {
    // SAFETY: AppKit sets it once, before it tells any app that it finished launching.
    let Some(app) = (unsafe { NSApp }) else {
        return;
    };
    // AppKit counts these calls, so each one is made only once. They may come from any thread.
    if IS_REOPENING_OFF.swap(!is_on, Ordering::AcqRel) == is_on {
        // SAFETY: both methods take and return nothing.
        unsafe {
            if is_on {
                let () = msg_send![app, enableRelaunchOnLogin];
            } else {
                let () = msg_send![app, disableRelaunchOnLogin];
            }
        }
    }
}

/// The app's own bundle as a login item, which macOS 13+ finds even after the user moved it.
struct LoginItem(Retained<AnyObject>);

impl LoginItem {
    fn find() -> Option<Self> {
        let is_bundle = NSBundle::mainBundle()
            .bundlePath()
            .to_string()
            .ends_with(".app");
        if !is_bundle {
            return None;
        }
        let class = AnyClass::get(c"SMAppService")?;
        // SAFETY: the class has this property, which is an object.
        let service: Option<Retained<AnyObject>> = unsafe { msg_send![class, mainAppService] };
        service.map(Self)
    }

    fn get_status(&self) -> Status {
        // SAFETY: an `SMAppService` has this property, which is an `NSInteger`.
        match unsafe { msg_send![&*self.0, status] } {
            STATUS_ENABLED => Status::Enabled,
            STATUS_REQUIRES_APPROVAL => Status::NeedsApproval,
            _ => Status::Disabled,
        }
    }

    fn register(&self) -> Result<()> {
        // SAFETY: an `SMAppService` has this method, which returns whether there's no error.
        let result: std::result::Result<(), Retained<NSError>> =
            unsafe { msg_send![&*self.0, registerAndReturnError: _] };
        match result {
            // It also fails if it's on already, or if the user has to allow it first.
            Err(error) if self.get_status() == Status::Disabled => Err(describe(&error)),
            _ => Ok(()),
        }
    }

    fn unregister(&self) -> Result<()> {
        // SAFETY: the same as for `register`.
        let result: std::result::Result<(), Retained<NSError>> =
            unsafe { msg_send![&*self.0, unregisterAndReturnError: _] };
        match result {
            // It also fails if it's off already.
            Err(error) if self.get_status() != Status::Disabled => Err(describe(&error)),
            _ => Ok(()),
        }
    }
}

/// A file that has launchd start the executable at the next login.
struct LaunchAgent {
    label: String,
    path: PathBuf,
    program: Option<PathBuf>,
    argument: String,
}

impl LaunchAgent {
    /// The app's agent, whether its file exists or not. A sandboxed app can't have one, since
    /// launchd doesn't look into that app's own library.
    fn find(autostart: &Autostart) -> Option<Self> {
        if env::var_os("APP_SANDBOX_CONTAINER_ID").is_some() {
            return None;
        }
        let label = format!("{}.autostart", autostart.id);
        Some(Self {
            path: PathBuf::from(NSHomeDirectory().to_string())
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist")),
            label,
            program: autostart.program.clone(),
            argument: autostart.argument.clone(),
        })
    }

    fn get_status(&self) -> Status {
        if !self.path.exists() {
            return Status::Disabled;
        }
        // macOS 13+ lets the user turn off launch agents, too.
        let is_denied = AnyClass::get(c"SMAppService").is_some_and(|class| {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&self.path.to_string_lossy()));
            // SAFETY: the class has this method, which takes a URL and returns an `NSInteger`.
            let status: NSInteger = unsafe { msg_send![class, statusForLegacyURL: &*url] };
            status == STATUS_REQUIRES_APPROVAL
        });
        if is_denied {
            Status::NeedsApproval
        } else {
            Status::Enabled
        }
    }

    /// Writes the file, unless it's there already.
    fn write(&self) -> Result<()> {
        let program = match &self.program {
            Some(program) => program.clone(),
            None => env::current_exe()?,
        };
        let program = program.to_str().ok_or(Error::InvalidPath)?;
        let contents = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
		<string>{}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#,
            escape_xml(&self.label),
            escape_xml(program),
            escape_xml(&self.argument),
        );
        if fs::read_to_string(&self.path).is_ok_and(|current| current == contents) {
            return Ok(());
        }
        if let Some(folder) = self.path.parent() {
            fs::create_dir_all(folder)?;
        }
        // launchd may read it at any time, so it's never half written.
        let new = self.path.with_extension("plist.new");
        fs::write(&new, contents)?;
        fs::rename(&new, &self.path)?;
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn describe(error: &NSError) -> Error {
    Error::Platform(error.localizedDescription().to_string())
}
