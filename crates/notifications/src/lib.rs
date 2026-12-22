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
mod push;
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

pub use completion::{begin_work, Completion};
pub use conversation::{Conversation, Message, Person};
pub use error::{Error, Result};
pub use identity::{get_launch, register_app, unregister_app, AppIdentity, Launch};
pub use interaction::{
    set_interaction_handler, set_ui_interaction_handler, Delivery, Interaction, InteractionKind,
    UiHandlerGuard,
};
pub use lifetime::{
    hold_process, on_app_exit, set_has_pending_work, set_idle_handler, set_quits_when_idle,
    ProcessHold,
};
pub use notification::{
    Action, LockScreenVisibility, MessageLayout, Notification, NotificationChannel, Progress,
    SemanticAction, Sound, Urgency, MAX_CONVERSATION_MESSAGES, MAX_PORTABLE_METADATA_LEN,
};
pub use push::{run_service_extension, set_present_pushed_while_active, PushedNotification};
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

/// Fails unless `path` is a regular file that opens, so not e.g. a folder or a FIFO.
pub(crate) fn check_readable_file(path: &Path) -> std::io::Result<()> {
    // Opening a FIFO waits for a writer, so the type comes first.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    File::open(path).map(drop)
}

/// Fails as the backends do on an image they can't use: with `Error::Io` if it can't be read, and
/// on Android and Linux, which pass its path on as text, with `Error::InvalidNotification` if that
/// isn't UTF-8.
pub(crate) fn check_image_file(path: &Path) -> Result<()> {
    check_readable_file(path)?;
    // Linux daemons get the resolved path.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    let path = &std::fs::canonicalize(path)?;
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", not(target_env = "ohos"))
    ))]
    if path.to_str().is_none() {
        return Err(Error::InvalidNotification);
    }
    Ok(())
}

#[cfg(test)]
mod readable_file_tests {
    use std::{fs, io::ErrorKind, path::PathBuf};

    use super::{check_image_file, check_readable_file, Error};

    /// A new, empty folder for `test` that no other test or process uses.
    fn create_folder(test: &str) -> PathBuf {
        let name = format!("robius-notifications-{test}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn only_regular_files_are_readable() {
        let folder = create_folder("readable-file");
        fs::write(folder.join("image.png"), b"\x89PNG").unwrap();
        fs::create_dir(folder.join("folder.png")).unwrap();
        let check =
            |name: &str| check_readable_file(&folder.join(name)).map_err(|error| error.kind());

        assert_eq!(check("image.png"), Ok(()));
        assert_eq!(check("folder.png"), Err(ErrorKind::InvalidInput));
        assert_eq!(check("missing.png"), Err(ErrorKind::NotFound));
        let _ = fs::remove_dir_all(&folder);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_unreadable_without_blocking() {
        use std::{process::Command, sync::mpsc, thread, time::Duration};

        let folder = create_folder("readable-fifo");
        let fifo = folder.join("fifo.png");
        // Without mkfifo there's no FIFO to try.
        let made = Command::new("mkfifo").arg(&fifo).status();
        if made.is_ok_and(|status| status.success()) {
            let (sender, receiver) = mpsc::channel();
            // On a thread, so a check that blocks fails the test instead of hanging it.
            thread::spawn(move || {
                sender.send(check_readable_file(&fifo).map_err(|error| error.kind()))
            });
            let result = receiver.recv_timeout(Duration::from_secs(10));
            assert_eq!(result, Ok(Err(ErrorKind::InvalidInput)));
        }
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn image_files_have_to_be_readable() {
        let folder = create_folder("image-file");
        let image = folder.join("image.png");
        fs::write(&image, b"\x89PNG").unwrap();
        let readable = check_image_file(&image);
        let missing = check_image_file(&folder.join("missing.png"));
        let _ = fs::remove_dir_all(&folder);
        assert!(readable.is_ok());
        assert!(matches!(missing, Err(Error::Io(_))));
    }

    // Linux daemons get the path as text, so one that isn't UTF-8 can't reach them.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    #[test]
    fn image_path_that_isnt_utf8_is_unusable_on_linux() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let folder = create_folder("image-not-utf8");
        let image = folder.join(OsStr::from_bytes(b"image-\xFF.png"));
        fs::write(&image, b"\x89PNG").unwrap();
        let result = check_image_file(&image);
        let _ = fs::remove_dir_all(&folder);
        assert!(matches!(result, Err(Error::InvalidNotification)));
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
        match get_xml_escape(ch) {
            Some(escape) => escaped.push_str(escape),
            None => escaped.push(ch),
        }
    }
    escaped
}

/// The longest start of `text` that [`escape_xml`] turns into at most `max_len` bytes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn get_escaped_xml_prefix(text: &str, max_len: usize) -> &str {
    let mut len = 0;
    for (end, ch) in text.char_indices() {
        len += get_xml_escape(ch).map_or(ch.len_utf8(), str::len);
        if len > max_len {
            return &text[..end];
        }
    }
    text
}

/// What an XML parser reads back from an attribute holding `escape_xml(text)`: every C0 control,
/// U+FFFE and U+FFFF becomes a space, and a CRLF just one.
pub(crate) fn normalize_xml_attribute(text: &str) -> String {
    text.replace("\r\n", " ")
        .chars()
        .map(|c| match c {
            '\0'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}' => ' ',
            c => c,
        })
        .collect()
}

/// What [`escape_xml`] turns `ch` into, or `None` where it stays as it is.
fn get_xml_escape(ch: char) -> Option<&'static str> {
    match ch {
        '&' => Some("&amp;"),
        '<' => Some("&lt;"),
        '>' => Some("&gt;"),
        '"' => Some("&quot;"),
        '\'' => Some("&apos;"),
        // XML 1.0 can't hold these even escaped, so a parser would reject the whole text.
        c if (c < ' ' && c != '\t' && c != '\n' && c != '\r')
            || c == '\u{FFFE}'
            || c == '\u{FFFF}' =>
        {
            Some(" ")
        }
        _ => None,
    }
}

#[cfg(test)]
mod xml_escape_tests {
    use super::*;

    #[test]
    fn escaped_prefix_is_the_longest_that_fits() {
        assert_eq!(get_escaped_xml_prefix(&"<".repeat(2000), 4991).len(), 1247);
        let cases = [
            ("a&b", 5, "a"),
            ("a&b", 6, "a&"),
            ("通😀", 6, "通"),
            ("\"'", 11, "\""),
            ("abc", 0, ""),
            ("abc", 99, "abc"),
        ];
        for (text, max_len, prefix) in cases {
            assert_eq!(get_escaped_xml_prefix(text, max_len), prefix);
        }
    }

    #[test]
    fn escape_xml_replaces_what_xml_cannot_hold() {
        assert_eq!(
            escape_xml("&<>\"'\u{1}\t\n\r\u{FFFE}\u{FFFF}é"),
            "&amp;&lt;&gt;&quot;&apos; \t\n\r  é"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::show::generate_id;

    #[test]
    fn empty_notification_is_invalid() {
        assert!(matches!(
            Notification::new().options.validate(),
            Err(Error::Empty)
        ));
        assert!(matches!(
            Notification::new()
                .set_title("  ")
                .set_body("")
                .options
                .validate(),
            Err(Error::Empty)
        ));
    }

    #[test]
    fn title_or_body_alone_is_valid() {
        assert!(Notification::new()
            .set_title("t")
            .options
            .validate()
            .is_ok());
        assert!(Notification::new().set_body("b").options.validate().is_ok());
    }

    #[test]
    fn empty_and_duplicate_action_ids_are_invalid() {
        let invalid_notifications = [
            Notification::new()
                .set_title("t")
                .add_action(Action::button("", "OK")),
            Notification::new()
                .set_title("t")
                .add_action(Action::button("ok", " ")),
            Notification::new()
                .set_title("t")
                .add_action(Action::button("ok", "OK"))
                .add_action(Action::reply("ok", "Reply")),
            Notification::new()
                .set_title("t")
                .add_action(Action::button("a", "A"))
                .add_action(Action::button("b", "B"))
                .add_action(Action::reply("c", "Reply"))
                .add_action(Action::button("a", "A again")),
            Notification::new().set_title("t").add_metadata("", "value"),
            Notification::new()
                .set_title("t")
                .set_channel(NotificationChannel::new("", "Messages")),
            Notification::new().set_title("t").set_channel(
                NotificationChannel::new("messages", "Messages").set_group("", "Work"),
            ),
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

        // Windows reads the two ids of each pair back as one, so they're duplicates, whether as a
        // button and a reply or as two replies.
        let same_ids = [
            ("a\tb", "a b"),
            ("a\r\nb", "a b"),
            ("a\rb", "a b"),
            ("x\u{1}y", "x y"),
            ("a\u{FFFE}b", "a b"),
            ("a\u{FFFF}b", "a b"),
        ];
        // These it reads apart.
        let different_ids = [("a b", "a  b"), ("ab", "a b")];
        let build_notifications = |id: &str, reply_id: &str| {
            [Action::button(id, "A"), Action::reply(id, "A")].map(|action| {
                Notification::new()
                    .set_title("t")
                    .add_action(action)
                    .add_action(Action::reply(reply_id, "B"))
            })
        };
        for (id, reply_id) in same_ids {
            for notification in build_notifications(id, reply_id) {
                assert!(
                    matches!(
                        notification.options.validate(),
                        Err(Error::InvalidNotification)
                    ),
                    "{id:?} and {reply_id:?}"
                );
            }
        }
        for (id, reply_id) in different_ids {
            for notification in build_notifications(id, reply_id) {
                assert!(
                    notification.options.validate().is_ok(),
                    "{id:?} and {reply_id:?}"
                );
            }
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
                Conversation::new("chat-42", "Team chat").set_group_conversation(true),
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
    fn message_image_needs_a_path() {
        let validate = |image: &str| {
            let sender = Person::new("p", "Pat");
            let message = Message::new(sender, "Sent a photo", SystemTime::UNIX_EPOCH);
            Notification::new()
                .set_conversation(Conversation::new("c", "Chat"))
                .add_message(message.set_image(image))
                .options
                .validate()
        };
        assert!(matches!(validate(""), Err(Error::InvalidNotification)));
        // Whether the file can be used is for the show to find out, which leaves it out if not.
        assert!(validate("missing.png").is_ok());
    }

    #[test]
    fn settings_scopes_validate_their_ids() {
        assert!(SettingsScope::App.validate().is_ok());
        assert!(SettingsScope::Channel {
            channel_id: "messages".to_owned()
        }
        .validate()
        .is_ok());
        assert!(SettingsScope::Conversation {
            channel_id: "messages".to_owned(),
            conversation_id: "chat-42".to_owned(),
        }
        .validate()
        .is_ok());

        let invalid_scopes = [
            SettingsScope::Channel {
                channel_id: " ".to_owned(),
            },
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
                .set_progress(Progress::Determinate {
                    current: 0,
                    total: 0
                })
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
