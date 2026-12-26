//! The notification service extension: the principal class the OS hands each push to, and what a
//! `PushedNotification` holds until it answers.

use std::{
    ffi::{c_char, c_int},
    iter, mem,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::NonNull,
    sync::{Arc, Mutex, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
use objc2::{
    define_class, msg_send,
    rc::{autoreleasepool, Allocated, Retained},
    runtime::{AnyObject, Bool},
    sel, ClassType, DefinedClass, MainThreadMarker, Message,
};
use objc2_foundation::{
    ns_string, NSArray, NSBundle, NSDictionary, NSError, NSJSONSerialization, NSJSONWritingOptions,
    NSMutableCopying, NSNumber, NSObjectProtocol, NSProcessInfo, NSString,
};
use objc2_user_notifications::{
    UNMutableNotificationContent, UNNotificationContent, UNNotificationInterruptionLevel,
    UNNotificationRequest, UNNotificationServiceExtension, UNUserNotificationCenter,
};

use super::Listing;
use crate::{
    dispatch,
    lazy_thread::run_caught,
    lock,
    notification::NotificationOptions,
    split::{self, Post, Step},
    Error, PushedNotification, Result,
};

/// The class the extension's Info.plist must name as its `NSExtensionPrincipalClass`.
const PRINCIPAL_CLASS: &str = "RobiusNotificationService";
/// The extension point the extension's Info.plist must name.
const EXTENSION_POINT: &str = "com.apple.usernotifications.service";
/// The subsystem that hands pushes to the principal class, which the extension's Info.plist must
/// name on macOS. On iOS, UIKit's does that without being named.
#[cfg(target_os = "macos")]
const SUBSYSTEM: &str = "NSExtensionService_Subsystem";
/// How long the app still has to answer once the OS says it's giving up, before the original
/// shows. The OS shows the original itself soon after, but without a badge the app set.
const EXPIRY_GRACE: Duration = Duration::from_secs(1);
/// Whether what the extension shows can be more than the push itself. On macOS, the app couldn't see
/// or remove anything else.
const CAN_SHOW_SEVERAL: bool = cfg!(not(target_os = "macos"));
/// How long to wait for the OS to list a push that's then taken down. It never lists one that came
/// while the app was open.
const TAKE_DOWN_TIME_LIMIT: Duration = Duration::from_secs(5);
/// How long to wait before checking again whether the OS lists it, which doubles each time.
const TAKE_DOWN_FIRST_PAUSE: Duration = Duration::from_millis(10);
/// How long to wait for the OS to set the badge before what shows brings it instead.
const BADGE_TIME_LIMIT: Duration = Duration::from_millis(500);
/// The entitlement that lets an extension show nothing for a push on iOS.
const FILTERING_ENTITLEMENT: &str = "com.apple.developer.usernotifications.filtering";

type Handler = Box<dyn Fn(PushedNotification) + Send + Sync>;

/// The app's handler, set once before the OS can hand over a push.
static HANDLER: OnceLock<Handler> = OnceLock::new();

#[link(name = "Foundation", kind = "framework")]
extern "C" {
    /// Runs an app extension's process; Foundation exports it, though no header declares it.
    fn NSExtensionMain(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

extern "C" {
    fn _NSGetArgc() -> *mut c_int;
    fn _NSGetArgv() -> *mut *mut *mut c_char;
}

pub(crate) fn run_service_extension(handler: Handler) -> Result<()> {
    if MainThreadMarker::new().is_none() {
        return Err(Error::Platform(
            "run_service_extension must run on the main thread".to_owned(),
        ));
    }
    autoreleasepool(|_| check_extension_bundle())?;
    HANDLER.set(handler).map_err(|_| Error::HandlerAlreadySet)?;
    // NSExtensionMain looks the principal class up by name, and defined classes only register
    // when first used.
    let _ = RobiusNotificationService::class();
    // SAFETY: these are the process's own arguments, as `main` got them, and this is the main
    // thread, which NSExtensionMain keeps for its run loop.
    let code = unsafe { NSExtensionMain(*_NSGetArgc(), *_NSGetArgv()) };
    std::process::exit(code)
}

/// Fails unless this process is a notification service extension whose principal class is ours.
fn check_extension_bundle() -> Result<()> {
    if !super::is_app_extension() {
        return Err(Error::NoAppBundle);
    }
    let extension = NSBundle::mainBundle()
        .objectForInfoDictionaryKey(ns_string!("NSExtension"))
        .and_then(|extension| extension.downcast::<NSDictionary>().ok());
    let get = |key: &NSString| {
        let value = extension.as_ref()?.objectForKey(key)?;
        Some(value.downcast::<NSString>().ok()?.to_string())
    };
    let point = get(ns_string!("NSExtensionPointIdentifier"));
    let class = get(ns_string!("NSExtensionPrincipalClass"));
    if point.as_deref() != Some(EXTENSION_POINT) || class.as_deref() != Some(PRINCIPAL_CLASS) {
        return Err(Error::Platform(format!(
            "the extension's Info.plist must give NSExtension an NSExtensionPointIdentifier of \
             {EXTENSION_POINT} and an NSExtensionPrincipalClass of {PRINCIPAL_CLASS}"
        )));
    }
    #[cfg(target_os = "macos")]
    {
        let subsystems = extension
            .as_ref()
            .and_then(|extension| extension.objectForKey(ns_string!("Subsystems")))
            .and_then(|subsystems| subsystems.downcast::<NSArray>().ok());
        let has_subsystem = subsystems.is_some_and(|subsystems| {
            subsystems.iter().any(|subsystem| {
                subsystem
                    .downcast_ref::<NSString>()
                    .is_some_and(|subsystem| subsystem.to_string() == SUBSYSTEM)
            })
        });
        // Without it, macOS ends the extension after 2 seconds and shows the original.
        if !has_subsystem {
            return Err(Error::Platform(format!(
                "on macOS, the extension's Info.plist must also give NSExtension a Subsystems \
                 array with {SUBSYSTEM}"
            )));
        }
    }
    Ok(())
}

pub(super) struct ServiceIvars {
    /// The pushes the OS handed this instance, which `serviceExtensionTimeWillExpire` is about.
    pushes: Mutex<Vec<Weak<Pushed>>>,
}

define_class!(
    // Not MainThreadOnly: the OS calls in on its own queues.
    #[unsafe(super(UNNotificationServiceExtension, objc2_foundation::NSObject))]
    #[name = "RobiusNotificationService"]
    #[ivars = ServiceIvars]
    pub(super) struct RobiusNotificationService;

    impl RobiusNotificationService {
        // The OS makes the instance with `init`, so the ivars are set here.
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Option<Retained<Self>> {
            let this = this.set_ivars(ServiceIvars {
                pushes: Mutex::new(Vec::new()),
            });
            unsafe { msg_send![super(this), init] }
        }

        #[unsafe(method(didReceiveNotificationRequest:withContentHandler:))]
        fn did_receive(
            &self,
            request: &UNNotificationRequest,
            content_handler: &DynBlock<dyn Fn(NonNull<UNNotificationContent>)>,
        ) {
            // Nothing may unwind into the OS. A push that lost its owner shows the original.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| self.receive(request, content_handler))
            }));
        }

        #[unsafe(method(serviceExtensionTimeWillExpire))]
        fn time_will_expire(&self) {
            // Nothing may unwind into the OS.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let pushes: Vec<Arc<Pushed>> = lock(&self.ivars().pushes)
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect();
                for pushed in pushes {
                    pushed.expire();
                }
            }));
        }
    }

    unsafe impl NSObjectProtocol for RobiusNotificationService {}
);

impl RobiusNotificationService {
    /// Hands the push to the app's handler, on a thread of its own so a slow one can't hold up
    /// the next push.
    fn receive(
        &self,
        request: &UNNotificationRequest,
        content_handler: &DynBlock<dyn Fn(NonNull<UNNotificationContent>)>,
    ) {
        let pushed = Arc::new(Pushed::new(request, content_handler));
        {
            let mut pushes = lock(&self.ivars().pushes);
            pushes.retain(|pushed| pushed.strong_count() > 0);
            pushes.push(Arc::downgrade(&pushed));
        }
        let Some(handler) = HANDLER.get() else {
            return;
        };
        // The app may have changed the notification categories since the last push, so this
        // one's first category decision reads them afresh. It's queued before any of its shows.
        dispatch::submit(super::categories::forget);
        let notification = PushedNotification {
            inner: PushedInner { pushed },
        };
        let spawned = thread::Builder::new()
            .name("robius-notifications-push".to_owned())
            .spawn(move || run_caught(|| handler(notification)));
        // The notification went with the closure, so the original shows.
        if let Err(error) = spawned {
            log_error!("couldn't start a thread for a pushed notification: {error}");
        }
    }
}

/// What a `PushedNotification` holds.
pub(crate) struct PushedInner {
    pushed: Arc<Pushed>,
}

impl PushedInner {
    pub(crate) fn payload(&self) -> &[u8] {
        &self.pushed.payload
    }

    pub(crate) fn set_badge(&mut self, count: Option<u32>) {
        lock(&self.pushed.state).badge = count;
    }

    pub(crate) fn show(self, notifications: Vec<NotificationOptions>) -> Result<()> {
        let pushed = self.pushed;
        // On the OS thread, like any show, so it lands after the handler's earlier calls.
        dispatch::queue(move || {
            let reply =
                autoreleasepool(|_| render(&pushed, &notifications)).unwrap_or_else(|error| {
                    log_error!("couldn't show a push, so showing the original: {error}");
                    Reply::Original
                });
            pushed.answer(reply);
        })
    }

    pub(crate) fn show_original(self) {
        answer_later(self.pushed, false);
    }

    pub(crate) fn hide(self) {
        answer_later(self.pushed, true);
    }

    pub(crate) fn can_hide(&self) -> bool {
        may_filter()
    }

    pub(crate) fn can_show_several(&self) -> bool {
        CAN_SHOW_SEVERAL
    }

    pub(crate) fn on_expiring(&self, f: Box<dyn FnOnce() + Send>) {
        let mut state = lock(&self.pushed.state);
        if state.answer.is_none() {
            // Answered, so the OS won't give up on it.
            drop(state);
            drop(f);
        } else if state.is_expiring {
            drop(state);
            run_caught(f);
        } else {
            state.on_expiring.push(f);
        }
    }
}

/// Answers on the OS thread, after the handler's earlier calls, so they reach the OS before it
/// may end the process.
fn answer_later(pushed: Arc<Pushed>, is_hidden: bool) {
    let reply = move || {
        if is_hidden {
            Reply::Hidden
        } else {
            Reply::Original
        }
    };
    if dispatch::start().is_err() {
        // Then no earlier call could have queued anything either.
        pushed.answer(reply());
        return;
    }
    dispatch::submit(move || pushed.answer(reply()));
}

/// A push the OS handed the extension, until it's answered.
struct Pushed {
    payload: Vec<u8>,
    request: RequestHolder,
    state: Mutex<State>,
}

struct State {
    /// UN's content handler, until the push is answered.
    answer: Option<ContentHandler>,
    /// What `set_badge` set.
    badge: Option<u32>,
    /// What `on_expiring` added, until the OS gives up or the push is answered.
    on_expiring: Vec<Box<dyn FnOnce() + Send>>,
    /// The OS said it's about to give up.
    is_expiring: bool,
}

/// What the push shows.
enum Reply {
    /// What the app's `show` made of it.
    Content(Retained<UNNotificationContent>),
    /// What was pushed.
    Original,
    /// Nothing, where the extension may do that (see `may_filter`), else the original in the
    /// notification list for a moment.
    Hidden,
}

impl Pushed {
    fn new(
        request: &UNNotificationRequest,
        content_handler: &DynBlock<dyn Fn(NonNull<UNNotificationContent>)>,
    ) -> Self {
        Self {
            payload: get_payload(request),
            request: RequestHolder(request.retain()),
            state: Mutex::new(State {
                answer: Some(ContentHandler(content_handler.copy())),
                badge: None,
                on_expiring: Vec::new(),
                is_expiring: false,
            }),
        }
    }

    /// Hands UN what the push shows, unless something already answered it.
    fn answer(&self, reply: Reply) {
        let (answer, badge, on_expiring) = {
            let mut state = lock(&self.state);
            let on_expiring = mem::take(&mut state.on_expiring);
            (state.answer.take(), state.badge, on_expiring)
        };
        // Answered, the OS won't give up on it, so these never run. They're dropped unlocked, as
        // what they hold may call back in.
        drop(on_expiring);
        if let Some(answer) = answer {
            autoreleasepool(|_| answer.send(self.request.get(), reply, badge));
        }
    }

    /// The OS is about to give up: runs the app's `on_expiring` callbacks, and shows the original
    /// unless the app answers soon.
    fn expire(self: &Arc<Self>) {
        let on_expiring = {
            let mut state = lock(&self.state);
            if state.answer.is_none() || state.is_expiring {
                return;
            }
            state.is_expiring = true;
            mem::take(&mut state.on_expiring)
        };
        // Not on the OS thread, which may be stuck on whatever made the push late.
        let pushed = Arc::clone(self);
        let fallback = move || pushed.answer(Reply::Original);
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::UserInitiated,
        ));
        match DispatchTime::try_from(EXPIRY_GRACE) {
            Ok(when) => {
                if queue.after(when, fallback).is_err() {
                    self.answer(Reply::Original);
                }
            }
            Err(_) => fallback(),
        }
        for f in on_expiring {
            run_caught(f);
        }
    }
}

impl Drop for Pushed {
    // Unanswered, the push shows the original, after what the handler handed the OS thread.
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        let Some(answer) = state.answer.take() else {
            return;
        };
        let (badge, request) = (state.badge, self.request.clone());
        let send = move || autoreleasepool(|_| answer.send(request.get(), Reply::Original, badge));
        if dispatch::start().is_ok() {
            dispatch::submit(send);
        } else {
            send();
        }
    }
}

/// UN's content handler for a push.
struct ContentHandler(RcBlock<dyn Fn(NonNull<UNNotificationContent>)>);
// SAFETY: UN's handler may be called and released on any thread.
unsafe impl Send for ContentHandler {}

impl ContentHandler {
    /// Calls UN's handler with what `reply` shows for `request`, with `badge` if it's set.
    fn send(self, request: &UNNotificationRequest, reply: Reply, badge: Option<u32>) {
        let content = match reply {
            Reply::Content(content) => content,
            Reply::Hidden if may_filter() => {
                let content = UNMutableNotificationContent::new();
                // Nothing shows, but the badge still changes.
                let badge = badge
                    .map(NSNumber::new_u32)
                    .or_else(|| request.content().badge());
                content.setBadge(badge.as_deref());
                Retained::into_super(content)
            }
            // iOS insists on showing it, so it goes into the notification list without a banner or
            // a sound, and is taken down again right away.
            Reply::Hidden => {
                // Before the answer, since the OS may suspend the extension right after it.
                take_down_once_listed(RequestHolder(request.retain()));
                let content = request.content().mutableCopy();
                content.setSound(None);
                // interruptionLevel only exists on iOS 15+.
                if content.respondsToSelector(sel!(setInterruptionLevel:)) {
                    content.setInterruptionLevel(UNNotificationInterruptionLevel::Passive);
                }
                if let Some(badge) = badge {
                    content.setBadge(Some(&NSNumber::new_u32(badge)));
                }
                Retained::into_super(content)
            }
            Reply::Original => {
                let original = request.content();
                match badge {
                    Some(badge) => {
                        let content = original.mutableCopy();
                        content.setBadge(Some(&NSNumber::new_u32(badge)));
                        Retained::into_super(content)
                    }
                    None => original,
                }
            }
        };
        self.0
            .call((NonNull::from(&*set_badge_separately(content)),));
    }
}

/// Sets the badge that `content` brings right away, and returns `content` without it.
///
/// iOS sets a notification's badge once more when it's done presenting it. By then, a later push
/// may have changed the badge, or even taken the notification down.
fn set_badge_separately(
    content: Retained<UNNotificationContent>,
) -> Retained<UNNotificationContent> {
    let Some(badge) = content.badge() else {
        return content;
    };
    // On macOS, the extension's notification center isn't the app's.
    let is_set = !cfg!(target_os = "macos")
        && super::get_notification_center().is_ok_and(|center| {
            // setBadgeCount: only exists on iOS 16+.
            center.respondsToSelector(sel!(setBadgeCount:withCompletionHandler:))
                && super::wait_for_answer_until(
                    Some(Instant::now() + BADGE_TIME_LIMIT),
                    |block| {
                        let count = badge.integerValue();
                        center.setBadgeCount_withCompletionHandler(count, Some(block));
                    },
                    |error: *mut NSError| error.is_null(),
                )
                .unwrap_or(false)
        });
    if !is_set {
        return content;
    }
    let content = content.mutableCopy();
    content.setBadge(None);
    Retained::into_super(content)
}

/// Takes down a push as soon as the OS lists it, and keeps the extension running until then.
fn take_down_once_listed(request: RequestHolder) {
    let block = RcBlock::new(move |is_expired: Bool| {
        // With `true`, the OS only says that it's about to suspend the extension.
        if is_expired.as_bool() {
            return;
        }
        run_caught(|| {
            let started = Instant::now();
            let mut pause = TAKE_DOWN_FIRST_PAUSE;
            while !autoreleasepool(|_| take_down_if_listed(request.get()))
                && started.elapsed() < TAKE_DOWN_TIME_LIMIT
            {
                thread::sleep(pause);
                pause *= 2;
            }
        });
    });
    // SAFETY: the OS runs the block on another thread, and what it holds is `Send` and `Sync`.
    unsafe {
        NSProcessInfo::processInfo().performExpiringActivityWithReason_usingBlock(
            ns_string!("Taking down a push that shows nothing"),
            &block,
        );
    }
}

/// Takes down a push, or returns false if the OS doesn't list it.
fn take_down_if_listed(request: &UNNotificationRequest) -> bool {
    let Ok(center) = super::get_notification_center() else {
        return false;
    };
    let deadline = Some(Instant::now() + TAKE_DOWN_TIME_LIMIT);
    let id = request.identifier();
    let os_id = id.to_string();
    let is_listed = super::get_delivered_requests_until(center, deadline)
        .is_some_and(|requests| requests.iter().any(|ids| ids.os_id == os_id));
    if is_listed {
        center.removeDeliveredNotificationsWithIdentifiers(&NSArray::from_retained_slice(&[id]));
        // The OS may suspend the extension once this returns.
        super::wait_until_sent_by(center, deadline);
    }
    is_listed
}

#[derive(Clone)]
struct RequestHolder(Retained<UNNotificationRequest>);
// SAFETY: a request can't change once made, so any thread may use it.
unsafe impl Send for RequestHolder {}
unsafe impl Sync for RequestHolder {}

impl RequestHolder {
    // A method, so a closure that uses the request takes the holder along, not just the request.
    fn get(&self) -> &UNNotificationRequest {
        &self.0
    }
}

/// The request's userInfo as JSON, or an empty object if it has something JSON can't hold.
fn get_payload(request: &UNNotificationRequest) -> Vec<u8> {
    let user_info = request.content().userInfo();
    let object: &AnyObject = &user_info;
    // Serializing an object JSON can't hold throws, so it's checked first.
    // SAFETY: both take any object.
    let data = unsafe {
        if NSJSONSerialization::isValidJSONObject(object) {
            NSJSONSerialization::dataWithJSONObject_options_error(
                object,
                NSJSONWritingOptions::empty(),
            )
            .ok()
        } else {
            None
        }
    };
    match data {
        Some(data) => data.to_vec(),
        None => {
            log_warn!("a push's payload isn't JSON, so its handler gets an empty object");
            b"{}".to_vec()
        }
    }
}

/// Whether this extension may show nothing for a push. Any extension may on macOS, which doesn't
/// show empty content, while iOS shows the original instead without the entitlement.
fn may_filter() -> bool {
    static MAY_FILTER: OnceLock<bool> = OnceLock::new();
    *MAY_FILTER.get_or_init(|| {
        cfg!(target_os = "macos")
            || autoreleasepool(|_| super::entitlements::is_set(FILTERING_ENTITLEMENT))
    })
}

/// On the OS thread: shows `notifications` in order, as the app's own shows would, and returns what
/// the push shows.
///
/// UN lists the push by when it came, so below everything posted since. So the push becomes the
/// first notification they post, and the others are posted after it, which leaves the last on top.
fn render(pushed: &Pushed, notifications: &[NotificationOptions]) -> Result<Reply> {
    let center = super::get_notification_center()?;
    // The app's badge for it, else the push's own.
    let badge = lock(&pushed.state)
        .badge
        .map(NSNumber::new_u32)
        .or_else(|| pushed.request.get().content().badge());
    let badge = badge.as_deref();
    let mut content = None;
    let mut has_shown_others = false;
    for (i, options) in notifications.iter().enumerate() {
        let is_last = i + 1 == notifications.len();
        if !CAN_SHOW_SEVERAL && !is_last {
            if let Err(error) = take_down_left_out_messages(center, options) {
                log_warn!(
                    "couldn't take down old messages of notification {}: {error}",
                    options.id
                );
            }
        } else if content.is_some() {
            has_shown_others = true;
            if let Err(error) = super::show_with(options, false) {
                log_warn!(
                    "couldn't show notification {} along with a push: {error}",
                    options.id
                );
            }
        } else if options.splits_messages() {
            // Even if none of them has anything new, the push shows something, unless it may hide.
            let must_show = is_last && !may_filter();
            content = render_messages(center, options, badge, must_show)?;
        } else {
            content = render_whole(center, options, badge)?;
        }
    }
    // Showing the others can take seconds. If the app started meanwhile, it may have shown the
    // push's own notification itself.
    if has_shown_others {
        if let Some(id) = content.as_deref().and_then(super::get_stored_id) {
            super::remove_requests(center, [id]);
            super::wait_until_sent(center);
        }
    }
    Ok(content.map_or(Reply::Hidden, Reply::Content))
}

/// Takes down the messages of `options` that still show, but that it no longer includes, and posts
/// nothing.
fn take_down_left_out_messages(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
) -> Result<()> {
    if !options.splits_messages() {
        return Ok(());
    }
    let listing = super::list_notifications_of(center, &options.id)?;
    let mut removed_any = false;
    let result = split::plan_show(options, &listing.listed).run(|step| {
        if let Step::Remove(id) = step {
            super::remove_notification(center, id, &listing);
            removed_any = true;
        }
        Ok(())
    });
    if removed_any {
        super::wait_until_sent(center);
    }
    result
}

/// What the push shows for `options` whose messages don't split, which takes the place of what UN
/// shows with its id, or `None` if there's nothing to replace and it only does that.
fn render_whole(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
    badge: Option<&NSNumber>,
) -> Result<Option<Retained<UNNotificationContent>>> {
    let listing = if options.has_generated_id {
        Listing::default()
    } else {
        super::list_notifications_of(center, &options.id)?
    };
    if options.replace_only && listing.listed.is_empty() {
        return Ok(None);
    }
    let is_showing = listing.listed.iter().any(|listed| listed.is_delivered);
    let is_quiet = is_showing && options.alerts_once();
    let content = build_content(center, options, is_quiet, None, badge);
    // It takes the place of what shows with its id, and of its message notifications.
    if !options.has_generated_id {
        super::remove_requests(
            center,
            iter::once(options.id.as_str()).chain(listing.os_ids.iter().map(String::as_str)),
        );
        split::remove_tracked(&options.id);
        super::wait_until_sent(center);
    }
    Ok(Some(content))
}

/// Shows `options` whose messages split as the app's own show would, except that the push becomes
/// the first notification it posts, which this returns, or `None` if it posts nothing. If the push
/// `must_show` something, it quietly takes the newest message's place then.
fn render_messages(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
    badge: Option<&NSNumber>,
    must_show: bool,
) -> Result<Option<Retained<UNNotificationContent>>> {
    let listing = super::list_notifications_of(center, &options.id)?;
    let newest = split::build_newest_message_notification(options);
    let is_newest = |post: &Post| {
        newest
            .as_ref()
            .is_some_and(|(newest, _)| newest.id == post.options.id)
    };
    let mut first = None;
    let mut removed_any = false;
    let result = split::plan_show(options, &listing.listed).run(|step| match step {
        Step::Remove(id) => {
            super::remove_notification(center, id, &listing);
            removed_any = true;
            Ok(())
        }
        // The push is all that shows, so it's the newest message's.
        Step::Post(post) if !CAN_SHOW_SEVERAL && !is_newest(post) => Ok(()),
        // Built now, and passed to UN once every other step ran.
        Step::Post(post) if first.is_none() => {
            let content = build_content(
                center,
                &post.options,
                post.is_quiet,
                Some(post.fingerprint),
                badge,
            );
            first = Some((post.options.id.clone(), content));
            Ok(())
        }
        Step::Post(post) => {
            let request = super::build_request(
                center,
                &post.options,
                post.is_quiet,
                Some(post.fingerprint),
                false,
            )?;
            super::add_request(center, request)?;
            removed_any |= super::remove_extension_shown(center, &post.options.id, &listing);
            Ok(())
        }
    });
    if let Err(error) = result {
        log_warn!(
            "couldn't show every message of notification {} for a push: {error}",
            options.id
        );
    }
    // Nothing is left to replace if it only does that.
    if first.is_none() && must_show && !(options.replace_only && listing.listed.is_empty()) {
        first = newest.map(|(newest, fingerprint)| {
            let content = build_content(center, &newest, true, Some(fingerprint), badge);
            (newest.id, content)
        });
    }
    let content = first.map(|(id, content)| {
        super::remove_notification(center, &id, &listing);
        removed_any = true;
        content
    });
    if removed_any {
        super::wait_until_sent(center);
    }
    Ok(content)
}

/// The content for `options` as the push shows it: like the app's own, with the id the app knows
/// it by stored in it, since UN keeps the push's request id. Pictures that can't be used are left
/// out, and without a badge of its own it gets `badge`.
fn build_content(
    center: &UNUserNotificationCenter,
    options: &NotificationOptions,
    is_quiet: bool,
    fingerprint: Option<u64>,
    badge: Option<&NSNumber>,
) -> Retained<UNNotificationContent> {
    let content = super::build_content(center, options, is_quiet, fingerprint);
    if options.badge_count.is_none() {
        content.setBadge(badge);
    }
    super::set_notification_id(&content, &options.id);
    // UN takes the copy away with the push.
    let _ = super::attach_images(&content, options, false);
    super::enrich_content(content, options)
}
