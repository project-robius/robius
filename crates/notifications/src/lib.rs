#![doc = include_str!("../README.md")]
// Without a backend, the code that feeds one goes unused.
#![cfg_attr(
    not(any(
        target_os = "android",
        target_vendor = "apple",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos")),
    )),
    allow(dead_code)
)]

// Logs failures that no caller hears about, with the `log` feature.
macro_rules! log_at {
    ($level:ident, $($arg:tt)+) => {{
        #[cfg(feature = "log")]
        log::$level!($($arg)+);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)+);
    }};
}

macro_rules! log_error {
    ($($arg:tt)+) => { log_at!(error, $($arg)+) };
}

macro_rules! log_warn {
    ($($arg:tt)+) => { log_at!(warn, $($arg)+) };
}

mod callback;
mod completion;
mod conversation;
mod dispatch;
mod error;
mod identity;
mod interaction;
mod lazy_thread;
mod lifetime;
mod notification;
mod schedule;
mod settings;
mod show;
#[cfg(any(target_vendor = "apple", target_os = "windows"))]
mod split;
mod sys;

use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

pub use completion::Completion;
pub use conversation::{Conversation, Message, Person};
pub use error::{Error, Result};
pub use identity::{get_launch, register_app, unregister_app, AppIdentity, Launch};
pub use interaction::{
    set_interaction_handler, set_ui_interaction_handler, Delivery, Interaction, InteractionKind,
    UiHandlerGuard,
};
pub use lifetime::{on_app_exit, set_has_pending_work, set_idle_handler};
pub use notification::{
    Action, LockScreenVisibility, MessageLayout, Notification, NotificationChannel, Progress,
    SemanticAction, Sound, Urgency, MAX_CONVERSATION_MESSAGES, MAX_PORTABLE_METADATA_LEN,
};
pub use settings::{NotificationSettings, PermissionOptions, SettingsScope};
pub use show::{
    cancel, cancel_all, remove_all_conversations, remove_conversation, set_app_badge,
    update_after_reply, update_progress, ReplyUpdate,
};

/// Asks to show notifications; `on_result` gets whether they're allowed.
pub fn request_permission<F>(options: PermissionOptions, on_result: F) -> Result<()>
where
    F: FnOnce(Result<bool>) + Send + 'static,
{
    sys::ensure_available()?;
    dispatch::submit_with_callback(on_result, move |callback| {
        sys::request_permission(options, callback)
    })
}

/// Reports the ids of this app's notifications that are still showing.
pub fn get_active_notification_ids<F>(on_result: F) -> Result<()>
where
    F: FnOnce(Result<Vec<String>>) + Send + 'static,
{
    sys::ensure_available()?;
    dispatch::submit_with_callback(on_result, sys::get_active_notification_ids)
}

/// Reports the user's notification settings for `scope`.
pub fn get_notification_settings<F>(scope: SettingsScope, on_result: F) -> Result<()>
where
    F: FnOnce(Result<NotificationSettings>) + Send + 'static,
{
    sys::ensure_available()?;
    scope.validate()?;
    dispatch::submit_with_callback(on_result, move |callback| {
        sys::get_notification_settings(scope, callback)
    })
}

/// Opens the OS notification settings for `scope`, or the closest page it has.
pub fn open_notification_settings(scope: SettingsScope) -> Result<()> {
    sys::ensure_available()?;
    scope.validate()?;
    if !sys::OPENS_SETTINGS {
        return Err(Error::Unsupported);
    }
    dispatch::queue(move || {
        if let Err(error) = sys::open_notification_settings(scope) {
            log_error!("couldn't open the notification settings: {error}");
        }
    })
}

/// The extension an image file's first bytes call for: png, jpg, gif or heic.
#[cfg_attr(
    not(any(target_vendor = "apple", target_os = "windows")),
    allow(dead_code)
)]
pub(crate) fn read_image_extension(path: &Path) -> Option<&'static str> {
    let mut header = Vec::with_capacity(12);
    File::open(path)
        .and_then(|file| file.take(12).read_to_end(&mut header))
        .ok()?;
    match header.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [_, _, _, _, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'c']
        | [_, _, _, _, b'f', b't', b'y', b'p', b'm', b'i', b'f', b'1'] => Some("heic"),
        _ => None,
    }
}

/// Locks `mutex`, even if a panic poisoned it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every one of `results` has run; the first error is returned and the rest are logged.
#[cfg_attr(
    not(any(target_vendor = "apple", target_os = "windows")),
    allow(dead_code)
)]
pub(crate) fn keep_first_error(results: impl IntoIterator<Item = Result<()>>) -> Result<()> {
    let mut first = Ok(());
    for result in results {
        match result {
            Err(error) if first.is_ok() => first = Err(error),
            Err(error) => log_warn!("another notification call failed too: {error}"),
            Ok(()) => {}
        }
    }
    first
}

/// 64-bit FNV-1a, a tiny hash that, unlike std's, stays the same across runs and Rust versions.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn hash_fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Escapes `text` for XML and the markup Linux daemons parse.
#[cfg_attr(any(target_vendor = "apple", target_os = "android"), allow(dead_code))]
pub(crate) fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            // XML 1.0 can't hold these even escaped, so a parser would reject the whole text.
            c if (c < ' ' && c != '\t' && c != '\n' && c != '\r')
                || c == '\u{FFFE}'
                || c == '\u{FFFF}' =>
            {
                escaped.push(' ')
            }
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::show::generate_id;

    #[test]
    fn empty_notification_is_invalid() {
        assert!(matches!(
            Notification::new().options.validate(),
            Err(Error::Empty)
        ));
        assert!(matches!(
            Notification::new().set_title("  ").set_body("").options.validate(),
            Err(Error::Empty)
        ));
    }

    #[test]
    fn title_or_body_alone_is_valid() {
        assert!(Notification::new().set_title("t").options.validate().is_ok());
        assert!(Notification::new().set_body("b").options.validate().is_ok());
    }

    #[test]
    fn empty_and_duplicate_action_ids_are_invalid() {
        let invalid_notifications = [
            Notification::new().set_title("t").add_action(Action::button("", "OK")),
            Notification::new().set_title("t").add_action(Action::button("ok", " ")),
            Notification::new()
                .set_title("t")
                .add_action(Action::button("ok", "OK"))
                .add_action(Action::reply("ok", "Reply")),
            Notification::new().set_title("t").add_metadata("", "value"),
            Notification::new()
                .set_title("t")
                .set_channel(NotificationChannel::new("", "Messages")),
            Notification::new()
                .set_title("t")
                .set_channel(NotificationChannel::new("messages", "Messages").set_group("", "Work")),
            Notification::new()
                .set_title("t")
                .set_conversation(Conversation::new("", "Chat")),
            Notification::new()
                .set_title("t")
                .set_conversation(Conversation::new("chat-1", " ")),
        ];

        for notification in invalid_notifications {
            assert!(matches!(
                notification.options.validate(),
                Err(Error::InvalidNotification)
            ));
        }
    }

    #[test]
    fn valid_builder_options_pass_validation() {
        let notification = Notification::new()
            .set_id("new-message")
            .set_title("New message")
            .set_body("Hello from Robius!")
            .set_subtitle("Robius")
            .set_channel(
                NotificationChannel::new("messages", "Messages")
                    .set_description("New chat messages")
                    .set_importance(Urgency::Critical)
                    .set_group("work", "Work account"),
            )
            .set_conversation(
                Conversation::new("chat-42", "Team chat")
                    .set_group_conversation(true),
            )
            .set_urgency(Urgency::Critical)
            .set_sound(Sound::Default)
            .set_badge_count(3)
            .set_group("conversation-42")
            .set_timeout(Duration::from_secs(10))
            .add_metadata("conversation", "42")
            .add_action(Action::button("mark-read", "Mark as read").set_destructive(true))
            .add_action(Action::reply("reply", "Reply").set_placeholder("Type a reply…"));

        assert!(notification.options.validate().is_ok());
    }

    #[test]
    fn settings_scopes_validate_their_ids() {
        assert!(SettingsScope::App.validate().is_ok());
        assert!(SettingsScope::Channel { channel_id: "messages".to_owned() }.validate().is_ok());
        assert!(SettingsScope::Conversation {
            channel_id: "messages".to_owned(),
            conversation_id: "chat-42".to_owned(),
        }
        .validate()
        .is_ok());

        let invalid_scopes = [
            SettingsScope::Channel { channel_id: " ".to_owned() },
            SettingsScope::Conversation {
                channel_id: "messages".to_owned(),
                conversation_id: "".to_owned(),
            },
            SettingsScope::Conversation {
                channel_id: "".to_owned(),
                conversation_id: "chat-42".to_owned(),
            },
        ];
        for scope in invalid_scopes {
            assert!(matches!(scope.validate(), Err(Error::InvalidNotification)));
        }
    }

    #[test]
    fn zero_total_progress_is_invalid() {
        assert!(matches!(
            Notification::new()
                .set_title("t")
                .set_progress(Progress::Determinate { current: 0, total: 0 })
                .options
                .validate(),
            Err(Error::InvalidNotification)
        ));
        assert!(Notification::new()
            .set_title("t")
            .set_progress(Progress::Indeterminate)
            .options
            .validate()
            .is_ok());
    }

    #[test]
    fn generated_ids_are_unique() {
        assert_ne!(generate_id(), generate_id());
    }
}
