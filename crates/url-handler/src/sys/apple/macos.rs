//! macOS: LaunchServices sends a URL that opens the app as a "get URL" Apple event, to the app
//! that runs, or right after it launches. Universal links come to the app delegate instead.

use std::{
    ffi::CString,
    mem,
    ptr::{self, NonNull},
    sync::{Mutex, Once, OnceLock},
};

use block2::RcBlock;
use objc2::{
    define_class, msg_send,
    rc::{autoreleasepool, Retained},
    runtime::{AnyObject, Bool, Imp, NSObject, Sel},
    sel, ClassType, Encode,
};
use objc2_app_kit::{
    NSApplicationDidFinishLaunchingNotification, NSApplicationWillFinishLaunchingNotification,
    NSWorkspace,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSBundle, NSNotification, NSNotificationCenter,
    NSString, NSUserActivity, NSURL,
};

use super::{
    deliver_user_activity,
    hooks::{self, Method},
};
use crate::{catch_panic, lock, Result};

/// `kInternetEventClass` and `kAEGetURL`, both `'GURL'`.
const GET_URL_EVENT: u32 = u32::from_be_bytes(*b"GURL");
/// `keyDirectObject`, the event's parameter that holds the URL.
const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

/// On the main thread: takes "get URL" events now, and again as launch is about to finish, where
/// Apple says to install Apple event handlers, after AppKit's own. Also puts our universal link
/// method on the app delegate, which Makepad, like many toolkits, only sets once the app object
/// exists.
///
/// AppKit hands the URL that launched the app over from the event loop, after `finishLaunching`,
/// so even a handler installed once that returned still gets it.
pub(super) fn install() {
    install_event_handler();
    hook_app_delegate();
    observe_launch();
}

/// Makes our target the handler of "get URL" events, in place of AppKit's.
fn install_event_handler() {
    static TARGET: OnceLock<KeptObject> = OnceLock::new();
    let target = TARGET.get_or_init(|| {
        // SAFETY: `new` makes an instance of the class.
        let target: Retained<EventTarget> = unsafe { msg_send![EventTarget::class(), new] };
        KeptObject(Retained::into_super(Retained::into_super(target)))
    });
    let manager = NSAppleEventManager::sharedAppleEventManager();
    // SAFETY: the target has a method with this selector that takes two Apple events, and it
    // lives as long as the process, as the manager doesn't keep it. Both codes are four-char
    // codes, which are `u32`s.
    unsafe {
        let () = msg_send![
            &manager,
            setEventHandler: &*target.0,
            andSelector: sel!(handleGetURLEvent:withReplyEvent:),
            forEventClass: GET_URL_EVENT,
            andEventID: GET_URL_EVENT
        ];
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this adds nothing to it.
    #[unsafe(super(NSObject))]
    #[name = "RobiusUrlHandlerEventTarget"]
    struct EventTarget;

    impl EventTarget {
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        fn handle_get_url_event(
            &self,
            event: Option<&NSAppleEventDescriptor>,
            _reply: Option<&NSAppleEventDescriptor>,
        ) {
            // Nothing may unwind into the OS, which calls this.
            let _ = catch_panic(|| {
                autoreleasepool(|_| {
                    // SAFETY: it takes a four-char code, a `u32`, and returns a descriptor or nil.
                    let url: Option<Retained<NSAppleEventDescriptor>> = event.and_then(|event| unsafe {
                        msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT]
                    });
                    let url = url.and_then(|url| url.stringValue());
                    let Some(url) = url else {
                        log_warn!("macOS sent a \"get URL\" event without a URL");
                        return;
                    };
                    // The event's string is the URL as given, which `NSURL` would reject if it
                    // isn't valid, but the app may still want it.
                    crate::delivery::deliver(crate::OpenedUrl::new(url.to_string()));
                })
            });
        }
    }
);

struct KeptObject(Retained<AnyObject>);
// SAFETY: it's only kept, and only used on the main thread.
unsafe impl Send for KeptObject {}
unsafe impl Sync for KeptObject {}

/// The observers `observe_launch` added, until launch finishes.
static OBSERVERS: Mutex<Vec<Observer>> = Mutex::new(Vec::new());

struct Observer(Retained<AnyObject>);
// SAFETY: the token only ever goes back to the notification center, which any thread may use.
unsafe impl Send for Observer {}

/// Takes "get URL" events again as launch is about to finish, in case AppKit set its own handler
/// meanwhile, and hooks the app delegate there and once launch finished, for an app that sets it
/// late.
fn observe_launch() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
        let will_finish = RcBlock::new(|_: NonNull<NSNotification>| {
            // Nothing may unwind into the OS, which calls this.
            let _ = catch_panic(|| {
                install_event_handler();
                hook_app_delegate();
            });
        });
        let did_finish = RcBlock::new(|_: NonNull<NSNotification>| {
            let _ = catch_panic(|| {
                autoreleasepool(|_| {
                    install_event_handler();
                    hook_app_delegate();
                    let center = NSNotificationCenter::defaultCenter();
                    for observer in lock(&OBSERVERS).drain(..) {
                        // SAFETY: this is an observer that `observe_launch` added.
                        unsafe { center.removeObserver(&observer.0) };
                    }
                })
            });
        });
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = lock(&OBSERVERS);
        // SAFETY: the names are AppKit's, and with no queue each block runs where AppKit posts
        // the notification, on the main thread, during launch.
        unsafe {
            for (name, block) in [
                (NSApplicationWillFinishLaunchingNotification, &will_finish),
                (NSApplicationDidFinishLaunchingNotification, &did_finish),
            ] {
                let observer: Option<Retained<AnyObject>> = msg_send![
                    &center,
                    addObserverForName: name,
                    object: ptr::null::<AnyObject>(),
                    queue: ptr::null::<AnyObject>(),
                    usingBlock: &**block
                ];
                observers.extend(observer.map(Observer));
            }
        }
    });
}

/// Puts our universal link method on the app delegate's class, if the app has a delegate yet.
fn hook_app_delegate() {
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *mut AnyObject;
    }
    // Not `sharedApplication`, which would make the app object before the app's own setup.
    // SAFETY: AppKit's global is nil or the app object.
    let Some(app) = (unsafe { Retained::retain(NSApp) }) else {
        return;
    };
    // SAFETY: `delegate` takes nothing and returns the delegate or nil, and this is the main thread.
    let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, delegate] };
    if let Some(delegate) = delegate {
        hooks::hook_object(&delegate, &get_methods());
    }
}

/// `application:continueUserActivity:restorationHandler:`, which takes the app, the activity and
/// a block, and returns a BOOL.
type ContinueFn = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut AnyObject,
    *mut AnyObject,
) -> Bool;

fn get_methods() -> [Method; 1] {
    static TYPES: OnceLock<CString> = OnceLock::new();
    let types = TYPES.get_or_init(|| {
        CString::new(format!("{}@:@@@?", Bool::ENCODING)).expect("an encoding has no NUL")
    });
    [Method {
        selector: sel!(application:continueUserActivity:restorationHandler:),
        // SAFETY: the runtime calls it with the signature its selector has on an app delegate.
        imp: unsafe { mem::transmute::<ContinueFn, Imp>(continue_user_activity) },
        types,
    }]
}

/// `application:continueUserActivity:restorationHandler:`, for universal links.
unsafe extern "C-unwind" fn continue_user_activity(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    activity: *mut AnyObject,
    restoration_handler: *mut AnyObject,
) -> Bool {
    let is_ours = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: AppKit passes an NSUserActivity.
            deliver_user_activity(unsafe { activity.cast::<NSUserActivity>().as_ref() })
        })
    })
    .unwrap_or(false);
    // SAFETY: these are the call's arguments.
    let Some(next) = (unsafe { hooks::find_next(this, cmd) }) else {
        return Bool::new(is_ours);
    };
    let (receiver, imp) = next.call_parts(this);
    // SAFETY: the method has this signature, as the selector's does on an app delegate.
    let send = unsafe { mem::transmute::<Imp, ContinueFn>(imp) };
    let is_theirs = unsafe { send(receiver, cmd, app, activity, restoration_handler) };
    Bool::new(is_ours || is_theirs.as_bool())
}

pub(super) fn opens_this_app(scheme: &str) -> Result<bool> {
    autoreleasepool(|_| {
        let bundle = NSBundle::mainBundle();
        // A process that isn't an app bundle, e.g. a `cargo run` build, never gets URLs.
        let is_app_bundle = bundle.bundleIdentifier().is_some()
            && bundle.bundlePath().to_string().ends_with(".app");
        if !is_app_bundle {
            return Ok(false);
        }
        let Some(url) = NSURL::URLWithString(&NSString::from_str(&format!("{scheme}:"))) else {
            return Ok(false);
        };
        let Some(app_url) = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url) else {
            return Ok(false);
        };
        Ok(is_same_file(&app_url, &bundle.bundleURL()))
    })
}

/// Whether both file URLs lead to the same file, with links resolved.
fn is_same_file(a: &NSURL, b: &NSURL) -> bool {
    let resolve = |url: &NSURL| {
        url.URLByResolvingSymlinksInPath()
            .and_then(|url| url.path())
            .map(|path| path.to_string().trim_end_matches('/').to_owned())
    };
    matches!((resolve(a), resolve(b)), (Some(a), Some(b)) if a == b)
}
