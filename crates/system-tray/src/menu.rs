/// An entry of a tray icon's menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub(crate) kind: Kind,
    pub(crate) label: String,
    pub(crate) is_enabled: bool,
    pub(crate) is_checked: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An entry to choose, with the id that names it in [`TrayEvent::MenuItem`](crate::TrayEvent::MenuItem).
    Action(String),
    Separator,
    Submenu(Vec<MenuItem>),
}

impl MenuItem {
    /// An entry that the user can choose, which sends a
    /// [`TrayEvent::MenuItem`](crate::TrayEvent::MenuItem) with this `id`.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::with_kind(Kind::Action(id.into()), label.into())
    }

    /// A line between groups of entries.
    pub fn separator() -> Self {
        Self::with_kind(Kind::Separator, String::new())
    }

    /// An entry that opens a menu of its own.
    pub fn submenu(label: impl Into<String>, items: impl IntoIterator<Item = MenuItem>) -> Self {
        Self::with_kind(Kind::Submenu(items.into_iter().collect()), label.into())
    }

    fn with_kind(kind: Kind, label: String) -> Self {
        Self {
            kind,
            label,
            is_enabled: true,
            is_checked: None,
        }
    }

    /// Whether the user can choose it, by default `true`. Otherwise, it's grayed out.
    pub fn enabled(mut self, is_enabled: bool) -> Self {
        self.is_enabled = is_enabled;
        self
    }

    /// Gives it a check mark that's on or off. Choosing it doesn't change the mark by itself, so
    /// set a new menu for that.
    pub fn checked(mut self, is_checked: bool) -> Self {
        self.is_checked = Some(is_checked);
        self
    }
}
