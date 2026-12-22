//! iOS: UIKit passes a URL that opens the app to the app delegate, or with scenes (iOS 13 and
//! later) to the scene delegate, both when it launches the app for it and while it runs.
//! Universal links come there too, as user activities.

use std::{
    ffi::CString,
    mem,
    ptr::{self, NonNull},
    sync::{Mutex, Once, OnceLock},
};

use block2::RcBlock;
use objc2::{
    msg_send,
    rc::{autoreleasepool, Retained},
    runtime::{AnyObject, Bool, Imp, Sel},
    sel, ClassType, Encode,
};
use objc2_foundation::{
    ns_string, NSArray, NSBundle, NSClassFromString, NSDictionary, NSNotification,
    NSNotificationCenter, NSString, NSUserActivity, NSURL,
};
use objc2_ui_kit::{UIApplication, UIApplicationDidFinishLaunchingNotification};

use super::{
    deliver_url, deliver_user_activity,
    hooks::{self, responds_to, Method},
};
use crate::{catch_panic, lock, Result};

/// On the main thread: puts our methods on the app delegate's class, right away if the app has a
/// delegate, else once launch finishes, and on the scene delegates' classes, from the Info.plist
/// before any scene connects, and from each scene as it connects.
pub(super) fn install() {
    hook_scene_delegates_from_info_plist();
    observe_scenes();
    if !hook_app_delegate() {
        observe_launch();
    }
}

/// Hooks the app delegate's class, if the app has a delegate yet.
fn hook_app_delegate() -> bool {
    // SAFETY: `sharedApplication` takes nothing and returns the app object or nil before
    // `UIApplicationMain` made it.
    let app: Option<Retained<AnyObject>> =
        unsafe { msg_send![UIApplication::class(), sharedApplication] };
    let Some(app) = app else {
        return false;
    };
    // SAFETY: `delegate` takes nothing and returns the delegate or nil, and this is the main thread.
    let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, delegate] };
    let Some(delegate) = delegate else {
        return false;
    };
    if hooks::hook_object(&delegate, &get_app_delegate_methods()) {
        reassign_app_delegate(&app, delegate);
    }
    true
}

/// Sets `delegate` as the app's delegate again, as UIKit only checks which methods its delegate
/// has when it's set, e.g. that it can open URLs, which an app that supports opening documents in
/// place must. The app object only keeps its delegate weakly, so we keep it too, for good, as an
/// app delegate stays for the whole process anyway.
fn reassign_app_delegate(app: &AnyObject, delegate: Retained<AnyObject>) {
    static KEPT: OnceLock<KeptObject> = OnceLock::new();
    let delegate = &KEPT.get_or_init(|| KeptObject(delegate)).0;
    // SAFETY: `setDelegate:` takes an app delegate or nil, and this is the main thread.
    unsafe {
        let () = msg_send![app, setDelegate: ptr::null::<AnyObject>()];
        let () = msg_send![app, setDelegate: &**delegate];
    }
}

/// Sets `delegate` as the scene's delegate again, so UIKit notices the methods we added to it.
/// The scene keeps its delegate, and we hold it meanwhile.
fn reassign_scene_delegate(scene: &AnyObject, delegate: &AnyObject) {
    // SAFETY: `setDelegate:` takes a scene delegate or nil, and this is the main thread.
    unsafe {
        let () = msg_send![scene, setDelegate: ptr::null::<AnyObject>()];
        let () = msg_send![scene, setDelegate: delegate];
    }
}

struct KeptObject(Retained<AnyObject>);
// SAFETY: it's only kept, and only used on the main thread.
unsafe impl Send for KeptObject {}
unsafe impl Sync for KeptObject {}

/// The observer that `observe_launch` added, until launch finishes.
static LAUNCH_OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

struct Observer(Retained<AnyObject>);
// SAFETY: the token only ever goes back to the notification center, which any thread may use.
unsafe impl Send for Observer {}

/// Hooks the app delegate once launch finishes, when every app has its delegate. UIKit asks it
/// to open a launch's URL only after that.
fn observe_launch() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
        let on_launch_finished = RcBlock::new(|_: NonNull<NSNotification>| {
            // Nothing may unwind into the OS, which calls this.
            let _ = catch_panic(|| {
                autoreleasepool(|_| {
                    hook_app_delegate();
                    if let Some(observer) = lock(&LAUNCH_OBSERVER).take() {
                        // SAFETY: this is the observer that `observe_launch` added.
                        unsafe {
                            NSNotificationCenter::defaultCenter().removeObserver(&observer.0)
                        };
                    }
                })
            });
        });
        // SAFETY: UIKit's constant.
        let name = unsafe { UIApplicationDidFinishLaunchingNotification };
        *lock(&LAUNCH_OBSERVER) = add_observer(name, &on_launch_finished).map(Observer);
    });
}

/// Hooks each scene's delegate as it connects, for one the Info.plist doesn't name, e.g. one the
/// app delegate configures in code. The scene that connects first may have passed its URL on
/// by then, so prefer naming the class in the Info.plist.
fn observe_scenes() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
        let on_scene_connecting = RcBlock::new(|notification: NonNull<NSNotification>| {
            let _ = catch_panic(|| {
                autoreleasepool(|_| {
                    // SAFETY: the OS passes a valid notification, whose object is the scene.
                    let scene = unsafe { notification.as_ref() }.object();
                    let Some(scene) = scene else {
                        return;
                    };
                    // SAFETY: `delegate` takes nothing and returns the scene's delegate or nil.
                    let delegate: Option<Retained<AnyObject>> =
                        unsafe { msg_send![&*scene, delegate] };
                    let Some(delegate) = delegate else {
                        return;
                    };
                    if hooks::hook_object(&delegate, &get_scene_delegate_methods()) {
                        reassign_scene_delegate(&scene, &delegate);
                    }
                })
            });
        });
        // By value, as the constant doesn't exist before iOS 13, which Rust still supports. The
        // center keeps the observer, which stays as long as the process.
        let _ = add_observer(
            ns_string!("UISceneWillConnectNotification"),
            &on_scene_connecting,
        );
    });
}

/// Runs `block` for each notification named `name`, and returns the observer's token.
fn add_observer(
    name: &NSString,
    block: &RcBlock<dyn Fn(NonNull<NSNotification>)>,
) -> Option<Retained<AnyObject>> {
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: with no queue, the block runs where UIKit posts the notification, on the main thread.
    unsafe {
        msg_send![
            &center,
            addObserverForName: name,
            object: ptr::null::<AnyObject>(),
            queue: ptr::null::<AnyObject>(),
            usingBlock: &**block
        ]
    }
}

/// Hooks the scene delegate classes that the Info.plist's scene manifest names, before any scene
/// of theirs connects, so even the URL that launched the app reaches us.
fn hook_scene_delegates_from_info_plist() {
    let Some(info) = NSBundle::mainBundle().infoDictionary() else {
        return;
    };
    let configurations =
        get_dictionary(info.objectForKey(ns_string!("UIApplicationSceneManifest"))).and_then(
            |manifest| get_dictionary(manifest.objectForKey(ns_string!("UISceneConfigurations"))),
        );
    let Some(configurations) = configurations else {
        return;
    };
    // Each role (app windows, external displays, ...) has an array of configurations.
    for role in configurations.allValues().iter() {
        let Ok(role) = role.downcast::<NSArray>() else {
            continue;
        };
        for configuration in role.iter() {
            let class_name = get_dictionary(Some(configuration))
                .and_then(|configuration| {
                    configuration.objectForKey(ns_string!("UISceneDelegateClassName"))
                })
                .and_then(|name| name.downcast::<NSString>().ok());
            let Some(class_name) = class_name else {
                continue;
            };
            // Unlike `objc_getClass`, this also finds Swift classes by their `Module.Class` name.
            // No scene of the class exists yet, so UIKit sees our methods once it makes one.
            match NSClassFromString(&class_name) {
                Some(class) => {
                    hooks::hook_class(class, &get_scene_delegate_methods());
                }
                None => log_warn!(
                    "found no scene delegate class named {class_name} from the Info.plist"
                ),
            }
        }
    }
}

/// The strings in `object` if it's an array of strings, e.g. from an Info.plist.
fn get_strings(object: Option<Retained<AnyObject>>) -> Vec<String> {
    let Some(array) = object.and_then(|object| object.downcast::<NSArray>().ok()) else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|item| item.downcast::<NSString>().ok())
        .map(|string| string.to_string())
        .collect()
}

fn get_dictionary(object: Option<Retained<AnyObject>>) -> Option<Retained<NSDictionary>> {
    object?.downcast::<NSDictionary>().ok()
}

/// The type encoding of a method that returns a BOOL, whose encoding differs by architecture.
fn get_bool_types(arguments: &str) -> &'static CString {
    static OPEN_URL: OnceLock<CString> = OnceLock::new();
    static CONTINUE: OnceLock<CString> = OnceLock::new();
    let cell = if arguments == "@@@" {
        &OPEN_URL
    } else {
        &CONTINUE
    };
    cell.get_or_init(|| {
        CString::new(format!("{}@:{arguments}", Bool::ENCODING)).expect("an encoding has no NUL")
    })
}

/// `application:openURL:options:`, which takes the app, the URL and the options.
type OpenUrlFn = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut AnyObject,
    *mut AnyObject,
) -> Bool;
/// `application:continueUserActivity:restorationHandler:`, which takes the app, the activity and
/// a block.
type ContinueFn = OpenUrlFn;
/// The scene delegate's methods, which take two or three objects and return nothing.
type TwoObjectsFn =
    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject);
type ThreeObjectsFn = unsafe extern "C-unwind" fn(
    *mut AnyObject,
    Sel,
    *mut AnyObject,
    *mut AnyObject,
    *mut AnyObject,
);

fn get_app_delegate_methods() -> [Method; 2] {
    // SAFETY: the runtime calls each with the signature its selector has on an app delegate.
    unsafe {
        [
            Method {
                selector: sel!(application:openURL:options:),
                imp: mem::transmute::<OpenUrlFn, Imp>(open_url),
                types: get_bool_types("@@@"),
            },
            Method {
                selector: sel!(application:continueUserActivity:restorationHandler:),
                imp: mem::transmute::<ContinueFn, Imp>(continue_user_activity),
                types: get_bool_types("@@@?"),
            },
        ]
    }
}

fn get_scene_delegate_methods() -> [Method; 3] {
    // SAFETY: the runtime calls each with the signature its selector has on a scene delegate.
    unsafe {
        [
            Method {
                selector: sel!(scene:willConnectToSession:options:),
                imp: mem::transmute::<ThreeObjectsFn, Imp>(scene_will_connect),
                types: c"v@:@@@",
            },
            Method {
                selector: sel!(scene:openURLContexts:),
                imp: mem::transmute::<TwoObjectsFn, Imp>(scene_open_url_contexts),
                types: c"v@:@@",
            },
            Method {
                selector: sel!(scene:continueUserActivity:),
                imp: mem::transmute::<TwoObjectsFn, Imp>(scene_continue_user_activity),
                types: c"v@:@@",
            },
        ]
    }
}

/// `application:openURL:options:`, for a URL that launched the app or came while it runs.
unsafe extern "C-unwind" fn open_url(
    this: *mut AnyObject,
    cmd: Sel,
    app: *mut AnyObject,
    url: *mut AnyObject,
    options: *mut AnyObject,
) -> Bool {
    let is_ours = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: UIKit passes an NSURL.
            deliver_url(unsafe { url.cast::<NSURL>().as_ref() })
        })
    })
    .unwrap_or(false);
    // SAFETY: these are the call's arguments.
    let is_theirs = match unsafe { hooks::find_next(this, cmd) } {
        Some(next) => {
            let (receiver, imp) = next.call_parts(this);
            // SAFETY: the method has this signature, as the selector's does on an app delegate.
            let send = unsafe { mem::transmute::<Imp, OpenUrlFn>(imp) };
            unsafe { send(receiver, cmd, app, url, options) }.as_bool()
        }
        // SAFETY: these are the call's arguments.
        None => unsafe { pass_on_to_old_method(this, app, url, options) },
    };
    Bool::new(is_ours || is_theirs)
}

/// Calls the app delegate's older open URL method, which UIKit only calls while the delegate
/// lacks the one ours added, and returns its answer.
///
/// # Safety
/// The arguments must be those of a call to our `open_url`.
unsafe fn pass_on_to_old_method(
    this: *mut AnyObject,
    app: *mut AnyObject,
    url: *mut AnyObject,
    options: *mut AnyObject,
) -> bool {
    // SAFETY: the caller passes the object the call came to.
    let Some(delegate) = (unsafe { this.as_ref() }) else {
        return false;
    };
    let with_source = sel!(application:openURL:sourceApplication:annotation:);
    if responds_to(delegate, with_source) {
        // SAFETY: the caller passes UIKit's options dictionary, or nil.
        let options = unsafe { options.cast::<NSDictionary>().as_ref() };
        let get_option = |key: &NSString| options.and_then(|options| options.objectForKey(key));
        // The keys' values, as the constants aren't in every iOS version Rust supports.
        let source = get_option(ns_string!(
            "UIApplicationOpenURLOptionsSourceApplicationKey"
        ));
        let annotation = get_option(ns_string!("UIApplicationOpenURLOptionsAnnotationKey"));
        // SAFETY: the method takes the app, the URL, a string or nil and an object or nil.
        let handled: Bool = unsafe {
            msg_send![
                delegate,
                application: app,
                openURL: url,
                sourceApplication: source.as_deref(),
                annotation: annotation.as_deref()
            ]
        };
        return handled.as_bool();
    }
    let handle_open_url = sel!(application:handleOpenURL:);
    if responds_to(delegate, handle_open_url) {
        // SAFETY: the method takes the app and the URL.
        let handled: Bool = unsafe { msg_send![delegate, application: app, handleOpenURL: url] };
        return handled.as_bool();
    }
    false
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
            // SAFETY: UIKit passes an NSUserActivity.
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

/// `scene:willConnectToSession:options:`, whose options hold the URLs and universal links that
/// launched the scene.
unsafe extern "C-unwind" fn scene_will_connect(
    this: *mut AnyObject,
    cmd: Sel,
    scene: *mut AnyObject,
    session: *mut AnyObject,
    options: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: UIKit passes a UISceneConnectionOptions.
            let Some(options) = (unsafe { options.as_ref() }) else {
                return;
            };
            // SAFETY: both take nothing and return a set.
            let contexts: Option<Retained<AnyObject>> = unsafe { msg_send![options, URLContexts] };
            deliver_url_contexts(contexts.as_deref());
            let activities: Option<Retained<AnyObject>> =
                unsafe { msg_send![options, userActivities] };
            for activity in get_set_items(activities.as_deref()) {
                deliver_user_activity(activity.downcast_ref::<NSUserActivity>());
            }
        })
    });
    // SAFETY: these are the call's arguments.
    if let Some(next) = unsafe { hooks::find_next(this, cmd) } {
        let (receiver, imp) = next.call_parts(this);
        // SAFETY: the method takes three objects, as the selector's does on a scene delegate.
        let send = unsafe { mem::transmute::<Imp, ThreeObjectsFn>(imp) };
        unsafe { send(receiver, cmd, scene, session, options) };
    }
}

/// `scene:openURLContexts:`, for URLs that came while the scene runs.
unsafe extern "C-unwind" fn scene_open_url_contexts(
    this: *mut AnyObject,
    cmd: Sel,
    scene: *mut AnyObject,
    contexts: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        // SAFETY: UIKit passes a set of UIOpenURLContexts.
        autoreleasepool(|_| deliver_url_contexts(unsafe { contexts.as_ref() }))
    });
    // SAFETY: these are the call's arguments.
    unsafe { pass_on_two(this, cmd, scene, contexts) };
}

/// `scene:continueUserActivity:`, for universal links that came while the scene runs.
unsafe extern "C-unwind" fn scene_continue_user_activity(
    this: *mut AnyObject,
    cmd: Sel,
    scene: *mut AnyObject,
    activity: *mut AnyObject,
) {
    let _ = catch_panic(|| {
        autoreleasepool(|_| {
            // SAFETY: UIKit passes an NSUserActivity.
            deliver_user_activity(unsafe { activity.cast::<NSUserActivity>().as_ref() });
        })
    });
    // SAFETY: these are the call's arguments.
    unsafe { pass_on_two(this, cmd, scene, activity) };
}

/// Passes on a call that takes two objects, after ours.
///
/// # Safety
/// The arguments must be the call's, for a method taking two objects.
unsafe fn pass_on_two(
    this: *mut AnyObject,
    cmd: Sel,
    first: *mut AnyObject,
    second: *mut AnyObject,
) {
    // SAFETY: the caller passes the call's own arguments.
    let Some(next) = (unsafe { hooks::find_next(this, cmd) }) else {
        return;
    };
    let (receiver, imp) = next.call_parts(this);
    // SAFETY: the method takes two objects, as the caller guarantees.
    let send = unsafe { mem::transmute::<Imp, TwoObjectsFn>(imp) };
    unsafe { send(receiver, cmd, first, second) };
}

/// Passes the app the URL of each UIOpenURLContext in `contexts`, a set.
fn deliver_url_contexts(contexts: Option<&AnyObject>) {
    for context in get_set_items(contexts) {
        // SAFETY: `URL` takes nothing and returns the context's NSURL.
        let url: Option<Retained<NSURL>> = unsafe { msg_send![&*context, URL] };
        deliver_url(url.as_deref());
    }
}

/// The objects in `set`, an NSSet or nil.
fn get_set_items(set: Option<&AnyObject>) -> Vec<Retained<AnyObject>> {
    let Some(set) = set else {
        return Vec::new();
    };
    // SAFETY: an NSSet's `allObjects` takes nothing and returns an array.
    let items: Option<Retained<NSArray>> = unsafe { msg_send![set, allObjects] };
    items.map(|items| items.to_vec()).unwrap_or_default()
}

pub(super) fn opens_this_app(scheme: &str) -> Result<bool> {
    autoreleasepool(|_| {
        let Some(info) = NSBundle::mainBundle().infoDictionary() else {
            return Ok(false);
        };
        let url_types = info.objectForKey(ns_string!("CFBundleURLTypes"));
        let Some(url_types) = url_types.and_then(|types| types.downcast::<NSArray>().ok()) else {
            return Ok(false);
        };
        let is_listed = url_types.iter().any(|url_type| {
            get_dictionary(Some(url_type)).is_some_and(|url_type| {
                get_strings(url_type.objectForKey(ns_string!("CFBundleURLSchemes")))
                    .iter()
                    .any(|listed| listed.eq_ignore_ascii_case(scheme))
            })
        });
        Ok(is_listed)
    })
}
