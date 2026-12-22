use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    check_image_file,
    conversation::{Conversation, Message},
    normalize_xml_attribute, sys, Error, Result,
};

/// The most metadata (every key and value, in UTF-8 bytes) a notification can carry on every platform.
pub const MAX_PORTABLE_METADATA_LEN: usize = 512;

/// The most metadata pairs a notification can carry on every platform.
const MAX_METADATA_PAIRS: usize = 16;

/// The most messages a conversation notification keeps on every platform, the newest ones
/// (Android's `MessagingStyle.MAXIMUM_RETAINED_MESSAGES`).
pub const MAX_CONVERSATION_MESSAGES: usize = 25;

/// Joins a notification's id and a message's id into the id of that message's own notification.
pub(crate) const MESSAGE_ID_SEPARATOR: char = '\u{1F}';

/// A system notification builder.
#[derive(Clone, Debug, Default)]
pub struct Notification {
    pub(crate) options: NotificationOptions,
}

impl Notification {
    /// Creates an empty notification.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a stable id: showing another notification with the same id replaces this one.
    /// Without one, `show` generates an id and returns it.
    #[must_use]
    pub fn set_id(mut self, id: impl Into<String>) -> Self {
        self.options.id = id.into();
        self
    }

    /// Sets the title, the most prominent line of text. Ignored once messages are added.
    #[must_use]
    pub fn set_title(mut self, title: impl Into<String>) -> Self {
        self.options.title = Some(title.into());
        self
    }

    /// Sets the body text. Ignored once messages are added.
    #[must_use]
    pub fn set_body(mut self, body: impl Into<String>) -> Self {
        self.options.body = Some(body.into());
        self
    }

    /// Sets a secondary line near the title, where the platform has one.
    /// Ignored once messages are added.
    #[must_use]
    pub fn set_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.options.subtitle = Some(subtitle.into());
        self
    }

    /// Posts it in this channel (an Android notification category users can tune).
    #[doc(alias = "set_category")]
    #[must_use]
    pub fn set_channel(mut self, channel: NotificationChannel) -> Self {
        self.options.channel = Some(channel);
        self
    }

    /// Sets how strongly it interrupts the user. On Android an explicit channel's importance wins.
    #[must_use]
    pub fn set_urgency(mut self, urgency: Urgency) -> Self {
        self.options.urgency = Some(urgency);
        self
    }

    /// Sets its sound. `Sound::Silent` silences just this notification, on every platform.
    #[must_use]
    pub fn set_sound(mut self, sound: Sound) -> Self {
        self.options.sound = Some(sound);
        self
    }

    /// Sets the app icon badge that comes with this notification (iOS and macOS only).
    #[must_use]
    pub fn set_badge_count(mut self, count: u32) -> Self {
        self.options.badge_count = Some(count);
        self
    }

    /// Stacks notifications with the same group id together, where supported.
    ///
    /// On Android, the ones without a group stack too, except persistent ones, ones with a
    /// progress bar, and below Android 16, ones with a timeout. To keep one apart, give it a
    /// group of its own.
    #[doc(alias = "thread")]
    #[must_use]
    pub fn set_group(mut self, group: impl Into<String>) -> Self {
        self.options.group = Some(group.into());
        self
    }

    /// Attaches an image file shown with the notification, where supported.
    #[must_use]
    pub fn set_image<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.options.image = Some(path.as_ref().to_owned());
        self
    }

    /// Removes the notification after this long (Android, Windows, most Linux daemons).
    #[must_use]
    pub fn set_timeout(mut self, timeout: Duration) -> Self {
        self.options.timeout = Some(timeout);
        self
    }

    /// Attaches a key-value pair that comes back in every `Interaction` with it, unless the message
    /// shown has a pair with that key. A tap on a Windows conversation header carries none.
    #[must_use]
    pub fn add_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.metadata.push((key.into(), value.into()));
        self
    }

    /// Attaches a key-value pair that interactions get where this one notification shows all of its
    /// messages, on top of the newest message's metadata. That's with `MessageLayout::Combined`,
    /// and with `Native` on platforms where a message has no notification of its own.
    ///
    /// E.g. each message can name itself as the one to open, while a notification that combines
    /// them names the oldest.
    #[must_use]
    pub fn add_combined_metadata(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.options
            .combined_metadata
            .push((key.into(), value.into()));
        self
    }

    /// Adds a button or quick-reply field. Put the important ones first.
    #[must_use]
    pub fn add_action(mut self, action: Action) -> Self {
        self.options.actions.push(action);
        self
    }

    /// Makes this a notification about an ongoing chat with one or more people.
    #[must_use]
    pub fn set_conversation(mut self, conversation: Conversation) -> Self {
        self.options.conversation = Some(conversation);
        self
    }

    /// Adds one of the conversation's messages, oldest first.
    /// The crate builds the title, body and conversation label from them.
    #[must_use]
    pub fn add_message(mut self, message: Message) -> Self {
        self.options.messages.push(message);
        self
    }

    /// Sets how it shows its messages: all in one notification (the default), or the platform's way.
    #[must_use]
    pub fn set_message_layout(mut self, layout: MessageLayout) -> Self {
        self.options.message_layout = layout;
        self
    }

    /// Only alerts (sound, banner) if no notification with this id is showing yet.
    /// Use it when re-posting something the user was already alerted about.
    #[must_use]
    pub fn set_only_alert_once(mut self, only_alert_once: bool) -> Self {
        self.options.only_alert_once = only_alert_once;
        self
    }

    /// Only replaces a notification with this id that's still showing or queued to show, and
    /// shows nothing otherwise. Pair it with `set_only_alert_once` for quiet updates.
    #[must_use]
    pub fn set_replace_only(mut self, replace_only: bool) -> Self {
        self.options.replace_only = replace_only;
        self
    }

    /// Reports dismissals as `Dismissed` while the app runs, only where that never launches or
    /// wakes it.
    #[must_use]
    pub fn set_reports_dismissal(mut self, reports_dismissal: bool) -> Self {
        self.options.reports_dismissal = reports_dismissal;
        self
    }

    /// Shows a progress bar; move it later with `update_progress`.
    #[must_use]
    pub fn set_progress(mut self, progress: Progress) -> Self {
        self.options.progress = Some(progress);
        self
    }

    /// Sets the time it's about, shown instead of the post time where supported.
    #[must_use]
    pub fn set_timestamp(mut self, timestamp: SystemTime) -> Self {
        self.options.timestamp = Some(timestamp);
        self
    }

    /// Keeps it until the user or app removes it, where supported.
    #[must_use]
    pub fn set_persistent(mut self, persistent: bool) -> Self {
        self.options.persistent = persistent;
        self
    }

    /// Sets how much a locked device shows (Android).
    #[must_use]
    pub fn set_lock_screen_visibility(mut self, visibility: LockScreenVisibility) -> Self {
        self.options.lock_screen_visibility = Some(visibility);
        self
    }

    /// Asks to break through Do Not Disturb; needs an Apple entitlement or an Android user grant.
    ///
    /// On Android it applies to the whole channel, from Android 9 on and only once the user gives
    /// the app Do Not Disturb access, until the user edits that channel.
    #[must_use]
    pub fn set_bypass_do_not_disturb(mut self, bypass: bool) -> Self {
        self.options.bypass_dnd = bypass;
        self
    }

    /// Lets the OS add buttons that it suggests from the text, like one that opens what looks
    /// like a web address in it. It does by default; only Android 10 and newer suggest any.
    #[must_use]
    pub fn set_suggested_actions(mut self, suggested_actions: bool) -> Self {
        self.options.hides_suggested_actions = !suggested_actions;
        self
    }

    /// Shows it at `time` instead of now.
    #[must_use]
    pub fn set_scheduled_time(mut self, time: SystemTime) -> Self {
        self.options.scheduled_time = Some(time);
        self
    }
}

/// A button or quick-reply field on a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) kind: ActionKind,
    pub(crate) placeholder: Option<String>,
    pub(crate) destructive: bool,
    pub(crate) foreground: bool,
    pub(crate) authentication_required: bool,
    pub(crate) semantic_action: Option<SemanticAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionKind {
    Button,
    Reply,
}

impl Action {
    /// A plain button; its `id` comes back in `InteractionKind::Action`.
    pub fn button(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self::new(id.into(), title.into(), ActionKind::Button)
    }

    /// A quick-reply field; the text comes back in `InteractionKind::Reply`.
    pub fn reply(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self::new(id.into(), title.into(), ActionKind::Reply)
    }

    fn new(id: String, title: String, kind: ActionKind) -> Self {
        Self {
            id,
            title,
            kind,
            placeholder: None,
            destructive: false,
            foreground: false,
            authentication_required: false,
            semantic_action: None,
        }
    }

    /// Sets the hint shown in an empty quick-reply field.
    #[must_use]
    pub fn set_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Marks it destructive (red on Apple platforms).
    #[must_use]
    pub fn set_destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    /// Brings the app to the foreground when pressed (iOS, macOS, Windows, Android).
    ///
    /// When the press starts the app on macOS or Windows, it arrives as a background launch
    /// (`Launch::Notification`), so bring up the UI from the handler (Makepad: `Cx::request_ui()`).
    #[must_use]
    pub fn set_foreground(mut self, foreground: bool) -> Self {
        self.foreground = foreground;
        self
    }

    /// Only runs once the device is unlocked (iOS, macOS, Android 12+).
    #[must_use]
    pub fn set_authentication_required(mut self, required: bool) -> Self {
        self.authentication_required = required;
        self
    }

    /// Tells assistants and Android Auto what this button does (Android).
    #[must_use]
    pub fn set_semantic_action(mut self, action: SemanticAction) -> Self {
        self.semantic_action = Some(action);
        self
    }
}

/// What a button does, for assistants and Android Auto. Quick replies are always "reply".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SemanticAction {
    /// Marks the conversation as read.
    MarkAsRead,
    /// Deletes the conversation or message.
    Delete,
    /// Archives the conversation.
    Archive,
    /// Mutes the conversation.
    Mute,
    /// Unmutes the conversation.
    Unmute,
}

/// A progress bar on a notification, e.g. for a download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// A busy indicator with no specific completion amount.
    Indeterminate,
    /// A bar filled to `current` out of `total`; a `current` past `total` is complete.
    Determinate {
        /// How much is done so far.
        current: u32,
        /// The total amount of work; must be non-zero.
        total: u32,
    },
}

impl Progress {
    pub(crate) fn is_valid(self) -> bool {
        !matches!(self, Self::Determinate { total: 0, .. })
    }
}

/// `current` out of `total`, with `current` capped at `total` and a `total` past `max` scaled
/// down to `max` with its ratio kept. It rounds down, so the bar only fills once done.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn scale_progress(current: u32, total: u32, max: u32) -> (u32, u32) {
    let current = current.min(total);
    if total <= max {
        return (current, total);
    }
    // Multiplying before dividing keeps the precision, and the product always fits in a u64.
    let scaled = u64::from(current) * u64::from(max) / u64::from(total);
    (scaled as u32, max)
}

/// How much of a notification a locked device shows (Android).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockScreenVisibility {
    /// The full content.
    Public,
    /// That it's there, with its content hidden.
    Private,
    /// Nothing at all.
    Secret,
}

/// A kind of notification users can tune or turn off on its own: an Android notification
/// channel, shown in Android's settings as a notification "category". Other platforms ignore it.
#[doc(alias("category", "categories"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationChannel {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) importance: Urgency,
    /// A `(group id, group name)` pair; see [`NotificationChannel::set_group`].
    pub(crate) group: Option<(String, String)>,
}

impl NotificationChannel {
    /// A channel with a stable `id` and a `name` users see.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: None,
            importance: Urgency::Normal,
            group: None,
        }
    }

    /// Puts it under a titled section of channels in the system settings, e.g. one per account.
    /// Android keeps the first group a channel gets, and Android 8 only takes one at creation.
    #[doc(alias("category_group", "section"))]
    #[must_use]
    pub fn set_group(mut self, group_id: impl Into<String>, group_name: impl Into<String>) -> Self {
        self.group = Some((group_id.into(), group_name.into()));
        self
    }

    /// Sets the description users see for it.
    #[must_use]
    pub fn set_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the importance of its notifications. Android applies it only when the channel is
    /// first created; after that only the user can change it.
    #[must_use]
    pub fn set_importance(mut self, importance: Urgency) -> Self {
        self.importance = importance;
        self
    }
}

/// How strongly a notification interrupts the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Urgency {
    /// No banner and no sound.
    Low,
    /// The platform's regular behavior.
    #[default]
    Normal,
    /// More prominent than usual (Android heads-up), without breaking through Do Not Disturb.
    High,
    /// Time-sensitive: can break through Do Not Disturb and may never auto-hide. Use sparingly.
    Critical,
}

/// The sound played when a notification is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Sound {
    /// The platform's default notification sound.
    #[default]
    Default,
    /// No sound, for this notification only.
    Silent,
    /// A sound the platform knows by this name: a file bundled with the app (Apple), a system
    /// sound (macOS), a sound-theme name (Linux) or an `ms-winsoundevent:` name (Windows).
    Named(String),
}

/// How a notification shows its conversation's messages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageLayout {
    /// One notification shows them all.
    #[default]
    Combined,
    /// One notification per message, stacked by conversation, where messaging apps do that (iOS
    /// 15+, macOS 12+, Windows), and `Combined` elsewhere. Every message needs an id.
    Native,
}

/// Everything a `Notification` was built with, as the backends get it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct NotificationOptions {
    /// Never empty once `show` hands the options to a backend.
    pub(crate) id: String,
    /// `show` generated `id`, so nothing had it before that show: there's nothing to replace.
    pub(crate) has_generated_id: bool,
    pub(crate) title: Option<String>,
    pub(crate) body: Option<String>,
    pub(crate) subtitle: Option<String>,
    pub(crate) channel: Option<NotificationChannel>,
    pub(crate) urgency: Option<Urgency>,
    pub(crate) sound: Option<Sound>,
    pub(crate) badge_count: Option<u32>,
    pub(crate) group: Option<String>,
    pub(crate) image: Option<PathBuf>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) metadata: Vec<(String, String)>,
    /// `show` moves it into `metadata`, or drops it if the messages split.
    pub(crate) combined_metadata: Vec<(String, String)>,
    pub(crate) actions: Vec<Action>,
    pub(crate) conversation: Option<Conversation>,
    pub(crate) messages: Vec<Message>,
    /// Once `show` hands the options to a backend, `Native` means they split.
    pub(crate) message_layout: MessageLayout,
    pub(crate) only_alert_once: bool,
    pub(crate) reports_dismissal: bool,
    pub(crate) replace_only: bool,
    pub(crate) progress: Option<Progress>,
    /// Tells apart the showings of a progress notification with this id, across runs too; 0
    /// without progress.
    pub(crate) progress_generation: u64,
    pub(crate) timestamp: Option<SystemTime>,
    pub(crate) persistent: bool,
    pub(crate) lock_screen_visibility: Option<LockScreenVisibility>,
    pub(crate) bypass_dnd: bool,
    pub(crate) hides_suggested_actions: bool,
    pub(crate) scheduled_time: Option<SystemTime>,
}

impl NotificationOptions {
    /// Checks the options the same way on every platform, so a notification that shows on one
    /// shows on all of them.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.messages.is_empty() && is_blank(&self.title) && is_blank(&self.body) {
            return Err(Error::Empty);
        }

        // A generated id can't be showing yet, so there would be nothing to replace.
        let id_is_valid = if self.id.is_empty() {
            !self.replace_only
        } else {
            is_valid_notification_id(&self.id)
        };

        // Windows hands a reply's text back under its id as XML reads it, so ids that read the
        // same would mix up there.
        let mut action_ids = HashSet::new();
        let actions_are_valid = self.actions.iter().all(|action| {
            is_valid_id(&action.id)
                && !action.title.trim().is_empty()
                && action_ids.insert(normalize_xml_attribute(&action.id))
        });

        // Where a notification splits, each message's metadata goes on top of this, so every
        // message's has to fit with it, and the newest one's with what only a combined one gets.
        let metadata_is_valid = is_valid_metadata(&self.metadata)
            && is_valid_metadata(&self.get_combined_metadata())
            && self
                .messages
                .iter()
                .all(|message| is_valid_metadata(&self.get_message_metadata(message)));

        let channel_is_valid = self.channel.as_ref().map_or(true, |channel| {
            is_valid_id(&channel.id)
                && !channel.name.trim().is_empty()
                && channel
                    .group
                    .as_ref()
                    .map_or(true, |(group_id, group_name)| {
                        is_valid_id(group_id) && !group_name.trim().is_empty()
                    })
        });

        let conversation_is_valid = self.conversation.as_ref().map_or(true, |conversation| {
            is_valid_id(&conversation.id)
                && !conversation.name.trim().is_empty()
                && !is_empty_path(&conversation.icon)
        });

        let mut message_ids = HashSet::new();
        let messages_are_valid = self.messages.is_empty()
            || (self.conversation.is_some()
                && self.messages.iter().all(|message| {
                    let message_id_is_valid = match &message.id {
                        Some(id) => is_valid_notification_id(id) && message_ids.insert(id.as_str()),
                        None => self.message_layout != MessageLayout::Native,
                    };
                    message_id_is_valid
                        && is_valid_id(&message.sender.id)
                        && !message.sender.name.trim().is_empty()
                        && !is_empty_path(&message.sender.icon)
                        && !message.text.trim().is_empty()
                        && !is_empty_path(&message.image)
                }));

        let progress_is_valid = self.progress.map_or(true, Progress::is_valid);

        // A sound name reaches D-Bus as-is, where a NUL would cost the whole connection.
        let sound_is_valid = match &self.sound {
            Some(Sound::Named(name)) => is_valid_id(name),
            _ => true,
        };

        if id_is_valid
            && actions_are_valid
            && metadata_is_valid
            && channel_is_valid
            && conversation_is_valid
            && messages_are_valid
            && progress_is_valid
            && sound_is_valid
            && self.group.as_deref().map_or(true, is_valid_id)
            && !is_empty_path(&self.image)
        {
            Ok(())
        } else {
            Err(Error::InvalidNotification)
        }
    }

    /// Replaces NUL with a space in every string users see, since some platforms can't carry it.
    pub(crate) fn sanitize(&mut self) {
        let texts = [&mut self.title, &mut self.body, &mut self.subtitle]
            .into_iter()
            .flatten();
        let actions = self.actions.iter_mut().flat_map(|action| {
            std::iter::once(&mut action.title).chain(action.placeholder.as_mut())
        });
        let channel = self.channel.iter_mut().flat_map(|channel| {
            std::iter::once(&mut channel.name)
                .chain(channel.description.as_mut())
                .chain(channel.group.as_mut().map(|(_, group_name)| group_name))
        });
        let conversation = self
            .conversation
            .iter_mut()
            .map(|conversation| &mut conversation.name);
        let messages = self
            .messages
            .iter_mut()
            .flat_map(|message| [&mut message.sender.name, &mut message.text]);
        for text in texts
            .chain(actions)
            .chain(channel)
            .chain(conversation)
            .chain(messages)
        {
            sanitize_text(text);
        }
    }

    /// The newest message, which the conversation's layout is built from.
    pub(crate) fn newest_message(&self) -> Option<&Message> {
        self.messages.last()
    }

    /// The newest message's sender with messages, else the title.
    pub(crate) fn display_title(&self) -> Option<&str> {
        match self.newest_message() {
            Some(message) => Some(&message.sender.name),
            None => self.title.as_deref(),
        }
    }

    /// With messages, the conversation's name for a group chat and nothing for a one-to-one chat;
    /// without them, the subtitle.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub(crate) fn display_subtitle(&self) -> Option<&str> {
        if self.messages.is_empty() {
            return self.subtitle.as_deref();
        }
        self.conversation
            .as_ref()
            .filter(|conversation| conversation.group_conversation)
            .map(|conversation| conversation.name.as_str())
    }

    /// The newest message's text with messages, else the body.
    pub(crate) fn display_body(&self) -> Option<&str> {
        match self.newest_message() {
            Some(message) => Some(&message.text),
            None => self.body.as_deref(),
        }
    }

    /// The time it's about: the one set with `set_timestamp`, else the newest message's.
    #[cfg_attr(any(target_vendor = "apple", target_os = "linux"), allow(dead_code))]
    pub(crate) fn display_timestamp(&self) -> Option<SystemTime> {
        self.timestamp
            .or_else(|| self.newest_message().map(|message| message.timestamp))
    }

    /// The picture it shows where one shows: the newest message's, else the one set with
    /// `set_image`. Never an older message's, which would go with newer text.
    #[cfg_attr(any(target_os = "android", target_os = "linux"), allow(dead_code))]
    pub(crate) fn display_image(&self) -> Option<&Path> {
        self.newest_message()
            .and_then(|message| message.image.as_deref())
            .or(self.image.as_deref())
    }

    /// Leaves out the messages' pictures that can't be used, as avatars are, so one never fails a
    /// show, and a split sees the picture each message's notification shows. On iOS, macOS and
    /// Windows that's also one the platform can't show.
    pub(crate) fn leave_out_unusable_message_images(&mut self) {
        let id = &self.id;
        for message in &mut self.messages {
            let Some(image) = &message.image else {
                continue;
            };
            let result = check_image_file(image).and_then(|()| sys::check_message_image(image));
            if let Err(error) = result {
                log_warn!(
                    "couldn't use the image of a message of notification {id}, so leaving it \
                     out: {error}"
                );
                message.image = None;
            }
        }
    }

    /// Whether it alerts only if nothing with its id is showing; progress updates never re-alert.
    pub(crate) fn alerts_once(&self) -> bool {
        self.only_alert_once || self.progress.is_some()
    }

    /// Whether the backend posts each message as its own notification. A scheduled one never
    /// splits, so what the OS holds for later is always one notification.
    pub(crate) fn splits_messages(&self) -> bool {
        self.message_layout == MessageLayout::Native
            && !self.messages.is_empty()
            && self.scheduled_time.is_none()
            && sys::splits_messages()
    }

    /// What interactions with `message` carry: this metadata minus the keys `message` has, then
    /// `message`'s own pairs.
    pub(crate) fn get_message_metadata(&self, message: &Message) -> Vec<(String, String)> {
        self.metadata
            .iter()
            .filter(|(key, _)| !message.metadata.iter().any(|(top_key, _)| top_key == key))
            .chain(&message.metadata)
            .cloned()
            .collect()
    }

    /// What interactions with the one notification that shows all the messages carry: the newest
    /// one's metadata minus the keys `combined_metadata` has, then those pairs.
    pub(crate) fn get_combined_metadata(&self) -> Vec<(String, String)> {
        let Some(message) = self.newest_message() else {
            return self.metadata.clone();
        };
        let mut metadata = self.get_message_metadata(message);
        metadata.retain(|(key, _)| {
            !self
                .combined_metadata
                .iter()
                .any(|(top_key, _)| top_key == key)
        });
        metadata.extend_from_slice(&self.combined_metadata);
        metadata
    }
}

/// Replaces NUL with a space, since some platforms can't carry it.
pub(crate) fn sanitize_text(text: &mut String) {
    if text.contains('\0') {
        *text = text.replace('\0', " ");
    }
}

/// Whether `id` can name something on every platform: not blank, and no NUL.
pub(crate) fn is_valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains('\0')
}

/// Like `is_valid_id`, without the separator a message's own notification has in its id.
pub(crate) fn is_valid_notification_id(id: &str) -> bool {
    is_valid_id(id) && !id.contains(MESSAGE_ID_SEPARATOR)
}

/// Whether `metadata` fits every platform's budget, with valid keys and no NUL in its values.
fn is_valid_metadata(metadata: &[(String, String)]) -> bool {
    let len: usize = metadata
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .sum();
    metadata.len() <= MAX_METADATA_PAIRS
        && len <= MAX_PORTABLE_METADATA_LEN
        && metadata
            .iter()
            .all(|(key, value)| is_valid_id(key) && !value.contains('\0'))
}

fn is_blank(text: &Option<String>) -> bool {
    text.as_deref().map_or(true, |text| text.trim().is_empty())
}

fn is_empty_path(path: &Option<PathBuf>) -> bool {
    path.as_deref()
        .is_some_and(|path| path.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::Person;

    /// A notification of `messages`, oldest first, each with the picture it names, if any.
    fn build_options(messages: &[Option<&str>]) -> NotificationOptions {
        let mut notification = Notification::new().set_conversation(Conversation::new("c", "Chat"));
        for image in messages {
            let mut message = Message::new(Person::new("p", "Pat"), "Hi", SystemTime::UNIX_EPOCH);
            if let Some(image) = image {
                message = message.set_image(image);
            }
            notification = notification.add_message(message);
        }
        notification.options
    }

    #[test]
    fn shown_image_is_the_newest_messages_else_the_notifications() {
        let mut options = build_options(&[None, Some("newest.png")]);
        options.image = Some(PathBuf::from("notification.png"));
        assert_eq!(options.display_image(), Some(Path::new("newest.png")));
        // An older message's would go with newer text.
        let mut options = build_options(&[Some("older.png"), None]);
        assert_eq!(options.display_image(), None);
        options.image = Some(PathBuf::from("notification.png"));
        assert_eq!(options.display_image(), Some(Path::new("notification.png")));
        let mut options = Notification::new().set_title("t").options;
        options.image = Some(PathBuf::from("notification.png"));
        assert_eq!(options.display_image(), Some(Path::new("notification.png")));
    }

    #[test]
    fn message_images_that_cant_be_used_are_left_out() {
        let name = format!("robius-notifications-message-images-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("folder.png")).unwrap();
        let readable = folder.join("readable.png");
        fs::write(&readable, b"\x89PNG").unwrap();
        let webp = folder.join("picture.webp");
        fs::write(&webp, b"RIFF\x1a\0\0\0WEBPVP8L").unwrap();
        let paths = [
            readable.clone(),
            folder.join("missing.png"),
            folder.join("folder.png"),
            webp.clone(),
        ];
        let images: Vec<Option<&str>> = paths.iter().map(|path| path.to_str()).collect();
        let mut options = build_options(&images);
        options.image = Some(folder.join("missing.png"));
        options.leave_out_unusable_message_images();
        let _ = fs::remove_dir_all(&folder);
        let images: Vec<Option<PathBuf>> = options
            .messages
            .into_iter()
            .map(|message| message.image)
            .collect();
        // iOS, macOS and Windows can't show a WebP.
        let shown_webp =
            (!cfg!(any(target_vendor = "apple", target_os = "windows"))).then_some(webp);
        assert_eq!(images, [Some(readable), None, None, shown_webp]);
        // The notification's own image is the show's to fail on.
        assert_eq!(options.image, Some(folder.join("missing.png")));
    }

    #[test]
    fn progress_past_java_ints_keeps_its_ratio() {
        let max = i32::MAX as u32;
        // Totals that fit stay exact, and past the end is done.
        assert_eq!(scale_progress(30, 100, max), (30, 100));
        assert_eq!(scale_progress(max - 1, max, max), (max - 1, max));
        assert_eq!(scale_progress(200, 100, max), (100, 100));
        // Bigger totals keep their ratio and only fill once done.
        assert_eq!(scale_progress(0, u32::MAX, max), (0, max));
        assert_eq!(scale_progress(max, u32::MAX, max), (max / 2, max));
        assert_eq!(scale_progress(u32::MAX - 1, u32::MAX, max), (max - 1, max));
        assert_eq!(scale_progress(max, max + 1, max), (max - 1, max));
        assert_eq!(scale_progress(u32::MAX, u32::MAX, max), (max, max));
        assert_eq!(scale_progress(u32::MAX, max + 1, max), (max, max));

        let mut last = 0;
        for current in (0..3_000_000_000).step_by(7_919_993) {
            let (scaled, total) = scale_progress(current, 3_000_000_000, max);
            assert_eq!(total, max);
            assert!(scaled >= last && scaled < max, "{current} of 3,000,000,000");
            last = scaled;
        }
    }
}
