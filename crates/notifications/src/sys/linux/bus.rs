//! The OS thread's connection to the notification daemon, and what it knows about the
//! notifications it showed there.

use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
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
    names::{BusName, ErrorName, OwnedUniqueName, UniqueName, WellKnownName},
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
    lifetime, lock,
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
/// The bus's answers for a call to a name nobody has, with and without auto-start. A daemon's
/// unique name gets them once that daemon has left the bus.
const SERVICE_UNKNOWN: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
const NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";

const LAUNCHER_ENTRY_PATH: &str = "/com/canonical/unity/launcherentry";
const LAUNCHER_ENTRY_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Set at exit: nothing shown after that could be clicked.
static EXITING: AtomicBool = AtomicBool::new(false);
/// Set once the daemon dropped a notification, which is logged only the first time.
static DROPPED_ANY: AtomicBool = AtomicBool::new(false);
/// The connection and its open notifications, for `run_exit_steps` to close.
static OPEN_AT_EXIT: Mutex<Option<(Connection, Vec<OpenNotification>)>> = Mutex::new(None);
/// Set while the connection has notifications open, whose interactions only this process gets,
/// and which GNOME removes once this process leaves the bus.
static HAS_OPEN: AtomicBool = AtomicBool::new(false);

/// One of our open notifications as a daemon knows it: the daemon that gave its server id, the
/// only one that id means anything to, and the id.
type OpenNotification = (Option<OwnedUniqueName>, u32);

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
    /// Whether one that timed out can stay hidden when it's replaced. KDE Plasma 6.4 and later keep
    /// one with buttons in the history, without closing it.
    can_hide_replaced: bool,
}

impl Capabilities {
    /// Until the daemon answers, buttons and a reply field are harmless to send,
    /// and escaping is right for nearly every daemon, since they parse markup.
    const UNKNOWN: Self = Self {
        actions: true,
        body_markup: true,
        inline_reply: true,
        can_hide_replaced: false,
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
    /// The daemon that answered it, the only one whose signals are about this version. Its server
    /// id means nothing to any other, so closes and replaces go only to this one.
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
    /// Whether the listener has heard the name change owner.
    name_owner_changed: bool,
    /// The daemons that gave up the name whose notifications the OS thread hasn't forgotten yet,
    /// unless the listener heard them take it back. Unique names are never reused, so a new daemon
    /// is never one of them.
    former_owners: HashSet<OwnedUniqueName>,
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
        let open = state.tracked.get_open();
        state.tracked.clear();
        // Sent without waiting, so a hung daemon can't hold up the OS thread for each one.
        for (owner, server_id) in open {
            // Gone once a close found it broken, and a new one couldn't close what it showed.
            let Some(connection) = &state.connection else {
                break;
            };
            let sent = send_close(connection, owner.as_deref(), server_id);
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
    let Some((connection, open)) = lock(&OPEN_AT_EXIT).take() else {
        return;
    };
    let (closed, all_closed) = mpsc::channel();
    let closing = thread::Builder::new()
        .name("robius-notifications-exit".to_owned())
        .spawn(move || {
            for (owner, server_id) in open {
                if let Err(error) = send_close(&connection, owner.as_deref(), server_id) {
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

/// Whether this process has notifications open: they keep it running, since they need it.
pub(crate) fn has_notifications_needing_process() -> bool {
    HAS_OPEN.load(SeqCst)
}

/// Runs `f` with the OS thread's state, then updates what `run_exit_steps` closes and whether
/// notifications keep the process running.
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let (result, has_open) = STATE.with_borrow_mut(|state| {
        let result = f(state);
        let open = match &state.connection {
            Some(connection) if !state.tracked.server_ids.is_empty() => {
                Some((connection.clone(), state.tracked.get_open()))
            }
            _ => None,
        };
        let has_open = open.is_some();
        *lock(&OPEN_AT_EXIT) = open;
        (result, has_open)
    });
    // The first one opening needs the process, and the last one closing may leave it with nothing
    // to do.
    let had_open = HAS_OPEN.swap(has_open, SeqCst);
    if has_open && !had_open {
        lifetime::note_needed();
    } else if had_open && !has_open {
        lifetime::queue_idle_check();
    }
    result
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

    /// Whether `owner`, the daemon that showed a tracked version, still has the name. It does
    /// unless it's one of the listener's former owners. A daemon that left stops being one once
    /// this thread forgets its notifications, after which nothing tracked is its own. The listener
    /// can hear that a daemon gave up the name before this thread does, but a daemon that just
    /// took the name can answer this thread before the listener hears of that. So can one that
    /// took it back, which is refused until the listener hears of that only if it took it back
    /// before this thread forgot its notifications.
    fn has_name(&self, owner: Option<&UniqueName<'_>>) -> bool {
        let Some(listener) = &self.listener else {
            return true;
        };
        let listener = lock(listener);
        match owner {
            Some(owner) => !listener.former_owners.contains(owner.as_str()),
            // Which daemon showed it isn't known, so only until the name changes owner.
            None => !listener.name_owner_changed,
        }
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
            can_hide_replaced: names.iter().any(|name| name.starts_with("x-kde-")),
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
        // Only the daemon that showed it can replace it, and not once it has given up the name,
        // which the listener can know before this thread does.
        let mut replaced = self
            .tracked
            .server_ids
            .get(&options.id)
            .map(|&server_id| (server_id, self.tracked.get_owner(server_id)))
            .filter(|(_, owner)| self.has_name(owner.as_deref()));
        if replace_only && replaced.is_none() {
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
        // One that should alert can't take the place of a hidden one, so it shows as a new one there,
        // and then closes the earlier one.
        let should_alert = !replace_only && !options.alerts_once();
        let outdated = if should_alert && capabilities.can_hide_replaced {
            replaced.take()
        } else {
            None
        };
        let replaces_id = replaced.as_ref().map(|&(server_id, _)| server_id);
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
        // Only the newest message shows, so its picture goes with it, and an older one's would go
        // with newer text. One that can't be used is left out, like an avatar.
        let message_image = options
            .newest_message()
            .and_then(|message| message.image.as_deref())
            .and_then(|image| {
                get_image_path(image)
                    .map_err(|error| {
                        log_warn!(
                            "couldn't use the image of a message of notification {}, so leaving \
                             it out: {error}",
                            options.id
                        )
                    })
                    .ok()
            });
        // The newest message's picture, else the notification's own image, else the
        // conversation's or the sender's avatar, if one can be read.
        let image = message_image.or(image).or_else(|| {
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
        let owner = replaced.as_ref().and_then(|(_, owner)| owner.as_deref());
        let reply = connection.call_method(
            Some(get_destination(owner)),
            PATH,
            Some(INTERFACE),
            "Notify",
            &arguments,
        );
        // The daemon that showed it has left the bus, taking it along, so this shows a new one,
        // unless it's only an update.
        if replaces_id.is_some() && reply.as_ref().is_err_and(is_gone) {
            self.tracked.server_ids.remove(&options.id);
            return self.notify(options, replace_only, post);
        }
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
        let outdated_id = outdated.as_ref().map(|&(server_id, _)| server_id);
        if let Some(replaced_id) = replaces_id.or(outdated_id) {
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
                return self.close_server_id(reply.header().sender(), server_id);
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
        // Only now, since KDE Plasma turns down the same text again within a second.
        if let Some((outdated_id, owner)) = outdated {
            if let Err(error) = self.close_server_id(owner.as_deref(), outdated_id) {
                log_error!("couldn't close notification {outdated_id}: {error}");
            }
        }
        Ok(())
    }

    /// Closes the notification with our `id`, forgetting it first so a late signal finds nothing.
    fn close(&mut self, id: &str) -> Result<()> {
        let server_id = self.tracked.server_ids.get(id).copied();
        let owner = server_id.and_then(|server_id| self.tracked.get_owner(server_id));
        self.tracked.retain(|shown| shown.id != id);
        server_id.map_or(Ok(()), |server_id| {
            self.close_server_id(owner.as_deref(), server_id)
        })
    }

    /// Closes `server_id` at `owner`, the daemon that gave it.
    fn close_server_id(&mut self, owner: Option<&UniqueName<'_>>, server_id: u32) -> Result<()> {
        // A new connection couldn't close what an earlier one showed.
        let Some(connection) = self.connection.clone() else {
            return Ok(());
        };
        match connection.call_method(
            Some(get_destination(owner)),
            PATH,
            Some(INTERFACE),
            "CloseNotification",
            &server_id,
        ) {
            // The spec has a daemon answer an error it doesn't name for a notification that's
            // already gone, and GNOME answers `InvalidArgs` for an id the caller no longer owns,
            // so any error answer means it's gone, like the bus's for a daemon that left.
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

    /// Forgets the notifications of `owner`, a daemon that gave up the name. Nothing tracked is
    /// its own after that, and anything it shows from then on, it shows while it has the name
    /// again, so it stops being a former owner.
    fn forget_departed(&mut self, owner: &UniqueName<'_>) {
        self.capabilities = None;
        self.tracked.forget_daemon(owner);
        if let Some(listener) = &self.listener {
            lock(listener).former_owners.remove(owner.as_str());
        }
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
                    if let Err(error) = self.close_server_id(newest.owner.as_deref(), server_id) {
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
                let sent = send_close(&connection, sender, server_id);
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
            Some(get_destination(sender)),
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

    /// The daemon that gave `server_id`, the only one that id means anything to.
    fn get_owner(&self, server_id: u32) -> Option<OwnedUniqueName> {
        self.shown.get(&server_id)?.last()?.owner.clone()
    }

    /// Our open notifications, each with the daemon that gave its server id.
    fn get_open(&self) -> Vec<OpenNotification> {
        self.server_ids
            .values()
            .map(|&server_id| (self.get_owner(server_id), server_id))
            .collect()
    }

    /// Forgets what `owner` showed, which went with it when it gave up the name, and anything
    /// whose daemon isn't known, which could be one of those. That frees their progress, as a
    /// close would, but reports no dismissal.
    fn forget_daemon(&mut self, owner: &UniqueName<'_>) {
        self.retain(|shown| shown.owner.as_deref().is_some_and(|other| other != owner));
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

impl Listener {
    /// Notes that the name went from `old_owner` to `new_owner`. A daemon that gave it up is a
    /// former owner until it takes it back or the OS thread forgets its notifications.
    fn handle_owner_change(
        &mut self,
        old_owner: Option<&UniqueName<'_>>,
        new_owner: Option<&UniqueName<'_>>,
    ) {
        self.name_owner_changed = true;
        if let Some(old_owner) = old_owner {
            self.former_owners.insert(old_owner.to_owned().into());
        }
        if let Some(new_owner) = new_owner {
            self.former_owners.remove(new_owner.as_str());
        }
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
            // Daemons that gave up the name, whose notifications go after their signals.
            let mut departed: Vec<OwnedUniqueName> = Vec::new();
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
                // zbus queues a message on every stream it's for before reading the next, so the
                // signals that came before these changes have all been handed on.
                for owner in departed.drain(..) {
                    submit_if_current(generation, move |state| state.forget_departed(&owner));
                }
                match Pin::new(&mut owner_changes).poll_next(cx) {
                    Poll::Ready(Some(change)) => {
                        let Ok(args) = change.args() else {
                            continue;
                        };
                        let to_owned =
                            |name: &UniqueName<'_>| OwnedUniqueName::from(name.to_owned());
                        // Known here first, so the OS thread stops replacing at the old daemon
                        // before it hears of this.
                        lock(&shared).handle_owner_change(
                            args.old_owner().as_ref(),
                            args.new_owner().as_ref(),
                        );
                        // A daemon that just took the name knows nothing yet; one that left took
                        // our notifications.
                        departed.extend(args.old_owner().as_ref().map(to_owned));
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

/// Sends `CloseNotification` to `owner`, the daemon that gave `server_id`, without waiting for an
/// answer, so a hung daemon can't hold up the caller. It starts no daemon either, since one that
/// isn't running shows nothing of ours.
fn send_close(
    connection: &Connection,
    owner: Option<&UniqueName<'_>>,
    server_id: u32,
) -> zbus::Result<()> {
    let call = Message::method_call(PATH, "CloseNotification")?
        .destination(get_destination(owner))?
        .interface(INTERFACE)?
        .with_flags(Flags::NoReplyExpected)?
        .with_flags(Flags::NoAutoStart)?
        .build(&server_id)?;
    connection.send(&call)
}

/// Where a call about a notification `owner` showed goes: to that daemon alone, since one that
/// took the name since may have given its id to another notification, even another app's. Unique
/// names are never reused, so once that daemon has left the bus, the call reaches no one. Without
/// an owner, as for a new notification, it goes to whoever has the name.
fn get_destination<'a>(owner: Option<&'a UniqueName<'_>>) -> BusName<'a> {
    match owner {
        Some(owner) => BusName::Unique(owner.as_ref()),
        None => BusName::WellKnown(WellKnownName::from_static_str_unchecked(DESTINATION)),
    }
}

/// Whether the bus answered that a call's destination isn't on it, as for a daemon that left.
fn is_gone(error: &zbus::Error) -> bool {
    matches!(
        error,
        zbus::Error::MethodError(name, ..)
            if matches!(name.as_str(), SERVICE_UNKNOWN | NAME_HAS_NO_OWNER)
    )
}

/// `image` as the `image-path` hint takes it, or an error if it can't be read or sent.
/// `check_image_file` checks the same, so the two must stay alike.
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
        matches!(name.as_str(), SERVICE_UNKNOWN | NAME_HAS_NO_OWNER)
            || name.starts_with("org.freedesktop.DBus.Error.Spawn.")
            || name.starts_with("org.freedesktop.systemd1.")
    });
    if is_no_service {
        Error::NoService
    } else {
        Error::Platform(format!("a D-Bus call failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str) -> OwnedUniqueName {
        OwnedUniqueName::try_from(name).unwrap()
    }

    /// A version of our `id` that's showing, which daemon `owner` answered.
    fn showing(id: &str, owner: &str) -> Shown {
        Shown {
            id: id.to_owned(),
            metadata: Vec::new(),
            inline_reply_action_id: None,
            is_resident: false,
            reports_dismissal: true,
            replace_only: false,
            progress_generation: 0,
            was_acted_on: false,
            action_answered_at: None,
            activation_token: None,
            shown_at: Sequence::default(),
            owner: Some(name(owner)),
            has_new_id: true,
            replaced_at: None,
            options: None,
        }
    }

    /// `a` and `b` from a daemon that then left, and `c` from the one that took the name.
    fn track_across_a_restart() -> Tracked {
        let mut tracked = Tracked::default();
        for (id, server_id, owner) in [("a", 1, ":1.5"), ("b", 2, ":1.5"), ("c", 3, ":1.9")] {
            tracked.server_ids.insert(id.to_owned(), server_id);
            tracked.shown.insert(server_id, vec![showing(id, owner)]);
        }
        tracked
    }

    #[test]
    fn a_daemon_that_left_takes_only_its_own_notifications() {
        let mut tracked = track_across_a_restart();
        // One no daemon is known for could be the old one's, so it goes too.
        let mut unknown = showing("d", ":1.9");
        unknown.owner = None;
        tracked.server_ids.insert("d".to_owned(), 4);
        tracked.shown.insert(4, vec![unknown]);
        tracked.forget_daemon(&name(":1.5"));
        // Gone from the active ids and the closes at exit, and a later show of `a` has no server
        // id to replace.
        assert_eq!(tracked.get_open(), [(Some(name(":1.9")), 3)]);
        assert!(!tracked.server_ids.contains_key("a"));
        assert_eq!(tracked.shown.keys().collect::<Vec<_>>(), [&3]);
    }

    #[test]
    fn each_close_at_exit_goes_to_the_daemon_that_gave_its_id() {
        let mut open = track_across_a_restart().get_open();
        open.sort_unstable_by_key(|&(_, server_id)| server_id);
        let expected = [
            (Some(name(":1.5")), 1),
            (Some(name(":1.5")), 2),
            (Some(name(":1.9")), 3),
        ];
        assert_eq!(open, expected);
    }

    #[test]
    fn calls_about_a_notification_go_only_to_its_daemon() {
        let owner = name(":1.5");
        assert_eq!(
            get_destination(Some(&*owner)),
            BusName::try_from(":1.5").unwrap()
        );
        // A new notification goes to whoever has the name, which may start a daemon for it.
        assert_eq!(get_destination(None), DESTINATION);
    }

    #[test]
    fn only_the_bus_missing_the_destination_means_the_daemon_left() {
        let call = Message::method_call(PATH, "Notify")
            .unwrap()
            .build(&())
            .unwrap();
        let answer = |name: &str| {
            let error = Message::error(&call.header(), name).unwrap();
            zbus::Error::from(error.build(&("why",)).unwrap())
        };
        assert!(is_gone(&answer(SERVICE_UNKNOWN)));
        assert!(is_gone(&answer(NAME_HAS_NO_OWNER)));
        // The daemon's own answers mean it's still there.
        assert!(!is_gone(&answer(EXCESS_NOTIFICATION_GENERATION)));
        assert!(!is_gone(&answer("org.freedesktop.DBus.Error.InvalidArgs")));
        let timed_out = io::Error::from(io::ErrorKind::TimedOut);
        assert!(!is_gone(&zbus::Error::InputOutput(Arc::new(timed_out))));
    }

    /// A state whose listener hasn't heard the name change owner.
    fn listening() -> (State, Arc<Mutex<Listener>>) {
        let listener = Arc::new(Mutex::new(Listener::default()));
        let state = State {
            listener: Some(listener.clone()),
            ..State::default()
        };
        (state, listener)
    }

    #[test]
    fn only_the_daemon_that_has_the_name_may_replace() {
        let (state, listener) = listening();
        let (old, new) = (name(":1.5"), name(":1.9"));
        // Until the name changes owner, the daemon that answered still has it.
        assert!(state.has_name(Some(&*old)));
        assert!(state.has_name(None));
        lock(&listener).handle_owner_change(Some(&*old), None);
        assert!(!state.has_name(Some(&*old)));
        lock(&listener).handle_owner_change(None, Some(&*new));
        assert!(!state.has_name(Some(&*old)));
        assert!(state.has_name(Some(&*new)));
        // A version with no known owner can't be told apart from the old daemon's.
        assert!(!state.has_name(None));
    }

    #[test]
    fn the_daemon_that_just_answered_may_replace_before_the_listener_hears_of_it() {
        let (state, listener) = listening();
        let (old, new) = (name(":1.5"), name(":1.9"));
        lock(&listener).handle_owner_change(Some(&*old), None);
        // A show started a new daemon, which answered before the listener heard it take the name.
        assert!(state.has_name(Some(&*new)));
        lock(&listener).handle_owner_change(None, Some(&*new));
        assert!(state.has_name(Some(&*new)));
    }

    #[test]
    fn a_daemon_that_takes_the_name_back_may_replace_again() {
        let (state, listener) = listening();
        let (first, second) = (name(":1.5"), name(":1.9"));
        // The first daemon stays on the bus while the second has the name, then gets it back.
        lock(&listener).handle_owner_change(Some(&*first), Some(&*second));
        assert!(!state.has_name(Some(&*first)));
        lock(&listener).handle_owner_change(Some(&*second), Some(&*first));
        assert!(state.has_name(Some(&*first)));
        assert!(!state.has_name(Some(&*second)));
    }

    #[test]
    fn a_daemon_whose_notifications_are_forgotten_may_replace_again() {
        let (mut state, listener) = listening();
        let (first, second) = (name(":1.5"), name(":1.9"));
        lock(&listener).handle_owner_change(Some(&*first), Some(&*second));
        state.forget_departed(&first);
        // The first daemon took the name back and answered before the listener heard of that.
        assert!(state.has_name(Some(&*first)));
        // Departures the OS thread has handled aren't kept for the rest of the connection.
        assert!(lock(&listener).former_owners.is_empty());
    }
}
