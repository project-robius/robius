use std::panic::{catch_unwind, AssertUnwindSafe};

use block2::DynBlock;
use objc2::{define_class, msg_send, rc::Retained, sel, AnyThread};
use objc2_foundation::{ns_string, NSObject, NSObjectProtocol};
use objc2_user_notifications::{
    UNNotification, UNNotificationDefaultActionIdentifier, UNNotificationDismissActionIdentifier,
    UNNotificationInterruptionLevel, UNNotificationPresentationOptions, UNNotificationResponse,
    UNTextInputNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

use super::CompletionInner;
use crate::{
    completion::Completion,
    interaction::{self, Interaction, InteractionKind},
    split,
};

define_class!(
    // Not MainThreadOnly: these callbacks can land on any thread.
    #[unsafe(super(NSObject))]
    pub(super) struct RobiusNotificationsDelegate;

    unsafe impl NSObjectProtocol for RobiusNotificationsDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for RobiusNotificationsDelegate {
        // The user did something with a notification: map it and hand it to the app.
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        #[allow(non_snake_case)]
        unsafe fn userNotificationCenter_didReceiveNotificationResponse_withCompletionHandler(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            // Nothing may unwind across this ObjC frame, and the OS completion
            // handler has to run no matter what.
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
                    // A message's own notification reports as its conversation's.
                    notification_id: split::get_parent_id(&request.identifier().to_string())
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
            _center: &UNUserNotificationCenter,
            notification: &UNNotification,
            completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            // Nothing may unwind across this ObjC frame.
            let is_passive = catch_unwind(AssertUnwindSafe(|| {
                let content = notification.request().content();
                // Before iOS 15/macOS 12 there's no interruption level, so we go by our own flag.
                if content.respondsToSelector(sel!(interruptionLevel)) {
                    content.interruptionLevel() == UNNotificationInterruptionLevel::Passive
                } else {
                    content
                        .userInfo()
                        .objectForKey(ns_string!(super::PASSIVE_KEY))
                        .is_some()
                }
            }))
            .unwrap_or(false);
            // A passive one (low urgency, or a quiet update) only goes to the list, like it does
            // in the background from iOS 15 and macOS 12 on.
            let options = if !objc2::available!(ios = 14.0, macos = 11.0, ..) {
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
            _center: &UNUserNotificationCenter,
            notification: Option<&UNNotification>,
        ) {
            // Same as above: nothing may unwind across this ObjC frame.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // The settings link may come from one specific notification, or from none.
                let (notification_id, metadata) = match notification {
                    Some(notification) => {
                        let request = notification.request();
                        (
                            split::get_parent_id(&request.identifier().to_string()).to_owned(),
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
    pub(super) fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
