# robius-system-tray

Show your app's icon in the system tray (the menu bar on macOS), with a tooltip and a menu, from Rust without depending on a UI toolkit.
It also tells you whether the user can see the icon, so an app that keeps running without a window can make sure that there's a way back to it.

```rust,no_run
use robius_system_tray::{Icon, MenuItem, TrayEvent, TrayIcon};

# let (width, height, pixels) = (1, 1, [0; 4]);
let icon = Icon::from_rgba(width, height, pixels)?;
let tray = TrayIcon::builder("org.example.App", "Example", icon)
    .menu([
        MenuItem::new("open", "Open Example"),
        MenuItem::separator(),
        MenuItem::new("quit", "Quit Example"),
    ])
    // Pass the events on to your UI's thread (Makepad: `Cx::post_action`).
    .show(|event| match event {
        TrayEvent::Click { activation_token } => println!("open the window with {activation_token:?}"),
        TrayEvent::MenuItem { id, .. } => println!("the user chose {id}"),
        TrayEvent::VisibilityChanged(is_visible) => println!("can the user see the icon? {is_visible}"),
        _ => {}
    })?;
// The icon shows until you drop it.
# Ok::<(), robius_system_tray::Error>(())
```

You can change its picture, tooltip, and menu at any time and from any thread, e.g., to add a dot while there are unread messages.
A menu can have submenus, check marks, separators, and disabled entries.

## Platforms

| Platform | Tray icon | Requirements |
| --- | --- | --- |
| macOS | ✅ `NSStatusItem` | an app that runs its event loop (`NSApplication`) |
| Windows | ✅ `Shell_NotifyIconW` | Windows 10+ |
| Linux | ✅ StatusNotifierItem and `com.canonical.dbusmenu` over D-Bus | a desktop that shows such icons, e.g., KDE, Xfce, Cinnamon, LXQt, COSMIC, a bar like Waybar, or GNOME with its [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/), which Ubuntu comes with |
| iOS, Android, others | ❌ | `Error::Unsupported` |

## Running without a window

An app that keeps running once its last window closes, e.g., to show notifications, needs a way back, or the user can neither open nor quit it.
`TrayIcon::can_run_without_window()` says whether there is one, which is the icon while the user can see it, or your app's icon in the Dock on macOS.
So quit with the last window while it says `false`, and open the window again if it does after a `TrayEvent::VisibilityChanged`.

* It takes a moment until the icon is visible, and it never is on a desktop without a tray. If one starts later, the icon shows up there.
* When Windows Explorer or a Linux desktop's panel restarts, the icon comes back by itself, so it only counts as gone after 10 seconds without it. On Windows, that's 30 seconds while the taskbar is there but doesn't take icons yet.
* On macOS, the user can hide each app's icon in the system settings. A click on your app in the Dock calls `applicationShouldHandleReopen:hasVisibleWindows:`, which has to open the window (Makepad does that itself).
* An icon behind the tray's arrow, or behind the `«` in the menu bar of macOS 27, counts as visible, too. Windows 11 puts new icons there until the user moves them, so tell the user that your app keeps running, e.g., with a notification.

## What differs between desktops

* A right click opens the menu. On macOS, any click does, as long as there's a menu. GNOME also opens it with a single click, and only sends a `Click` for a double click. So include an entry for what a click does.
* On Linux, a click brings an activation token along. Under Wayland, a window can only come to the front with one.
* On Linux, a Flatpak app needs `--talk-name=org.kde.StatusNotifierWatcher`.
* On Windows, drop the icon before your app exits, or it can stay in the tray until the pointer moves over it.
* On macOS, the picture can be a template, which the menu bar draws in its own color (`Icon::as_template()`). A dot that should stay red needs a picture of its own then (`Icon::with_badge()`), which works on every platform. An app that only wants icons on Windows and Linux can leave macOS out with `TrayIconBuilder::show_on_macos()`.
