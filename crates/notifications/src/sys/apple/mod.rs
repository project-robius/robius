mod categories;
#[cfg(feature = "apple-communication")]
mod communication;
mod completion;
mod delegate;
mod entitlements;
mod extension;
#[cfg(target_os = "macos")]
mod launch;
#[cfg(target_os = "ios")]
mod pending_work;

use std::{
    collections::HashMap,
    iter,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};

use block2::{DynBlock, RcBlock};
use delegate::RobiusNotificationsDelegate as Delegate;
use dispatch2::DispatchQueue;
use objc2::{
    encode::EncodeArgument,
    msg_send,
    rc::{autoreleasepool, Retained},
    runtime::{Bool, ProtocolObject},
    sel, ClassType,
};
use objc2_foundation::{
    ns_string, NSArray, NSBundle, NSDictionary, NSError, NSInteger, NSMutableCopying, NSNumber,
    NSObject, NSObjectProtocol, NSString, NSURL,
};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNErrorCode, UNErrorDomain,
    UNMutableNotificationContent, UNNotification, UNNotificationAttachment, UNNotificationContent,
    UNNotificationInterruptionLevel, UNNotificationRequest, UNNotificationSetting,
    UNNotificationSettings, UNNotificationSound, UNTimeIntervalNotificationTrigger,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

pub(crate) use completion::{begin_work, CompletionInner};
pub(crate) use extension::{run_service_extension, PushedInner};
#[cfg(target_os = "macos")]
pub(crate) use launch::is_launch_pending;

use super::Scheduling;
use crate::{
    callback::Callback,
    dispatch,
    error::build_never_answered_error,
    identity::{AppIdentity, Launch},
    lifetime::Pause,
    lock,
    notification::NotificationOptions,
    read_image_extension,
    show::{ReplyUpdateOptions, GENERATED_ID_PREFIX},
    split::{self, Step},
    Error, NotificationSettings, PermissionOptions, Result, SettingsScope, Sound, Urgency,
};

/// The userInfo key that marks a request as the crate's, so the delegate can tell its own
/// notifications from push notifications and other SDKs'.
const MARKER_KEY: &str = "robius.notification";
/// The userInfo key our metadata pairs are nested under.
const METADATA_KEY: &str = "robius.metadata";
/// The userInfo key that marks a passive notification, for systems without interruption levels.
const PASSIVE_KEY: &str = "robius.passive";
/// The userInfo key a message's own notification keeps its fingerprint under.
const FINGERPRINT_KEY: &str = "robius.fingerprint";
/// The userInfo key that keeps the id the app knows a notification by, where its request id isn't
/// that: an extension shows a push under the id the OS gave the push.
const ID_KEY: &str = "robius.id";
/// The largest image UN attaches, which its documentation gives as 10 MB: 10 × 1024 × 1024 bytes.
const MAX_IMAGE_ATTACHMENT_LEN: u64 = 10 * 1024 * 1024;

pub(crate) const SUPPORTED: bool = true;
/// The OS fires scheduled requests itself, even after the app exits.
pub(crate) const SCHEDULING: Scheduling = Scheduling::Os;
/// An iOS app's UI can go while its process stays.
pub(crate) const EXITS_WITH_UI: bool = cfg!(target_os = "macos");
pub(crate) const OPENS_SETTINGS: bool = cfg!(any(target_os = "ios", target_os = "macos"));

pub(crate) fn get_unavailable_error() -> Option<Error> {
    // The main bundle can't change while the process runs.
    static IS_APP_BUNDLE: OnceLock<bool> = OnceLock::new();
    let is_app_bundle =
        *IS_APP_BUNDLE.get_or_init(|| autoreleasepool(|_| ensure_app_bundle().is_ok()));
    (!is_app_bundle).then_some(Error::NoAppBundle)
}

/// Older messages repost without a banner, which takes passive delivery (iOS 15, macOS 12).
pub(crate) fn splits_messages() -> bool {
    objc2::available!(ios = 15.0, macos = 12.0)
}

pub(crate) fn register_app(_identity: &AppIdentity) -> Result<Launch> {
    // An extension isn't launched for interactions and can't schedule background tasks.
    if is_app_extension() {
        return Ok(Launch::Normal);
    }
    autoreleasepool(|_| {
        #[cfg(target_os = "macos")]
        launch::observe_launch();
        #[cfg(target_os = "ios")]
        pending_work::register();
    });
    // On macOS this becomes `Notification` once launch finishes, if it was for a button or reply.
    Ok(Launch::Normal)
}

pub(crate) fn run_exit_steps() {}

/// UN keeps the app's notifications after it exits, and launches it for their interactions.
pub(crate) fn has_notifications_needing_process() -> bool {
    false
}

/// Only macOS says late why it started the app, once launch finishes.
#[cfg(not(target_os = "macos"))]
pub(crate) fn is_launch_pending() -> bool {
    false
}

pub(crate) fn init_os_thread() {}

pub(crate) fn show(options: &NotificationOptions) -> Result<()> {
    // An image the app's own show can't read or copy is the app's to hear about, and one it
    // can't read fails it even when nothing would show, as on the other platforms.
    if let Some(image) = &options.image {
        crate::check_readable_file(image)?;
    }
    show_with(options, true)
}

/// Shows `options`, leaving out the notification's image if it can't be read or copied, unless
/// `is_image_required`. A split show still fails on that image if it can't be read, which its
/// plan checks before any step.
fn show_with(options: &NotificationOptions, is_image_required: bool) -> Result<()> {
    autoreleasepool(|_| {
        let center = get_notification_center()?;
        // Without our delegate installed, a foregrounded app shows nothing.
        ensure_delegate(center);
        let listing = if needs_listing(options) {
            list_notifications_of(center, &options.id)?
        } else {
            Listing::default()
        };
        if options.splits_messages() {
            let mut removed_any = false;
            let mut posted_any = false;
            let result = split::plan_show(options, &listing.listed).run(|step| match step {
                Step::Remove(id) => {
                    remove_notification(center, id, &listing);
                    removed_any = true;
                    Ok(())
                }
                Step::Post(post) => {
                    let request = build_request(
                        center,
                        &post.options,
                        post.is_quiet,
                        Some(post.fingerprint),
                        is_image_required,
                    )?;
                    add_request(center, request)?;
                    posted_any = true;
                    removed_any |= remove_extension_shown(center, &post.options.id, &listing);
                    Ok(())
                }
            });
            // Posting many messages takes seconds, in which an extension may have shown one too.
            if posted_any {
                removed_any |= remove_extension_duplicates(center, &options.id);
            }
            if removed_any {
                wait_until_sent(center);
            }
            return result;
        }
        if options.replace_only && listing.listed.is_empty() {
            return Ok(());
        }
        let is_showing = listing.listed.iter().any(|listed| listed.is_delivered);
        let is_quiet = is_showing && options.alerts_once();
        let request = build_request(center, options, is_quiet, None, is_image_required)?;
        // Its message notifications go after UN has taken it, so a failed show leaves them.
        // UN may still add one it never answers, but a duplicate beats losing them.
        add_request(center, request)?;
        // The add's wait doesn't cover the removals, which UN must have before a hold ends.
        let removed_messages = remove_message_notifications(center, &options.id, &listing);
        if remove_extension_shown(center, &options.id, &listing) || removed_messages {
            wait_until_sent(center);
        }
        split::remove_tracked(&options.id);
        Ok(())
    })
}

/// Whether a show needs what UN has for its id. A generated id has nothing to replace, but any
/// other may have an extension's notification to take the place of.
fn needs_listing(options: &NotificationOptions) -> bool {
    !options.has_generated_id
}

/// The request for `options`, with a message notification's `fingerprint` in it. It attaches the
/// newest message's picture, else the notification's image, which fails it if it can't be read or
/// copied and `is_image_required`. Any other picture that can't be used is left out.
fn build_request(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
    is_quiet: bool,
    fingerprint: Option<u64>,
    is_image_required: bool,
) -> Result<BuiltRequest> {
    let content = build_content(center, options, is_quiet, fingerprint);
    let image_copy = attach_images(&content, options, is_image_required)?;
    // Conversation notifications get the full communication treatment
    // (sender avatar, Focus integration) when the feature is enabled.
    let content = enrich_content(content, options);
    // A scheduled time becomes an OS-side trigger; no trigger = deliver right
    // away. Reusing an id replaces the older notification either way, and
    // cancel() also removes still-pending scheduled requests.
    let trigger = options.scheduled_time.map(|time| {
        // Core only passes a future time, but the interval must be > 0,
        // so we clamp it in case the deadline just passed.
        let seconds = time
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO)
            .as_secs_f64()
            .max(0.001);
        Retained::into_super(
            UNTimeIntervalNotificationTrigger::triggerWithTimeInterval_repeats(seconds, false),
        )
    });
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&options.id),
        &content,
        trigger.as_deref(),
    );
    Ok(BuiltRequest {
        request,
        image_copy,
    })
}

/// Attaches the newest message's picture to `content`, else the notification's image, which
/// fails if it can't be read or copied and `is_image_required`. Any other picture that can't be
/// used is left out. Returns the attached copy, which UN takes away once it accepts the content.
fn attach_images(
    content: &UNMutableNotificationContent,
    options: &NotificationOptions,
    is_image_required: bool,
) -> Result<Option<PathBuf>> {
    // A message's own notification shows its message's picture, and a combined one its newest
    // message's. One the OS won't attach counts as left out too.
    let message_image_copy = options
        .newest_message()
        .and_then(|message| message.image.as_deref())
        .and_then(|image| {
            check_message_image(image)
                .and_then(|()| attach_image(content, image))
                .unwrap_or_else(|error| {
                    log_warn!(
                        "couldn't use the image of a message of notification {}, so leaving it \
                         out: {error}",
                        options.id
                    );
                    None
                })
        });
    match (message_image_copy, &options.image) {
        (Some(copy), _) => Ok(Some(copy)),
        (None, Some(image)) => match attach_image(content, image) {
            Err(error) if !is_image_required => {
                log_warn!(
                    "couldn't use the image of notification {}, so leaving it out: {error}",
                    options.id
                );
                Ok(None)
            }
            result => result,
        },
        (None, None) => Ok(None),
    }
}

/// A request ready for UN, and the image copy UN takes away once it accepts the request.
struct BuiltRequest {
    request: Retained<UNNotificationRequest>,
    image_copy: Option<PathBuf>,
}

/// Hands UN a request from [`build_request`].
fn add_request(center: &UNUserNotificationCenter, built: BuiltRequest) -> Result<()> {
    let result = wait_for_answer(
        |block| center.addNotificationRequest_withCompletionHandler(&built.request, Some(block)),
        |error| check_error(error, "adding the notification"),
    )
    .unwrap_or_else(|| Err(build_never_answered_error()));
    // UN only takes the copy away when it accepts the request.
    if let (Err(_), Some(copy)) = (&result, built.image_copy) {
        let _ = std::fs::remove_file(copy);
    }
    // UN's answer doesn't always say that the app's notifications are turned off: iOS 26 and
    // macOS 27 accept the request but don't show it, and iOS 27 fails it with an unnamed error.
    if is_permission_denied(center) {
        return Err(Error::PermissionDenied);
    }
    result
}

/// Whether the user or the OS has turned the app's notifications off.
fn is_permission_denied(center: &UNUserNotificationCenter) -> bool {
    wait_for_answer(
        |block| center.getNotificationSettingsWithCompletionHandler(block),
        |settings: NonNull<UNNotificationSettings>| {
            let settings = unsafe { settings.as_ref() };
            settings.authorizationStatus() == UNAuthorizationStatus::Denied
        },
    )
    .unwrap_or(false)
}

/// Upgrades a conversation notification to a communication notification, falling back to
/// the plain content when that isn't possible (feature off, no messages, or an old OS).
#[cfg(feature = "apple-communication")]
fn enrich_content(
    content: Retained<UNMutableNotificationContent>,
    options: &NotificationOptions,
) -> Retained<UNNotificationContent> {
    communication::enrich(&content, options).unwrap_or_else(|| Retained::into_super(content))
}

#[cfg(not(feature = "apple-communication"))]
fn enrich_content(
    content: Retained<UNMutableNotificationContent>,
    _options: &NotificationOptions,
) -> Retained<UNNotificationContent> {
    Retained::into_super(content)
}

/// UN may still have taken a request it never answered, but with no in-process schedule or
/// progress bar here, nothing on screen depends on that.
pub(crate) fn show_may_have_happened() -> bool {
    false
}

// Nothing to update: these platforms don't render notification progress,
// so show() drew no bar in the first place.
pub(crate) fn update_progress(_options: &NotificationOptions) -> Result<()> {
    Ok(())
}

pub(crate) fn cancel(id: &str) -> Result<()> {
    autoreleasepool(|_| {
        let center = get_notification_center()?;
        // Its message notifications and what an extension showed for it go with it, though it
        // still goes if UN won't list them.
        let listing = list_notifications_of(center, id);
        let os_ids = listing.iter().flat_map(|listing| &listing.os_ids);
        remove_requests(center, iter::once(id).chain(os_ids.map(String::as_str)));
        wait_until_sent(center);
        listing.map(drop)
    })
}

pub(crate) fn cancel_all() -> Result<()> {
    autoreleasepool(|_| {
        let center = get_notification_center()?;
        center.removeAllPendingNotificationRequests();
        center.removeAllDeliveredNotifications();
        wait_until_sent(center);
        Ok(())
    })
}

pub(crate) fn request_permission(options: PermissionOptions, callback: Callback<bool>) {
    autoreleasepool(|_| {
        let center = match get_notification_center() {
            Ok(center) => center,
            Err(error) => return callback.send(Err(error)),
        };
        // Install the delegate now, so an OpenSettings event can reach us
        // even if the app never shows a notification first.
        ensure_delegate(center);
        categories::seed(center);
        let mut authorization = UNAuthorizationOptions::Alert
            | UNAuthorizationOptions::Sound
            | UNAuthorizationOptions::Badge;
        if options.provides_app_settings {
            // Makes the system's notification settings UI link back to the app.
            authorization |= UNAuthorizationOptions::ProvidesAppNotificationSettings;
        }
        if options.provisional {
            // Quiet delivery with no prompt; the OS grants this immediately.
            authorization |= UNAuthorizationOptions::Provisional;
        }
        // Critical-alert authorization shows a prompt, which a provisional request promises not to.
        if options.critical_alerts && !options.provisional {
            authorization |= UNAuthorizationOptions::CriticalAlert;
        }
        // The block must be a `Fn`, but our callback is `FnOnce`: park it for the one call.
        let callback = Mutex::new(Some(callback));
        let block = RcBlock::new(move |granted: Bool, error: *mut NSError| {
            let Some(callback) = lock(&callback).take() else {
                return;
            };
            if granted.as_bool() {
                return callback.send(Ok(true));
            }
            callback.send(match check_error(error, "the permission request") {
                Ok(()) | Err(Error::PermissionDenied) => Ok(false),
                Err(error) => Err(error),
            });
        });
        center.requestAuthorizationWithOptions_completionHandler(authorization, &block);
    })
}

pub(crate) fn init_interaction_listener() -> Result<()> {
    autoreleasepool(|_| {
        // UN only hands a launch's response to a delegate that's set before launch finishes.
        ensure_delegate(get_notification_center()?);
        // Also here, so a macOS launch for a button or reply is seen even without `register_app`.
        #[cfg(target_os = "macos")]
        if !is_app_extension() {
            launch::observe_launch();
        }
        dispatch::submit(|| {
            autoreleasepool(|_| {
                if let Ok(center) = get_notification_center() {
                    categories::seed(center);
                }
            })
        });
        Ok(())
    })
}

// Every scope reports app-level settings; that's all the OS exposes to apps here.
pub(crate) fn get_notification_settings(
    _scope: SettingsScope,
    callback: Callback<NotificationSettings>,
) {
    autoreleasepool(|_| {
        let center = match get_notification_center() {
            Ok(center) => center,
            Err(error) => return callback.send(Err(error)),
        };
        // The block must be a `Fn`, but our callback is `FnOnce`: park it for the one call.
        let callback = Mutex::new(Some(callback));
        let block = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            let Some(callback) = lock(&callback).take() else {
                return;
            };
            let settings = unsafe { settings.as_ref() };
            // Provisional/Ephemeral are limited grants, but notifications do get shown.
            let enabled = matches!(
                settings.authorizationStatus(),
                UNAuthorizationStatus::Authorized
                    | UNAuthorizationStatus::Provisional
                    | UNAuthorizationStatus::Ephemeral
            );
            callback.send(Ok(NotificationSettings {
                enabled,
                urgency: None,
                sound_enabled: map_setting(settings.soundSetting()),
                badge_enabled: map_setting(settings.badgeSetting()),
                customized_by_user: None,
                priority_conversation: None,
            }));
        });
        center.getNotificationSettingsWithCompletionHandler(&block);
    })
}

pub(crate) fn set_app_badge(count: u32) -> Result<()> {
    autoreleasepool(|_| {
        let center = get_notification_center()?;
        // setBadgeCount: only exists on iOS 16+/macOS 13+.
        if !center.respondsToSelector(sel!(setBadgeCount:withCompletionHandler:)) {
            set_badge_on_main_queue(count);
            return Ok(());
        }
        let count = NSInteger::try_from(count).unwrap_or(NSInteger::MAX);
        wait_for_answer(
            |block| center.setBadgeCount_withCompletionHandler(count, Some(block)),
            |error| check_error(error, "setting the badge"),
        )
        .unwrap_or_else(|| Err(build_never_answered_error()))
    })
}

/// Sets UIKit's badge number, for iOS before 16.
#[cfg(target_os = "ios")]
fn set_badge_on_main_queue(count: u32) {
    DispatchQueue::main().exec_async(move || {
        if let Some(app) = get_shared_application() {
            #[allow(deprecated)]
            app.setApplicationIconBadgeNumber(NSInteger::try_from(count).unwrap_or(NSInteger::MAX));
        }
    });
}

/// Sets the Dock tile's label, for macOS before 13.
#[cfg(target_os = "macos")]
fn set_badge_on_main_queue(count: u32) {
    // An extension has no Dock tile, and asking for the app object would make one.
    if is_app_extension() {
        return;
    }
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        let label = (count > 0).then(|| NSString::from_str(&count.to_string()));
        objc2_app_kit::NSApplication::sharedApplication(mtm)
            .dockTile()
            .setBadgeLabel(label.as_deref());
    });
}

#[cfg(not(any(target_os = "ios", target_os = "macos")))]
fn set_badge_on_main_queue(_count: u32) {}

pub(crate) fn get_active_notification_ids(callback: Callback<Vec<String>>) {
    let ids = autoreleasepool(|_| {
        let requests = get_delivered_requests(get_notification_center()?)
            .ok_or_else(build_never_answered_error)?;
        Ok(split::get_parent_ids(
            requests.into_iter().map(|request| request.id),
        ))
    });
    callback.send(ids);
}

// No per-channel or per-conversation pages here: every scope opens the same page.
pub(crate) fn open_notification_settings(_scope: SettingsScope) -> Result<()> {
    // An extension can't open other apps.
    if is_app_extension() {
        return Err(Error::Unsupported);
    }
    DispatchQueue::main().exec_async(open_app_settings);
    Ok(())
}

// iOS: deep-link to our app's page in the Settings app.
#[cfg(target_os = "ios")]
fn open_app_settings() {
    // "app-settings:" (iOS 8+). The notification-specific constant is
    // iOS 15.4+ only and might not even link on older systems.
    let Some(url) =
        NSURL::URLWithString(unsafe { objc2_ui_kit::UIApplicationOpenSettingsURLString })
    else {
        return;
    };
    if let Some(app) = get_shared_application() {
        // An empty options dictionary, so nothing to get the types wrong on.
        unsafe { app.openURL_options_completionHandler(&url, &NSDictionary::new(), None) };
    }
}

// macOS: jump to the Notifications pane of System Settings. This URL scheme
// is undocumented, so it's best-effort; openURL tells us whether it worked.
#[cfg(target_os = "macos")]
fn open_app_settings() {
    let is_opened = NSURL::URLWithString(ns_string!(
        "x-apple.systempreferences:com.apple.preference.notifications"
    ))
    .is_some_and(|url| objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url));
    if !is_opened {
        log_warn!("couldn't open the notification settings");
    }
}

// Other Apple platforms have no settings page we can open.
#[cfg(not(any(target_os = "ios", target_os = "macos")))]
fn open_app_settings() {}

// NotSupported (or anything unknown) means "can't say".
fn map_setting(setting: UNNotificationSetting) -> Option<bool> {
    match setting {
        UNNotificationSetting::Enabled => Some(true),
        UNNotificationSetting::Disabled => Some(false),
        _ => None,
    }
}

// Installs our delegate on the center. show() needs this too (for foreground
// presentation); interactions wait in the crate until the app sets a handler.
fn ensure_delegate(center: &UNUserNotificationCenter) {
    // The OS never calls an extension's delegate: the app gets the interactions.
    if is_app_extension() {
        return;
    }
    // The center only holds its delegate weakly, so this static keeps ours alive forever.
    static DELEGATE: OnceLock<DelegateHolder> = OnceLock::new();
    // Another delegate that takes the center over is only reported once.
    static IS_DISPLACED: AtomicBool = AtomicBool::new(false);
    let mut is_new = false;
    let ours = DELEGATE.get_or_init(|| {
        // The center has one delegate, so ours hands the one it replaces the calls about
        // notifications that aren't ours.
        let replaced = center.delegate();
        if replaced.is_some() {
            log_warn!(
                "replacing another UNUserNotificationCenter delegate, which still gets the calls \
                 about notifications that robius-notifications didn't post"
            );
        }
        let delegate = DelegateHolder(Delegate::new(replaced));
        center.setDelegate(Some(delegate.as_protocol()));
        is_new = true;
        delegate
    });
    if is_new || IS_DISPLACED.load(Ordering::Relaxed) {
        return;
    }
    // Ours isn't set again, which would only start a tug-of-war with the other one.
    let is_ours = center
        .delegate()
        .is_some_and(|current| std::ptr::eq(&*current, ours.as_protocol()));
    if !is_ours && !IS_DISPLACED.swap(true, Ordering::Relaxed) {
        log_warn!(
            "robius-notifications' UNUserNotificationCenter delegate was replaced, so taps, \
             buttons and replies no longer reach the app's handlers"
        );
    }
}

// After setup the delegate is only ever poked by ObjC callbacks, never from Rust, and it only
// pokes the delegate it replaced from those callbacks, on the thread UN made them on.
struct DelegateHolder(Retained<Delegate>);
unsafe impl Send for DelegateHolder {}
unsafe impl Sync for DelegateHolder {}

impl DelegateHolder {
    fn as_protocol(&self) -> &ProtocolObject<dyn UNUserNotificationCenterDelegate> {
        ProtocolObject::from_ref(&*self.0)
    }
}

// A bare binary can carry an embedded Info.plist with a bundle id (Makepad adds one),
// so only a `.app` path, or an app extension's `.appex`, shows the system knows the app.
fn ensure_app_bundle() -> Result<()> {
    let bundle = NSBundle::mainBundle();
    let path = bundle.bundlePath().to_string();
    let is_bundle = path.ends_with(".app") || path.ends_with(".appex");
    if is_bundle && bundle.bundleIdentifier().is_some() {
        Ok(())
    } else {
        Err(Error::NoAppBundle)
    }
}

/// Whether this process is an app extension, like a notification service extension, rather than
/// the app.
fn is_app_extension() -> bool {
    // The main bundle can't change while the process runs.
    static IS_APP_EXTENSION: OnceLock<bool> = OnceLock::new();
    *IS_APP_EXTENSION.get_or_init(|| {
        autoreleasepool(|_| {
            NSBundle::mainBundle()
                .bundlePath()
                .to_string()
                .ends_with(".appex")
        })
    })
}

/// The notification center, or [`Error::NoAppBundle`] where the system won't give one.
fn get_notification_center() -> Result<&'static UNUserNotificationCenter> {
    // Asked only once: when UN throws here, its one-time setup stays locked and a second ask hangs.
    static CENTER: OnceLock<Option<CenterHolder>> = OnceLock::new();
    let center = CENTER.get_or_init(|| {
        ensure_app_bundle().ok()?;
        // SAFETY: `currentNotificationCenter` takes nothing and returns the center or nil.
        let center: Option<Retained<UNUserNotificationCenter>> =
            objc2::exception::catch(|| unsafe {
                msg_send![UNUserNotificationCenter::class(), currentNotificationCenter]
            })
            .ok()
            .flatten();
        center.map(CenterHolder)
    });
    center
        .as_ref()
        .map(|center| &*center.0)
        .ok_or(Error::NoAppBundle)
}

struct CenterHolder(Retained<UNUserNotificationCenter>);
// SAFETY: the notification center may be used from any thread.
unsafe impl Send for CenterHolder {}
unsafe impl Sync for CenterHolder {}

/// The app's `UIApplication`, or `None` before `UIApplicationMain` made it, and in an extension,
/// which has none.
#[cfg(target_os = "ios")]
fn get_shared_application() -> Option<Retained<objc2_ui_kit::UIApplication>> {
    if is_app_extension() {
        return None;
    }
    // SAFETY: `sharedApplication` takes nothing and only returns the app UIKit made, or nil.
    // The handle is typed main-thread-only, as the app is, except that Apple documents
    // `beginBackgroundTaskWithName:expirationHandler:` and `endBackgroundTask:` as safe to call
    // from a non-main thread. Off the main thread, those two are all a caller may use it for
    // (not even `mtm()`), which is why the badge and settings callers use it on the main queue.
    unsafe { msg_send![objc2_ui_kit::UIApplication::class(), sharedApplication] }
}

/// Whether the app is in the background, as far as this thread can tell.
fn is_in_background() -> bool {
    #[cfg(target_os = "ios")]
    if objc2::MainThreadMarker::new().is_some() {
        return get_shared_application().is_some_and(|app| {
            app.applicationState() == objc2_ui_kit::UIApplicationState::Background
        });
    }
    false
}

/// The content for `options`. A quiet one makes no sound and doesn't light up the screen.
fn build_content(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
    is_quiet: bool,
    fingerprint: Option<u64>,
) -> Retained<UNMutableNotificationContent> {
    let content = UNMutableNotificationContent::new();
    if let Some(title) = options.display_title() {
        content.setTitle(&NSString::from_str(title));
    }
    if let Some(subtitle) = options.display_subtitle() {
        content.setSubtitle(&NSString::from_str(subtitle));
    }
    if let Some(body) = options.display_body() {
        content.setBody(&NSString::from_str(body));
    }
    if let Some(count) = options.badge_count {
        content.setBadge(Some(&NSNumber::new_u32(count)));
    }
    // An explicit group wins; otherwise a conversation groups its notifications.
    let thread_id = options.group.as_deref().or_else(|| {
        options
            .conversation
            .as_ref()
            .map(|conversation| conversation.id.as_str())
    });
    if let Some(thread_id) = thread_id {
        content.setThreadIdentifier(&NSString::from_str(thread_id));
    }
    // Critical alerts need the critical sound variants to play during DND.
    let sound = match (
        options.sound.as_ref().unwrap_or(&Sound::Default),
        options.bypass_dnd,
    ) {
        // A nil sound means silence.
        (Sound::Silent, _) => None,
        (Sound::Default, false) => Some(UNNotificationSound::defaultSound()),
        (Sound::Default, true) => Some(UNNotificationSound::defaultCriticalSound()),
        (Sound::Named(name), false) => {
            Some(UNNotificationSound::soundNamed(&NSString::from_str(name)))
        }
        (Sound::Named(name), true) => Some(UNNotificationSound::criticalSoundNamed(
            &NSString::from_str(name),
        )),
    };
    if let Some(sound) = sound.filter(|_| !is_quiet) {
        content.setSound(Some(&sound));
    }
    // bypass_dnd = a critical alert, which punches through DND/Focus. Without
    // the critical-alerts entitlement the OS silently downgrades it, which is fine.
    let level = if is_quiet {
        Some(UNNotificationInterruptionLevel::Passive)
    } else if options.bypass_dnd {
        Some(UNNotificationInterruptionLevel::Critical)
    } else {
        options.urgency.map(|urgency| match urgency {
            Urgency::Low => UNNotificationInterruptionLevel::Passive,
            Urgency::Normal | Urgency::High => UNNotificationInterruptionLevel::Active,
            Urgency::Critical => UNNotificationInterruptionLevel::TimeSensitive,
        })
    };
    // interruptionLevel only exists on iOS 15+/macOS 12+; calling it on older systems would crash.
    if let Some(level) = level.filter(|_| content.respondsToSelector(sel!(setInterruptionLevel:))) {
        content.setInterruptionLevel(level);
    }
    // relevanceScore is iOS 15+/macOS 12+ too.
    let is_urgent = matches!(options.urgency, Some(Urgency::High | Urgency::Critical));
    if is_urgent && content.respondsToSelector(sel!(setRelevanceScore:)) {
        content.setRelevanceScore(1.0);
    }
    let is_passive = level == Some(UNNotificationInterruptionLevel::Passive);
    set_user_info(&content, &options.metadata, is_passive, fingerprint);
    // progress, timestamp, persistent and lock_screen_visibility have no
    // UNNotification equivalent, so they're ignored here.
    if let Some(category_id) = categories::get_category_id(center, &options.actions) {
        content.setCategoryIdentifier(&NSString::from_str(&category_id));
    }
    content
}

/// Sets the userInfo of [`build_content`]: our marker, the metadata as a flat [k1, v1, ...] array
/// that keeps order and duplicate keys like the other backends, the passive flag and the
/// fingerprint.
fn set_user_info(
    content: &UNMutableNotificationContent,
    metadata: &[(String, String)],
    is_passive: bool,
    fingerprint: Option<u64>,
) {
    let mut keys = vec![ns_string!(MARKER_KEY)];
    let mut values: Vec<Retained<NSObject>> = vec![Retained::into_super(Retained::into_super(
        NSNumber::new_bool(true),
    ))];
    if !metadata.is_empty() {
        let flat: Vec<Retained<NSString>> = metadata
            .iter()
            .flat_map(|(key, value)| [NSString::from_str(key), NSString::from_str(value)])
            .collect();
        keys.push(ns_string!(METADATA_KEY));
        values.push(Retained::into_super(NSArray::from_retained_slice(&flat)));
    }
    if is_passive {
        keys.push(ns_string!(PASSIVE_KEY));
        values.push(Retained::into_super(Retained::into_super(
            NSNumber::new_bool(true),
        )));
    }
    if let Some(fingerprint) = fingerprint {
        keys.push(ns_string!(FINGERPRINT_KEY));
        values.push(Retained::into_super(NSString::from_str(
            &split::encode_fingerprint(fingerprint),
        )));
    }
    let user_info = NSDictionary::from_retained_objects(&keys, &values);
    // All plist-safe types (strings, an array of them, and numbers), which is what userInfo wants.
    unsafe { content.setUserInfo(&Retained::cast_unchecked(user_info)) };
}

/// Whether `request` is one the crate made, rather than a push notification or another SDK's.
fn is_crate_notification(request: &UNNotificationRequest) -> bool {
    let content = request.content();
    let user_info = content.userInfo();
    // A request from before the marker has another key of ours if it had metadata, a generated id
    // if it was shown without one, and a category of ours if it had actions (in the first builds,
    // always). From later builds, one that was passive or a message's own has another key of ours
    // too. So one that a later build showed with `set_id` and nothing else (no metadata, actions
    // or quiet delivery) has none of these, and counts as another's.
    let keys = [
        ns_string!(MARKER_KEY),
        ns_string!(METADATA_KEY),
        ns_string!(PASSIVE_KEY),
        ns_string!(FINGERPRINT_KEY),
        ns_string!(ID_KEY),
    ];
    keys.into_iter()
        .any(|key| user_info.objectForKey(key).is_some())
        || content
            .categoryIdentifier()
            .to_string()
            .starts_with(categories::CATEGORY_ID_PREFIX)
        || request
            .identifier()
            .to_string()
            .starts_with(GENERATED_ID_PREFIX)
}

/// The id the app knows `request` by: the one stored with an extension's notification, else the
/// request's own.
fn get_notification_id(request: &UNNotificationRequest) -> String {
    get_stored_id(&request.content()).unwrap_or_else(|| request.identifier().to_string())
}

/// The id that [`set_notification_id`] stored in `content`, if it did.
fn get_stored_id(content: &UNNotificationContent) -> Option<String> {
    content
        .userInfo()
        .objectForKey(ns_string!(ID_KEY))
        .and_then(|id| Some(id.downcast::<NSString>().ok()?.to_string()))
        .filter(|id| !id.is_empty())
}

/// Stores `id` in `content`'s userInfo as the id the app knows it by.
fn set_notification_id(content: &UNMutableNotificationContent, id: &str) {
    let user_info = content.userInfo().mutableCopy();
    let id = NSString::from_str(id);
    // SAFETY: both are strings, which userInfo takes.
    unsafe {
        let _: () = msg_send![&*user_info, setObject: &*id, forKey: ns_string!(ID_KEY)];
        content.setUserInfo(&user_info);
    }
}

/// Reads back the metadata pairs that [`build_content`] stored in userInfo.
fn get_metadata(content: &UNNotificationContent) -> Vec<(String, String)> {
    let Some(value) = content
        .userInfo()
        .objectForKey(&NSString::from_str(METADATA_KEY))
    else {
        return Vec::new();
    };
    let Some(flat) = value.downcast_ref::<NSArray>() else {
        return Vec::new();
    };
    let mut strings = flat
        .iter()
        .filter_map(|item| item.downcast::<NSString>().ok())
        .map(|string| string.to_string());
    let mut pairs = Vec::new();
    while let (Some(key), Some(value)) = (strings.next(), strings.next()) {
        pairs.push((key, value));
    }
    pairs
}

// The system MOVES the attached file into its own store (only bundle-internal
// files get copied), so hand it a throwaway copy and keep the caller's file intact.
// An image UN won't attach is left out, so the notification still shows.
fn attach_image(content: &UNMutableNotificationContent, image: &Path) -> Result<Option<PathBuf>> {
    crate::check_readable_file(image)?;
    // UN infers the type from the extension, so if the image's own isn't one it knows,
    // the copy gets the one its first bytes call for.
    let extension = get_copy_extension(image);
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = format!("robius-notification-{}-{count}", std::process::id());
    if let Some(extension) = extension {
        name.push('.');
        name.push_str(extension);
    }
    let copy = std::env::temp_dir().join(name);
    if let Err(error) = std::fs::copy(image, &copy) {
        // A copy that failed partway would otherwise stay behind.
        let _ = std::fs::remove_file(&copy);
        return Err(error.into());
    }
    let attachment = match NSURL::from_file_path(&copy) {
        // An empty identifier makes the system generate one.
        Some(url) => unsafe {
            UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                ns_string!(""),
                &url,
                None,
            )
        }
        .map_err(|error| error.localizedDescription().to_string()),
        None => Err("its copy has no file URL".to_owned()),
    };
    match attachment {
        Ok(attachment) => {
            content.setAttachments(&NSArray::from_retained_slice(&[attachment]));
            Ok(Some(copy))
        }
        // e.g. an unsupported file type or an over-sized image
        Err(reason) => {
            log_warn!("leaving out an image the OS won't attach: {reason}");
            let _ = std::fs::remove_file(&copy);
            Ok(None)
        }
    }
}

/// Fails on a message's picture that UN shouldn't get: one whose copy wouldn't be typed as a PNG,
/// JPEG or GIF, or one over UN's limit for images.
pub(crate) fn check_message_image(image: &Path) -> Result<()> {
    // First, as reading a FIFO's first bytes would wait for a writer.
    crate::check_readable_file(image)?;
    let is_shown_type = get_copy_extension(image).is_some_and(|extension| {
        ["png", "jpg", "jpeg", "gif"]
            .iter()
            .any(|shown| extension.eq_ignore_ascii_case(shown))
    });
    let reason = if !is_shown_type {
        "not a PNG, JPEG or GIF"
    } else if std::fs::metadata(image)?.len() > MAX_IMAGE_ATTACHMENT_LEN {
        "over the 10 MB UserNotifications takes"
    } else {
        return Ok(());
    };
    Err(std::io::Error::new(std::io::ErrorKind::InvalidData, reason).into())
}

/// The extension `image`'s copy gets, which UN types it by: its own, unless UN doesn't know that
/// one and the image's first bytes call for one it does.
fn get_copy_extension(image: &Path) -> Option<&str> {
    let extension = image.extension().and_then(|extension| extension.to_str());
    let is_known_extension = extension.is_some_and(|extension| {
        ["png", "jpg", "jpeg", "gif", "heic"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    if is_known_extension {
        extension
    } else {
        read_image_extension(image).or(extension)
    }
}

/// Hands `call` a completion block, then waits for what `answer` makes of the block's argument.
///
/// `None` if the OS lets go of the block without calling it.
fn wait_for_answer<A: EncodeArgument, T: Send + 'static>(
    call: impl FnOnce(&DynBlock<dyn Fn(A)>),
    answer: impl Fn(A) -> T + Send + 'static,
) -> Option<T> {
    wait_for_answer_until(None, call, answer)
}

/// Like [`wait_for_answer`], but also `None` once `deadline` passes.
fn wait_for_answer_until<A: EncodeArgument, T: Send + 'static>(
    deadline: Option<Instant>,
    call: impl FnOnce(&DynBlock<dyn Fn(A)>),
    answer: impl Fn(A) -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = mpsc::channel();
    let block = RcBlock::new(move |argument: A| {
        // After the deadline no one receives it, so the answer is just dropped.
        let _ = sender.send(answer(argument));
    });
    call(&block);
    // Only the OS's copy of the block may keep the channel open.
    drop(block);
    match deadline {
        Some(deadline) => receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok(),
        None => receiver.recv().ok(),
    }
}

/// Waits until UN has sent the server every call made before this one.
fn wait_until_sent(center: &UNUserNotificationCenter) {
    wait_until_sent_by(center, None);
}

/// Like [`wait_until_sent`], but gives up at `deadline`; false if UN didn't answer in time.
// UN sends calls in order and answers this query only after sending it.
fn wait_until_sent_by(center: &UNUserNotificationCenter, deadline: Option<Instant>) -> bool {
    wait_for_answer_until(
        deadline,
        |block| center.getNotificationSettingsWithCompletionHandler(block),
        |_: NonNull<UNNotificationSettings>| {},
    )
    .is_some()
}

/// The ids of a delivered or pending request and of its category.
struct RequestIds {
    /// The id the app knows it by.
    id: String,
    /// UN's identifier for it, which differs from `id` for an extension's notification.
    os_id: String,
    category_id: String,
    /// The fingerprint a message notification was posted with.
    fingerprint: Option<u64>,
}

impl RequestIds {
    fn of(request: &UNNotificationRequest) -> Self {
        let content = request.content();
        let fingerprint = content
            .userInfo()
            .objectForKey(ns_string!(FINGERPRINT_KEY))
            .and_then(|value| {
                split::decode_fingerprint(&value.downcast_ref::<NSString>()?.to_string())
            });
        Self {
            id: get_notification_id(request),
            os_id: request.identifier().to_string(),
            category_id: content.categoryIdentifier().to_string(),
            fingerprint,
        }
    }
}

/// Waits for the app's delivered notifications, or `None` if UN never answers.
fn get_delivered_requests(center: &UNUserNotificationCenter) -> Option<Vec<RequestIds>> {
    get_delivered_requests_until(center, None)
}

/// Like [`get_delivered_requests`], but also `None` once `deadline` passes.
fn get_delivered_requests_until(
    center: &UNUserNotificationCenter,
    deadline: Option<Instant>,
) -> Option<Vec<RequestIds>> {
    wait_for_answer_until(
        deadline,
        |block| center.getDeliveredNotificationsWithCompletionHandler(block),
        |notifications: NonNull<NSArray<UNNotification>>| {
            let notifications = unsafe { notifications.as_ref() };
            notifications
                .iter()
                .map(|notification| RequestIds::of(&notification.request()))
                .collect()
        },
    )
}

/// Waits for the app's scheduled notifications, or `None` if UN never answers.
fn get_pending_requests(center: &UNUserNotificationCenter) -> Option<Vec<RequestIds>> {
    get_pending_requests_until(center, None)
}

/// Like [`get_pending_requests`], but also `None` once `deadline` passes.
fn get_pending_requests_until(
    center: &UNUserNotificationCenter,
    deadline: Option<Instant>,
) -> Option<Vec<RequestIds>> {
    wait_for_answer_until(
        deadline,
        |block| center.getPendingNotificationRequestsWithCompletionHandler(block),
        |requests: NonNull<NSArray<UNNotificationRequest>>| {
            let requests = unsafe { requests.as_ref() };
            requests
                .iter()
                .map(|request| RequestIds::of(&request))
                .collect()
        },
    )
}

/// What UN has for a notification, delivered or pending: itself and its messages' notifications,
/// by the ids the app knows them by, whether the app or an extension showed them.
#[derive(Default)]
struct Listing {
    listed: Vec<split::Listed>,
    /// UN's identifier for each of `listed`, in the same order.
    os_ids: Vec<String>,
}

impl Listing {
    /// UN's identifiers for what the app knows as `id`.
    fn get_os_ids<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.listed
            .iter()
            .zip(&self.os_ids)
            .filter(move |(listed, _)| listed.id == id)
            .map(|(_, os_id)| os_id.as_str())
    }
}

/// What UN has for notification `id`.
fn list_notifications_of(center: &UNUserNotificationCenter, id: &str) -> Result<Listing> {
    list_notifications_of_until(center, id, None).ok_or_else(build_never_answered_error)
}

/// Like [`list_notifications_of`], but `None` if UN never answers, or not before `deadline`.
fn list_notifications_of_until(
    center: &UNUserNotificationCenter,
    id: &str,
    deadline: Option<Instant>,
) -> Option<Listing> {
    // Pending goes first, so a request that fires in between still shows up in one of them.
    let pending = get_pending_requests_until(center, deadline)?;
    let delivered = get_delivered_requests_until(center, deadline)?;
    let requests: Vec<(RequestIds, bool)> = pending
        .into_iter()
        .map(|request| (request, false))
        .chain(delivered.into_iter().map(|request| (request, true)))
        .filter(|(request, _)| {
            request.id == id || split::is_message_notification_of(&request.id, id)
        })
        .collect();
    // Two showing with one id, the app's and an extension's from shows that crossed, can't both be
    // up to date, so a split posts that message again, which leaves just one.
    let mut showing_counts: HashMap<&str, usize> = HashMap::new();
    for (request, is_delivered) in &requests {
        if *is_delivered {
            *showing_counts.entry(&request.id).or_default() += 1;
        }
    }
    let is_duplicate = |id: &str| showing_counts.get(id).is_some_and(|count| *count > 1);
    let mut listing = Listing::default();
    for (request, is_delivered) in &requests {
        let fingerprint = request.fingerprint.filter(|_| !is_duplicate(&request.id));
        listing.listed.push(split::Listed {
            id: request.id.clone(),
            is_delivered: *is_delivered,
            fingerprint,
        });
        listing.os_ids.push(request.os_id.clone());
    }
    Some(listing)
}

/// Removes the delivered and pending notifications with these ids.
fn remove_requests(
    center: &UNUserNotificationCenter,
    ids: impl IntoIterator<Item = impl AsRef<str>>,
) {
    let ids = build_id_list(ids);
    center.removePendingNotificationRequestsWithIdentifiers(&ids);
    center.removeDeliveredNotificationsWithIdentifiers(&ids);
}

/// Removes what UN has that the app knows as `id`, whoever showed it.
fn remove_notification(center: &UNUserNotificationCenter, id: &str, listing: &Listing) {
    remove_requests(center, iter::once(id).chain(listing.get_os_ids(id)));
}

/// Removes the message notifications in `listing` that belong to notification `id`, returning
/// whether there were any.
fn remove_message_notifications(
    center: &UNUserNotificationCenter,
    id: &str,
    listing: &Listing,
) -> bool {
    let children: Vec<&str> = listing
        .listed
        .iter()
        .zip(&listing.os_ids)
        .filter(|(listed, _)| split::is_message_notification_of(&listed.id, id))
        .map(|(_, os_id)| os_id.as_str())
        .collect();
    if children.is_empty() {
        return false;
    }
    remove_requests(center, children);
    true
}

/// Removes what an extension showed in `listing` for `id`, which a request with that id just
/// replaced, returning whether there was any.
fn remove_extension_shown(center: &UNUserNotificationCenter, id: &str, listing: &Listing) -> bool {
    let os_ids: Vec<&str> = listing
        .get_os_ids(id)
        .filter(|os_id| *os_id != id)
        .collect();
    if os_ids.is_empty() {
        return false;
    }
    remove_requests(center, os_ids);
    true
}

/// Removes what an extension showed for messages of notification `id` that the app shows as well,
/// returning whether there was any.
fn remove_extension_duplicates(center: &UNUserNotificationCenter, id: &str) -> bool {
    let Ok(listing) = list_notifications_of(center, id) else {
        return false;
    };
    let duplicates: Vec<&str> = listing
        .listed
        .iter()
        .zip(&listing.os_ids)
        .filter(|(listed, os_id)| listed.id != **os_id && listing.os_ids.contains(&listed.id))
        .map(|(_, os_id)| os_id.as_str())
        .collect();
    if duplicates.is_empty() {
        return false;
    }
    remove_requests(center, duplicates);
    true
}

fn build_id_list(ids: impl IntoIterator<Item = impl AsRef<str>>) -> Retained<NSArray<NSString>> {
    let ids: Vec<Retained<NSString>> = ids
        .into_iter()
        .map(|id| NSString::from_str(id.as_ref()))
        .collect();
    NSArray::from_retained_slice(&ids)
}

/// The OS's answer as a result: UN's "not allowed" is the user's choice, anything else a failure.
fn check_error(error: *mut NSError, what: &str) -> Result<()> {
    let Some(error) = (unsafe { error.as_ref() }) else {
        return Ok(());
    };
    let is_un_error = unsafe { UNErrorDomain }.is_some_and(|domain| *error.domain() == *domain);
    if is_un_error && UNErrorCode(error.code()) == UNErrorCode::NotificationsNotAllowed {
        return Err(Error::PermissionDenied);
    }
    Err(Error::Platform(format!(
        "{what} failed: {}",
        error.localizedDescription()
    )))
}

pub(crate) fn remove_conversation(conversation_id: &str) -> Result<()> {
    delete_donations(Some(conversation_id))
}

pub(crate) fn remove_all_conversations() -> Result<()> {
    delete_donations(None)
}

#[cfg(feature = "apple-communication")]
fn delete_donations(conversation_id: Option<&str>) -> Result<()> {
    autoreleasepool(|_| communication::delete_donations(conversation_id))
}

// Only the `apple-communication` feature donates anything.
#[cfg(not(feature = "apple-communication"))]
fn delete_donations(_conversation_id: Option<&str>) -> Result<()> {
    Ok(())
}

// There's no status line here, so the notice tells the user how the reply is going.
pub(crate) fn update_after_reply(id: &str, update: ReplyUpdateOptions) -> Result<()> {
    // The crate shows the notice on the app's behalf, so it goes without an image it can't use.
    let shown = update
        .notice
        .as_ref()
        .map_or(Ok(()), |notice| show_with(notice, false));
    let is_replaced = update.notice.is_some_and(|notice| notice.id == id);
    let removed = if update.is_sent && !is_replaced {
        autoreleasepool(|_| {
            let center = get_notification_center()?;
            let listing = list_notifications_of(center, id);
            let delivered: Vec<(&str, &str)> = listing
                .iter()
                .flat_map(|listing| listing.listed.iter().zip(&listing.os_ids))
                .filter(|(listed, _)| listed.is_delivered)
                .map(|(listed, os_id)| (listed.id.as_str(), os_id.as_str()))
                .collect();
            let os_ids = delivered.iter().map(|(_, os_id)| *os_id);
            center.removeDeliveredNotificationsWithIdentifiers(&build_id_list(
                iter::once(id).chain(os_ids),
            ));
            // We forget just the ones we remove, so a message the user dismissed stays gone.
            for (child, _) in delivered.iter().filter(|(child, _)| *child != id) {
                split::remove_tracked(child);
            }
            wait_until_sent(center);
            listing.map(drop)
        })
    } else {
        Ok(())
    };
    shown.and(removed)
}

// Completions update the request from other threads too, so the update reads the flag itself.
#[cfg(target_os = "ios")]
pub(crate) fn set_has_pending_work(_has_pending_work: bool) -> Result<()> {
    autoreleasepool(|_| pending_work::update_request())
}

// A background launch's idle check is all that pending work changes here.
#[cfg(not(target_os = "ios"))]
pub(crate) fn set_has_pending_work(_has_pending_work: bool) -> Result<()> {
    Ok(())
}

pub(crate) fn unregister_app(_identity: &AppIdentity) -> Result<()> {
    Ok(())
}

pub(crate) fn pause_activations(_reason: Pause) {}

pub(crate) fn resume_activations() {}

pub(crate) fn close_activations_if(is_idle: impl FnOnce() -> bool) -> bool {
    is_idle()
}

// Jobs wait for what UN must have before a hold ends, and a hold ends on the main queue, behind
// any work they queued there.
pub(crate) fn run_after_os_effects(then: Box<dyn FnOnce() + Send>) {
    then();
}

pub(crate) fn check_available() -> Result<()> {
    Ok(())
}

pub(crate) fn wake_at(_deadline: SystemTime) -> Result<()> {
    Ok(())
}

pub(crate) fn cancel_wake() {}

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use block2::DynBlock;
    use objc2::rc::Retained;
    use objc2_foundation::{ns_string, NSDictionary, NSString};
    use objc2_user_notifications::{
        UNMutableNotificationContent, UNNotificationContent, UNNotificationRequest,
    };

    use super::categories::CATEGORY_ID_PREFIX;
    use crate::show::generate_id;

    // A `cargo test` binary isn't a .app bundle, so the guard must say no, since touching
    // UNUserNotificationCenter here would throw an ObjC exception and kill the process.
    #[test]
    fn unpackaged_binary_has_no_app_bundle() {
        assert!(matches!(
            super::ensure_app_bundle(),
            Err(crate::Error::NoAppBundle)
        ));
    }

    // No UN call, and the same answers on every OS version.
    #[test]
    fn generated_ids_skip_listing() {
        let mut options = crate::Notification::new().set_only_alert_once(true).options;
        options.has_generated_id = true;
        assert!(!super::needs_listing(&options));

        let mut options = crate::Notification::new()
            .set_progress(crate::Progress::Indeterminate)
            .options;
        options.has_generated_id = true;
        assert!(!super::needs_listing(&options));

        let options = crate::Notification::new()
            .set_id("a")
            .set_only_alert_once(true)
            .options;
        assert!(super::needs_listing(&options));
    }

    // UN may keep a block without ever calling it, so a bounded wait has to end by itself.
    #[test]
    fn bounded_wait_ends_at_its_deadline() {
        let (sender, receiver) = mpsc::channel();
        // On a thread, so a wait that ignores its deadline fails the test instead of hanging it.
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(50);
            let called = super::wait_for_answer_until(
                Some(deadline),
                |block: &DynBlock<dyn Fn(i32)>| block.call((1,)),
                |argument| argument,
            );
            let mut kept = None;
            let uncalled = super::wait_for_answer_until(
                Some(deadline),
                |block: &DynBlock<dyn Fn(i32)>| kept = Some(block.copy()),
                |argument| argument,
            );
            let is_past_deadline = Instant::now() >= deadline;
            // The answer then comes with no one waiting, which mustn't panic.
            kept.expect("the call keeps the block").call((2,));
            sender.send((called, uncalled, is_past_deadline))
        });
        let result = receiver.recv_timeout(Duration::from_secs(10));
        assert_eq!(result, Ok((Some(1), None, true)));
    }

    /// Content with these userInfo keys, each set to an empty string, and this category.
    fn build_content_with(
        keys: &[&NSString],
        category_id: &str,
    ) -> Retained<UNMutableNotificationContent> {
        let values: Vec<Retained<NSString>> = keys.iter().map(|_| NSString::new()).collect();
        let user_info = NSDictionary::from_retained_objects(keys, &values);
        let content = UNMutableNotificationContent::new();
        unsafe { content.setUserInfo(&Retained::cast_unchecked(user_info)) };
        content.setCategoryIdentifier(&NSString::from_str(category_id));
        content
    }

    #[test]
    fn message_pictures_must_be_png_jpeg_or_gif_up_to_10_mb() {
        let name = format!("robius-notifications-un-pictures-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let png = b"\x89PNG\r\n\x1a\n".as_slice();
        let heic = b"\0\0\0\x18ftypheic".as_slice();
        let files = [
            ("upper.PNG", png),
            ("photo.jpeg", b"\xFF\xD8\xFF".as_slice()),
            // Typed by its first bytes, as its copy would be.
            ("no-extension", png),
            ("misnamed.webp", png),
            ("real.webp", b"RIFF\x1a\0\0\0WEBPVP8L".as_slice()),
            // HEIC isn't one of them, though UN takes it.
            ("photo.heic", heic),
            ("no-extension-heic", heic),
        ];
        let mut results: Vec<(&str, bool)> = files
            .iter()
            .map(|(name, bytes)| {
                let path = folder.join(name);
                std::fs::write(&path, bytes).unwrap();
                (*name, super::check_message_image(&path).is_ok())
            })
            .collect();
        // Set by length alone, so nothing that big is written.
        for (name, len) in [
            ("at-limit.jpg", super::MAX_IMAGE_ATTACHMENT_LEN),
            ("over-limit.jpg", super::MAX_IMAGE_ATTACHMENT_LEN + 1),
        ] {
            let path = folder.join(name);
            std::fs::File::create(&path).unwrap().set_len(len).unwrap();
            results.push((name, super::check_message_image(&path).is_ok()));
        }
        let _ = std::fs::remove_dir_all(&folder);
        let expected = [
            ("upper.PNG", true),
            ("photo.jpeg", true),
            ("no-extension", true),
            ("misnamed.webp", true),
            ("real.webp", false),
            ("photo.heic", false),
            ("no-extension-heic", false),
            ("at-limit.jpg", true),
            ("over-limit.jpg", false),
        ];
        assert_eq!(results, expected);
    }

    /// Whether a request with this id for `content` is the crate's.
    fn is_crate_request(id: &str, content: &UNNotificationContent) -> bool {
        let id = NSString::from_str(id);
        let request =
            UNNotificationRequest::requestWithIdentifier_content_trigger(&id, content, None);
        super::is_crate_notification(&request)
    }

    // Requests are plain objects, so this needs no app bundle and no UN center.
    #[test]
    fn only_notifications_the_crate_marked_are_its_own() {
        // Even one with no metadata, no passive flag and no fingerprint.
        let ours = UNMutableNotificationContent::new();
        super::set_user_info(&ours, &[], false, None);
        assert!(is_crate_request("a", &ours));
        // A push notification's userInfo is its payload.
        let push = build_content_with(&[ns_string!("aps"), ns_string!("room_id")], "MESSAGE");
        assert!(!is_crate_request("push", &push));
        let bare = build_content_with(&[], "");
        assert!(!is_crate_request("a", &bare));
        // Ones posted before the marker, with metadata, with actions or without an id.
        let with_metadata = build_content_with(&[ns_string!(super::METADATA_KEY)], "");
        assert!(is_crate_request("a", &with_metadata));
        let category_id = format!("{CATEGORY_ID_PREFIX}actions-0123456789abcdef");
        let with_actions = build_content_with(&[], &category_id);
        assert!(is_crate_request("a", &with_actions));
        assert!(is_crate_request(&generate_id(), &bare));
        // The first builds gave one without actions this category.
        let from_first_builds = build_content_with(&[], "robius-notifications-base");
        assert!(is_crate_request("a", &from_first_builds));
    }
}
