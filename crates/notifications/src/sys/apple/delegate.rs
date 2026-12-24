use std::{
    ffi::c_void,
    mem,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Mutex,
};

use block2::{DynBlock, RcBlock};
use objc2::{
    define_class,
    ffi::{
        objc_getAssociatedObject, objc_msgSend, objc_setAssociatedObject,
        OBJC_ASSOCIATION_RETAIN_NONATOMIC,
    },
    msg_send,
    rc::Retained,
    runtime::{AnyObject, Imp, ProtocolObject, Sel},
    sel, AnyThread, DefinedClass,
};
use objc2_foundation::{ns_string, NSNumber, NSObject, NSObjectProtocol};
use objc2_user_notifications::{
    UNNotification, UNNotificationDefaultActionIdentifier, UNNotificationDismissActionIdentifier,
    UNNotificationInterruptionLevel, UNNotificationPresentationOptions, UNNotificationResponse,
    UNPushNotificationTrigger, UNTextInputNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};

use super::CompletionInner;
use crate::{
    completion::{self, Completion},
    interaction::{self, Interaction, InteractionKind},
    lock, split,
};

pub(super) struct Ivars {
    /// The delegate ours replaced, which gets the calls about notifications that aren't ours. The
    /// center only held it weakly, so ours keeps it. It was read before ours existed, so it's
    /// never ours.
    replaced: Option<Retained<ProtocolObject<dyn UNUserNotificationCenterDelegate>>>,
}

define_class!(
    // Not MainThreadOnly: these callbacks can land on any thread.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    pub(super) struct RobiusNotificationsDelegate;

    unsafe impl NSObjectProtocol for RobiusNotificationsDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for RobiusNotificationsDelegate {
        // The user did something with a notification: map it and hand it to the app.
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        #[allow(non_snake_case)]
        unsafe fn userNotificationCenter_didReceiveNotificationResponse_withCompletionHandler(
            &self,
            center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            // Nothing may unwind across this ObjC frame, and the OS completion
            // handler has to run no matter what.
            let forward = catch_unwind(AssertUnwindSafe(|| {
                let forward = self.forward(
                    center,
                    &response.notification(),
                    sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:),
                )?;
                Some((forward, HeldHandler::for_response(completion_handler)))
            }));
            if let Ok(Some((forward, handler))) = forward {
                // It calls the handler, so the response isn't the app's. The process waits for it,
                // since a macOS button or reply on its notification also launches the app without
                // a window.
                unsafe { forward.did_receive(center, response, &handler) };
                return;
            }
            let interaction = catch_unwind(AssertUnwindSafe(|| {
                let request = response.notification().request();
                let action_id = response.actionIdentifier();
                // These statics are just marker identifiers; reading them is harmless.
                let (default_id, dismiss_id) = unsafe {
                    (
                        UNNotificationDefaultActionIdentifier,
                        UNNotificationDismissActionIdentifier,
                    )
                };
                let kind = if *action_id == *default_id {
                    InteractionKind::Activated
                } else if *action_id == *dismiss_id {
                    // Dismissals are never reported on Apple.
                    return None;
                } else if let Some(reply) =
                    response.downcast_ref::<UNTextInputNotificationResponse>()
                {
                    InteractionKind::Reply {
                        action_id: action_id.to_string(),
                        text: reply.userText().to_string(),
                    }
                } else {
                    InteractionKind::Action {
                        id: action_id.to_string(),
                    }
                };
                Some(Interaction {
                    // A message's own notification reports as its conversation's, and an
                    // extension's by the id it was shown with.
                    notification_id: split::get_parent_id(&super::get_notification_id(&request))
                        .to_owned(),
                    kind,
                    metadata: super::get_metadata(&request.content()),
                    activation_token: None,
                })
            }));
            let Ok(Some(interaction)) = interaction else {
                completion_handler.call(());
                return;
            };
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let completion = Completion::new(CompletionInner::for_response(
                    completion_handler,
                    &interaction.kind,
                ));
                interaction::deliver(interaction, completion);
            }));
        }

        // Also show notifications while the app is in the foreground.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        #[allow(non_snake_case)]
        unsafe fn userNotificationCenter_willPresentNotification_withCompletionHandler(
            &self,
            center: &UNUserNotificationCenter,
            notification: &UNNotification,
            completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            // Nothing may unwind across this ObjC frame.
            let forward = catch_unwind(AssertUnwindSafe(|| {
                let forward = self.forward(
                    center,
                    notification,
                    sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
                )?;
                Some((forward, HeldHandler::for_presentation(completion_handler)))
            }));
            if let Ok(Some((forward, handler))) = forward {
                // It picks the presentation, through the handler.
                unsafe { forward.will_present(center, notification, &handler) };
                return;
            }
            let (is_passive, pushed) = catch_unwind(AssertUnwindSafe(|| {
                let request = notification.request();
                let content = request.content();
                // Before iOS 15/macOS 12 there's no interruption level, so we go by our own flag.
                let is_passive = if content.respondsToSelector(sel!(interruptionLevel)) {
                    content.interruptionLevel() == UNNotificationInterruptionLevel::Passive
                } else {
                    content
                        .userInfo()
                        .objectForKey(ns_string!(super::PASSIVE_KEY))
                        .is_some()
                };
                let is_pushed = request.trigger().is_some_and(|trigger| {
                    trigger
                        .downcast_ref::<UNPushNotificationTrigger>()
                        .is_some()
                });
                let pushed = is_pushed.then(|| super::is_crate_notification(&request));
                (is_passive, pushed)
            }))
            .unwrap_or((false, None));
            // A passive one (low urgency, or a quiet update) only goes to the list, like it does
            // in the background from iOS 15 and macOS 12 on.
            // While the app goes to the background, iOS still asks for a moment.
            let options = if let Some(is_ours) = pushed.filter(|_| {
                !crate::push::presents_pushed_while_active() && !super::is_in_background()
            }) {
                // An extension's rendering may have taken the place of one the app showed, so it
                // stays in the list, quietly. Before iOS 14 and macOS 11 only a banner lists it,
                // so it keeps a silent one, as a passive one does.
                if is_ours && objc2::available!(ios = 14.0, macos = 11.0, ..) {
                    UNNotificationPresentationOptions::List
                        | UNNotificationPresentationOptions::Badge
                } else if is_ours {
                    #[allow(deprecated)]
                    let alert = UNNotificationPresentationOptions::Alert;
                    alert | UNNotificationPresentationOptions::Badge
                } else {
                    UNNotificationPresentationOptions::empty()
                }
            } else if !objc2::available!(ios = 14.0, macos = 11.0, ..) {
                // Banner/List replaced Alert in iOS 14/macOS 11. Before that, only Alert puts it
                // in the list, so a passive one keeps its banner and just loses its sound.
                #[allow(deprecated)]
                let alert = UNNotificationPresentationOptions::Alert
                    | UNNotificationPresentationOptions::Badge;
                if is_passive {
                    alert
                } else {
                    alert | UNNotificationPresentationOptions::Sound
                }
            } else if is_passive {
                UNNotificationPresentationOptions::List | UNNotificationPresentationOptions::Badge
            } else {
                UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound
                    | UNNotificationPresentationOptions::Badge
            };
            completion_handler.call((options,));
        }

        // The user asked to see the app's own notification settings screen.
        #[unsafe(method(userNotificationCenter:openSettingsForNotification:))]
        #[allow(non_snake_case)]
        unsafe fn userNotificationCenter_openSettingsForNotification(
            &self,
            center: &UNUserNotificationCenter,
            notification: Option<&UNNotification>,
        ) {
            // Same as above: nothing may unwind across this ObjC frame. A link from no
            // notification (the Settings app's) is about the app, so it stays ours.
            let forward = catch_unwind(AssertUnwindSafe(|| {
                self.forward(
                    center,
                    notification?,
                    sel!(userNotificationCenter:openSettingsForNotification:),
                )
            }));
            if let Ok(Some(forward)) = forward {
                unsafe { forward.open_settings(center, notification) };
                return;
            }
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // The settings link may come from one specific notification, or from none.
                let (notification_id, metadata) = match notification {
                    Some(notification) => {
                        let request = notification.request();
                        (
                            split::get_parent_id(&super::get_notification_id(&request)).to_owned(),
                            super::get_metadata(&request.content()),
                        )
                    }
                    None => (String::new(), Vec::new()),
                };
                let interaction = Interaction {
                    notification_id,
                    kind: InteractionKind::OpenSettings,
                    metadata,
                    activation_token: None,
                };
                let completion = Completion::new(CompletionInner::default());
                interaction::deliver(interaction, completion);
            }));
        }
    }
);

impl RobiusNotificationsDelegate {
    /// Ours, which hands `replaced` the calls about notifications that aren't ours.
    pub(super) fn new(
        replaced: Option<Retained<ProtocolObject<dyn UNUserNotificationCenterDelegate>>>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { replaced });
        unsafe { msg_send![super(this), init] }
    }

    /// The replaced delegate, to hand the `selector` call about `notification` to: only for a
    /// notification that isn't ours, if that delegate implements `selector`, and unless ours can
    /// tell the call came from it. Ours can if that delegate is `center`'s, in front of ours, or
    /// if ours already handed it this call about this notification, whatever path the call took
    /// back and however late. A delegate in front of ours through another object still gets the
    /// call twice, from the front and then from ours, since ours can't know it already had it.
    fn forward(
        &self,
        center: &UNUserNotificationCenter,
        notification: &UNNotification,
        selector: Sel,
    ) -> Option<Forward<'_>> {
        let replaced = self.ivars().replaced.as_deref()?;
        let is_ours = super::is_crate_notification(&notification.request());
        if is_ours || !replaced.respondsToSelector(selector) {
            return None;
        }
        // If it's `center`'s delegate again, in front of ours, it had the call first and handed it
        // on to ours. Then ours handles the call, as it would if it had replaced no delegate.
        let is_in_front = center
            .delegate()
            .is_some_and(|current| ptr::eq(&*current, replaced));
        if is_in_front {
            return None;
        }
        Forward::start(replaced, notification, selector)
    }
}

/// A call being handed to the replaced delegate. It's sent outside `catch_unwind`, so whatever
/// that delegate throws goes on up to UN, as it would without ours.
///
/// It's sent with a plain `objc_msgSend` cast to the method's signature, as UN sends it. In debug
/// builds, `msg_send!` would panic out of ours instead for a delegate whose class doesn't have the
/// method, like a proxy that answers through message forwarding.
struct Forward<'a> {
    replaced: &'a ProtocolObject<dyn UNUserNotificationCenterDelegate>,
    selector: Sel,
}

impl<'a> Forward<'a> {
    /// Marks the `selector` call about `notification` as handed on, for as long as the
    /// notification lives; `None` if it already is, since then the call came back.
    fn start(
        replaced: &'a ProtocolObject<dyn UNUserNotificationCenterDelegate>,
        notification: &UNNotification,
        selector: Sel,
    ) -> Option<Self> {
        // Checked and set under this, so two threads can't both hand the call on.
        static MARKING: Mutex<()> = Mutex::new(());
        // A byte of this for each call keys its mark. Code often keys a value on an object by a
        // method's selector (`_cmd`), so ours uses keys that no other code has.
        static MARK_KEYS: [u8; 3] = [0; 3];
        let call = if selector
            == sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:)
        {
            0
        } else if selector
            == sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:)
        {
            1
        } else {
            2
        };
        let key = ptr::from_ref(&MARK_KEYS[call]).cast::<c_void>();
        let object = ptr::from_ref(notification).cast::<AnyObject>();
        let mark = NSNumber::new_bool(true);
        let _marking = lock(&MARKING);
        if !unsafe { objc_getAssociatedObject(object, key) }.is_null() {
            return None;
        }
        // The runtime keeps the mark with the notification, without keeping the notification, and
        // lets it go when the notification is freed.
        unsafe {
            objc_setAssociatedObject(
                object.cast_mut(),
                key,
                Retained::as_ptr(&mark).cast_mut().cast(),
                OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
        Some(Self { replaced, selector })
    }

    /// Sends the call, which must be `didReceiveNotificationResponse`'s.
    unsafe fn did_receive(
        &self,
        center: &UNUserNotificationCenter,
        response: &UNNotificationResponse,
        handler: &DynBlock<dyn Fn()>,
    ) {
        type Send = unsafe extern "C-unwind" fn(
            *const AnyObject,
            Sel,
            *const UNUserNotificationCenter,
            *const UNNotificationResponse,
            *const DynBlock<dyn Fn()>,
        );
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let receiver = ptr::from_ref(self.replaced).cast();
        unsafe { send(receiver, self.selector, center, response, handler) };
    }

    /// Sends the call, which must be `willPresentNotification`'s.
    unsafe fn will_present(
        &self,
        center: &UNUserNotificationCenter,
        notification: &UNNotification,
        handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
    ) {
        type Send = unsafe extern "C-unwind" fn(
            *const AnyObject,
            Sel,
            *const UNUserNotificationCenter,
            *const UNNotification,
            *const DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        );
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let receiver = ptr::from_ref(self.replaced).cast();
        unsafe { send(receiver, self.selector, center, notification, handler) };
    }

    /// Sends the call, which must be `openSettingsForNotification`'s.
    unsafe fn open_settings(
        &self,
        center: &UNUserNotificationCenter,
        notification: Option<&UNNotification>,
    ) {
        type Send = unsafe extern "C-unwind" fn(
            *const AnyObject,
            Sel,
            *const UNUserNotificationCenter,
            *const UNNotification,
        );
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let receiver = ptr::from_ref(self.replaced).cast();
        let notification = notification.map_or(ptr::null(), ptr::from_ref);
        unsafe { send(receiver, self.selector, center, notification) };
    }
}

/// UN's handler for a call handed to the replaced delegate. Only the first call reaches UN, so if
/// that delegate answers and also hands the call back to ours with this handler, ours adds no
/// second answer. Until it's called or let go without being called, it holds `T` too. Like UN's
/// own handler, it may be called and let go on any thread.
struct HeldHandler<F: ?Sized, T>(Mutex<Option<(RcBlock<F>, T)>>);

impl<F: ?Sized, T> HeldHandler<F, T> {
    fn new(handler: &DynBlock<F>, held: T) -> Self {
        Self(Mutex::new(Some((handler.copy(), held))))
    }

    /// Calls UN's handler with `call` the first time only, then lets go of what's held with it.
    fn call_once(&self, call: impl FnOnce(&DynBlock<F>)) {
        let taken = lock(&self.0).take();
        if let Some((handler, held)) = taken {
            call(&handler);
            drop(held);
        }
    }
}

impl HeldHandler<dyn Fn(), Pending> {
    /// The handler to give the replaced delegate for a response: it calls UN's `handler` once,
    /// then lets the process go. The process counts as busy until it's called or let go, so an
    /// idle launch waits.
    fn for_response(handler: &DynBlock<dyn Fn()>) -> RcBlock<dyn Fn()> {
        let held = Self::new(handler, Pending::new());
        RcBlock::new(move || held.call_once(|handler| handler.call(())))
    }
}

impl HeldHandler<dyn Fn(UNNotificationPresentationOptions), ()> {
    /// The handler to give the replaced delegate for a presentation: it calls UN's `handler`
    /// once.
    fn for_presentation(
        handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
    ) -> RcBlock<dyn Fn(UNNotificationPresentationOptions)> {
        let held = Self::new(handler, ());
        RcBlock::new(move |options: UNNotificationPresentationOptions| {
            held.call_once(|handler| handler.call((options,)));
        })
    }
}

/// Counts as pending until it drops.
struct Pending;

impl Pending {
    fn new() -> Self {
        completion::add_pending();
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        completion::remove_pending();
    }
}

// Only the system makes centers, notifications and responses, so fakes stand in for them,
// answering just what the delegate asks. None of this needs an app bundle or a UN center.
#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, OnceCell, RefCell},
        collections::VecDeque,
        mem,
        rc::Rc,
    };

    use block2::{DynBlock, RcBlock};
    use objc2::{
        define_class,
        ffi::{objc_msgSend, objc_setAssociatedObject, OBJC_ASSOCIATION_RETAIN_NONATOMIC},
        msg_send,
        rc::{autoreleasepool, Retained, Weak},
        runtime::{AnyObject, Imp, ProtocolObject, Sel},
        sel, AnyThread, DefinedClass, Message,
    };
    use objc2_foundation::{ns_string, NSNumber, NSObject, NSObjectProtocol, NSString};
    use objc2_user_notifications::{
        UNMutableNotificationContent, UNNotification, UNNotificationDefaultActionIdentifier,
        UNNotificationDismissActionIdentifier, UNNotificationPresentationOptions,
        UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    use super::RobiusNotificationsDelegate as Delegate;
    use crate::{
        completion::{get_pending_count, PENDING_TESTS},
        lock,
    };

    /// The hand-offs a delegate queued to make later, as one that hands calls on asynchronously
    /// does. The test makes them, with `run_hand_offs`.
    type HandOffs = Rc<RefCell<VecDeque<Box<dyn FnOnce()>>>>;

    type PresentationHandler = DynBlock<dyn Fn(UNNotificationPresentationOptions)>;

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Retained<UNNotificationRequest>]
        struct RobiusFakeNotification;

        impl RobiusFakeNotification {
            #[unsafe(method_id(request))]
            fn request(&self) -> Retained<UNNotificationRequest> {
                self.ivars().clone()
            }
        }
    );

    impl RobiusFakeNotification {
        /// A notification the crate posted if `is_ours`, and otherwise another SDK's.
        fn new(is_ours: bool) -> Retained<Self> {
            let content = UNMutableNotificationContent::new();
            if is_ours {
                super::super::set_user_info(&content, &[], false, None);
            }
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                ns_string!("id"),
                &content,
                None,
            );
            let this = Self::alloc().set_ivars(request);
            unsafe { msg_send![super(this), init] }
        }
    }

    struct FakeResponseIvars {
        notification: Retained<RobiusFakeNotification>,
        action_id: Retained<NSString>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = FakeResponseIvars]
        struct RobiusFakeResponse;

        impl RobiusFakeResponse {
            #[unsafe(method_id(notification))]
            fn notification(&self) -> Retained<RobiusFakeNotification> {
                self.ivars().notification.clone()
            }

            #[unsafe(method_id(actionIdentifier))]
            fn action_identifier(&self) -> Retained<NSString> {
                self.ivars().action_id.clone()
            }
        }
    );

    impl RobiusFakeResponse {
        /// The user's `action_id` on `notification`.
        fn new(notification: &RobiusFakeNotification, action_id: &NSString) -> Retained<Self> {
            let this = Self::alloc().set_ivars(FakeResponseIvars {
                notification: notification.retain(),
                action_id: action_id.retain(),
            });
            unsafe { msg_send![super(this), init] }
        }
    }

    define_class!(
        // The center, which only says which delegate it has.
        #[unsafe(super(NSObject))]
        #[ivars = Retained<AnyObject>]
        struct RobiusFakeCenter;

        impl RobiusFakeCenter {
            #[unsafe(method_id(delegate))]
            fn delegate(&self) -> Retained<AnyObject> {
                self.ivars().clone()
            }
        }
    );

    impl RobiusFakeCenter {
        /// A center with `front` as its delegate, which gets the center's calls.
        fn new(front: &AnyObject) -> Retained<Self> {
            let this = Self::alloc().set_ivars(front.retain());
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Default)]
    struct FakeDelegateIvars {
        calls: RefCell<Vec<&'static str>>,
        /// Hands each call about a notification on to this one instead, as a delegate that wraps
        /// it does.
        next: OnceCell<Weak<AnyObject>>,
        /// Queues those hand-offs here, instead of making them before it returns.
        later: OnceCell<HandOffs>,
        /// Answers each presentation and response itself too, before handing it on.
        also_answers: Cell<bool>,
        /// Keeps UN's handler for a response in `kept_handler`, to call later, instead of calling
        /// it.
        keeps_handler: Cell<bool>,
        kept_handler: RefCell<Option<RcBlock<dyn Fn()>>>,
    }

    define_class!(
        // The delegate ours replaced, or one that took the center later. It answers every call
        // itself, or hands each call about a notification on to the one it wraps.
        #[unsafe(super(NSObject))]
        #[ivars = FakeDelegateIvars]
        struct RobiusFakeDelegate;

        unsafe impl NSObjectProtocol for RobiusFakeDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for RobiusFakeDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                center: &UNUserNotificationCenter,
                notification: &UNNotification,
                completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                self.ivars().calls.borrow_mut().push("present");
                let Some(next) = self.get_next() else {
                    completion_handler.call((UNNotificationPresentationOptions::List,));
                    return;
                };
                if self.ivars().also_answers.get() {
                    completion_handler.call((UNNotificationPresentationOptions::List,));
                }
                let (center, notification) = (center.retain(), notification.retain());
                let handler = completion_handler.copy();
                self.hand_on(move || unsafe {
                    send_will_present(&next, &center, &notification, &handler);
                });
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &DynBlock<dyn Fn()>,
            ) {
                self.ivars().calls.borrow_mut().push("respond");
                let Some(next) = self.get_next() else {
                    if self.ivars().keeps_handler.get() {
                        *self.ivars().kept_handler.borrow_mut() = Some(completion_handler.copy());
                    } else {
                        completion_handler.call(());
                    }
                    return;
                };
                if self.ivars().also_answers.get() {
                    completion_handler.call(());
                }
                let (center, response) = (center.retain(), response.retain());
                let handler = completion_handler.copy();
                self.hand_on(move || unsafe {
                    send_did_receive(&next, &center, &response, &handler);
                });
            }

            #[unsafe(method(userNotificationCenter:openSettingsForNotification:))]
            fn open_settings(
                &self,
                center: &UNUserNotificationCenter,
                notification: Option<&UNNotification>,
            ) {
                self.ivars().calls.borrow_mut().push("open settings");
                if let (Some(next), Some(notification)) = (self.get_next(), notification) {
                    let (center, notification) = (center.retain(), notification.retain());
                    self.hand_on(move || unsafe {
                        send_open_settings(&next, &center, &notification);
                    });
                }
            }
        }
    );

    impl RobiusFakeDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(FakeDelegateIvars::default());
            unsafe { msg_send![super(this), init] }
        }

        /// Has it wrap `next`, handing each call about a notification on to it: before it
        /// returns, or with `later`, when the test makes the hand-offs queued there.
        fn wrap(&self, next: &AnyObject, later: Option<&HandOffs>) {
            let _ = self.ivars().next.set(Weak::new(next));
            if let Some(later) = later {
                let _ = self.ivars().later.set(Rc::clone(later));
            }
        }

        fn get_next(&self) -> Option<Retained<AnyObject>> {
            self.ivars().next.get().and_then(Weak::load)
        }

        fn hand_on(&self, hand_off: impl FnOnce() + 'static) {
            match self.ivars().later.get() {
                Some(later) => later.borrow_mut().push_back(Box::new(hand_off)),
                None => hand_off(),
            }
        }
    }

    define_class!(
        // A replaced delegate that implements none of the calls.
        #[unsafe(super(NSObject))]
        struct RobiusBareDelegate;

        unsafe impl NSObjectProtocol for RobiusBareDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for RobiusBareDelegate {}
    );

    impl RobiusBareDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(());
            unsafe { msg_send![super(this), init] }
        }
    }

    define_class!(
        // A replaced delegate that answers through another, like a weak or multicast proxy: it
        // says it implements what the other does, but its class has none of it.
        #[unsafe(super(NSObject))]
        #[ivars = Retained<RobiusFakeDelegate>]
        struct RobiusFakeProxy;

        unsafe impl NSObjectProtocol for RobiusFakeProxy {}

        unsafe impl UNUserNotificationCenterDelegate for RobiusFakeProxy {}

        impl RobiusFakeProxy {
            #[unsafe(method(respondsToSelector:))]
            fn responds_to_selector(&self, selector: Sel) -> bool {
                let is_own: bool = unsafe { msg_send![super(self), respondsToSelector: selector] };
                is_own || self.ivars().respondsToSelector(selector)
            }

            #[unsafe(method(forwardingTargetForSelector:))]
            fn forwarding_target_for_selector(&self, _selector: Sel) -> *mut AnyObject {
                Retained::as_ptr(self.ivars()).cast_mut().cast()
            }
        }
    );

    impl RobiusFakeProxy {
        fn new(target: Retained<RobiusFakeDelegate>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(target);
            unsafe { msg_send![super(this), init] }
        }
    }

    /// Sends `willPresentNotification` to `receiver` with a plain `objc_msgSend`, as UN does, so a
    /// proxy gets it through message forwarding in debug builds too.
    unsafe fn send_will_present(
        receiver: &AnyObject,
        center: &AnyObject,
        notification: &AnyObject,
        handler: &PresentationHandler,
    ) {
        type Send = unsafe extern "C-unwind" fn(
            &AnyObject,
            Sel,
            &AnyObject,
            &AnyObject,
            &PresentationHandler,
        );
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let selector = sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:);
        unsafe { send(receiver, selector, center, notification, handler) };
    }

    /// Like `send_will_present`, for `didReceiveNotificationResponse`.
    unsafe fn send_did_receive(
        receiver: &AnyObject,
        center: &AnyObject,
        response: &AnyObject,
        handler: &DynBlock<dyn Fn()>,
    ) {
        type Send = unsafe extern "C-unwind" fn(
            &AnyObject,
            Sel,
            &AnyObject,
            &AnyObject,
            &DynBlock<dyn Fn()>,
        );
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let selector =
            sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:);
        unsafe { send(receiver, selector, center, response, handler) };
    }

    /// Like `send_will_present`, for `openSettingsForNotification`.
    unsafe fn send_open_settings(
        receiver: &AnyObject,
        center: &AnyObject,
        notification: &AnyObject,
    ) {
        type Send = unsafe extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, &AnyObject);
        let send = unsafe { mem::transmute::<Imp, Send>(objc_msgSend) };
        let selector = sel!(userNotificationCenter:openSettingsForNotification:);
        unsafe { send(receiver, selector, center, notification) };
    }

    /// Has `center`'s delegate present `notification` in the foreground, returning each
    /// presentation it gets, which counts later ones too.
    fn present(
        center: &RobiusFakeCenter,
        notification: &RobiusFakeNotification,
    ) -> Rc<RefCell<Vec<UNNotificationPresentationOptions>>> {
        let presented = Rc::new(RefCell::new(Vec::new()));
        let handler = RcBlock::new({
            let presented = Rc::clone(&presented);
            move |options: UNNotificationPresentationOptions| presented.borrow_mut().push(options)
        });
        unsafe { send_will_present(center.ivars(), center, notification, &handler) };
        presented
    }

    /// Has `center`'s delegate take `response`, returning how many times UN's handler has been
    /// called, which counts later calls too.
    fn respond_with(center: &RobiusFakeCenter, response: &RobiusFakeResponse) -> Rc<Cell<usize>> {
        let handled = Rc::new(Cell::new(0));
        let handler = RcBlock::new({
            let handled = Rc::clone(&handled);
            move || handled.set(handled.get() + 1)
        });
        unsafe { send_did_receive(center.ivars(), center, response, &handler) };
        handled
    }

    /// Has `center`'s delegate take a tap on `notification`, like `respond_with`.
    fn respond(
        center: &RobiusFakeCenter,
        notification: &RobiusFakeNotification,
    ) -> Rc<Cell<usize>> {
        let tap = unsafe { UNNotificationDefaultActionIdentifier };
        respond_with(center, &RobiusFakeResponse::new(notification, tap))
    }

    /// Has `center`'s delegate take a dismissal of `notification`, like `respond_with`. The crate
    /// answers one itself, without telling the app.
    fn dismiss(
        center: &RobiusFakeCenter,
        notification: &RobiusFakeNotification,
    ) -> Rc<Cell<usize>> {
        let dismissal = unsafe { UNNotificationDismissActionIdentifier };
        respond_with(center, &RobiusFakeResponse::new(notification, dismissal))
    }

    /// Has `center`'s delegate open the settings for `notification`.
    fn open_settings(center: &RobiusFakeCenter, notification: &RobiusFakeNotification) {
        unsafe { send_open_settings(center.ivars(), center, notification) };
    }

    /// Makes the first `count` hand-offs `later` has queued, counting the ones those queue.
    fn run_hand_offs(later: &HandOffs, count: usize) {
        for _ in 0..count {
            let hand_off = later.borrow_mut().pop_front();
            hand_off.expect("a hand-off is queued")();
        }
    }

    /// Where the replaced delegate is, as it wraps ours and so hands ours each call it gets.
    #[derive(Clone, Copy, Debug)]
    enum Place {
        /// Behind ours, which replaced it, so the center's calls reach ours first.
        Behind,
        /// In front of ours again through a new proxy, while ours keeps the old proxy, which it
        /// replaced.
        NewProxy,
        /// In front of ours again, wrapped by another delegate as it wraps ours.
        Wrapper,
    }

    impl Place {
        const ALL: [Self; 3] = [Self::Behind, Self::NewProxy, Self::Wrapper];

        /// How many times the replaced delegate gets each call. In front of ours through another
        /// object, it gets it twice, since ours can't know it already had it.
        fn get_call_count(self) -> usize {
            match self {
                Self::Behind => 1,
                Self::NewProxy | Self::Wrapper => 2,
            }
        }
    }

    /// A center whose calls reach the replaced delegate, which wraps ours.
    struct Chain {
        center: Retained<RobiusFakeCenter>,
        replaced: Retained<RobiusFakeDelegate>,
        /// The replaced delegate only holds ours weakly.
        _ours: Retained<Delegate>,
    }

    impl Chain {
        /// The replaced delegate hands each call on to ours before it returns, or with `later`,
        /// when the test makes the hand-offs queued there.
        fn new(place: Place, later: Option<&HandOffs>) -> Self {
            let replaced = RobiusFakeDelegate::new();
            let (kept, front) = match place {
                Place::Behind => (ProtocolObject::from_retained(replaced.clone()), None),
                Place::NewProxy => (
                    ProtocolObject::from_retained(RobiusFakeProxy::new(replaced.clone())),
                    Some(Retained::into_super(RobiusFakeProxy::new(replaced.clone()))),
                ),
                Place::Wrapper => {
                    let wrapper = RobiusFakeDelegate::new();
                    wrapper.wrap(&replaced, None);
                    let kept = ProtocolObject::from_retained(replaced.clone());
                    (kept, Some(Retained::into_super(wrapper)))
                }
            };
            let ours = Delegate::new(Some(kept));
            replaced.wrap(&ours, later);
            let center = match &front {
                Some(front) => RobiusFakeCenter::new(front),
                None => RobiusFakeCenter::new(&ours),
            };
            Self {
                center,
                replaced,
                _ours: ours,
            }
        }
    }

    /// How the crate presents a notification that isn't passive, from macOS 11 on.
    fn get_crate_presentation() -> UNNotificationPresentationOptions {
        UNNotificationPresentationOptions::Banner
            | UNNotificationPresentationOptions::List
            | UNNotificationPresentationOptions::Sound
            | UNNotificationPresentationOptions::Badge
    }

    #[test]
    fn replaced_delegate_presents_only_what_isnt_ours() {
        let replaced = RobiusFakeDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        let center = RobiusFakeCenter::new(&ours);
        // Each notification is a call of its own, so each of theirs goes to it.
        for _ in 0..2 {
            let theirs = present(&center, &RobiusFakeNotification::new(false)).take();
            assert_eq!(theirs, [UNNotificationPresentationOptions::List]);
        }
        let own = present(&center, &RobiusFakeNotification::new(true)).take();
        assert_eq!(own, [get_crate_presentation()]);
        assert_eq!(replaced.ivars().calls.take(), ["present", "present"]);
    }

    #[test]
    fn crate_presents_what_the_replaced_delegate_doesnt() {
        let replaced = RobiusBareDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced)));
        let center = RobiusFakeCenter::new(&ours);
        let presented = present(&center, &RobiusFakeNotification::new(false)).take();
        assert_eq!(presented, [get_crate_presentation()]);
    }

    #[test]
    fn replaced_delegate_back_in_front_runs_once() {
        for later in [None, Some(HandOffs::default())] {
            let replaced = RobiusFakeDelegate::new();
            let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
            // It took the center back, and hands every presentation on to ours, at once or later.
            replaced.wrap(&ours, later.as_ref());
            let center = RobiusFakeCenter::new(&replaced);
            let presented = present(&center, &RobiusFakeNotification::new(false));
            if let Some(later) = &later {
                run_hand_offs(later, 1);
                assert!(later.borrow().is_empty());
            }
            assert_eq!(presented.take(), [get_crate_presentation()]);
            assert_eq!(replaced.ivars().calls.take(), ["present"]);
        }
    }

    #[test]
    fn presentation_handed_back_stays_with_the_crate() {
        for place in Place::ALL {
            for later in [None, Some(HandOffs::default())] {
                let chain = Chain::new(place, later.as_ref());
                let count = place.get_call_count();
                let presented = present(&chain.center, &RobiusFakeNotification::new(false));
                if let Some(later) = &later {
                    // It hands the call on each time it gets it. The last time, ours has it back
                    // and presents it.
                    run_hand_offs(later, count - 1);
                    assert!(presented.borrow().is_empty(), "{place:?}");
                    run_hand_offs(later, 1);
                    assert!(later.borrow().is_empty(), "{place:?}");
                }
                assert_eq!(presented.take(), [get_crate_presentation()], "{place:?}");
                let calls = chain.replaced.ivars().calls.take();
                assert_eq!(calls, vec!["present"; count], "{place:?}");
            }
        }
    }

    #[test]
    fn response_handed_back_stays_with_the_crate() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        for place in Place::ALL {
            for later in [None, Some(HandOffs::default())] {
                let chain = Chain::new(place, later.as_ref());
                let count = place.get_call_count();
                let handled = dismiss(&chain.center, &RobiusFakeNotification::new(false));
                if let Some(later) = &later {
                    // Once ours hands it the call, the process waits until UN's handler is called.
                    run_hand_offs(later, count - 1);
                    assert_eq!(handled.get(), 0, "{place:?}");
                    assert_eq!(get_pending_count(), before + 1, "{place:?}");
                    // Handed back to ours, the dismissal is answered at once.
                    run_hand_offs(later, 1);
                    assert!(later.borrow().is_empty(), "{place:?}");
                }
                assert_eq!(handled.get(), 1, "{place:?}");
                assert_eq!(get_pending_count(), before, "{place:?}");
                let calls = chain.replaced.ivars().calls.take();
                assert_eq!(calls, vec!["respond"; count], "{place:?}");
            }
        }
    }

    #[test]
    fn settings_link_handed_back_stays_with_the_crate() {
        let _pending = lock(&PENDING_TESTS);
        for place in Place::ALL {
            for later in [None, Some(HandOffs::default())] {
                let before = get_pending_count();
                let chain = Chain::new(place, later.as_ref());
                let count = place.get_call_count();
                open_settings(&chain.center, &RobiusFakeNotification::new(false));
                if let Some(later) = &later {
                    run_hand_offs(later, count - 1);
                    assert_eq!(get_pending_count(), before, "{place:?}");
                    run_hand_offs(later, 1);
                    assert!(later.borrow().is_empty(), "{place:?}");
                }
                // The crate takes the link once, and it waits with its `Completion` for a
                // handler, which these tests never set.
                assert_eq!(get_pending_count(), before + 1, "{place:?}");
                let calls = chain.replaced.ivars().calls.take();
                assert_eq!(calls, vec!["open settings"; count], "{place:?}");
            }
        }
    }

    #[test]
    fn answered_call_handed_back_stays_with_the_crate() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        for place in Place::ALL {
            for later in [None, Some(HandOffs::default())] {
                let chain = Chain::new(place, later.as_ref());
                // It answers each call itself, and then hands it on to ours too.
                chain.replaced.ivars().also_answers.set(true);
                let count = place.get_call_count();
                let notification = RobiusFakeNotification::new(false);
                let presented = present(&chain.center, &notification);
                if let Some(later) = &later {
                    run_hand_offs(later, count);
                    assert!(later.borrow().is_empty(), "{place:?}");
                }
                // UN only gets its answers, one for each time it got the call.
                let answers = vec![UNNotificationPresentationOptions::List; count];
                assert_eq!(presented.take(), answers, "{place:?}");
                let handled = dismiss(&chain.center, &notification);
                if let Some(later) = &later {
                    run_hand_offs(later, count);
                    assert!(later.borrow().is_empty(), "{place:?}");
                }
                assert_eq!(handled.get(), count, "{place:?}");
                assert_eq!(get_pending_count(), before, "{place:?}");
                let calls = chain.replaced.ivars().calls.take();
                let expected = [vec!["present"; count], vec!["respond"; count]].concat();
                assert_eq!(calls, expected, "{place:?}");
            }
        }
    }

    #[test]
    fn replaced_delegate_behind_a_wrapper_of_ours_gets_each_call_once() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        let replaced = RobiusFakeDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        // Another delegate took the center from ours and hands each call on to it.
        let wrapper = RobiusFakeDelegate::new();
        wrapper.wrap(&ours, None);
        let center = RobiusFakeCenter::new(&wrapper);
        let notification = RobiusFakeNotification::new(false);
        let presented = present(&center, &notification).take();
        assert_eq!(presented, [UNNotificationPresentationOptions::List]);
        let handled = respond(&center, &notification);
        assert_eq!(handled.get(), 1);
        assert_eq!(replaced.ivars().calls.take(), ["present", "respond"]);
        assert_eq!(get_pending_count(), before);
    }

    #[test]
    fn replaced_delegate_alone_takes_what_isnt_ours() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        let replaced = RobiusFakeDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        let center = RobiusFakeCenter::new(&ours);
        let notification = RobiusFakeNotification::new(false);
        let handled = respond(&center, &notification);
        open_settings(&center, &notification);
        assert_eq!(replaced.ivars().calls.take(), ["respond", "open settings"]);
        // Only it called the handler, and the crate made no `Completion` to report either call.
        assert_eq!(handled.get(), 1);
        assert_eq!(get_pending_count(), before);
    }

    // In a debug build, `msg_send!` would panic on these calls instead, since the proxy's class
    // has none of their methods.
    #[test]
    fn replaced_proxy_takes_what_isnt_ours() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        let target = RobiusFakeDelegate::new();
        let proxy = RobiusFakeProxy::new(target.clone());
        let ours = Delegate::new(Some(ProtocolObject::from_retained(proxy)));
        let center = RobiusFakeCenter::new(&ours);
        let notification = RobiusFakeNotification::new(false);
        let presented = present(&center, &notification).take();
        assert_eq!(presented, [UNNotificationPresentationOptions::List]);
        let handled = respond(&center, &notification);
        open_settings(&center, &notification);
        let calls = target.ivars().calls.take();
        assert_eq!(calls, ["present", "respond", "open settings"]);
        assert_eq!(handled.get(), 1);
        assert_eq!(get_pending_count(), before);
    }

    #[test]
    fn response_holds_the_process_until_the_replaced_delegate_is_done() {
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        let replaced = RobiusFakeDelegate::new();
        replaced.ivars().keeps_handler.set(true);
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        let center = RobiusFakeCenter::new(&ours);
        // Called later, the handler calls UN's once, then lets the process go.
        let handled = respond(&center, &RobiusFakeNotification::new(false));
        assert_eq!(get_pending_count(), before + 1);
        let kept = replaced.ivars().kept_handler.take().unwrap();
        kept.call(());
        kept.call(());
        assert_eq!(handled.get(), 1);
        assert_eq!(get_pending_count(), before);
        drop(kept);
        // Let go without being called, it lets the process go too. This response is about a new
        // notification, since ours would take a second one about the same one as handed back.
        let handled = respond(&center, &RobiusFakeNotification::new(false));
        assert_eq!(get_pending_count(), before + 1);
        drop(replaced.ivars().kept_handler.take());
        assert_eq!(handled.get(), 0);
        assert_eq!(get_pending_count(), before);
        assert_eq!(replaced.ivars().calls.take(), ["respond", "respond"]);
    }

    #[test]
    fn notification_handed_on_isnt_kept() {
        let _pending = lock(&PENDING_TESTS);
        let replaced = RobiusFakeDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        let center = RobiusFakeCenter::new(&ours);
        let notification = RobiusFakeNotification::new(false);
        let weak = Weak::from_retained(&notification);
        // The pool frees what the calls left autoreleased.
        autoreleasepool(|_| {
            present(&center, &notification);
            respond(&center, &notification);
            open_settings(&center, &notification);
        });
        let calls = replaced.ivars().calls.take();
        assert_eq!(calls, ["present", "respond", "open settings"]);
        drop(notification);
        assert!(weak.load().is_none());
    }

    #[test]
    fn value_another_library_keeps_on_a_notification_isnt_ours() {
        let _pending = lock(&PENDING_TESTS);
        let replaced = RobiusFakeDelegate::new();
        let ours = Delegate::new(Some(ProtocolObject::from_retained(replaced.clone())));
        let center = RobiusFakeCenter::new(&ours);
        let notification = RobiusFakeNotification::new(false);
        // Like one that keys a value by the method it's in (`_cmd`), whose name is its selector.
        for selector in [
            sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
            sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:),
            sel!(userNotificationCenter:openSettingsForNotification:),
        ] {
            let value = NSNumber::new_bool(true);
            unsafe {
                objc_setAssociatedObject(
                    Retained::as_ptr(&notification).cast_mut().cast(),
                    selector.name().as_ptr().cast(),
                    Retained::as_ptr(&value).cast_mut().cast(),
                    OBJC_ASSOCIATION_RETAIN_NONATOMIC,
                );
            }
        }
        autoreleasepool(|_| {
            present(&center, &notification);
            respond(&center, &notification);
            open_settings(&center, &notification);
        });
        let calls = replaced.ivars().calls.take();
        assert_eq!(calls, ["present", "respond", "open settings"]);
    }
}
