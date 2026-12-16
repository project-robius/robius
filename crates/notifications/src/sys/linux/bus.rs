//! The OS thread's connection to the notification daemon, and what it knows about the
//! notifications it showed there.

use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    fs,
    future::poll_fn,
    io,
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc, Arc, Mutex,
    },
    task::{Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use zbus::{
    blocking::{connection, Connection},
    export::futures_core::Stream,
    fdo::DBusProxy,
    message::{Flags, Sequence},
    names::{BusName, ErrorName, OwnedUniqueName, UniqueName},
    zvariant::Value,
    DBusError, Message, Proxy,
};

use super::{
    desktop_entry::{self, DesktopEntry},
    CompletionInner,
};
use crate::{
    callback::Callback,
    check_readable_file,
    completion::Completion,
    dispatch, escape_xml, hash_fnv1a,
    identity::AppIdentity,
    interaction::{self, Interaction, InteractionKind},
    lock,
    notification::{ActionKind, NotificationOptions},
    show::{self, ReplyUpdateOptions},
    Error, Progress, Result, Sound, Urgency,
};

const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";
/// D-Bus's own default, so a hung daemon can't hold up the OS thread for good.
const METHOD_TIMEOUT: Duration = Duration::from_secs(25);
const EXIT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long `notify` keeps to the daemon's answer about markup, so a burst of shows or progress
/// updates asks once.
const CAPABILITIES_MAX_AGE: Duration = Duration::from_secs(1);

const DEFAULT_ACTION: &str = "default";
const INLINE_REPLY_ACTION: &str = "inline-reply";
/// Button keys get a prefix, so an app's action id can never be one of the keys above.
const BUTTON_PREFIX: &str = "app.";
const REPLY_BUTTON_PREFIX: &str = "reply.";
/// `NotificationClosed`'s reason for a notification the user dismissed.
const DISMISSED_BY_USER: u32 = 2;
/// KDE Plasma's answer to a `Notify` with the same text as the one it took last, within a second.
const EXCESS_NOTIFICATION_GENERATION: &str =
    "org.freedesktop.Notifications.Error.ExcessNotificationGeneration";

const LAUNCHER_ENTRY_PATH: &str = "/com/canonical/unity/launcherentry";
const LAUNCHER_ENTRY_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Set at exit: nothing shown after that could be clicked.
static EXITING: AtomicBool = AtomicBool::new(false);
/// Set once the daemon dropped a notification, which is logged only the first time.
static DROPPED_ANY: AtomicBool = AtomicBool::new(false);
/// The connection and the server ids of its open notifications, for `run_exit_steps` to close.
static OPEN_AT_EXIT: Mutex<Option<(Connection, Vec<u32>)>> = Mutex::new(None);

/// Everything the OS thread knows about the daemon.
#[derive(Default)]
struct State {
    identity: Option<AppIdentity>,
    /// Looked up the first time it's needed, since that reads the file system.
    desktop_entry: OnceCell<Option<DesktopEntry>>,
    connection: Option<Connection>,
    listener: Option<Arc<Mutex<Listener>>>,
    /// Counts connections, so what a listener forwards from an earlier one is ignored.
    generation: u64,
    /// Forgotten whenever the daemon or the connection changes.
    capabilities: Option<Capabilities>,
    /// When the daemon was asked for `capabilities`.
    capabilities_asked_at: Option<Instant>,
    /// The last count the app set, sent again on a new connection.
    badge: Option<u32>,
    tracked: Tracked,
    /// Whether the last `notify` tried a `Notify` the daemon didn't turn down, so its notification
    /// may be showing even if the call failed.
    may_have_shown: bool,
}

#[derive(Clone, Copy)]
struct Capabilities {
    actions: bool,
    body_markup: bool,
    inline_reply: bool,
}

impl Capabilities {
    /// Until the daemon answers, buttons and a reply field are harmless to send,
    /// and escaping is right for nearly every daemon, since they parse markup.
    const UNKNOWN: Self = Self {
        actions: true,
        body_markup: true,
        inline_reply: true,
    };
}

/// What a `Notify` sends. Only the app's own show fails on an image it can't use, so the app
/// hears about it, while what the crate sends on the app's behalf goes without that image.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Post {
    /// The app's own show, or a scheduled one that came due, whose image the scheduler has
    /// already left out if it couldn't be used.
    Show,
    /// A progress update.
    Progress,
    /// A reply notice, or a show sent again.
    Notice,
}

/// The notifications the current connection showed that are still open, and the versions updates
/// replaced while a signal about one could still be on its way.
#[derive(Default)]
struct Tracked {
    server_ids: HashMap<String, u32>,
    /// The key is the daemon's id, and the value is every version shown under it, oldest first.
    shown: HashMap<u32, Vec<Shown>>,
}

/// What came with one version of a notification, for turning its signals into interactions.
struct Shown {
    id: String,
    metadata: Vec<(String, String)>,
    /// The quick reply the daemon shows as its text field.
    inline_reply_action_id: Option<String>,
    is_resident: bool,
    reports_dismissal: bool,
    /// Sent as an update, which only shows in place of an open notification.
    replace_only: bool,
    progress_generation: u64,
    was_acted_on: bool,
    /// When the daemon answered the call `act` makes after an action.
    action_answered_at: Option<Sequence>,
    /// From the click whose action comes next.
    activation_token: Option<String>,
    /// When the daemon answered the `Notify` that showed this version.
    shown_at: Sequence,
    /// The daemon that answered it, the only one whose signals are about this version.
    owner: Option<OwnedUniqueName>,
    /// Whether the daemon gave it a new id, rather than showing it in place of an open one.
    has_new_id: bool,
    /// When a newer version took its place, after which no signal is about this one.
    replaced_at: Option<Sequence>,
    /// Kept by the newest version while it has older ones, to show it again if one of those turns
    /// out to have closed before it was replaced.
    options: Option<Box<NotificationOptions>>,
}

/// What the OS thread shares with the thread that hands it the connection's signals.
#[derive(Default)]
struct Listener {
    /// Where an update last replaced a version. The listener reports back once every signal from
    /// before then is handed on, so the replaced versions can go.
    replaced_at: Sequence,
    /// Wakes the listener once `replaced_at` moves.
    waker: Option<Waker>,
}

pub(super) fn set_identity(identity: AppIdentity) {
    with_state(|state| {
        state.identity = Some(identity);
        state.desktop_entry = OnceCell::new();
    });
}

pub(super) fn connect() {
    if let Err(error) = with_state(|state| state.get_or_open_connection().map(drop)) {
        log_error!("couldn't connect to the notification service: {error}");
    }
}

pub(crate) fn show(options: &NotificationOptions) -> Result<()> {
    with_state(|state| state.notify(options, options.replace_only, Post::Show))
}

/// A `Notify` that timed out or lost its connection may still have shown.
pub(crate) fn show_may_have_happened() -> bool {
    STATE.with_borrow(|state| state.may_have_shown)
}

/// Sent as an update, since a dismissed or expired notification has no bar left to move.
pub(crate) fn update_progress(options: &NotificationOptions) -> Result<()> {
    with_state(|state| state.notify(options, true, Post::Progress))
}

pub(crate) fn cancel(id: &str) -> Result<()> {
    with_state(|state| state.close(id))
}

pub(crate) fn cancel_all() -> Result<()> {
    with_state(|state| {
        let server_ids: Vec<u32> = state.tracked.server_ids.values().copied().collect();
        state.tracked.clear();
        // Sent without waiting, so a hung daemon can't hold up the OS thread for each one.
        for server_id in server_ids {
            // Gone once a close found it broken, and a new one couldn't close what it showed.
            let Some(connection) = &state.connection else {
                break;
            };
            let sent = send_close(connection, server_id);
            if let Err(error) = state.check(sent) {
                log_error!("couldn't close notification {server_id}: {error}");
            }
        }
        Ok(())
    })
}

pub(crate) fn update_after_reply(id: &str, update: ReplyUpdateOptions) -> Result<()> {
    with_state(|state| {
        let closed = if update.is_sent {
            state.close(id)
        } else {
            Ok(())
        };
        let shown = update.notice.as_ref().map_or(Ok(()), |notice| {
            state.notify(notice, notice.replace_only, Post::Notice)
        });
        closed.and(shown)
    })
}

pub(crate) fn set_app_badge(count: u32) -> Result<()> {
    with_state(|state| {
        state.badge = Some(count);
        if state.get_desktop_entry().is_none() {
            return Ok(());
        }
        match state.connection {
            Some(_) => state.send_badge(),
            // A new connection sends the badge as it opens.
            None => state.get_or_open_connection().map(drop),
        }
    })
}

pub(crate) fn get_active_notification_ids(callback: Callback<Vec<String>>) {
    let mut ids: Vec<String> =
        with_state(|state| state.tracked.server_ids.keys().cloned().collect());
    ids.sort_unstable();
    callback.send(Ok(ids));
}

pub(crate) fn check_available() -> Result<()> {
    with_state(|state| match state.capabilities {
        Some(_) => Ok(()),
        None => state.query_capabilities().map(drop),
    })
}

/// Asks the daemon itself, so one that's gone is `NoService` even when an earlier answer is kept.
pub(crate) fn query_daemon() -> Result<()> {
    with_state(|state| state.query_capabilities().map(drop))
}

/// Closes this run's notifications, since nothing could click them after the exit. It sends the
/// closes from a fresh thread without waiting for the daemon, so a hung one can't delay the exit.
pub(crate) fn run_exit_steps() {
    EXITING.store(true, SeqCst);
    let Some((connection, server_ids)) = lock(&OPEN_AT_EXIT).take() else {
        return;
    };
    let (closed, all_closed) = mpsc::channel();
    let closing = thread::Builder::new()
        .name("robius-notifications-exit".to_owned())
        .spawn(move || {
            for server_id in server_ids {
                if let Err(error) = send_close(&connection, server_id) {
                    log_warn!("couldn't close notification {server_id} at exit: {error}");
                    break;
                }
            }
            let _ = closed.send(());
        });
    match closing {
        Ok(_) => {
            if all_closed.recv_timeout(EXIT_TIMEOUT).is_err() {
                log_warn!("this run's notifications weren't all closed at exit");
            }
        }
        Err(error) => log_error!("couldn't close this run's notifications at exit: {error}"),
    }
}

/// Runs `f` with the OS thread's state, then updates what `run_exit_steps` closes.
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(|state| {
        let result = f(state);
        let open = match &state.connection {
            Some(connection) if !state.tracked.server_ids.is_empty() => Some((
                connection.clone(),
                state.tracked.server_ids.values().copied().collect(),
            )),
            _ => None,
        };
        *lock(&OPEN_AT_EXIT) = open;
        result
    })
}

impl State {
    /// Gets the connection, opening one with its signal listener if there's none.
    fn get_or_open_connection(&mut self) -> Result<Connection> {
        if let Some(connection) = &self.connection {
            return Ok(connection.clone());
        }
        // Counted even if opening fails, so that attempt's listener can't pass for a later one's.
        self.generation += 1;
        // No session bus means no notification service either.
        let connection = connection::Builder::session()
            .and_then(|builder| builder.method_timeout(METHOD_TIMEOUT).build())
            .map_err(|_| Error::NoService)?;
        let listener = match listen(&connection, self.generation) {
            Ok(listener) => listener,
            Err(error) => {
                let _ = connection.close();
                return Err(error);
            }
        };
        self.connection = Some(connection.clone());
        self.listener = Some(listener);
        if self.badge.is_some() {
            if let Err(error) = self.send_badge() {
                log_error!("couldn't restore the app badge: {error}");
            }
        }
        Ok(connection)
    }

    /// Drops the connection and what it showed: GNOME won't let a new one replace or close those,
    /// and GNOME and dunst only signal the old one.
    fn disconnect(&mut self) {
        if let Some(connection) = self.connection.take() {
            // Its listener would otherwise keep a hung connection around.
            let _ = connection.close();
        }
        self.listener = None;
        self.capabilities = None;
        self.tracked.clear();
    }

    /// Maps a failed call's error, dropping the connection when it's gone.
    fn check<T>(&mut self, result: zbus::Result<T>) -> Result<T> {
        result.map_err(|error| {
            // A call that timed out only means the daemon is slow.
            let is_disconnected = matches!(
                &error,
                zbus::Error::InputOutput(error) if error.kind() != io::ErrorKind::TimedOut
            );
            if is_disconnected {
                self.disconnect();
            }
            map_error(error)
        })
    }

    /// The app's desktop entry, looked up the first time it's needed.
    fn get_desktop_entry(&self) -> Option<&DesktopEntry> {
        let identity = self.identity.as_ref()?;
        self.desktop_entry
            .get_or_init(|| {
                let entry = desktop_entry::find(&identity.id);
                if entry.is_none() {
                    log_warn!(
                        "found no desktop entry for {}, so notifications go without its icon and badge",
                        identity.id
                    );
                }
                entry
            })
            .as_ref()
    }

    /// Asks the daemon what it supports, remembering only an answer.
    fn query_capabilities(&mut self) -> Result<Capabilities> {
        let connection = self.get_or_open_connection()?;
        let asked_at = Instant::now();
        let names: Vec<String> = self.check(
            connection
                .call_method(
                    Some(DESTINATION),
                    PATH,
                    Some(INTERFACE),
                    "GetCapabilities",
                    &(),
                )
                .and_then(|reply| reply.body().deserialize()),
        )?;
        let has = |capability: &str| names.iter().any(|name| name == capability);
        let capabilities = Capabilities {
            actions: has("actions"),
            body_markup: has("body-markup"),
            inline_reply: has("inline-reply"),
        };
        self.capabilities = Some(capabilities);
        self.capabilities_asked_at = Some(asked_at);
        Ok(capabilities)
    }

    /// Shows `options`, replacing the notification with its id while that one's still open.
    /// A `replace_only` update shows nothing when there's no open one to replace.
    fn notify(
        &mut self,
        options: &NotificationOptions,
        replace_only: bool,
        post: Post,
    ) -> Result<()> {
        self.may_have_shown = false;
        // An image the app's own show can't use is the app's to hear about, even when nothing
        // would show.
        let image = match options.image.as_deref().map(get_image_path).transpose() {
            Err(error) if post == Post::Show => return Err(error),
            image => image,
        };
        if EXITING.load(SeqCst) {
            return Err(Error::Platform("the app is exiting".to_owned()));
        }
        let replaces_id = self.tracked.server_ids.get(&options.id).copied();
        if replace_only && replaces_id.is_none() {
            return Ok(());
        }
        let connection = self.get_or_open_connection()?;
        // A group chat's name over "Sender: text", else the title over the subtitle and body.
        let [title, subtitle, body] = [
            options.display_title(),
            options.display_subtitle(),
            options.display_body(),
        ]
        .map(|text| text.filter(|text| !text.trim().is_empty()));
        let (summary, body) = match (title, subtitle, body) {
            (Some(sender), Some(group_name), Some(text)) if options.newest_message().is_some() => {
                (group_name.to_owned(), format!("{sender}: {text}"))
            }
            (Some(title), subtitle, body) => {
                let lines: Vec<&str> = subtitle.into_iter().chain(body).collect();
                (title.to_owned(), lines.join("\n"))
            }
            (None, subtitle, body) => (
                body.unwrap_or_default().to_owned(),
                subtitle.unwrap_or_default().to_owned(),
            ),
        };
        let escaped = escape_xml(&body);
        // Only text the escaping changes depends on the daemon's current answer, which a config
        // reload can change, so it's asked again unless it just answered.
        let is_recent = self
            .capabilities_asked_at
            .is_some_and(|asked_at| asked_at.elapsed() < CAPABILITIES_MAX_AGE);
        let capabilities = match self.capabilities {
            Some(capabilities) if escaped == body || is_recent => capabilities,
            _ => self.query_capabilities().unwrap_or(Capabilities::UNKNOWN),
        };
        let body = if capabilities.body_markup {
            escaped
        } else {
            body
        };

        let mut actions = Vec::new();
        let mut inline_reply = None;
        if capabilities.actions {
            // Without the default action, a click on the notification never reaches the app.
            actions.extend([DEFAULT_ACTION.to_owned(), String::new()]);
            for action in &options.actions {
                let key = match action.kind {
                    ActionKind::Reply if capabilities.inline_reply && inline_reply.is_none() => {
                        inline_reply = Some(action);
                        INLINE_REPLY_ACTION.to_owned()
                    }
                    ActionKind::Reply => format!("{REPLY_BUTTON_PREFIX}{}", action.id),
                    ActionKind::Button => format!("{BUTTON_PREFIX}{}", action.id),
                };
                actions.extend([key, action.title.clone()]);
            }
        }

        // What the crate sends on the app's behalf goes as if it had no image it can't use.
        let image = image.unwrap_or_else(|error| {
            log_warn!(
                "couldn't use the image of notification {}, so leaving it out: {error}",
                options.id
            );
            None
        });
        // The notification's own image, else the conversation's or the sender's avatar, if one
        // can be read.
        let image = image.or_else(|| {
            options
                .conversation
                .iter()
                .filter_map(|conversation| conversation.icon.as_ref())
                .chain(
                    options
                        .newest_message()
                        .and_then(|message| message.sender.icon.as_ref()),
                )
                .find_map(|avatar| get_image_path(avatar).ok())
        });
        let desktop_entry = self.get_desktop_entry().cloned();
        let mut hints = HashMap::new();
        // Critical (2) never expires, per the spec, so High stays at 1.
        let urgency = match options.urgency.unwrap_or_default() {
            Urgency::Low => 0u8,
            Urgency::Normal | Urgency::High => 1,
            Urgency::Critical => 2,
        };
        hints.insert("urgency", Value::from(urgency));
        if let Some(entry) = &desktop_entry {
            hints.insert("desktop-entry", Value::from(entry.id.as_str()));
        }
        if options.conversation.is_some() {
            hints.insert("category", Value::from("im.received"));
        }
        if let Some(image) = &image {
            hints.insert("image-path", Value::from(image.as_str()));
        }
        let quiet = replaces_id.is_some() && options.alerts_once();
        // GNOME ignores `suppress-sound`, so a quiet one gets no sound name either.
        if quiet || options.sound == Some(Sound::Silent) {
            hints.insert("suppress-sound", Value::from(true));
        } else {
            // GNOME plays nothing without a name, so a conversation gets the spec's own example.
            let sound_name = match &options.sound {
                Some(Sound::Named(name)) => Some(name.as_str()),
                _ => (options.conversation.is_some() && options.urgency != Some(Urgency::Low))
                    .then_some("message-new-instant"),
            };
            if let Some(sound_name) = sound_name {
                hints.insert("sound-name", Value::from(sound_name));
            }
        }
        if let Some(placeholder) = inline_reply.and_then(|action| action.placeholder.as_deref()) {
            hints.insert("x-kde-reply-placeholder-text", Value::from(placeholder));
        }
        // `validate` keeps `total` above zero. Indeterminate progress has no hint.
        if let Some(Progress::Determinate { current, total }) = options.progress {
            let percent = (u64::from(current) * 100 / u64::from(total)).min(100);
            hints.insert("value", Value::from(percent as i32));
        }
        if options.persistent {
            hints.insert("resident", Value::from(true));
        }

        let app_name = match &self.identity {
            Some(identity) => identity.display_name.clone(),
            None => desktop_entry::get_executable_name().unwrap_or_default(),
        };
        // Daemons show one icon, and the notification's own image comes first.
        let app_icon = match (&image, &desktop_entry) {
            (None, Some(entry)) => entry.icon.as_deref().unwrap_or_default(),
            _ => "",
        };
        // 0 means never to the daemon, so a tiny timeout rounds up to 1 ms.
        let expire_timeout = match options.timeout {
            _ if options.persistent => 0,
            Some(timeout) => i32::try_from(timeout.as_millis())
                .unwrap_or(i32::MAX)
                .max(1),
            None => -1,
        };
        let arguments = (
            app_name,
            replaces_id.unwrap_or(0),
            app_icon,
            summary,
            body,
            actions,
            hints,
            expire_timeout,
        );
        let reply = connection.call_method(
            Some(DESTINATION),
            PATH,
            Some(INTERFACE),
            "Notify",
            &arguments,
        );
        // Only an error reply means the daemon didn't take it: a call that timed out, lost its
        // connection or got a reply that doesn't decode may still have shown.
        self.may_have_shown = !matches!(
            reply,
            Err(zbus::Error::MethodError(..) | zbus::Error::FDO(_))
        );
        // KDE Plasma turns down the same text again within a second, and it draws no `value` bar,
        // so a progress update it turned down loses nothing.
        let is_excess = matches!(
            &reply,
            Err(zbus::Error::MethodError(name, ..))
                if name.as_str() == EXCESS_NOTIFICATION_GENERATION
        );
        if is_excess && post == Post::Progress {
            return Ok(());
        }
        let reply = self.check(reply)?;
        let server_id: u32 = self.check(reply.body().deserialize())?;
        // Daemons answer 0 for a notification they dropped, which can't be replaced or closed.
        if server_id == 0 {
            // Once, as dunst does this for every notification one of the user's rules hides.
            if !DROPPED_ANY.swap(true, SeqCst) {
                log_warn!(
                    "the notification daemon dropped notification {} (only the first is logged)",
                    options.id
                );
            }
            // A new one never showed, so like a closed one it has no bar left to move. One it was
            // to replace still shows.
            if replaces_id.is_none() && options.progress.is_some() {
                show::remove_closed_progress(&options.id, options.progress_generation);
            }
            return Ok(());
        }
        let shown_at = reply.recv_position();
        if let Some(replaced_id) = replaces_id {
            if let Some(replaced) = self
                .tracked
                .shown
                .get_mut(&replaced_id)
                .and_then(|versions| versions.last_mut())
            {
                replaced.replaced_at = Some(shown_at);
                replaced.options = None;
                if let Some(listener) = &self.listener {
                    let mut listener = lock(listener);
                    listener.replaced_at = shown_at;
                    if let Some(waker) = listener.waker.take() {
                        waker.wake();
                    }
                }
            }
            // A new id means the one it was to replace had closed, and an update shouldn't bring
            // it back.
            if replace_only && server_id != replaced_id {
                self.tracked.server_ids.remove(&options.id);
                show::remove_closed_progress(&options.id, options.progress_generation);
                return self.close_server_id(server_id);
            }
        }
        let versions = self.tracked.shown.entry(server_id).or_default();
        // Unless this replaced it, a known id coming back means a restarted daemon reused it.
        if replaces_id != Some(server_id) {
            if let Some(earlier) = versions.last() {
                if self.tracked.server_ids.get(&earlier.id) == Some(&server_id) {
                    self.tracked.server_ids.remove(&earlier.id);
                }
                if earlier.replaced_at.is_none() {
                    show::remove_closed_progress(&earlier.id, earlier.progress_generation);
                }
            }
            versions.clear();
        }
        self.tracked
            .server_ids
            .insert(options.id.clone(), server_id);
        versions.push(Shown {
            id: options.id.clone(),
            metadata: options.metadata.clone(),
            inline_reply_action_id: inline_reply.map(|action| action.id.clone()),
            is_resident: options.persistent,
            reports_dismissal: options.reports_dismissal,
            replace_only,
            progress_generation: options.progress_generation,
            was_acted_on: false,
            action_answered_at: None,
            activation_token: None,
            shown_at,
            owner: reply
                .header()
                .sender()
                .map(|sender| sender.to_owned().into()),
            has_new_id: replaces_id != Some(server_id),
            replaced_at: None,
            options: (replaces_id == Some(server_id)).then(|| Box::new(options.clone())),
        });
        Ok(())
    }

    /// Closes the notification with our `id`, forgetting it first so a late signal finds nothing.
    fn close(&mut self, id: &str) -> Result<()> {
        let server_id = self.tracked.server_ids.get(id).copied();
        self.tracked.retain(|shown| shown.id != id);
        server_id.map_or(Ok(()), |server_id| self.close_server_id(server_id))
    }

    fn close_server_id(&mut self, server_id: u32) -> Result<()> {
        // A new connection couldn't close what an earlier one showed.
        let Some(connection) = self.connection.clone() else {
            return Ok(());
        };
        match connection.call_method(
            Some(DESTINATION),
            PATH,
            Some(INTERFACE),
            "CloseNotification",
            &server_id,
        ) {
            // The spec has a daemon answer an error it doesn't name for a notification that's
            // already gone, and GNOME answers `InvalidArgs` for an id the caller no longer owns,
            // so any error answer means it's gone.
            Err(zbus::Error::MethodError(..)) => Ok(()),
            result => self.check(result).map(drop),
        }
    }

    /// Sends the launcher entry's count, which docks match by the entry, not the object path.
    fn send_badge(&mut self) -> Result<()> {
        let (Some(count), Some(connection)) = (self.badge, self.connection.clone()) else {
            return Ok(());
        };
        let Some(entry) = self.get_desktop_entry() else {
            return Ok(());
        };
        let path = format!(
            "{LAUNCHER_ENTRY_PATH}/{:016x}",
            hash_fnv1a(entry.id.bytes())
        );
        let uri = format!("application://{}.desktop", entry.id);
        let properties = HashMap::from([
            ("count", Value::from(i64::from(count))),
            ("count-visible", Value::from(count > 0)),
        ]);
        let sent = connection.emit_signal(
            None::<BusName<'_>>,
            path.as_str(),
            LAUNCHER_ENTRY_INTERFACE,
            "Update",
            &(uri, properties),
        );
        self.check(sent)
    }

    fn handle_signal(&mut self, signal: &Message) {
        let header = signal.header();
        let Some(member) = header.member() else {
            return;
        };
        let sender = header.sender();
        let position = signal.recv_position();
        // Signals come in order, so none about a version replaced before this one can still come.
        self.tracked.remove_replaced_up_to(position);
        let body = signal.body();
        match member.as_str() {
            "ActionInvoked" => {
                let Ok((server_id, key)) = body.deserialize::<(u32, String)>() else {
                    return;
                };
                // A reply shown as a button can't carry text, so the app opens the conversation.
                let kind = if key == DEFAULT_ACTION
                    || key == INLINE_REPLY_ACTION
                    || key.starts_with(REPLY_BUTTON_PREFIX)
                {
                    InteractionKind::Activated
                } else if let Some(id) = key.strip_prefix(BUTTON_PREFIX) {
                    InteractionKind::Action { id: id.to_owned() }
                } else {
                    return;
                };
                self.act(server_id, position, sender, kind);
            }
            "NotificationReplied" => {
                let Ok((server_id, text)) = body.deserialize::<(u32, String)>() else {
                    return;
                };
                let action_id = self
                    .tracked
                    .find_version(server_id, position, sender)
                    .and_then(|shown| shown.inline_reply_action_id.clone());
                if let Some(action_id) = action_id {
                    self.act(
                        server_id,
                        position,
                        sender,
                        InteractionKind::Reply { action_id, text },
                    );
                }
            }
            // Daemons send it right before the click's action, which takes it.
            "ActivationToken" => {
                let Ok((server_id, token)) = body.deserialize::<(u32, String)>() else {
                    return;
                };
                if let Some(shown) = self.tracked.find_version(server_id, position, sender) {
                    shown.activation_token = Some(token);
                }
            }
            "NotificationClosed" => {
                let Ok((server_id, reason)) = body.deserialize::<(u32, u32)>() else {
                    return;
                };
                let Some(closed) = self.tracked.find_version(server_id, position, sender) else {
                    return;
                };
                // Some daemons close a notification after an action, which isn't a dismissal.
                // They send that close before answering the call `act` makes.
                let is_for_action = closed.was_acted_on
                    && closed.action_answered_at.map_or(true, |at| position < at);
                // A daemon that closes one before even answering its `Notify` goes by its own
                // rules, whatever reason it gives.
                let is_before_answer = position < closed.shown_at;
                let is_dismissal =
                    reason == DISMISSED_BY_USER && !is_for_action && !is_before_answer;
                let dismissed = (is_dismissal && closed.reports_dismissal)
                    .then(|| (closed.id.clone(), closed.metadata.clone()));
                show::remove_closed_progress(&closed.id, closed.progress_generation);
                let closed_at = closed.shown_at;
                let mut newer = self.tracked.remove_server_id(server_id).unwrap_or_default();
                newer.retain(|shown| shown.shown_at > closed_at);
                // An update replaced it after it closed, so the daemon re-created it.
                // Only a show that isn't an update stays, sent fresh since KDE may have dropped it.
                let should_show = newer.iter().any(|shown| !shown.replace_only);
                if newer
                    .last()
                    .is_some_and(|newest| newest.replaced_at.is_some())
                {
                    // The newer ones were replaced in turn, so they wait for their own signals.
                    self.tracked.shown.insert(server_id, newer);
                } else if let Some(mut newest) = newer.pop() {
                    // Closed before it's sent again, since newer KDE Plasma then takes the same
                    // text at once. Plasma 6.8 and earlier still turn that down within a second.
                    if let Err(error) = self.close_server_id(server_id) {
                        log_error!("couldn't close notification {server_id}: {error}");
                    }
                    if let Some(options) = newest.options.take().filter(|_| should_show) {
                        if let Err(error) = self.notify(&options, false, Post::Notice) {
                            log_error!("couldn't show notification {} again: {error}", options.id);
                        }
                    }
                    // Unless it's showing again, its progress can't be updated any more.
                    if !self.tracked.server_ids.contains_key(&newest.id) {
                        show::remove_closed_progress(&newest.id, newest.progress_generation);
                    }
                }
                // A dismissal of an older version isn't news while a newer one still shows.
                if let Some((notification_id, metadata)) = dismissed {
                    if !self.tracked.server_ids.contains_key(&notification_id) {
                        deliver(Interaction {
                            notification_id,
                            kind: InteractionKind::Dismissed,
                            metadata,
                            activation_token: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// Delivers what the user did with a notification, then closes a non-resident one as the spec
    /// has daemons do, since dunst and mako can leave it showing. A replaced version waits for its
    /// own close.
    fn act(
        &mut self,
        server_id: u32,
        position: Sequence,
        sender: Option<&UniqueName<'_>>,
        kind: InteractionKind,
    ) {
        let Some(shown) = self.tracked.find_version(server_id, position, sender) else {
            return;
        };
        shown.was_acted_on = true;
        let interaction = Interaction {
            notification_id: shown.id.clone(),
            kind,
            metadata: shown.metadata.clone(),
            activation_token: shown.activation_token.take(),
        };
        let is_showing = shown.replaced_at.is_none();
        let is_resident = shown.is_resident;
        let reports_later_dismissal = is_showing && is_resident && shown.reports_dismissal;
        let should_close = is_showing && !is_resident;
        if should_close {
            let progress_generation = shown.progress_generation;
            self.tracked.remove_server_id(server_id);
            show::remove_closed_progress(&interaction.notification_id, progress_generation);
        }
        deliver(interaction);
        if should_close {
            // Sent without waiting, so a hung daemon can't hold up the OS thread for each click.
            // It still goes out before anything the handler queues.
            if let Some(connection) = self.connection.clone() {
                let sent = send_close(&connection, server_id);
                if let Err(error) = self.check(sent) {
                    log_error!("couldn't close notification {server_id}: {error}");
                }
            }
            return;
        }
        // A resident one can stay, and daemons that close it for this action send that close
        // before answering this call, so a close after the answer is the user's own.
        let connection = match &self.connection {
            Some(connection) if reports_later_dismissal => connection.clone(),
            _ => return,
        };
        let reply = connection.call_method(
            Some(DESTINATION),
            PATH,
            Some(INTERFACE),
            "GetServerInformation",
            &(),
        );
        let answered_at = match self.check(reply) {
            Ok(reply) => Some(reply.recv_position()),
            Err(error) => {
                log_warn!("couldn't reach the notification daemon after an action: {error}");
                None
            }
        };
        if let Some(shown) = self.tracked.find_version(server_id, position, sender) {
            shown.action_answered_at = answered_at;
        }
    }
}

impl Tracked {
    /// Finds the version showing under `server_id` when `sender` sent a signal at `position`.
    fn find_version(
        &mut self,
        server_id: u32,
        position: Sequence,
        sender: Option<&UniqueName<'_>>,
    ) -> Option<&mut Shown> {
        let versions = self.shown.get_mut(&server_id)?;
        let index = match versions.iter().rposition(|shown| shown.shown_at < position) {
            Some(index) => index,
            // A daemon never reuses an id, so what it sent about a new one before answering with
            // it is about that notification.
            None if versions.first().is_some_and(|first| first.has_new_id) => 0,
            None => return None,
        };
        // A restarted daemon may hand out the same ids again, so only the one that answered sends
        // signals about this version.
        Some(&mut versions[index]).filter(|shown| {
            shown.owner.as_deref() == sender
                && shown
                    .replaced_at
                    .map_or(true, |replaced_at| position < replaced_at)
        })
    }

    /// Drops the versions replaced at or before `position`, once no signal about them can come.
    fn remove_replaced_up_to(&mut self, position: Sequence) {
        self.retain(|shown| {
            shown
                .replaced_at
                .map_or(true, |replaced_at| replaced_at > position)
        });
    }

    /// Forgets the versions shown under `server_id`, and our id's tie to it if it's showing there.
    fn remove_server_id(&mut self, server_id: u32) -> Option<Vec<Shown>> {
        let versions = self.shown.remove(&server_id)?;
        if let Some(newest) = versions.last() {
            if self.server_ids.get(&newest.id) == Some(&server_id) {
                self.server_ids.remove(&newest.id);
            }
        }
        Some(versions)
    }

    /// Keeps the versions `keep` accepts, and our ids only while their newest version is kept.
    fn retain(&mut self, keep: impl Fn(&Shown) -> bool) {
        self.shown.retain(|_, versions| {
            versions.retain(|shown| {
                let is_kept = keep(shown);
                // A showing one we stop tracking can't be updated any more.
                if !is_kept && shown.replaced_at.is_none() {
                    show::remove_closed_progress(&shown.id, shown.progress_generation);
                }
                is_kept
            });
            // With no older version left, it can't turn out to have replaced a closed one.
            if let [newest] = versions.as_mut_slice() {
                newest.options = None;
            }
            !versions.is_empty()
        });
        let shown = &self.shown;
        self.server_ids
            .retain(|_, server_id| shown.contains_key(server_id));
    }

    fn clear(&mut self) {
        self.retain(|_| false);
    }
}

/// Listens for the daemon's signals and its name changing owner, on the connection that sends
/// `Notify`, since most daemons send their signals only to that one.
fn listen(connection: &Connection, generation: u64) -> Result<Arc<Mutex<Listener>>> {
    // zbus runs this, since with tokio even dropping one of these streams needs its runtime.
    zbus::block_on(async {
        let mut signals = Proxy::new(connection.inner(), DESTINATION, PATH, INTERFACE)
            .await
            .map_err(map_error)?
            .receive_all_signals()
            .await
            .map_err(map_error)?;
        let mut owner_changes = DBusProxy::new(connection.inner())
            .await
            .map_err(map_error)?
            .receive_name_owner_changed_with_args(&[(0, DESTINATION)])
            .await
            .map_err(map_error)?;
        let listener = Arc::new(Mutex::new(Listener::default()));
        let shared = listener.clone();
        // Hands each item to the OS thread without ever blocking, since zbus stops reading replies
        // while a stream's queue is full. The streams only end with the connection.
        let hand_on_signals = move || {
            let mut reported_up_to = Sequence::default();
            // zbus runs this too, since with tokio it may only read the socket while some thread
            // is inside its `block_on`. The streams get dropped in there as well.
            zbus::block_on(poll_fn(move |cx| loop {
                // Read first, so an empty stream means every signal before it was handed on.
                let up_to = {
                    let mut listener = lock(&shared);
                    listener.waker = Some(cx.waker().clone());
                    listener.replaced_at
                };
                match Pin::new(&mut signals).poll_next(cx) {
                    Poll::Ready(Some(signal)) => {
                        submit_if_current(generation, move |state| state.handle_signal(&signal));
                        continue;
                    }
                    Poll::Ready(None) => return Poll::Ready(()),
                    Poll::Pending if up_to > reported_up_to => {
                        reported_up_to = up_to;
                        submit_if_current(generation, move |state| {
                            state.tracked.remove_replaced_up_to(up_to);
                        });
                    }
                    Poll::Pending => {}
                }
                match Pin::new(&mut owner_changes).poll_next(cx) {
                    // A daemon that just took the name knows nothing yet; one that left took our
                    // notifications.
                    Poll::Ready(Some(change))
                        if change.args().is_ok_and(|args| args.old_owner().is_none()) => {}
                    Poll::Ready(Some(change)) => {
                        let position = change.message().recv_position();
                        submit_if_current(generation, move |state| {
                            state.capabilities = None;
                            state.tracked.retain(|shown| shown.shown_at > position);
                        });
                    }
                    Poll::Ready(None) => return Poll::Ready(()),
                    Poll::Pending => return Poll::Pending,
                }
            }));
            submit_if_current(generation, State::disconnect);
        };
        thread::Builder::new()
            .name("robius-notifications-signals".to_owned())
            .spawn(hand_on_signals)
            .map_err(Error::Io)?;
        Ok(listener)
    })
}

/// Queues `f` to run with the OS thread's state, unless a later connection came along by then.
fn submit_if_current(generation: u64, f: impl FnOnce(&mut State) + Send + 'static) {
    dispatch::submit(move || {
        with_state(|state| {
            if generation == state.generation {
                f(state);
            }
        });
    });
}

fn deliver(interaction: Interaction) {
    interaction::deliver(interaction, Completion::new(CompletionInner::default()));
}

/// Sends `CloseNotification` without waiting for an answer, so a hung daemon can't hold up the
/// caller. It starts no daemon either, since one that isn't running shows nothing of ours.
fn send_close(connection: &Connection, server_id: u32) -> zbus::Result<()> {
    let call = Message::method_call(PATH, "CloseNotification")?
        .destination(DESTINATION)?
        .interface(INTERFACE)?
        .with_flags(Flags::NoReplyExpected)?
        .with_flags(Flags::NoAutoStart)?
        .build(&server_id)?;
    connection.send(&call)
}

/// `image` as the `image-path` hint takes it, or an error if it can't be read or sent.
/// `schedule::check_image` checks the same, so the two must stay alike.
fn get_image_path(image: &Path) -> Result<String> {
    check_readable_file(image)?;
    let path = fs::canonicalize(image)?.into_os_string();
    // D-Bus strings are UTF-8, so a path that isn't can't be sent.
    path.into_string().map_err(|_| Error::InvalidNotification)
}

/// Maps a zbus error, with `NoService` for no daemon on the bus and none it could start.
fn map_error(error: zbus::Error) -> Error {
    let name = match &error {
        zbus::Error::MethodError(name, ..) => Some(ErrorName::from(name)),
        zbus::Error::FDO(error) => Some(DBusError::name(&**error)),
        _ => None,
    };
    // A call to a daemon that won't start gets the bus's or systemd's activation error.
    let is_no_service = name.is_some_and(|name| {
        matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ) || name.starts_with("org.freedesktop.DBus.Error.Spawn.")
            || name.starts_with("org.freedesktop.systemd1.")
    });
    if is_no_service {
        Error::NoService
    } else {
        Error::Platform(format!("a D-Bus call failed: {error}"))
    }
}
