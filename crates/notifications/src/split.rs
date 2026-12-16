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
    Result, SemanticAction,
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
        // the removals had run.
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

    let template = NotificationOptions {
        messages: Vec::new(),
        ..options.clone()
    };
    let children: Vec<NotificationOptions> = options
        .messages
        .iter()
        .filter_map(|message| {
            Some(NotificationOptions {
                id: get_message_notification_id(&parent_id, message.id.as_deref()?),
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
        })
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
            let is_quiet = match status {
                Status::New => !may_alert || Some(i) != newest_new,
                Status::Changed => true,
                // Posted again after an older one, so the newest message still ends up on top.
                Status::Unchanged if first_posted.is_some_and(|first| first < i) => true,
                Status::Unchanged | Status::Dismissed => continue,
            };
            posts.push(Post {
                options: child,
                fingerprint,
                is_quiet,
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

/// The inverse of [`encode_fingerprint`]; anything else gives `None`.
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
    fields.extend([
        child
            .image
            .as_deref()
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
    use crate::{Conversation, Error, Message, Notification, Person};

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
}
