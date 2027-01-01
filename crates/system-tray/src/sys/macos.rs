//! macOS: an `NSStatusItem` in the menu bar.
//!
//! AppKit only works on the main thread, so the items stay there, and the app's changes to them
//! wait their turn in the main queue, which the app's event loop runs.

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use dispatch2::DispatchQueue;
use objc2::{
    define_class, msg_send, rc::Retained, runtime::AnyObject, sel, AnyThread, DefinedClass,
    MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBitmapFormat, NSBitmapImageRep,
    NSColorSpace, NSControlStateValueOn, NSDeviceRGBColorSpace, NSImage, NSImageView, NSMenu,
    NSMenuItem, NSRunningApplication, NSSquareStatusItemLength, NSStatusBar, NSStatusItem,
};
use objc2_foundation::{
    ns_string, NSKeyValueObservingOptions, NSObject, NSObjectNSKeyValueObserverRegistration,
    NSSize, NSString,
};

use crate::{menu::Kind, Handler, Icon, MenuItem, Result, TrayEvent, TrayIconBuilder};

/// The icon's width and height in the menu bar, in points.
const SIZE: usize = 18;

thread_local! {
    /// The items by their numbers, on the main thread.
    static ITEMS: RefCell<HashMap<u64, Item>> = RefCell::default();
}

pub(crate) struct TrayIcon {
    number: u64,
    is_visible: Arc<AtomicBool>,
}

impl TrayIcon {
    pub(crate) fn show(builder: TrayIconBuilder, handler: Handler) -> Result<Self> {
        static NEXT_NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let is_visible = Arc::<AtomicBool>::default();
        let events = Events {
            handler,
            is_visible: is_visible.clone(),
        };
        on_main(move |mtm| {
            let item = Item::new(&builder, events, mtm);
            ITEMS.with(|items| items.borrow_mut().insert(number, item));
        });
        Ok(Self { number, is_visible })
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.is_visible.load(Ordering::Acquire)
    }

    pub(crate) fn set_icon(&self, icon: Icon) {
        self.with_item(move |item, mtm| item.set_icon(&icon, mtm));
    }

    pub(crate) fn set_tooltip(&self, tooltip: String) {
        self.with_item(move |item, mtm| item.set_tooltip(&tooltip, mtm));
    }

    pub(crate) fn set_menu(&self, menu: Vec<MenuItem>) {
        self.with_item(move |item, mtm| item.set_menu(&menu, mtm));
    }

    fn with_item(&self, change: impl FnOnce(&Item, MainThreadMarker) + Send + 'static) {
        let number = self.number;
        on_main(move |mtm| {
            ITEMS.with(|items| {
                if let Some(item) = items.borrow().get(&number) {
                    change(item, mtm);
                }
            });
        });
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        let number = self.number;
        on_main(move |_| drop(ITEMS.with(|items| items.borrow_mut().remove(&number))));
    }
}

/// Whether the app shows in the Dock, where a click opens its window again.
pub(crate) fn has_dock_icon() -> bool {
    let policy = NSRunningApplication::currentApplication().activationPolicy();
    policy == NSApplicationActivationPolicy::Regular
}

/// Runs this on the main thread, once the app's event loop gets to it. An app can't show an item
/// before it has a loop.
fn on_main(run: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            run(mtm);
        }
    });
}

/// Where the item's events go.
struct Events {
    handler: Handler,
    is_visible: Arc<AtomicBool>,
}

struct Item {
    title: Retained<NSString>,
    item: Retained<NSStatusItem>,
    /// Shows the icon's badge over the button's own picture, since AppKit draws all of a template
    /// in one color.
    badge: Retained<NSImageView>,
    /// AppKit doesn't keep it, so this has to.
    target: Retained<Target>,
}

impl Item {
    fn new(builder: &TrayIconBuilder, events: Events, mtm: MainThreadMarker) -> Self {
        let item = Self {
            title: NSString::from_str(&builder.title),
            item: NSStatusBar::systemStatusBar().statusItemWithLength(NSSquareStatusItemLength),
            badge: NSImageView::new(mtm),
            target: Target::new(events, mtm),
        };
        // Keeps the place that the user gives it.
        item.item
            .setAutosaveName(Some(&NSString::from_str(&builder.id)));
        item.set_icon(&builder.icon, mtm);
        item.set_tooltip(&builder.tooltip, mtm);
        item.set_menu(&builder.menu, mtm);
        if let Some(button) = item.item.button(mtm) {
            // Both draw their picture in their middle.
            item.badge.setFrame(button.bounds());
            item.badge.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            button.addSubview(&item.badge);
            // SAFETY: the target has this method, and lives as long as the item.
            unsafe {
                button.setTarget(Some(&item.target));
                button.setAction(Some(sel!(click:)));
            }
        }
        // SAFETY: the target has the method for this, and `drop` ends it. This also calls it now.
        unsafe {
            item.item.addObserver_forKeyPath_options_context(
                &item.target,
                ns_string!("visible"),
                NSKeyValueObservingOptions::Initial,
                ptr::null_mut(),
            );
        }
        item
    }

    fn set_icon(&self, icon: &Icon, mtm: MainThreadMarker) {
        let image = make_image(icon);
        // VoiceOver reads this.
        image.setAccessibilityDescription(Some(&self.title));
        if let Some(button) = self.item.button(mtm) {
            button.setImage(Some(&image));
        }
        let badge = icon.badge.as_deref().map(make_image);
        self.badge.setImage(badge.as_deref());
    }

    fn set_tooltip(&self, tooltip: &str, mtm: MainThreadMarker) {
        if let Some(button) = self.item.button(mtm) {
            button.setToolTip(Some(&NSString::from_str(tooltip)));
        }
    }

    fn set_menu(&self, items: &[MenuItem], mtm: MainThreadMarker) {
        // With a menu, a click opens that. Without one, it goes to the button's target.
        let menu = (!items.is_empty()).then(|| make_menu(items, &self.target, mtm));
        self.item.setMenu(menu.as_deref());
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        // SAFETY: `new` added this observer.
        unsafe {
            self.item
                .removeObserver_forKeyPath(&self.target, ns_string!("visible"))
        };
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

define_class!(
    // SAFETY: `NSObject` asks nothing of its subclasses, and this has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RobiusSystemTrayTarget"]
    #[ivars = Events]
    struct Target;

    impl Target {
        #[unsafe(method(click:))]
        fn click(&self, _sender: Option<&AnyObject>) {
            self.ivars().handler.call(TrayEvent::Click { activation_token: None });
        }

        #[unsafe(method(choose:))]
        fn choose(&self, item: &NSMenuItem) {
            let id = item.representedObject().and_then(|id| id.downcast::<NSString>().ok());
            if let Some(id) = id {
                self.ivars().handler.call(TrayEvent::MenuItem {
                    id: id.to_string(),
                    activation_token: None,
                });
            }
        }

        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_visibility(
            &self,
            _key_path: Option<&NSString>,
            item: Option<&NSStatusItem>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            let is_visible = item.is_some_and(|item| item.isVisible());
            let Events { handler, is_visible: was_visible } = self.ivars();
            if was_visible.swap(is_visible, Ordering::AcqRel) != is_visible {
                handler.call(TrayEvent::VisibilityChanged(is_visible));
            }
        }
    }
);

impl Target {
    fn new(events: Events, mtm: MainThreadMarker) -> Retained<Self> {
        let target = Self::alloc(mtm).set_ivars(events);
        // SAFETY: `NSObject`'s own `init`.
        unsafe { msg_send![super(target), init] }
    }
}

/// Makes the picture for displays with one and with two pixels per point.
fn make_image(icon: &Icon) -> Retained<NSImage> {
    let size = NSSize::new(SIZE as f64, SIZE as f64);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    for scale in [1, 2] {
        if let Some(bitmap) = make_bitmap(icon, SIZE * scale) {
            bitmap.setSize(size);
            image.addRepresentation(&bitmap);
        }
    }
    image.setTemplate(icon.is_template);
    image
}

fn make_bitmap(icon: &Icon, size: usize) -> Option<Retained<NSBitmapImageRep>> {
    let pixels = icon.scaled(size);
    let width = size as isize;
    // SAFETY: without planes, it makes its own room for the pixels.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            ptr::null_mut(),
            width,
            width,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            width * 4,
            32,
        )
    }?;
    let room = bitmap.bitmapData();
    if room.is_null() {
        return None;
    }
    // SAFETY: the room is for `size` rows of `size` pixels with 4 bytes each, as asked for above.
    unsafe { slice::from_raw_parts_mut(room, pixels.len()) }.copy_from_slice(&pixels);
    bitmap.bitmapImageRepByRetaggingWithColorSpace(&NSColorSpace::sRGBColorSpace())
}

fn make_menu(items: &[MenuItem], target: &Target, mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    // Otherwise, AppKit decides itself which entries can be chosen.
    menu.setAutoenablesItems(false);
    for item in items {
        if item.kind == Kind::Separator {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            continue;
        }
        // SAFETY: the target has this method.
        let entry = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(&item.label),
                Some(sel!(choose:)),
                ns_string!(""),
            )
        };
        match &item.kind {
            // SAFETY: the target is an object with the method above, and lives as long as the
            // item. It takes the id back out as the string that it is.
            Kind::Action(id) => unsafe {
                entry.setTarget(Some(target));
                entry.setRepresentedObject(Some(&NSString::from_str(id)));
            },
            Kind::Submenu(items) => entry.setSubmenu(Some(&make_menu(items, target, mtm))),
            Kind::Separator => {}
        }
        entry.setEnabled(item.is_enabled);
        if item.is_checked == Some(true) {
            entry.setState(NSControlStateValueOn);
        }
        menu.addItem(&entry);
    }
    menu
}
