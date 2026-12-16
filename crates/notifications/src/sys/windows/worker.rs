//! What the OS thread keeps about this app's toasts, and every toast job that needs it.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    check_readable_file,
    completion::Completion,
    dispatch,
    interaction::{self, Interaction, InteractionKind},
    notification::NotificationOptions,
    show::{self, ReplyUpdateOptions},
    split::{self, Listed, Step},
    Error, Progress, Result, Urgency,
};

/// Every toast of the crate's goes in this group, and its tag tells it apart within it.
const GROUP: &str = "robius";
/// The first build that takes `scenario="urgent"`.
const URGENT_SCENARIO_BUILD: u32 = 22546;
/// How long a picture copy handed to a toast stays, even while Windows doesn't list that toast.
const RECENT_COPY_TIME: Duration = Duration::from_secs(60);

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
    /// Ids that can't be their own tag, by the hashed tag they got.
    long_tags: HashMap<String, String>,
    /// Each progress toast's last data sequence number, which an update has to exceed.
    progress: HashMap<String, u32>,
    /// Toasts with in-process event handlers, kept alive so their events keep coming.
    shown: HashMap<String, ToastNotification>,
    /// Whether this Windows takes `scenario="urgent"`.
    urgent_scenario: bool,
    /// Where pictures whose names don't say their type get copies that do.
    copy_folder: Option<PathBuf>,
    /// When each copy, by name, was last handed to a toast, for the last `RECENT_COPY_TIME`.
    recent_copies: HashMap<String, Instant>,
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
            shown: HashMap::new(),
            urgent_scenario: version.dwBuildNumber >= URGENT_SCENARIO_BUILD,
            copy_folder: identity::get_app_folder(identity.packaged, &identity.aumid)
                .map(|folder| folder.join(images::FOLDER)),
            recent_copies: HashMap::new(),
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
        // An image that can't be read fails it even when nothing would show, so the app hears of
        // it, as on the other platforms. A notice has already left out such an image.
        if let Some(image) = &options.image {
            check_readable_file(image)?;
        }
        if options.splits_messages() {
            return self.show_messages(options);
        }
        let tag = toast_xml::get_tag(&options.id);
        // Read once, for the cleanup, the check below and removing the scheduled toast this
        // replaces, and before the history, so a toast that shows in between is in one of them.
        let scheduled = self.read_our_scheduled_toasts();
        // This replaces the message toasts of a split show of its id, which count as it showing.
        let shown = match self.read_shown() {
            Ok(shown) => {
                // Toasts that left without an event, like one clicked through COM, lose what's
                // kept for them here.
                if let Ok(scheduled) = &scheduled {
                    self.remove_gone_toast_entries(&shown, scheduled);
                }
                shown
            }
            Err(error) if !options.replace_only => {
                log_warn!("couldn't look for the message toasts that {tag} replaces: {error}");
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        let is_showing = shown
            .iter()
            .any(|toast| toast.tag == tag || toast.is_message_of(&options.id));
        let scheduled = match scheduled {
            Ok(scheduled) => scheduled,
            Err(error) if options.replace_only && !is_showing => return Err(error),
            Err(error) => {
                log_warn!("couldn't look for the scheduled toast that {tag} replaces: {error}");
                Vec::new()
            }
        };
        // A toast scheduled by any of the app's processes counts while it's still waiting to show.
        if options.replace_only
            && !is_showing
            && !scheduled
                .iter()
                .any(|toast| toast.Tag().is_ok_and(|toast_tag| toast_tag == tag))
        {
            return Ok(());
        }
        let message_tags: Vec<String> = shown
            .into_iter()
            .filter(|toast| toast.is_message_of(&options.id))
            .map(|toast| toast.tag)
            .collect();
        match options.scheduled_time {
            Some(time) => self.schedule(options, &tag, time, is_showing, &message_tags, &scheduled),
            None => self.show_now(options, &tag, is_showing, &message_tags, &scheduled),
        }
    }

    pub(super) fn update_progress(&mut self, options: &NotificationOptions) -> Result<()> {
        let Some(progress) = options.progress else {
            return Ok(());
        };
        let tag = toast_xml::get_tag(&options.id);
        // Dropped until the time of its latest show, if that's still scheduled, as the README
        // says, so the fallback below can't show the scheduled toast early. After that time it
        // isn't early, so no read is spent on it.
        if options
            .scheduled_time
            .is_some_and(|time| time > SystemTime::now())
            && self.is_scheduled(&tag)?
        {
            return Ok(());
        }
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
            self.leave_out_unusable_image(&mut options);
            return self.show_toast(&options, &tag, true, None);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self, id: &str) -> Result<()> {
        let removed = self.remove_toast(&toast_xml::get_tag(id));
        // Its message toasts go too, which Notification Center still has after a restart.
        let removed_messages = self.read_shown().and_then(|shown| {
            let messages = shown.iter().filter(|toast| toast.is_message_of(id));
            keep_first_error(messages.map(|toast| {
                // Only what we remove, so after a reply one the user dismissed stays gone.
                if let Some(message_id) = &toast.id {
                    split::remove_tracked(message_id);
                }
                self.remove_shown(&toast.tag)
            }))
        });
        keep_first_error([removed, removed_messages])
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
        let shown = update.notice.map_or(Ok(()), |mut notice| {
            self.leave_out_unusable_image(&mut notice);
            self.show(&notice)
        });
        keep_first_error([removed, shown])
    }

    pub(super) fn read_active_ids(&mut self) -> Result<Vec<String>> {
        let shown = self.read_shown()?;
        let scheduled = self.read_our_scheduled_toasts().unwrap_or_default();
        self.remove_gone_toast_entries(&shown, &scheduled);
        Ok(split::get_parent_ids(
            shown.into_iter().filter_map(|toast| toast.id),
        ))
    }

    /// Shows each of `options`' messages as a toast of its own, changing only what changed.
    fn show_messages(&mut self, options: &NotificationOptions) -> Result<()> {
        let tag = toast_xml::get_tag(&options.id);
        let shown = self.read_shown()?;
        // One read serves the cleanup, the plan and removing the parent's scheduled toast.
        let scheduled = self.read_our_scheduled_toasts();
        self.remove_gone_toast_entries(&shown, scheduled.as_deref().unwrap_or_default());
        let mut listed: Vec<Listed> = shown
            .into_iter()
            .filter_map(|toast| {
                let id = if toast.tag == tag {
                    options.id.clone()
                } else {
                    toast
                        .id
                        .filter(|id| split::is_message_notification_of(id, &options.id))?
                };
                Some(Listed {
                    id,
                    is_delivered: true,
                    fingerprint: read_launch_arguments(&toast.toast)
                        .and_then(|arguments| arguments.fingerprint),
                })
            })
            .collect();
        let scheduled = scheduled?;
        if scheduled
            .iter()
            .any(|toast| toast.Tag().is_ok_and(|toast_tag| toast_tag == tag))
        {
            listed.push(Listed {
                id: options.id.clone(),
                is_delivered: false,
                fingerprint: None,
            });
        }
        split::plan_show(options, &listed).run(|step| match step {
            // Message toasts are never scheduled.
            Step::Remove(id) if split::is_message_notification_of(id, &options.id) => {
                self.remove_shown(&toast_xml::get_tag(id))
            }
            Step::Remove(id) => {
                let tag = toast_xml::get_tag(id);
                let removed = self.remove_scheduled_in(&scheduled, &tag);
                keep_first_error([removed, self.remove_shown(&tag)])
            }
            Step::Post(post) => {
                let tag = toast_xml::get_tag(&post.options.id);
                self.show_toast(&post.options, &tag, post.is_quiet, Some(post.fingerprint))
            }
        })
    }

    /// Shows `options` right away, in place of the toasts among `scheduled` with its tag and of
    /// the message toasts with `message_tags`.
    fn show_now(
        &mut self,
        options: &NotificationOptions,
        tag: &str,
        is_showing: bool,
        message_tags: &[String],
        scheduled: &[ScheduledToastNotification],
    ) -> Result<()> {
        let quiet = options.alerts_once() && is_showing;
        let toast = self.build_toast(options, tag, quiet, None)?;
        // Removed before it shows, since at the cap of about 20 toasts a new one pushes out the
        // oldest, which may be another conversation's rather than one it replaces.
        self.remove_replaced(&options.id, tag, message_tags, scheduled);
        self.show_built_toast(options, tag, toast)
    }

    fn show_toast(
        &mut self,
        options: &NotificationOptions,
        tag: &str,
        quiet: bool,
        fingerprint: Option<u64>,
    ) -> Result<()> {
        let toast = self.build_toast(options, tag, quiet, fingerprint)?;
        self.show_built_toast(options, tag, toast)
    }

    /// Builds the toast for `options`, so that only handing it to Windows is left.
    fn build_toast(
        &mut self,
        options: &NotificationOptions,
        tag: &str,
        quiet: bool,
        fingerprint: Option<u64>,
    ) -> Result<BuiltToast> {
        let [logo, hero, inline] = self.get_image_uris(options)?;
        let xml = toast_xml::build_toast_xml(
            options,
            fingerprint,
            logo,
            hero,
            inline,
            quiet,
            self.urgent_scenario,
        )?;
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
        Ok(BuiltToast {
            toast,
            sequence,
            has_handlers,
        })
    }

    /// Shows a toast from `build_toast`, then updates what's kept for its tag.
    fn show_built_toast(
        &mut self,
        options: &NotificationOptions,
        tag: &str,
        built: BuiltToast,
    ) -> Result<()> {
        let BuiltToast {
            toast,
            sequence,
            has_handlers,
        } = built;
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
        is_showing: bool,
        message_tags: &[String],
        scheduled: &[ScheduledToastNotification],
    ) -> Result<()> {
        // Windows shows it without us, so as on Apple, what's showing now decides if it's quiet.
        let quiet = options.alerts_once() && is_showing;
        let [logo, hero, inline] = self.get_image_uris(options)?;
        let xml = toast_xml::build_toast_xml(
            options,
            None,
            logo,
            hero,
            inline,
            quiet,
            self.urgent_scenario,
        )?;
        let toast = ScheduledToastNotification::CreateScheduledToastNotification(
            &parse_xml_document(&xml)?,
            to_datetime(time),
        )?;
        toast.SetTag(&HSTRING::from(tag))?;
        toast.SetGroup(&self.group)?;
        if quiet || options.urgency == Some(Urgency::Low) {
            toast.SetSuppressPopup(true)?;
        }
        if let Some(expiration) = get_expiration(options, time) {
            // Older Windows versions don't take one on scheduled toasts, which costs nothing else.
            let _ = toast.SetExpirationTime(&expiration);
        }
        // Removed before it's scheduled, or it would go with every scheduled toast of its tag.
        self.remove_replaced(&options.id, tag, message_tags, scheduled);
        match self.notifier.AddToSchedule(&toast) {
            Ok(()) => {
                if toast_xml::is_hashed(tag) {
                    self.long_tags.insert(tag.to_owned(), options.id.clone());
                }
                Ok(())
            }
            // Its time passed while it was built, so it shows now, with progress data if any.
            Err(_) if time <= SystemTime::now() => {
                let mut options = options.clone();
                options.scheduled_time = None;
                self.show_toast(&options, tag, quiet, None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Leaves out an image the toast couldn't show, so a toast the crate shows on the app's behalf
    /// still shows. The app's own show fails on such an image instead, so the app hears of it.
    fn leave_out_unusable_image(&self, options: &mut NotificationOptions) {
        let Some(image) = &options.image else {
            return;
        };
        if let Err(error) = ToastImage::new(image, self.copy_folder.as_deref()) {
            log_warn!(
                "couldn't use the image of notification {}, so leaving it out: {error}",
                options.id
            );
            options.image = None;
        }
    }

    /// The `file:///` URIs of the toast's avatar, hero picture and inline picture. One whose name
    /// doesn't say its type shows through a copy that does, and an avatar or a message's picture
    /// that can't be read is left out, as is a message's picture of a type a toast doesn't take.
    fn get_image_uris(&mut self, options: &NotificationOptions) -> Result<[Option<String>; 3]> {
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
        // A message's own toast shows its message's picture after the text, and a combined one its
        // newest message's. Only without one does the notification's image show, at the top.
        let inline = options
            .newest_message()
            .and_then(|message| message.image.as_deref())
            .and_then(|image| {
                images::check_type(image)
                    .and_then(|()| ToastImage::new(image, folder))
                    .map_err(|error| {
                        log_warn!(
                            "couldn't use the image of a message of notification {}, so leaving \
                             it out: {error}",
                            options.id
                        )
                    })
                    .ok()
            });
        let hero = match (&inline, options.image.as_deref()) {
            (None, Some(image)) => Some(ToastImage::new(image, folder)?),
            _ => None,
        };
        let images = [logo, hero, inline];
        let needs_copying = images
            .iter()
            .flatten()
            .any(|image| image.copy_from.is_some());
        // Windows may not list a toast that shows yet, like one a split show posted just before
        // this, so the copies handed to toasts lately count as shown.
        let now = Instant::now();
        self.recent_copies
            .retain(|_, handed_out| now.duration_since(*handed_out) < RECENT_COPY_TIME);
        // Copies no toast shows anymore go before a new one comes, so they never pile up.
        if let Some(folder) = folder.filter(|_| needs_copying) {
            let keep: Vec<&str> = images
                .iter()
                .flatten()
                .filter_map(|image| image.path.file_name()?.to_str())
                .chain(self.recent_copies.keys().map(String::as_str))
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
            // A copy, once written, counts as shown from now.
            if folder.is_some_and(|folder| path.parent() == Some(folder)) {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    self.recent_copies.insert(name.to_owned(), now);
                }
            }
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

    /// Removes the toast with `tag`, showing or scheduled, and what's kept for it.
    fn remove_toast(&mut self, tag: &str) -> Result<()> {
        let scheduled = self.remove_scheduled(tag);
        let shown = self.remove_shown(tag);
        keep_first_error([scheduled, shown])
    }

    /// Removes the showing toast with `tag` and what's kept for it, leaving the schedule alone.
    /// Enough for a message toast, which is never scheduled.
    fn remove_shown(&mut self, tag: &str) -> Result<()> {
        let removed = ignore_not_found(if self.identity.packaged {
            self.history
                .RemoveGroupedTag(&HSTRING::from(tag), &self.group)
        } else {
            self.history.RemoveGroupedTagWithId(
                &HSTRING::from(tag),
                &self.group,
                &self.identity.aumid,
            )
        });
        self.long_tags.remove(tag);
        self.progress.remove(tag);
        self.shown.remove(tag);
        removed
    }

    /// Removes what a show of `id` replaces: the message toasts with `message_tags`, their
    /// tracking, and every toast among `scheduled` with `tag`. Called once its toast is built, so a
    /// failed build keeps them.
    fn remove_replaced(
        &mut self,
        id: &str,
        tag: &str,
        message_tags: &[String],
        scheduled: &[ScheduledToastNotification],
    ) {
        for message_tag in message_tags {
            if let Err(error) = self.remove_shown(message_tag) {
                log_warn!("couldn't remove the message toast that {tag} replaces: {error}");
            }
        }
        split::remove_tracked(id);
        if let Err(error) = self.remove_scheduled_in(scheduled, tag) {
            log_warn!("couldn't remove the scheduled toast that {tag} replaces: {error}");
        }
    }

    /// Whether a toast with `tag` waits for its time. Only Windows knows, since any of the app's
    /// processes may have scheduled it.
    fn is_scheduled(&self, tag: &str) -> Result<bool> {
        Ok(self
            .read_our_scheduled_toasts()?
            .iter()
            .any(|toast| toast.Tag().is_ok_and(|toast_tag| toast_tag == tag)))
    }

    /// The crate's toasts in Notification Center, each with its id where that can be told.
    fn read_shown(&mut self) -> Result<Vec<ShownToast>> {
        let mut shown = Vec::new();
        for toast in self.read_our_history()? {
            let Ok(tag) = toast.Tag() else {
                continue;
            };
            let tag = tag.to_string_lossy();
            let id = if !toast_xml::is_hashed(&tag) {
                Some(tag.clone())
            } else if let Some(id) = self.long_tags.get(&tag) {
                Some(id.clone())
            } else {
                // An earlier run's toast, whose arguments still carry its id.
                let id = read_launch_arguments(&toast).map(|arguments| arguments.id);
                if let Some(id) = &id {
                    self.long_tags.insert(tag.clone(), id.clone());
                }
                id
            };
            shown.push(ShownToast { tag, id, toast });
        }
        Ok(shown)
    }

    /// Drops what's kept for toasts that are neither in `shown` nor in `scheduled`, other than
    /// their progress sequence numbers.
    fn remove_gone_toast_entries(
        &mut self,
        shown: &[ShownToast],
        scheduled: &[ScheduledToastNotification],
    ) {
        let mut live_tags: HashSet<String> = shown.iter().map(|toast| toast.tag.clone()).collect();
        live_tags.extend(
            scheduled
                .iter()
                .filter_map(|toast| toast.Tag().ok())
                .map(|tag| tag.to_string_lossy()),
        );
        // Toasts the user removed send us nothing, so this is where their entries go. Sequence
        // numbers stay, since a toast that shows may not be listed yet, and its bar would ignore
        // numbers that started over.
        self.long_tags.retain(|tag, _| live_tags.contains(tag));
        self.shown.retain(|tag, _| live_tags.contains(tag));
    }

    /// Removes the pending scheduled toasts with `tag`, whichever of the app's processes
    /// scheduled them.
    fn remove_scheduled(&self, tag: &str) -> Result<()> {
        self.remove_scheduled_in(&self.read_our_scheduled_toasts()?, tag)
    }

    /// Like `remove_scheduled`, among `scheduled` toasts already read.
    fn remove_scheduled_in(
        &self,
        scheduled: &[ScheduledToastNotification],
        tag: &str,
    ) -> Result<()> {
        for toast in scheduled {
            if toast.Tag().is_ok_and(|toast_tag| toast_tag == tag) {
                ignore_not_found(self.notifier.RemoveFromSchedule(toast))?;
            }
        }
        Ok(())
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

struct ShownToast {
    tag: String,
    /// `None` for a hashed tag whose launch arguments the crate can't read.
    id: Option<String>,
    toast: ToastNotification,
}

impl ShownToast {
    fn is_message_of(&self, id: &str) -> bool {
        self.id
            .as_deref()
            .is_some_and(|own_id| split::is_message_notification_of(own_id, id))
    }
}

/// A toast ready to show, with what's kept for it once it does.
struct BuiltToast {
    toast: ToastNotification,
    /// Its progress data's sequence number, if it has a bar.
    sequence: Option<u32>,
    /// Whether it has in-process event handlers to keep alive.
    has_handlers: bool,
}

fn read_launch_arguments(toast: &ToastNotification) -> Option<toast_xml::Arguments> {
    let launch = toast
        .Content()
        .and_then(|content| content.DocumentElement())
        .and_then(|element| element.GetAttribute(h!("launch")))
        .ok()?;
    toast_xml::decode_arguments(&launch.to_string_lossy())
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
