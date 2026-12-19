//! The notification categories the crate registers, one per set of actions.
//!
//! All of it runs on the OS thread, so no caller and no UN queue ever waits on it.
//!
//! The app and its extensions share the system's set, which `setNotificationCategories:` replaces
//! whole. So every write starts from the set as it is now, only the app drops categories, and an
//! extension reads the set afresh for each push.

use std::{cell::RefCell, collections::HashSet, ptr::NonNull};

use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSSet, NSString};
use objc2_user_notifications::{
    UNNotificationAction, UNNotificationActionOptions, UNNotificationCategory,
    UNNotificationCategoryOptions, UNTextInputNotificationAction, UNUserNotificationCenter,
};

use crate::{hash_fnv1a, notification::ActionKind, Action};

/// Every category the crate makes has an id that starts with this.
pub(super) const CATEGORY_ID_PREFIX: &str = "robius-notifications-";

thread_local! {
    /// Every category the system has for this app, ours included, as last read or written.
    static CATEGORIES: RefCell<Option<Vec<Retained<UNNotificationCategory>>>> =
        const { RefCell::new(None) };
    /// Our categories made while the system's couldn't be read, which the next read registers.
    static UNREGISTERED: RefCell<Vec<Retained<UNNotificationCategory>>> =
        const { RefCell::new(Vec::new()) };
}

/// Takes in the system's categories before the crate first registers any.
pub(super) fn seed(center: &UNUserNotificationCenter) {
    CATEGORIES.with_borrow_mut(|categories| {
        if categories.is_none() {
            // Stays unset if UN never answers, so the next call asks again.
            *categories = get_seed_categories(center);
        }
    });
}

/// Has the next category decision read the system's categories afresh, as an extension's first
/// one for each push does, since the app may have changed them in between.
pub(super) fn forget() {
    CATEGORIES.set(None);
}

/// The category for `actions`, registered first if it's new and UN answers, or at the next read
/// if it doesn't; `None` without actions.
pub(super) fn get_category_id(
    center: &UNUserNotificationCenter,
    actions: &[Action],
) -> Option<String> {
    if actions.is_empty() {
        return None;
    }
    // Same action set, same id, so categories don't pile up across shows or runs.
    let fields = actions.iter().flat_map(|action| {
        [
            action.id.as_str(),
            action.title.as_str(),
            if matches!(action.kind, ActionKind::Reply) {
                "reply"
            } else {
                "button"
            },
            action.placeholder.as_deref().unwrap_or(""),
            if action.destructive { "1" } else { "0" },
            if action.foreground { "1" } else { "0" },
            if action.authentication_required {
                "1"
            } else {
                "0"
            },
        ]
    });
    // A 0 byte ends each field, so shifted boundaries can't collide.
    let hash = hash_fnv1a(fields.flat_map(|field| field.bytes().chain(std::iter::once(0))));
    let id = format!("{CATEGORY_ID_PREFIX}actions-{hash:016x}");
    CATEGORIES.with_borrow_mut(|known| {
        let is_fresh = known.is_none();
        if is_fresh {
            *known = get_seed_categories(center);
        }
        let is_registered = known
            .iter()
            .flatten()
            .any(|category| category.identifier().to_string() == id);
        if is_registered {
            return;
        }
        let category = build_category(&id, actions);
        // The app or an extension may have added categories since the set was last read, which
        // writing over them would erase, so a write starts from a fresh read.
        let current = if is_fresh {
            known.take()
        } else {
            read_categories(center)
        };
        let Some(mut categories) = current else {
            // Writing over a set we couldn't read would erase every category in it, so this one
            // waits for the next read.
            log_warn!("couldn't read the notification categories, so {id} may show no actions");
            UNREGISTERED.with_borrow_mut(|unregistered| add_missing(unregistered, [category]));
            return;
        };
        add_missing(&mut categories, UNREGISTERED.take());
        categories.push(category);
        register(center, &categories);
        *known = Some(categories);
    });
    Some(id)
}

/// The category with id `id` for `actions`.
fn build_category(id: &str, actions: &[Action]) -> Retained<UNNotificationCategory> {
    let actions: Vec<Retained<UNNotificationAction>> = actions
        .iter()
        .map(|action| {
            let mut options = UNNotificationActionOptions::empty();
            if action.destructive {
                options |= UNNotificationActionOptions::Destructive;
            }
            if action.foreground {
                options |= UNNotificationActionOptions::Foreground;
            }
            if action.authentication_required {
                options |= UNNotificationActionOptions::AuthenticationRequired;
            }
            let action_id = NSString::from_str(&action.id);
            let title = NSString::from_str(&action.title);
            match action.kind {
                ActionKind::Button => UNNotificationAction::actionWithIdentifier_title_options(
                    &action_id, &title, options,
                ),
                ActionKind::Reply => {
                    let placeholder =
                        NSString::from_str(action.placeholder.as_deref().unwrap_or(""));
                    Retained::into_super(
                        UNTextInputNotificationAction::actionWithIdentifier_title_options_textInputButtonTitle_textInputPlaceholder(
                            &action_id, &title, options, &title, &placeholder,
                        ),
                    )
                }
            }
        })
        .collect();
    UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(id),
        &NSArray::from_retained_slice(&actions),
        &NSArray::new(),
        UNNotificationCategoryOptions::empty(),
    )
}

/// The system's categories, or `None` if UN never answers. Ones the crate made while UN didn't
/// answer are added.
///
/// In the app, the crate's own ones that no notification uses any more are dropped, and the rest
/// lose any dismiss action, since that would launch or wake the app.
fn get_seed_categories(
    center: &UNUserNotificationCenter,
) -> Option<Vec<Retained<UNNotificationCategory>>> {
    let system_categories = read_categories(center)?;
    // Only the app drops or changes ours: it keeps the set it read for the whole run, which an
    // extension's changes would make stale. An extension reads the set afresh for each push.
    let is_app = !super::is_app_extension();
    // Without both answers we can't tell which ones are unused, so none get dropped.
    // Pending goes first, so a request that fires in between still shows up in one of them.
    let used_ids: Option<HashSet<String>> = if is_app {
        super::get_pending_requests(center)
            .zip(super::get_delivered_requests(center))
            .map(|(pending, delivered)| {
                pending
                    .into_iter()
                    .chain(delivered)
                    .map(|request| request.category_id)
                    .collect()
            })
    } else {
        None
    };
    let mut categories = Vec::with_capacity(system_categories.len());
    let mut is_changed = false;
    for category in system_categories {
        let id = category.identifier().to_string();
        let options = category.options();
        if !is_app || !id.starts_with(CATEGORY_ID_PREFIX) {
            categories.push(category);
        } else if used_ids
            .as_ref()
            .is_some_and(|used_ids| !used_ids.contains(&id))
        {
            is_changed = true;
        } else if options.contains(UNNotificationCategoryOptions::CustomDismissAction) {
            is_changed = true;
            categories.push(
                UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                    &category.identifier(),
                    &category.actions(),
                    &category.intentIdentifiers(),
                    options - UNNotificationCategoryOptions::CustomDismissAction,
                ),
            );
        } else {
            categories.push(category);
        }
    }
    is_changed |= add_missing(&mut categories, UNREGISTERED.take());
    if is_changed {
        register(center, &categories);
    }
    Some(categories)
}

/// Adds each of `new` whose id isn't in `categories` yet; true if any was.
fn add_missing(
    categories: &mut Vec<Retained<UNNotificationCategory>>,
    new: impl IntoIterator<Item = Retained<UNNotificationCategory>>,
) -> bool {
    let mut is_added = false;
    for category in new {
        let id = category.identifier().to_string();
        let is_known = categories
            .iter()
            .any(|known| known.identifier().to_string() == id);
        if !is_known {
            categories.push(category);
            is_added = true;
        }
    }
    is_added
}

struct SystemCategories(Vec<Retained<UNNotificationCategory>>);
// SAFETY: categories can't change once made, so any thread may use them.
unsafe impl Send for SystemCategories {}

/// The system's categories for this app, as they are now, or `None` if UN never answers.
fn read_categories(
    center: &UNUserNotificationCenter,
) -> Option<Vec<Retained<UNNotificationCategory>>> {
    let categories = super::wait_for_answer(
        |block| center.getNotificationCategoriesWithCompletionHandler(block),
        |categories: NonNull<NSSet<UNNotificationCategory>>| {
            SystemCategories(unsafe { categories.as_ref() }.to_vec())
        },
    )?;
    Some(categories.0)
}

fn register(center: &UNUserNotificationCenter, categories: &[Retained<UNNotificationCategory>]) {
    center.setNotificationCategories(&NSSet::from_retained_slice(categories));
}

#[cfg(test)]
mod tests {
    use objc2::rc::Retained;
    use objc2_foundation::{NSArray, NSString};
    use objc2_user_notifications::{UNNotificationCategory, UNNotificationCategoryOptions};

    use super::add_missing;

    fn build_categories(ids: &[&str]) -> Vec<Retained<UNNotificationCategory>> {
        ids.iter()
            .map(|id| {
                UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                    &NSString::from_str(id),
                    &NSArray::new(),
                    &NSArray::new(),
                    UNNotificationCategoryOptions::empty(),
                )
            })
            .collect()
    }

    fn get_ids(categories: &[Retained<UNNotificationCategory>]) -> Vec<String> {
        categories
            .iter()
            .map(|category| category.identifier().to_string())
            .collect()
    }

    // Categories are plain objects, so this needs no app bundle and no UN center.
    #[test]
    fn missing_categories_are_added_once_by_id() {
        let mut categories = build_categories(&["app", "a"]);
        let new = build_categories(&["b", "a", "b"]);
        assert!(add_missing(&mut categories, new));
        assert_eq!(get_ids(&categories), ["app", "a", "b"]);
        assert!(!add_missing(&mut categories, build_categories(&["app"])));
        assert!(!add_missing(&mut categories, build_categories(&[])));
        assert_eq!(get_ids(&categories), ["app", "a", "b"]);
    }
}
