//! What the OS thread keeps about this app's toasts, and every toast job that needs it.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use windows::{
    core::{h, IInspectable, Interface, HSTRING},
    Data::Xml::Dom::XmlDocument,
    Foundation::{DateTime, IPropertyValue, IReference, PropertyValue, TypedEventHandler},
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::System::SystemInformation::OSVERSIONINFOW,
    UI::Notifications::{
        NotificationData, NotificationSetting, NotificationUpdateResult,
        ScheduledToastNotification, ToastActivatedEventArgs, ToastDismissalReason,
        ToastDismissedEventArgs, ToastNotification, ToastNotificationHistory,
        ToastNotificationManager, ToastNotificationPriority, ToastNotifier,
    },
};

use super::{
    activator,
    identity::{self, Identity},
    ignore_not_found,
    images::{self, ToastImage},
    keep_first_error, toast_xml, CompletionInner,
};
use crate::{
    completion::Completion,
    dispatch,
    interaction::{self, Interaction, InteractionKind},
    notification::NotificationOptions,
    show::{self, ReplyUpdateOptions},
    Error, Progress, Result, Urgency,
};

/// Every toast of the crate's goes in this group, and its tag tells it apart within it.
const GROUP: &str = "robius";
/// The first build that takes `scenario="urgent"`.
const URGENT_SCENARIO_BUILD: u32 = 22546;

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Runs `job` with the toast state, setting it up on first use.
pub(super) fn with_state<R>(job: impl FnOnce(&mut State) -> Result<R>) -> Result<R> {
    STATE.with_borrow_mut(|state| {
        let state = match state {
            Some(state) => state,
            None => state.insert(State::new()?),
        };
        job(state)
    })
}

pub(super) struct State {
    identity: &'static Identity,
    notifier: ToastNotifier,
    history: ToastNotificationHistory,
    group: HSTRING,
    /// Ids too long to be their own tag, by the hashed tag they got.
    long_tags: HashMap<String, String>,
    /// Each progress toast's last data sequence number, which an update has to exceed.
    progress: HashMap<String, u32>,
    /// Tags of scheduled toasts that may still be pending, read from Windows when first needed.
    scheduled: Option<HashSet<String>>,
    /// Toasts with in-process event handlers, kept alive so their events keep coming.
    shown: HashMap<String, ToastNotification>,
    /// Whether this Windows takes `scenario="urgent"`.
    urgent_scenario: bool,
    /// Where pictures whose names don't say their type get copies that do.
    copy_folder: Option<PathBuf>,
}

impl State {
    fn new() -> Result<Self> {
        let identity = identity::get_or_derive_identity();
        if identity.is_derived {
            activator::register_derived(identity);
        }
        // `RtlGetVersion` reports the real build even without a manifest.
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        let _ = unsafe { RtlGetVersion(&mut version) };
        Ok(Self {
            identity,
            notifier: identity::create_notifier(identity.packaged, &identity.aumid)?,
            history: ToastNotificationManager::History()?,
            group: HSTRING::from(GROUP),
            long_tags: HashMap::new(),
            progress: HashMap::new(),
            scheduled: None,
            shown: HashMap::new(),
            urgent_scenario: version.dwBuildNumber >= URGENT_SCENARIO_BUILD,
            copy_folder: identity::get_app_folder(identity.packaged, &identity.aumid)
                .map(|folder| folder.join(images::FOLDER)),
        })
    }

    pub(super) fn is_enabled(&self) -> Result<bool> {
        Ok(self.notifier.Setting()? == NotificationSetting::Enabled)
    }

    pub(super) fn show(&mut self, options: &NotificationOptions) -> Result<()> {
        // An error here comes back from showing it too, with more to say.
        if matches!(self.notifier.Setting(), Ok(setting) if setting != NotificationSetting::Enabled)
        {
            return Err(Error::PermissionDenied);
        }
        let tag = toast_xml::get_tag(&options.id);
        if options.replace_only && !self.is_showing(&tag)? {
            // A toast we scheduled counts while it's still waiting to show.
            let is_scheduled = self.get_or_load_scheduled_tags()?.contains(&tag)
                && self
                    .read_our_scheduled_toasts()?
                    .iter()
                    .any(|toast| toast.Tag().is_ok_and(|toast_tag| toast_tag == tag.as_str()));
            if !is_scheduled {
                self.get_or_load_scheduled_tags()?.remove(&tag);
                return Ok(());
            }
        }
        match options.scheduled_time {
            Some(time) => self.schedule(options, &tag, time),
            None => self.show_now(options, &tag),
        }
    }

    pub(super) fn update_progress(&mut self, options: &NotificationOptions) -> Result<()> {
        let Some(progress) = options.progress else {
            return Ok(());
        };
        let tag = toast_xml::get_tag(&options.id);
        // A toast that's gone stays gone.
        if !self.is_showing(&tag)? {
            return Ok(());
        }
        let sequence = self.progress.get(&tag).map_or(1, |sequence| sequence + 1);
        let updated = self.notifier.UpdateWithTagAndGroup(
            &build_progress_data(progress, sequence)?,
            &HSTRING::from(&tag),
            &self.group,
        )?;
        if updated == NotificationUpdateResult::Succeeded {
            self.progress.insert(tag, sequence);
            return Ok(());
        }
        // A fired scheduled toast has no data to update, so it gets some by showing again, quietly.
        if self.is_showing(&tag)? {
            let mut options = options.clone();
            options.scheduled_time = None;
            return self.show_toast(&options, &tag, true);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self, id: &str) -> Result<()> {
        let tag = toast_xml::get_tag(id);
        let scheduled = self.remove_scheduled(&tag);
        let shown = ignore_not_found(if self.identity.packaged {
            self.history
                .RemoveGroupedTag(&HSTRING::from(&tag), &self.group)
        } else {
            self.history.RemoveGroupedTagWithId(
                &HSTRING::from(&tag),
                &self.group,
                &self.identity.aumid,
            )
        });
        self.long_tags.remove(&tag);
        self.progress.remove(&tag);
        self.shown.remove(&tag);
        keep_first_error([scheduled, shown])
    }

    pub(super) fn cancel_all(&mut self) -> Result<()> {
        let scheduled = self.read_our_scheduled_toasts().and_then(|toasts| {
            keep_first_error(
                toasts
                    .iter()
                    .map(|toast| ignore_not_found(self.notifier.RemoveFromSchedule(toast))),
            )
        });
        let shown = ignore_not_found(if self.identity.packaged {
            self.history.RemoveGroup(&self.group)
        } else {
            self.history
                .RemoveGroupWithId(&self.group, &self.identity.aumid)
        });
        self.long_tags.clear();
        self.progress.clear();
        self.shown.clear();
        // Read again from Windows next time, since a removal above may have failed.
        self.scheduled = None;
        keep_first_error([scheduled, shown])
    }

    pub(super) fn update_after_reply(
        &mut self,
        id: &str,
        update: ReplyUpdateOptions,
    ) -> Result<()> {
        // Removed before the notice shows, in case the notice has the same id.
        let removed = if update.is_sent {
            self.cancel(id)
        } else {
            Ok(())
        };
        let shown = update.notice.map_or(Ok(()), |notice| self.show(&notice));
        keep_first_error([removed, shown])
    }

    pub(super) fn read_active_ids(&mut self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut live_tags = HashSet::new();
        for toast in self.read_our_history()? {
            let Ok(tag) = toast.Tag() else {
                continue;
            };
            let tag = tag.to_string_lossy();
            if !toast_xml::is_hashed(&tag) {
                ids.push(tag.clone());
            } else if let Some(id) = self.long_tags.get(&tag) {
                ids.push(id.clone());
            } else if let Some(arguments) = toast
                .Content()
                .and_then(|content| content.DocumentElement())
                .and_then(|element| element.GetAttribute(h!("launch")))
                .ok()
                .and_then(|launch| toast_xml::decode_arguments(&launch.to_string_lossy()))
            {
                // An earlier run's toast, whose arguments still carry its id.
                self.long_tags.insert(tag.clone(), arguments.id.clone());
                ids.push(arguments.id);
            }
            live_tags.insert(tag);
        }
        if let Ok(scheduled) = self.get_or_load_scheduled_tags() {
            live_tags.extend(scheduled.iter().cloned());
        }
        // Toasts the user removed send us nothing, so this is where their entries go.
        self.long_tags.retain(|tag, _| live_tags.contains(tag));
        self.progress.retain(|tag, _| live_tags.contains(tag));
        self.shown.retain(|tag, _| live_tags.contains(tag));
        Ok(ids)
    }

    /// Shows `options` right away, in place of a scheduled toast with its tag.
    fn show_now(&mut self, options: &NotificationOptions, tag: &str) -> Result<()> {
        if let Err(error) = self.remove_scheduled(tag) {
            log_warn!("couldn't remove the scheduled toast that {tag} replaces: {error}");
        }
        let quiet = options.alerts_once() && self.is_showing(tag).unwrap_or(false);
        self.show_toast(options, tag, quiet)
    }

    fn show_toast(&mut self, options: &NotificationOptions, tag: &str, quiet: bool) -> Result<()> {
        let [logo, hero] = self.get_image_uris(options)?;
        let xml = toast_xml::build_toast_xml(options, logo, hero, quiet, self.urgent_scenario)?;
        let toast = ToastNotification::CreateToastNotification(&parse_xml_document(&xml)?)?;
        // The same tag and group as a toast that's showing replaces it.
        toast.SetTag(&HSTRING::from(tag))?;
        toast.SetGroup(&self.group)?;
        match options.urgency {
            Some(Urgency::Low) => toast.SetSuppressPopup(true)?,
            Some(Urgency::High) => toast.SetPriority(ToastNotificationPriority::High)?,
            Some(Urgency::Critical) if !self.urgent_scenario => {
                toast.SetPriority(ToastNotificationPriority::High)?
            }
            _ => {}
        }
        if quiet {
            toast.SetSuppressPopup(true)?;
        }
        if let Some(expiration) = get_expiration(options, SystemTime::now()) {
            if let Err(error) = toast.SetExpirationTime(&expiration) {
                log_warn!("couldn't set when toast {tag} expires: {error}");
            }
        }
        let sequence = match options.progress {
            Some(progress) => {
                let sequence = self.progress.get(tag).map_or(1, |sequence| sequence + 1);
                toast.SetData(&build_progress_data(progress, sequence)?)?;
                Some(sequence)
            }
            None => None,
        };
        let has_handlers = self.attach_handlers(&toast, options)?;
        self.notifier.Show(&toast)?;

        // Only once Windows took it, so a toast that never showed leaves nothing behind.
        match sequence {
            Some(sequence) => self.progress.insert(tag.to_owned(), sequence),
            None => self.progress.remove(tag),
        };
        if toast_xml::is_hashed(tag) {
            self.long_tags.insert(tag.to_owned(), options.id.clone());
        }
        if has_handlers {
            self.shown.insert(tag.to_owned(), toast);
        } else {
            self.shown.remove(tag);
        }
        Ok(())
    }

    fn schedule(
        &mut self,
        options: &NotificationOptions,
        tag: &str,
        time: SystemTime,
    ) -> Result<()> {
        if let Err(error) = self.remove_scheduled(tag) {
            log_warn!("couldn't remove the scheduled toast that {tag} replaces: {error}");
        }
        let [logo, hero] = self.get_image_uris(options)?;
        let xml = toast_xml::build_toast_xml(options, logo, hero, false, self.urgent_scenario)?;
        let toast = ScheduledToastNotification::CreateScheduledToastNotification(
            &parse_xml_document(&xml)?,
            to_datetime(time),
        )?;
        toast.SetTag(&HSTRING::from(tag))?;
        toast.SetGroup(&self.group)?;
        if options.urgency == Some(Urgency::Low) {
            toast.SetSuppressPopup(true)?;
        }
        if let Some(expiration) = get_expiration(options, time) {
            // Older Windows versions don't take one on scheduled toasts, which costs nothing else.
            let _ = toast.SetExpirationTime(&expiration);
        }
        match self.notifier.AddToSchedule(&toast) {
            Ok(()) => {
                if let Ok(scheduled) = self.get_or_load_scheduled_tags() {
                    scheduled.insert(tag.to_owned());
                }
                if toast_xml::is_hashed(tag) {
                    self.long_tags.insert(tag.to_owned(), options.id.clone());
                }
                Ok(())
            }
            // Its time passed while it was built, so it shows now, with progress data if any.
            Err(_) if time <= SystemTime::now() => {
                let mut options = options.clone();
                options.scheduled_time = None;
                self.show_now(&options, tag)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The `file:///` URIs of the toast's avatar and big picture. One whose name doesn't say its
    /// type shows through a copy that does, and an avatar that can't be read is left out.
    fn get_image_uris(&self, options: &NotificationOptions) -> Result<[Option<String>; 2]> {
        let folder = self.copy_folder.as_deref();
        // The group's avatar, or for a one-to-one chat the conversation's or else the sender's.
        let logo = options
            .conversation
            .as_ref()
            .and_then(|conversation| match conversation.icon.as_deref() {
                Some(icon) => Some(icon),
                None if conversation.group_conversation => None,
                None => options
                    .newest_message()
                    .and_then(|message| message.sender.icon.as_deref()),
            })
            .and_then(|icon| {
                ToastImage::new(icon, folder)
                    .map_err(|error| {
                        log_warn!("skipping the toast's avatar {}: {error}", icon.display())
                    })
                    .ok()
            });
        let hero = options
            .image
            .as_deref()
            .map(|image| ToastImage::new(image, folder))
            .transpose()?;
        let images = [logo, hero];
        let needs_copying = images
            .iter()
            .flatten()
            .any(|image| image.copy_from.is_some());
        // Copies no toast shows anymore go before a new one comes, so they never pile up.
        if let Some(folder) = folder.filter(|_| needs_copying) {
            let keep: Vec<&str> = images
                .iter()
                .flatten()
                .filter_map(|image| image.path.file_name()?.to_str())
                .collect();
            let removed = self.read_our_history().and_then(|history| {
                let scheduled = self.read_our_scheduled_toasts()?;
                let shown = history
                    .iter()
                    .map(ToastNotification::Content)
                    .chain(scheduled.iter().map(ScheduledToastNotification::Content))
                    .collect::<windows::core::Result<Vec<_>>>()?;
                images::remove_copies(folder, &shown, &keep)
            });
            if let Err(error) = removed {
                log_warn!("couldn't remove the picture copies toasts don't show anymore: {error}");
            }
        }
        Ok(images.map(|image| {
            let path = image?.take_path();
            // `canonicalize` adds a `\\?\` prefix, which a URI can't have.
            let text = path.to_string_lossy();
            let text = text
                .strip_prefix(r"\\?\UNC\")
                .map(|rest| format!(r"\\{rest}"))
                .or_else(|| text.strip_prefix(r"\\?\").map(str::to_owned))
                .unwrap_or_else(|| text.into_owned());

            let mut uri = String::from("file:///");
            for ch in text.chars() {
                match ch {
                    '\\' => uri.push('/'),
                    c if c.is_ascii_alphanumeric() || "/:-_.~".contains(c) => uri.push(c),
                    c => {
                        let mut buffer = [0; 4];
                        for byte in c.encode_utf8(&mut buffer).bytes() {
                            let _ = write!(uri, "%{byte:02X}");
                        }
                    }
                }
            }
            Some(uri)
        }))
    }

    /// Hooks up the in-process events this toast needs, returning whether it got any.
    /// Those events only come while this process runs, so clicks use them only without COM.
    fn attach_handlers(
        &self,
        toast: &ToastNotification,
        options: &NotificationOptions,
    ) -> Result<bool> {
        let needs_click_events = activator::needs_toast_events();
        if needs_click_events {
            toast.Activated(&TypedEventHandler::new(
                |toast: &Option<ToastNotification>, args: &Option<IInspectable>| {
                    // WinRT calls this, so a panic mustn't unwind into it.
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        drop_shown(toast.clone());
                        // COM brings the click itself once it can reach us.
                        if !activator::needs_toast_events() {
                            return;
                        }
                        let Some(args) = args
                            .as_ref()
                            .and_then(|args| args.cast::<ToastActivatedEventArgs>().ok())
                        else {
                            return;
                        };
                        let arguments = args
                            .Arguments()
                            .map(|arguments| arguments.to_string_lossy())
                            .unwrap_or_default();
                        let interaction = activator::parse_interaction(&arguments, |key| {
                            let value = args.UserInput().ok()?.Lookup(&HSTRING::from(key)).ok()?;
                            let text = value.cast::<IPropertyValue>().ok()?.GetString().ok()?;
                            Some(text.to_string_lossy())
                        });
                        interaction::deliver(
                            interaction,
                            Completion::new(CompletionInner::default()),
                        );
                    }));
                    Ok(())
                },
            ))?;
        }
        // Progress toasts listen too, so a swipe drops what `update_progress` keeps for them.
        let needs_dismissal_events = options.reports_dismissal || options.progress.is_some();
        if needs_dismissal_events {
            let notification_id = options.id.clone();
            let metadata = options.metadata.clone();
            let reports_dismissal = options.reports_dismissal;
            let progress_generation = options.progress_generation;
            toast.Dismissed(&TypedEventHandler::new(
                move |toast: &Option<ToastNotification>, args: &Option<ToastDismissedEventArgs>| {
                    // As above, never unwind into WinRT.
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        // Only the user's swipe counts, not a timeout or the app's own removal.
                        let swiped = args.as_ref().is_some_and(|args| {
                            args.Reason()
                                .is_ok_and(|reason| reason == ToastDismissalReason::UserCanceled)
                        });
                        if !swiped {
                            return;
                        }
                        show::remove_closed_progress(&notification_id, progress_generation);
                        if reports_dismissal {
                            let interaction = Interaction {
                                notification_id: notification_id.clone(),
                                kind: InteractionKind::Dismissed,
                                metadata: metadata.clone(),
                                activation_token: None,
                            };
                            interaction::deliver(
                                interaction,
                                Completion::new(CompletionInner::default()),
                            );
                        }
                        drop_shown(toast.clone());
                    }));
                    Ok(())
                },
            ))?;
        }
        Ok(needs_click_events || needs_dismissal_events)
    }

    /// Removes the pending scheduled toast with `tag`, if the crate scheduled one.
    fn remove_scheduled(&mut self, tag: &str) -> Result<()> {
        if !self.get_or_load_scheduled_tags()?.contains(tag) {
            return Ok(());
        }
        for toast in self.read_our_scheduled_toasts()? {
            if toast.Tag().is_ok_and(|toast_tag| toast_tag == tag) {
                ignore_not_found(self.notifier.RemoveFromSchedule(&toast))?;
            }
        }
        self.get_or_load_scheduled_tags()?.remove(tag);
        Ok(())
    }

    /// The tags of the crate's pending scheduled toasts, which only Windows knows at first.
    fn get_or_load_scheduled_tags(&mut self) -> Result<&mut HashSet<String>> {
        if self.scheduled.is_none() {
            let tags = self
                .read_our_scheduled_toasts()?
                .iter()
                .filter_map(|toast| toast.Tag().ok())
                .map(|tag| tag.to_string_lossy())
                .collect();
            self.scheduled = Some(tags);
        }
        Ok(self.scheduled.get_or_insert_with(HashSet::new))
    }

    fn read_our_scheduled_toasts(&self) -> Result<Vec<ScheduledToastNotification>> {
        let toasts = self.notifier.GetScheduledToastNotifications()?;
        Ok(toasts
            .into_iter()
            .filter(|toast| toast.Group().is_ok_and(|group| group == self.group))
            .collect())
    }

    /// The crate's toasts in Notification Center right now.
    fn read_our_history(&self) -> Result<Vec<ToastNotification>> {
        let toasts = if self.identity.packaged {
            self.history.GetHistory()?
        } else {
            self.history.GetHistoryWithId(&self.identity.aumid)?
        };
        Ok(toasts
            .into_iter()
            .filter(|toast| toast.Group().is_ok_and(|group| group == self.group))
            .collect())
    }

    fn is_showing(&self, tag: &str) -> Result<bool> {
        Ok(self
            .read_our_history()?
            .iter()
            .any(|toast| toast.Tag().is_ok_and(|toast_tag| toast_tag == tag)))
    }
}

/// Drops the reference that kept `toast`'s events coming, unless a newer toast took its tag.
fn drop_shown(toast: Option<ToastNotification>) {
    let Some(toast) = toast else {
        return;
    };
    dispatch::submit(move || {
        let Ok(tag) = toast.Tag() else {
            return;
        };
        STATE.with_borrow_mut(|state| {
            let Some(state) = state else {
                return;
            };
            let tag = tag.to_string_lossy();
            if state.shown.get(&tag) == Some(&toast) {
                state.shown.remove(&tag);
            }
        });
    });
}

/// When a toast with a timeout leaves Notification Center, counted `from` the time it shows.
/// Persistent toasts never do, and a timeout past the end of time is none at all.
fn get_expiration(options: &NotificationOptions, from: SystemTime) -> Option<IReference<DateTime>> {
    let timeout = options.timeout.filter(|_| !options.persistent)?;
    let time = from.checked_add(timeout)?;
    PropertyValue::CreateDateTime(to_datetime(time))
        .and_then(|value| value.cast())
        .ok()
}

/// The data a progress toast's bar reads from.
fn build_progress_data(progress: Progress, sequence: u32) -> Result<NotificationData> {
    let data = NotificationData::new()?;
    data.SetSequenceNumber(sequence)?;
    let values = data.Values()?;
    values.Insert(
        h!("progressValue"),
        &HSTRING::from(toast_xml::format_progress_value(progress)),
    )?;
    // No status line, but the binding needs the key.
    values.Insert(h!("progressStatus"), &HSTRING::new())?;
    Ok(data)
}

/// WinRT's time: 100 ns ticks since 1601, saturating rather than overflowing.
fn to_datetime(time: SystemTime) -> DateTime {
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    let ticks = time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_nanos() / 100).unwrap_or(i64::MAX)
    });
    DateTime {
        UniversalTime: UNIX_EPOCH_TICKS.saturating_add(ticks),
    }
}

pub(super) fn parse_xml_document(xml: &str) -> Result<XmlDocument> {
    let document = XmlDocument::new()?;
    document.LoadXml(&HSTRING::from(xml))?;
    Ok(document)
}
