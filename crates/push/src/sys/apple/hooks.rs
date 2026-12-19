//! The app delegate's remote notification methods, added to its class at runtime. UIKit and
//! AppKit hand the device token and pushes only to the app delegate, and an app's own delegate
//! (Makepad's, say) doesn't pass them on. Where the class already has one of these methods, ours
//! replaces it and calls it too, and where the delegate forwards them to another object (as
//! SwiftUI's does), ours forwards them there, so the app still gets every call.

use std::{
    ffi::CStr,
    fmt::Write,
    mem,
    panic::AssertUnwindSafe,
    ptr::{self, NonNull},
    sync::{Mutex, Once, OnceLock},
};

#[cfg(target_os = "ios")]
use block2::DynBlock;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
    define_class, ffi, msg_send,
    rc::{autoreleasepool, Retained},
    runtime::{AnyClass, AnyObject, Imp, NSObject, Sel},
    sel, ClassType, MainThreadMarker,
};
#[cfg(target_os = "macos")]
use objc2_app_kit::NSRemoteNotificationType;
use objc2_foundation::{
    ns_string, NSCocoaErrorDomain, NSData, NSError, NSJSONSerialization, NSJSONWritingOptions,
    NSNotification, NSNotificationCenter, NSString,
};
#[cfg(target_os = "ios")]
use objc2_ui_kit::UIBackgroundFetchResult;

use super::message;
use crate::{catch_panic, lock, Error};

/// A call to make to UIKit's or AppKit's app object, on the main thread.
#[derive(Clone, Copy)]
pub(super) enum Request {
    /// `registerForRemoteNotifications`, whose answer comes to our methods.
    Register,
    /// `unregisterForRemoteNotifications`.
    Unregister,
}

struct Hooks {
    /// Whether the app delegate has our methods.
    is_installed: bool,
    /// The latest request, until it's made.
    request: Option<Request>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks {
    is_installed: false,
    request: None,
});

/// Makes `request` on the main thread once our methods are in, in place of one that's still
/// waiting.
pub(super) fn request(request: Request) {
    let is_installed = {
        let mut hooks = lock(&HOOKS);
        hooks.request = Some(request);
        hooks.is_installed
    };
    if is_installed {
        on_main(make_request);
    }
}

/// Makes the waiting request, on the main thread.
fn make_request() {
    let request = {
        let mut hooks = lock(&HOOKS);
        if !hooks.is_installed {
            return;
        }
        hooks.request.take()
    };
    let (Some(request), Some(app)) = (request, get_app()) else {
        return;
    };
    let made: Result<(), _> = objc2::exception::catch(AssertUnwindSafe(|| match request {
        Request::Register => register(&app),
        // SAFETY: it takes nothing and returns nothing, and this is the main thread.
        Request::Unregister => unsafe { msg_send![&*app, unregisterForRemoteNotifications] },
    }));
    if let Err(exception) = made {
        let reason = exception.map_or_else(|| "unknown exception".to_owned(), |e| e.to_string());
        log_error!("the app object threw when asked about remote notifications: {reason}");
        if matches!(request, Request::Register) {
            super::on_registration_failed(|| Error::Platform(reason.clone()));
        }
    }
}

/// Asks APNs for the device's token, on the main thread.
fn register(app: &AnyObject) {
    // macOS only has this since 10.14. The older call, which also names the kinds of pushes the
    // OS may show, gets its answer through the same delegate methods.
    #[cfg(target_os = "macos")]
    if !responds_to(app, sel!(registerForRemoteNotifications)) {
        let types = NSRemoteNotificationType::Badge
            | NSRemoteNotificationType::Sound
            | NSRemoteNotificationType::Alert;
        // SAFETY: it takes the types and returns nothing, and this is the main thread.
        let () = unsafe { msg_send![app, registerForRemoteNotificationTypes: types] };
        return;
    }
    // SAFETY: it takes nothing and returns nothing, and this is the main thread.
    unsafe { msg_send![app, registerForRemoteNotifications] }
}

/// Adds our methods to the app delegate's class: right away if the app has a delegate, else once
/// launch finishes.
pub(super) fn install() {
    on_main(|| {
        if !install_now(false) {
            observe_launch();
        }
    });
}

/// Adds our methods to the app delegate's class, or to a delegate of ours for an app that has
/// finished launching without one. False if there's no app or no delegate yet.
fn install_now(has_launched: bool) -> bool {
    let Some(app) = get_app() else {
        return false;
    };
    // SAFETY: `delegate` takes nothing and returns the delegate or nil, and this is the main thread.
    let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, delegate] };
    let delegate = match delegate {
        Some(delegate) => delegate,
        None if has_launched || has_finished_launching() => set_own_delegate(&app),
        None => return false,
    };
    hook(&delegate);
    lock(&HOOKS).is_installed = true;
    make_request();
    true
}

/// The observer `observe_launch` added, until launch finishes.
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

/// Installs our methods once launch finishes, when every app has its delegate.
fn observe_launch() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
        let on_launch_finished = RcBlock::new(|_: NonNull<NSNotification>| {
            // Nothing may unwind into the OS, which calls this.
            let _ = catch_panic(|| {
                autoreleasepool(|_| {
                    let observer = lock(&OBSERVER).take();
                    if let Some(observer) = observer {
                        // SAFETY: this is the observer that `observe_launch` added.
                        unsafe {
                            NSNotificationCenter::defaultCenter().removeObserver(&observer.0)
                        };
                    }
                    install_now(true);
                })
            });
        });
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: the name is the OS's, and with no queue the block runs where the notification
        // is posted, on the main thread.
        let observer: Option<Retained<AnyObject>> = unsafe {
            msg_send![
                &center,
                addObserverForName: get_launch_notification_name(),
                object: ptr::null::<AnyObject>(),
                queue: ptr::null::<AnyObject>(),
                usingBlock: &*on_launch_finished
            ]
        };
        *lock(&OBSERVER) = observer.map(Observer);
    });
}

struct Observer(Retained<AnyObject>);
// SAFETY: the token only ever goes back to the notification center, which any thread may use.
unsafe impl Send for Observer {}

/// The index of each of our methods in `METHOD_COUNT`-long lists.
const REGISTERED: usize = 0;
const FAILED: usize = 1;
const RECEIVED: usize = 2;
const METHOD_COUNT: usize = 3;

/// One of our methods.
struct Method {
    selector: Sel,
    imp: Imp,
    /// Its type encoding, for a class that doesn't have the method yet.
    types: &'static CStr,
}

/// A method taking two objects, like `application:didRegisterForRemoteNotificationsWithDeviceToken:`.
type TwoObjectsFn =
    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject);

/// `application:didReceiveRemoteNotification:fetchCompletionHandler:`.
#[cfg(target_os = "ios")]
type ReceivedFn = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut AnyObject,
    *mut DynBlock<dyn Fn(UIBackgroundFetchResult)>,
);

/// Our methods, by index.
fn get_methods() -> [Method; METHOD_COUNT] {
    // SAFETY: the runtime calls each with the signature its selector and type encoding give.
    unsafe {
        [
            Method {
                selector: sel!(application:didRegisterForRemoteNotificationsWithDeviceToken:),
                imp: mem::transmute::<TwoObjectsFn, Imp>(did_register),
                types: c"v@:@@",
            },
            Method {
                selector: sel!(application:didFailToRegisterForRemoteNotificationsWithError:),
                imp: mem::transmute::<TwoObjectsFn, Imp>(did_fail),
                types: c"v@:@@",
            },
            #[cfg(target_os = "ios")]
            Method {
                selector: sel!(application:didReceiveRemoteNotification:fetchCompletionHandler:),
                imp: mem::transmute::<ReceivedFn, Imp>(did_receive),
                types: c"v@:@@@?",
            },
            // macOS's has no completion handler: AppKit doesn't suspend apps.
            #[cfg(target_os = "macos")]
            Method {
                selector: sel!(application:didReceiveRemoteNotification:),
                imp: mem::transmute::<TwoObjectsFn, Imp>(did_receive),
                types: c"v@:@@",
            },
        ]
    }
}

/// The class that has our methods.
struct Hooked {
    class: &'static AnyClass,
    /// What ran for each of our selectors before ours: the class's own method or an inherited one.
    previous: [Option<Imp>; METHOD_COUNT],
}

static HOOKED: OnceLock<Hooked> = OnceLock::new();

/// Puts our methods on `delegate`'s class, once per process.
fn hook(delegate: &AnyObject) {
    // `class` rather than the object's runtime class, which is KVO's own subclass while KVO
    // observes the delegate, and goes back once it stops.
    // SAFETY: `class` takes nothing and returns the object's class.
    let class: &'static AnyClass = unsafe { msg_send![delegate, class] };
    let hooked = HOOKED.get_or_init(|| Hooked {
        class,
        // SAFETY: each method has the signature its selector takes on an app delegate.
        previous: get_methods().map(|method| unsafe { replace_method(class, &method) }),
    });
    if !ptr::eq(hooked.class, class) {
        log_warn!(
            "the app delegate is of another class now, so its pushes and token no longer reach \
             robius-push"
        );
    }
}

/// Puts `method` on `class`, returning what ran for its selector before: the class's own method,
/// which ours replaces, or an inherited one, which ours overrides.
///
/// # Safety
/// `method` must have the signature that its selector has in `class`, if it has the selector.
unsafe fn replace_method(class: &AnyClass, method: &Method) -> Option<Imp> {
    let class = ptr::from_ref(class).cast_mut();
    // SAFETY: `class` is a class, and the selector is a selector.
    let previous = unsafe { ffi::class_getInstanceMethod(class, method.selector) };
    let previous = if previous.is_null() {
        None
    } else {
        // SAFETY: `previous` is the class's method.
        unsafe { ffi::method_getImplementation(previous) }
    };
    // SAFETY: the caller guarantees the signature, and `types` is its encoding.
    unsafe { ffi::class_replaceMethod(class, method.selector, method.imp, method.types.as_ptr()) };
    previous
}

/// Where a call that one of our methods took still goes.
enum Next {
    /// The method ours replaced or overrode, for the same object.
    Previous(Imp),
    /// The object the delegate forwards the call to.
    Target(Retained<AnyObject>),
}

impl Next {
    /// The receiver and implementation to call, given the delegate the call came to.
    fn call_parts(&self, this: *mut AnyObject) -> (*mut AnyObject, Imp) {
        match self {
            Self::Previous(imp) => (this, *imp),
            // SAFETY: `objc_msgSend` is called with the signature of the method it sends.
            Self::Target(target) => (Retained::as_ptr(target).cast_mut(), ffi::objc_msgSend),
        }
    }
}

/// Where the call of method `index` with selector `cmd`, made to delegate `this`, goes besides ours.
///
/// # Safety
/// `this` must be the object the call came to.
unsafe fn find_next(this: *mut AnyObject, cmd: Sel, index: usize) -> Option<Next> {
    let hooked = HOOKED.get()?;
    if let Some(previous) = hooked.previous[index] {
        return Some(Next::Previous(previous));
    }
    // SAFETY: the caller passes the object the call came to.
    let this = unsafe { this.as_ref() }?;
    // A delegate that forwards what it doesn't implement, like SwiftUI's, forwarded these calls
    // until ours took them.
    // SAFETY: NSObject's method, which takes a selector and returns an object or nil.
    let target: Option<Retained<AnyObject>> =
        unsafe { msg_send![this, forwardingTargetForSelector: cmd] };
    let target = target?;
    // Not back to a delegate with our methods, which would hand the call on again.
    let is_elsewhere =
        !ptr::eq(&*target, this) && responds_to(&target, cmd) && !is_kind_of(&target, hooked.class);
    is_elsewhere.then_some(Next::Target(target))
}

fn responds_to(object: &AnyObject, selector: Sel) -> bool {
    // SAFETY: NSObject's method, which takes a selector and returns a BOOL.
    unsafe { msg_send![object, respondsToSelector: selector] }
}

fn is_kind_of(object: &AnyObject, class: &AnyClass) -> bool {
    // SAFETY: NSObject's method, which takes a class and returns a BOOL.
    unsafe { msg_send![object, isKindOfClass: class] }
}

/// Hands the call of method `index` on, after ours. Outside `catch_panic`, so whatever the other
/// method throws goes on up to the OS, as it would without ours.
///
/// # Safety
/// The arguments must be the call's, for a method taking two objects.
unsafe fn pass_on(
    this: *mut AnyObject,
    cmd: Sel,
    index: usize,
    first: *mut AnyObject,
    second: *mut AnyObject,
) {
    // SAFETY: the caller passes the call's own arguments.
    let Some(next) = (unsafe { find_next(this, cmd, index) }) else {
        return;
    };
    let (receiver, imp) = next.call_parts(this);
    // SAFETY: the method takes two objects, as the caller guarantees.
    let send = unsafe { mem::transmute::<Imp, TwoObjectsFn>(imp) };
    unsafe { send(receiver, cmd, first, second) };
}

/// `application:didRegisterForRemoteNotificationsWithDeviceToken:`
unsafe extern "C-unwind" fn did_register(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    token: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: the OS passes the token as NSData.
            if let Some(token) = unsafe { token.cast::<NSData>().as_ref() } {
                super::on_token(encode_hex(&token.to_vec()));
            }
        })
    });
    // SAFETY: these are the call's arguments.
    unsafe { pass_on(this, cmd, REGISTERED, app, token) };
}

/// `application:didFailToRegisterForRemoteNotificationsWithError:`
unsafe extern "C-unwind" fn did_fail(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    error: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: the OS passes an NSError.
            let error = unsafe { error.cast::<NSError>().as_ref() };
            let reason = error.map_or_else(|| "APNs gave no reason".to_owned(), describe);
            log_warn!("couldn't register with APNs: {reason}");
            // Simulators that can't get pushes fail with this code: those on Intel Macs without
            // a T2 chip, and those before iOS 16 or on macOS before 13.
            // SAFETY: Foundation's constant.
            let cocoa = unsafe { NSCocoaErrorDomain };
            let is_unsupported = error
                .is_some_and(|error| error.code() == 3010 && error.domain().isEqualToString(cocoa));
            super::on_registration_failed(|| {
                if is_unsupported {
                    Error::Unsupported
                } else {
                    Error::Platform(reason.clone())
                }
            });
        })
    });
    // SAFETY: these are the call's arguments.
    unsafe { pass_on(this, cmd, FAILED, app, error) };
}

/// Why registering failed: the error's debug description where it has one, as AppKit's localized
/// one only gives a code (e.g. for an app without the entitlement).
fn describe(error: &NSError) -> String {
    // The key's constant is only in newer SDKs, and older OS versions lack the symbol.
    let debug = error
        .userInfo()
        .objectForKey(ns_string!("NSDebugDescription"));
    match debug
        .as_deref()
        .and_then(AnyObject::downcast_ref::<NSString>)
    {
        Some(debug) => debug.to_string(),
        None => error.localizedDescription().to_string(),
    }
}

/// `application:didReceiveRemoteNotification:fetchCompletionHandler:`, which UIKit calls for
/// silent pushes. UIKit gets the completion once the app's message and the method ours took over
/// are both done.
#[cfg(target_os = "ios")]
unsafe extern "C-unwind" fn did_receive(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    user_info: *mut AnyObject,
    handler: *mut DynBlock<dyn Fn(UIBackgroundFetchResult)>,
) {
    // SAFETY: these are the call's arguments.
    let next = unsafe { find_next(this, cmd, RECEIVED) };
    // SAFETY: the OS passes its completion handler, a block.
    let completion = unsafe { handler.as_ref() }
        .map(|handler| message::FetchCompletion::new(handler, 1 + usize::from(next.is_some())));
    // Made out here, so a panic in the app's part still finishes it when the share drops.
    let ours = completion.as_ref().map(message::FetchCompletion::share);
    let _ = catch_panic(move || {
        autoreleasepool(|_| {
            let since_launch = super::INIT_TIME.get().map(|time| time.elapsed());
            let hold = ours.map_or_else(crate::hold::Hold::none, |share| {
                message::build_hold(share, since_launch)
            });
            // SAFETY: the OS passes the push's userInfo, a dictionary.
            super::on_push(to_json(unsafe { user_info.as_ref() }), hold);
        })
    });
    let Some(next) = next else {
        // SAFETY: these are the call's arguments.
        unsafe { pass_on_to_old_method(this, app, user_info) };
        return;
    };
    let theirs = completion
        .as_ref()
        .map(|completion| message::build_handler_for(completion.share()));
    let theirs = theirs
        .as_deref()
        .map_or(ptr::null_mut(), |block| ptr::from_ref(block).cast_mut());
    let (receiver, imp) = next.call_parts(this);
    // SAFETY: the method has this signature, and the block lives until the call returns, which
    // copies it to keep it.
    let send = unsafe { mem::transmute::<Imp, ReceivedFn>(imp) };
    unsafe { send(receiver, cmd, app, user_info, theirs) };
}

/// Calls the delegate's `application:didReceiveRemoteNotification:`, which UIKit only calls while
/// the delegate lacks the method ours added.
///
/// # Safety
/// The arguments must be those of a call to our `did_receive`.
#[cfg(target_os = "ios")]
unsafe fn pass_on_to_old_method(
    this: *mut AnyObject,
    app: *mut AnyObject,
    user_info: *mut AnyObject,
) {
    let old = sel!(application:didReceiveRemoteNotification:);
    // SAFETY: the caller passes the object the call came to.
    let responds = unsafe { this.as_ref() }.is_some_and(|this| responds_to(this, old));
    if responds {
        // SAFETY: the method takes the app and the userInfo, as ours did.
        let send = unsafe { mem::transmute::<Imp, TwoObjectsFn>(ffi::objc_msgSend) };
        unsafe { send(this, old, app, user_info) };
    }
}

/// `application:didReceiveRemoteNotification:`, for pushes while the app runs.
#[cfg(target_os = "macos")]
unsafe extern "C-unwind" fn did_receive(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    user_info: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: the OS passes the push's userInfo, a dictionary.
            super::on_push(
                to_json(unsafe { user_info.as_ref() }),
                message::build_hold(),
            );
        })
    });
    // SAFETY: these are the call's arguments.
    unsafe { pass_on(this, cmd, RECEIVED, app, user_info) };
}

/// A push's userInfo as JSON, which it came as.
fn to_json(user_info: Option<&AnyObject>) -> Vec<u8> {
    let Some(user_info) = user_info else {
        return b"{}".to_vec();
    };
    // Writing an object that isn't valid JSON throws, rather than failing.
    // SAFETY: any object may be checked.
    if !unsafe { NSJSONSerialization::isValidJSONObject(user_info) } {
        log_warn!("a push's payload isn't JSON, so the app gets an empty one");
        return b"{}".to_vec();
    }
    // SAFETY: the object is valid JSON.
    let data = unsafe {
        NSJSONSerialization::dataWithJSONObject_options_error(
            user_info,
            NSJSONWritingOptions::empty(),
        )
    };
    match data {
        Ok(data) => data.to_vec(),
        Err(error) => {
            log_warn!(
                "couldn't write a push's payload as JSON, so the app gets an empty one: {}",
                error.localizedDescription()
            );
            b"{}".to_vec()
        }
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this adds nothing to it.
    #[unsafe(super(NSObject))]
    #[name = "RobiusPushAppDelegate"]
    struct OwnDelegate;
);

/// Makes a delegate of ours the app's, for an app that finished launching without one, since the
/// token and pushes only go to a delegate.
fn set_own_delegate(app: &AnyObject) -> Retained<AnyObject> {
    // The app object doesn't keep its delegate.
    static OWN_DELEGATE: OnceLock<KeptObject> = OnceLock::new();
    let delegate = OWN_DELEGATE.get_or_init(|| {
        // SAFETY: `new` makes an instance of the class.
        let delegate: Retained<OwnDelegate> = unsafe { msg_send![OwnDelegate::class(), new] };
        KeptObject(Retained::into_super(Retained::into_super(delegate)))
    });
    // SAFETY: `setDelegate:` takes an object, and this is the main thread.
    unsafe {
        let () = msg_send![app, setDelegate: &*delegate.0];
    }
    log_warn!("the app has no app delegate, so robius-push set its own");
    delegate.0.clone()
}

struct KeptObject(Retained<AnyObject>);
// SAFETY: it's only kept, and only used on the main thread.
unsafe impl Send for KeptObject {}
unsafe impl Sync for KeptObject {}

/// Runs `job` on the main thread: right away if this is it, else once the main queue gets to it.
fn on_main(job: impl FnOnce() + Send + 'static) {
    let job = move || {
        if catch_panic(job).is_none() {
            log_error!("robius-push's work on the main thread panicked");
        }
    };
    if MainThreadMarker::new().is_some() {
        job();
    } else {
        DispatchQueue::main().exec_async(job);
    }
}

/// UIKit's app object, or `None` before `UIApplicationMain` made it.
#[cfg(target_os = "ios")]
fn get_app() -> Option<Retained<AnyObject>> {
    // SAFETY: `sharedApplication` takes nothing and returns the app object or nil.
    unsafe { msg_send![objc2_ui_kit::UIApplication::class(), sharedApplication] }
}

/// AppKit's app object, or `None` before the app made it.
#[cfg(target_os = "macos")]
fn get_app() -> Option<Retained<AnyObject>> {
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *mut AnyObject;
    }
    // Not `sharedApplication`, which would make the app object, before the app's own setup.
    // SAFETY: AppKit's global is nil or the app object.
    unsafe { Retained::retain(NSApp) }
}

/// Whether the app finished launching. UIKit doesn't say, except by the launch notification.
#[cfg(target_os = "ios")]
fn has_finished_launching() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn has_finished_launching() -> bool {
    // SAFETY: `currentApplication` takes nothing and returns this process's NSRunningApplication.
    let current: Option<Retained<AnyObject>> =
        unsafe { msg_send![objc2::class!(NSRunningApplication), currentApplication] };
    // SAFETY: `isFinishedLaunching` takes nothing and returns a BOOL.
    current.is_some_and(|current| unsafe { msg_send![&*current, isFinishedLaunching] })
}

#[cfg(target_os = "ios")]
fn get_launch_notification_name() -> &'static objc2_foundation::NSString {
    // SAFETY: UIKit's constant.
    unsafe { objc2_ui_kit::UIApplicationDidFinishLaunchingNotification }
}

#[cfg(target_os = "macos")]
fn get_launch_notification_name() -> &'static objc2_foundation::NSString {
    // SAFETY: AppKit's constant.
    unsafe { objc2_app_kit::NSApplicationDidFinishLaunchingNotification }
}
