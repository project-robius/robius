//! Splitting a notification (the parent) into one notification per message (its children), for
//! the backends that show conversations that way. Plans and tracking only run in OS thread jobs.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    iter,
    path::Path,
};

use crate::{
    hash_fnv1a, keep_first_error,
    notification::{ActionKind, MessageLayout, NotificationOptions, MESSAGE_ID_SEPARATOR},
    Message, Result, SemanticAction,
};

thread_local! {
    /// The children we know were posted, so a show won't repost one the user dismissed.
    /// The key is a parent's id, and the value is the ids of its children.
    static TRACKED: RefCell<HashMap<String, HashSet<String>>> = RefCell::new(HashMap::new());
}

/// A notification of the parent's the OS has: one of its children, or one with exactly its id.
pub(crate) struct Listed {
    pub(crate) id: String,
    /// Showing, rather than waiting for its scheduled time.
    pub(crate) is_delivered: bool,
    /// The fingerprint stored with it, if there's one that decodes.
    pub(crate) fingerprint: Option<u64>,
}

/// A child for the backend to post, replacing any notification with its id.
pub(crate) struct Post {
    /// Just its message, laid out as one notification.
    pub(crate) options: NotificationOptions,
    /// For the backend to store with it, so a later show can tell whether it changed.
    pub(crate) fingerprint: u64,
    /// No sound and no banner.
    pub(crate) is_quiet: bool,
    /// It shows already, and is only posted again to end up on top of an older one.
    #[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
    pub(crate) is_only_for_order: bool,
}

/// One thing a split show has the backend do.
pub(crate) enum Step<'a> {
    /// Remove the delivered or pending notification with this id.
    Remove(&'a str),
    Post(&'a Post),
}

/// What a split show does: its removals, then its posts, oldest message first.
#[must_use = "a plan does nothing until it runs"]
pub(crate) struct Plan {
    parent_id: String,
    /// The children this show keeps tracking, to which `run` adds the ones it posts.
    tracked: HashSet<String>,
    removals: Vec<String>,
    posts: Vec<Post>,
}

impl Plan {
    /// Has `run_step` do every step, even after one fails, and returns the first error. A post
    /// that fails isn't tracked. An image a post can't read fails the plan before any step runs.
    pub(crate) fn run(self, mut run_step: impl FnMut(Step<'_>) -> Result<()>) -> Result<()> {
        let Self {
            parent_id,
            mut tracked,
            removals,
            posts,
        } = self;
        // Each post has the parent's image, so if it can't be read every post would fail after
        // the removals had run. Messages' pictures that can't be used are already left out.
        let images: HashSet<&Path> = posts
            .iter()
            .filter_map(|post| post.options.image.as_deref())
            .collect();
        for image in images {
            crate::check_readable_file(image)?;
        }
        let mut results: Vec<Result<()>> = removals
            .iter()
            .map(|id| run_step(Step::Remove(id)))
            .collect();
        for post in &posts {
            let result = run_step(Step::Post(post));
            if result.is_ok() {
                tracked.insert(post.options.id.clone());
            }
            results.push(result);
        }
        TRACKED.with_borrow_mut(|all_tracked| {
            if tracked.is_empty() {
                all_tracked.remove(&parent_id);
            } else {
                all_tracked.insert(parent_id, tracked);
            }
        });
        keep_first_error(results)
    }
}

/// How a show finds a child it's about to show.
enum Status {
    /// Showing, just as it would be posted now.
    Unchanged,
    /// Showing, with something else in it.
    Changed,
    /// Gone though it was posted, so the user or the OS removed it.
    Dismissed,
    /// Pending, or never posted as far as we can tell.
    New,
}

/// The plan for showing `options`, which split, given what the OS has of them in `listed`. Any
/// other notifications in `listed` are left alone.
pub(crate) fn plan_show(options: &NotificationOptions, listed: &[Listed]) -> Plan {
    let parent_id = options.id.clone();
    let listed: Vec<&Listed> = listed
        .iter()
        .filter(|listed| {
            listed.id == parent_id || is_message_notification_of(&listed.id, &parent_id)
        })
        .collect();
    let was_tracked = TRACKED
        .with_borrow(|all_tracked| all_tracked.get(&parent_id).cloned())
        .unwrap_or_default();

    let template = build_template(options);
    let children: Vec<NotificationOptions> = options
        .messages
        .iter()
        .filter_map(|message| build_child(options, &template, message))
        .collect();

    let mut removals: Vec<String> = Vec::new();
    for listed in &listed {
        let is_still_shown = children.iter().any(|child| child.id == listed.id);
        if !is_still_shown && !removals.contains(&listed.id) {
            removals.push(listed.id.clone());
        }
    }

    let statuses: Vec<(u64, Status)> = children
        .iter()
        .map(|child| {
            let fingerprint = get_fingerprint(child);
            let delivered = listed
                .iter()
                .find(|listed| listed.is_delivered && listed.id == child.id);
            let is_pending = listed
                .iter()
                .any(|listed| !listed.is_delivered && listed.id == child.id);
            let status = match delivered {
                Some(delivered) if delivered.fingerprint == Some(fingerprint) => Status::Unchanged,
                Some(_) => Status::Changed,
                None if !is_pending && was_tracked.contains(&child.id) => Status::Dismissed,
                None => Status::New,
            };
            (fingerprint, status)
        })
        .collect();
    // Children showing from an earlier run count too, so one the user dismisses stays gone.
    let tracked = children
        .iter()
        .zip(&statuses)
        .filter(|(child, (_, status))| {
            matches!(status, Status::Unchanged | Status::Changed) || was_tracked.contains(&child.id)
        })
        .map(|(child, _)| child.id.clone())
        .collect();

    let mut posts = Vec::new();
    // Replace-only shows nothing once nothing of the parent's is left to replace.
    if !options.replace_only || !listed.is_empty() {
        let may_alert = !options.alerts_once() || !listed.iter().any(|listed| listed.is_delivered);
        let newest_new = statuses
            .iter()
            .rposition(|(_, status)| matches!(status, Status::New));
        let first_posted = statuses
            .iter()
            .position(|(_, status)| matches!(status, Status::Changed | Status::New));
        for (i, (child, (fingerprint, status))) in children.into_iter().zip(statuses).enumerate() {
            let (is_quiet, is_only_for_order) = match status {
                Status::New => (!may_alert || Some(i) != newest_new, false),
                Status::Changed => (true, false),
                // Posted again after an older one, so the newest message still ends up on top.
                Status::Unchanged if first_posted.is_some_and(|first| first < i) => (true, true),
                Status::Unchanged | Status::Dismissed => continue,
            };
            posts.push(Post {
                options: child,
                fingerprint,
                is_quiet,
                is_only_for_order,
            });
        }
    }
    Plan {
        parent_id,
        tracked,
        removals,
        posts,
    }
}

/// The child that shows `options`' newest message, and its fingerprint, as a plan would post it.
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
pub(crate) fn build_newest_message_notification(
    options: &NotificationOptions,
) -> Option<(NotificationOptions, u64)> {
    let child = build_child(options, &build_template(options), options.newest_message()?)?;
    let fingerprint = get_fingerprint(&child);
    Some((child, fingerprint))
}

/// `options` without their messages, which each child starts from.
fn build_template(options: &NotificationOptions) -> NotificationOptions {
    NotificationOptions {
        messages: Vec::new(),
        ..options.clone()
    }
}

/// The child that shows `message` of `options`, made from their `template`; `None` for a message
/// without an id.
fn build_child(
    options: &NotificationOptions,
    template: &NotificationOptions,
    message: &Message,
) -> Option<NotificationOptions> {
    Some(NotificationOptions {
        id: get_message_notification_id(&options.id, message.id.as_deref()?),
        metadata: options.get_message_metadata(message),
        messages: vec![message.clone()],
        message_layout: MessageLayout::Combined,
        timestamp: Some(message.timestamp),
        // The plan applies these to the parent as a whole.
        only_alert_once: false,
        replace_only: false,
        reports_dismissal: false,
        progress: None,
        progress_generation: 0,
        ..template.clone()
    })
}

/// Stops tracking `id`'s children, or `id` alone when it's a child. `cancel` does this itself, so
/// a backend only needs it for what it removes on its own.
pub(crate) fn remove_tracked(id: &str) {
    TRACKED.with_borrow_mut(|all_tracked| match id.split_once(MESSAGE_ID_SEPARATOR) {
        None => {
            all_tracked.remove(id);
        }
        Some((parent_id, _)) => {
            if let Some(tracked) = all_tracked.get_mut(parent_id) {
                tracked.remove(id);
                if tracked.is_empty() {
                    all_tracked.remove(parent_id);
                }
            }
        }
    });
}

/// Stops tracking every child, which `cancel_all` does before the backend's.
pub(crate) fn clear_tracked() {
    TRACKED.with_borrow_mut(HashMap::clear);
}

/// The id of the child that shows the message with `message_id`.
pub(crate) fn get_message_notification_id(parent_id: &str, message_id: &str) -> String {
    format!("{parent_id}{MESSAGE_ID_SEPARATOR}{message_id}")
}

/// A child's parent's id, and any other `id` as it is.
pub(crate) fn get_parent_id(id: &str) -> &str {
    id.split_once(MESSAGE_ID_SEPARATOR)
        .map_or(id, |(parent_id, _)| parent_id)
}

/// Whether `id` is one of `parent_id`'s children.
pub(crate) fn is_message_notification_of(id: &str, parent_id: &str) -> bool {
    id.split_once(MESSAGE_ID_SEPARATOR)
        .is_some_and(|(id_parent, _)| id_parent == parent_id)
}

/// `ids` as the app knows them: each child's as its parent's, once, in the order they first come.
pub(crate) fn get_parent_ids(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .map(|mut id| {
            id.truncate(get_parent_id(&id).len());
            id
        })
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// A fingerprint as the backends store it: 16 hex digits.
pub(crate) fn encode_fingerprint(fingerprint: u64) -> String {
    format!("{fingerprint:016x}")
}

/// Reads what [`encode_fingerprint`] wrote; text that isn't 16 hex digits gives `None`.
pub(crate) fn decode_fingerprint(text: &str) -> Option<u64> {
    if text.len() != 16 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(text, 16).ok()
}

/// A hash of what a child shows and does, so a later show can tell whether it changed.
fn get_fingerprint(child: &NotificationOptions) -> u64 {
    let flag = |is_set: bool| Cow::Borrowed(if is_set { "1" } else { "0" });
    let mut fields: Vec<Cow<'_, str>> = vec![
        child.display_title().unwrap_or_default().into(),
        child.display_subtitle().unwrap_or_default().into(),
        child.display_body().unwrap_or_default().into(),
        // Each list starts with its length, so no item can pass for one of the next list's.
        child.metadata.len().to_string().into(),
    ];
    for (key, value) in &child.metadata {
        fields.extend([key.into(), value.into()]);
    }
    fields.push(child.actions.len().to_string().into());
    for action in &child.actions {
        let kind = match action.kind {
            ActionKind::Button => "button",
            ActionKind::Reply => "reply",
        };
        let semantic_action = match action.semantic_action {
            None => "",
            Some(SemanticAction::MarkAsRead) => "mark-as-read",
            Some(SemanticAction::Delete) => "delete",
            Some(SemanticAction::Archive) => "archive",
            Some(SemanticAction::Mute) => "mute",
            Some(SemanticAction::Unmute) => "unmute",
        };
        fields.extend([
            action.id.as_str().into(),
            action.title.as_str().into(),
            kind.into(),
            action.placeholder.as_deref().unwrap_or_default().into(),
            flag(action.destructive),
            flag(action.foreground),
            flag(action.authentication_required),
            semantic_action.into(),
        ]);
    }
    if let Some(conversation) = &child.conversation {
        fields.extend([
            conversation.id.as_str().into(),
            conversation.name.as_str().into(),
            flag(conversation.group_conversation),
            conversation
                .icon
                .as_deref()
                .map_or("".into(), Path::to_string_lossy),
        ]);
    }
    for message in &child.messages {
        fields.extend([
            message.sender.id.as_str().into(),
            message.sender.name.as_str().into(),
            message
                .sender
                .icon
                .as_deref()
                .map_or("".into(), Path::to_string_lossy),
        ]);
    }
    // The picture it shows, so one without a message's picture hashes the parent's as it always
    // did, and its fingerprint stays as it was posted.
    fields.extend([
        child
            .display_image()
            .map_or("".into(), Path::to_string_lossy),
        child.group.as_deref().unwrap_or_default().into(),
    ]);
    // A NUL ends each field, so shifted boundaries can't collide.
    hash_fnv1a(
        fields
            .iter()
            .flat_map(|field| field.bytes().chain(iter::once(0))),
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, time::SystemTime};

    use super::*;
    use crate::{Action, Conversation, Error, Message, Notification, Person};

    /// The plan for showing `id`'s two messages with `image` while `id` shows combined, which
    /// the plan removes first.
    fn plan_with_image(id: &str, image: PathBuf) -> Plan {
        let sender = Person::new("p", "Pat");
        let message = |message_id: &str| {
            Message::new(sender.clone(), "Hi", SystemTime::UNIX_EPOCH).set_id(message_id)
        };
        let options = Notification::new()
            .set_id(id)
            .set_conversation(Conversation::new("c", "Chat"))
            .add_message(message("m1"))
            .add_message(message("m2"))
            .set_message_layout(MessageLayout::Native)
            .set_image(image)
            .options;
        let listed = [Listed {
            id: id.to_owned(),
            is_delivered: true,
            fingerprint: None,
        }];
        plan_show(&options, &listed)
    }

    /// Runs `plan` with steps that succeed, returning the steps and what `run` returned.
    fn run_plan(plan: Plan) -> (Vec<String>, Result<()>) {
        let mut steps = Vec::new();
        let result = plan.run(|step| {
            steps.push(match step {
                Step::Remove(id) => format!("remove {id}"),
                Step::Post(post) => format!("post {}", post.options.id),
            });
            Ok(())
        });
        (steps, result)
    }

    #[test]
    fn unreadable_image_runs_no_step() {
        let folder = format!("robius-notifications-split-missing-{}", std::process::id());
        let image = std::env::temp_dir().join(folder).join("image.png");
        let tracked = HashSet::from([get_message_notification_id("unreadable", "gone")]);
        TRACKED.with_borrow_mut(|all_tracked| {
            all_tracked.insert("unreadable".to_owned(), tracked.clone());
        });

        let (steps, result) = run_plan(plan_with_image("unreadable", image));
        assert!(matches!(result, Err(Error::Io(_))));
        assert!(steps.is_empty(), "{steps:?}");
        let still_tracked =
            TRACKED.with_borrow(|all_tracked| all_tracked.get("unreadable").cloned());
        assert_eq!(still_tracked, Some(tracked));
    }

    #[test]
    fn readable_image_runs_every_step() {
        let name = format!("robius-notifications-split-image-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let image = folder.join("image.png");
        fs::write(&image, b"\x89PNG").unwrap();

        let (steps, result) = run_plan(plan_with_image("readable", image));
        let _ = fs::remove_dir_all(&folder);
        assert!(result.is_ok());
        let m1 = get_message_notification_id("readable", "m1");
        let m2 = get_message_notification_id("readable", "m2");
        let expected = [
            "remove readable".to_owned(),
            format!("post {m1}"),
            format!("post {m2}"),
        ];
        assert_eq!(steps, expected);
        let tracked = TRACKED.with_borrow(|all_tracked| all_tracked.get("readable").cloned());
        assert_eq!(tracked, Some(HashSet::from([m1, m2])));
    }

    /// The options for showing `id`'s messages with `message_ids`, oldest first, as one
    /// notification each.
    fn build_options(id: &str, message_ids: &[&str]) -> NotificationOptions {
        let sender = Person::new("p", "Pat");
        let mut notification = Notification::new()
            .set_id(id)
            .set_conversation(Conversation::new("c", "Chat"))
            .set_message_layout(MessageLayout::Native);
        for &message_id in message_ids {
            let text = format!("Message {message_id}");
            let message = Message::new(sender.clone(), text, SystemTime::UNIX_EPOCH);
            notification = notification.add_message(message.set_id(message_id));
        }
        notification.options
    }

    /// Shows `options` on an OS that has `listed`, which the steps change as a backend's would,
    /// and returns what each step did. Unlike `run_plan`, it adds "quietly" after a quiet post,
    /// so a bare "post" here alerts.
    fn run_show(options: &NotificationOptions, listed: &mut Vec<Listed>) -> Vec<String> {
        let mut steps = Vec::new();
        let plan = plan_show(options, listed);
        plan.run(|step| {
            steps.push(match step {
                Step::Remove(id) => {
                    listed.retain(|listed| listed.id != id);
                    format!("remove {id}")
                }
                Step::Post(post) => {
                    let id = &post.options.id;
                    listed.retain(|listed| listed.id != *id);
                    listed.push(Listed {
                        id: id.clone(),
                        is_delivered: true,
                        fingerprint: Some(post.fingerprint),
                    });
                    let quietly = if post.is_quiet { " quietly" } else { "" };
                    format!("post {id}{quietly}")
                }
            });
            Ok(())
        })
        .unwrap();
        steps
    }

    // Recorded before messages had pictures, so what's showing from before doesn't repost.
    #[test]
    fn message_without_a_picture_keeps_its_fingerprint() {
        let sender = Person::new("p", "Pat").set_icon("/avatars/pat.png");
        let options = Notification::new()
            .set_id("golden")
            .set_conversation(
                Conversation::new("c", "Chat")
                    .set_icon("/avatars/chat.png")
                    .set_group_conversation(true),
            )
            .set_message_layout(MessageLayout::Native)
            .set_image("/pictures/picture.png")
            .set_group("g")
            .add_metadata("k", "v")
            .add_action(Action::reply("reply", "Reply").set_placeholder("Type"))
            .add_message(Message::new(sender.clone(), "Hi", SystemTime::UNIX_EPOCH).set_id("m1"))
            .add_message(Message::new(sender, "Bye", SystemTime::UNIX_EPOCH).set_id("m2"))
            .options;
        let fingerprints: Vec<u64> = plan_show(&options, &[])
            .posts
            .iter()
            .map(|post| post.fingerprint)
            .collect();
        assert_eq!(fingerprints, [0x1619_3087_754a_bd49, 0xfa0b_0abc_7e0a_69ec]);
    }

    #[test]
    fn changed_message_picture_reposts_its_message_quietly() {
        let mut options = build_options("pictures", &["m1", "m2"]);
        let mut listed = Vec::new();
        run_show(&options, &mut listed);
        let m2 = get_message_notification_id("pictures", "m2");
        // The fingerprint goes by path, so these files needn't be there.
        for image in [Some("first.png"), Some("second.png"), None] {
            options.messages[1].image = image.map(PathBuf::from);
            let steps = run_show(&options, &mut listed);
            assert_eq!(steps, [format!("post {m2} quietly")], "{image:?}");
        }
    }

    #[test]
    fn notification_image_change_leaves_messages_with_their_own_picture() {
        let name = format!("robius-notifications-split-images-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let [first, second] = ["first.png", "second.png"].map(|name| folder.join(name));
        for image in [&first, &second] {
            fs::write(image, b"\x89PNG").unwrap();
        }
        let mut options = build_options("own-pictures", &["m1", "m2"]);
        options.messages[0].image = Some(PathBuf::from("own.png"));
        options.image = Some(first);
        let mut listed = Vec::new();
        run_show(&options, &mut listed);
        options.image = Some(second);
        let steps = run_show(&options, &mut listed);
        let _ = fs::remove_dir_all(&folder);
        // Only m2 shows the notification's image.
        let m2 = get_message_notification_id("own-pictures", "m2");
        assert_eq!(steps, [format!("post {m2} quietly")]);
    }

    #[test]
    fn fingerprints_round_trip_and_malformed_text_is_rejected() {
        assert_eq!(encode_fingerprint(0xab), "00000000000000ab");
        for fingerprint in [0, 1, 0x0123_4567_89ab_cdef, u64::MAX] {
            let text = encode_fingerprint(fingerprint);
            assert_eq!(decode_fingerprint(&text), Some(fingerprint), "{text:?}");
        }
        // `u64::from_str_radix` would take a leading '+'.
        let invalid = [
            "",
            "123456789abcdef",
            "0123456789abcdef0",
            "0123456789abcdeg",
            "+123456789abcdef",
        ];
        for text in invalid {
            assert_eq!(decode_fingerprint(text), None, "{text:?}");
        }
    }

    #[test]
    fn child_ids_map_back_to_their_parent() {
        let child = get_message_notification_id("chat", "m1");
        assert_eq!(get_parent_id(&child), "chat");
        assert_eq!(get_parent_id("chat"), "chat");
        assert!(is_message_notification_of(&child, "chat"));
        // The whole parent id has to match, not just a prefix.
        assert!(!is_message_notification_of(&child, "cha"));
        assert!(!is_message_notification_of("chat", "chat"));
        // In the order they last come instead, a would go before b.
        let ids = [
            get_message_notification_id("b", "1"),
            "a".to_owned(),
            get_message_notification_id("a", "3"),
            get_message_notification_id("b", "2"),
        ];
        assert_eq!(get_parent_ids(ids), ["b", "a"]);
    }

    #[test]
    fn first_show_posts_oldest_first_and_alerts_only_for_the_newest() {
        let options = build_options("first", &["m1", "m2", "m3"]);
        let steps = run_show(&options, &mut Vec::new());
        let [m1, m2, m3] = ["m1", "m2", "m3"].map(|id| get_message_notification_id("first", id));
        let expected = [
            format!("post {m1} quietly"),
            format!("post {m2} quietly"),
            format!("post {m3}"),
        ];
        assert_eq!(steps, expected);
    }

    #[test]
    fn identical_repeat_does_nothing() {
        let options = build_options("repeat", &["m1", "m2"]);
        let mut listed = Vec::new();
        run_show(&options, &mut listed);
        let steps = run_show(&options, &mut listed);
        assert!(steps.is_empty(), "{steps:?}");
    }

    #[test]
    fn dismissed_child_stays_gone_while_a_newer_message_alerts() {
        let [m1, m3] = ["m1", "m3"].map(|id| get_message_notification_id("dismissed", id));
        let mut listed = Vec::new();
        run_show(&build_options("dismissed", &["m1", "m2"]), &mut listed);
        // The user dismisses m1.
        listed.retain(|listed| listed.id != m1);
        let options = build_options("dismissed", &["m1", "m2", "m3"]);
        let steps = run_show(&options, &mut listed);
        assert_eq!(steps, [format!("post {m3}")]);
    }

    #[test]
    fn stale_children_and_the_parent_are_removed_and_nothing_else() {
        let [m1, m3] = ["m1", "m3"].map(|id| get_message_notification_id("stale", id));
        let mut listed = Vec::new();
        run_show(&build_options("stale", &["m1", "m2", "m3"]), &mut listed);
        // The parent shown combined, and a child of a parent whose id starts the same.
        let other_ids = [
            "stale".to_owned(),
            get_message_notification_id("stale-other", "m1"),
        ];
        listed.extend(other_ids.map(|id| Listed {
            id,
            is_delivered: true,
            fingerprint: None,
        }));
        let mut steps = run_show(&build_options("stale", &["m2"]), &mut listed);
        // Removals come in the order the OS listed them, so compare them sorted.
        steps.sort();
        let expected = [
            "remove stale".to_owned(),
            format!("remove {m1}"),
            format!("remove {m3}"),
        ];
        assert_eq!(steps, expected);
    }
}
