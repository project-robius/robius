use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

/// An ongoing chat (one person or a group) that notifications belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) icon: Option<PathBuf>,
    pub(crate) group_conversation: bool,
}

impl Conversation {
    /// A conversation with a stable `id` (e.g. a room id) and a display `name`.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            icon: None,
            group_conversation: false,
        }
    }

    /// Sets its avatar from an image file, with any extension or none.
    #[must_use]
    pub fn set_icon<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.icon = Some(path.as_ref().to_owned());
        self
    }

    /// Marks it as a group chat rather than a one-to-one chat.
    #[must_use]
    pub fn set_group_conversation(mut self, group_conversation: bool) -> Self {
        self.group_conversation = group_conversation;
        self
    }
}

/// Someone who sends messages in a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) icon: Option<PathBuf>,
}

impl Person {
    /// A person with a stable `id` (e.g. a user id) and a display `name`.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            icon: None,
        }
    }

    /// Sets their avatar from an image file, with any extension or none.
    #[must_use]
    pub fn set_icon<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.icon = Some(path.as_ref().to_owned());
        self
    }
}

/// One message in a conversation notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub(crate) sender: Person,
    pub(crate) text: String,
    pub(crate) timestamp: SystemTime,
    pub(crate) id: Option<String>,
    pub(crate) metadata: Vec<(String, String)>,
    pub(crate) image: Option<PathBuf>,
}

impl Message {
    /// A message `sender` sent at `timestamp`.
    pub fn new(sender: Person, text: impl Into<String>, timestamp: SystemTime) -> Self {
        Self {
            sender,
            text: text.into(),
            timestamp,
            id: None,
            metadata: Vec::new(),
            image: None,
        }
    }

    /// Sets a stable id (e.g. an event id), which `MessageLayout::Native` needs.
    #[must_use]
    pub fn set_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Attaches a key-value pair that interactions with this message get, on top of the
    /// notification's metadata. A notification that combines messages carries its newest one's,
    /// with [`Notification::add_combined_metadata`](crate::Notification::add_combined_metadata) on
    /// top.
    #[must_use]
    pub fn add_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.push((key.into(), value.into()));
        self
    }

    /// Attaches a picture to this message, like the photo an image message carries. It shows with
    /// the message where the platform can (see the README), and one that can't be used is left out.
    #[must_use]
    pub fn set_image<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.image = Some(path.as_ref().to_owned());
        self
    }
}
