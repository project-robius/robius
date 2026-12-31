//! The icon's menu as `com.canonical.dbusmenu` describes it, which the desktop draws.

use std::collections::{BTreeMap, HashMap};

use zbus::zvariant::Value;

use crate::{menu::Kind, MenuItem};

pub(super) type Properties = HashMap<&'static str, Value<'static>>;
/// An entry's id, its properties, and its own entries, each one a layout too.
pub(super) type Layout = (i32, Properties, Vec<Value<'static>>);

/// The id of the menu itself, whose children are its entries.
pub(super) const ROOT: i32 = 0;

pub(super) struct Menu {
    entries: BTreeMap<i32, Entry>,
    /// Counts up with each new menu.
    pub(super) revision: u32,
    next_id: i32,
}

struct Entry {
    item: MenuItem,
    children: Vec<i32>,
}

impl Menu {
    pub(super) fn new(items: Vec<MenuItem>) -> Self {
        let mut menu = Self {
            entries: BTreeMap::new(),
            revision: 0,
            next_id: ROOT + 1,
        };
        menu.replace(items);
        menu
    }

    /// Replaces the entries. Desktops remember what they read about an id, so each new entry gets
    /// one that wasn't used before.
    pub(super) fn replace(&mut self, items: Vec<MenuItem>) {
        self.revision += 1;
        self.entries.clear();
        let children = self.add(items);
        let item = MenuItem::submenu("", []);
        self.entries.insert(ROOT, Entry { item, children });
    }

    fn add(&mut self, items: Vec<MenuItem>) -> Vec<i32> {
        let mut ids = Vec::with_capacity(items.len());
        for mut item in items {
            let id = self.next_id;
            self.next_id += 1;
            let children = match &mut item.kind {
                Kind::Submenu(items) => self.add(std::mem::take(items)),
                _ => Vec::new(),
            };
            self.entries.insert(id, Entry { item, children });
            ids.push(id);
        }
        ids
    }

    /// The app's id of the entry that the user chose.
    pub(super) fn chosen(&self, id: i32) -> Option<String> {
        match &self.entries.get(&id)?.item.kind {
            Kind::Action(id) => Some(id.clone()),
            _ => None,
        }
    }

    /// The entry with `depth` levels of entries below it, where -1 is all of them.
    pub(super) fn layout(&self, id: i32, depth: i32, names: &[&str]) -> Option<Layout> {
        let children = match depth {
            0 => Vec::new(),
            _ => self
                .entries
                .get(&id)?
                .children
                .iter()
                .filter_map(|&child| self.layout(child, depth - 1, names).map(Value::from))
                .collect(),
        };
        Some((id, self.properties(id, names)?, children))
    }

    /// The properties of the entries in `ids`, or of all entries if that's empty.
    pub(super) fn all_properties(&self, ids: &[i32], names: &[&str]) -> Vec<(i32, Properties)> {
        self.entries
            .keys()
            .filter(|id| ids.is_empty() || ids.contains(id))
            .filter_map(|&id| Some((id, self.properties(id, names)?)))
            .collect()
    }

    /// The entry's properties that aren't at their default, limited to `names` unless that's empty.
    pub(super) fn properties(&self, id: i32, names: &[&str]) -> Option<Properties> {
        let item = &self.entries.get(&id)?.item;
        let mut properties = Properties::new();
        match item.kind {
            Kind::Action(_) => {}
            Kind::Separator => _ = properties.insert("type", "separator".into()),
            Kind::Submenu(_) => _ = properties.insert("children-display", "submenu".into()),
        }
        if !item.label.is_empty() {
            // One underscore marks the letter after it as the entry's key, and two show as one.
            properties.insert("label", item.label.replace('_', "__").into());
        }
        if !item.is_enabled {
            properties.insert("enabled", false.into());
        }
        if let Some(is_checked) = item.is_checked {
            properties.insert("toggle-type", "checkmark".into());
            properties.insert("toggle-state", i32::from(is_checked).into());
        }
        properties.retain(|name, _| names.is_empty() || names.contains(name));
        Some(properties)
    }
}
