# robius-autostart

Start your app when the user logs in to their computer, on macOS, Windows, and Linux.
It also tells your app whether the login started it, so that it can stay in the background then, e.g., with just an icon in the system tray.

```rust,no_run
use robius_autostart::{open_settings, Autostart, Status};

let autostart = Autostart::new("org.example.App", "Example");

// Each time your app starts, before its event loop runs:
autostart.init();

// Once your app is running:
if autostart.was_started_at_login() {
    println!("don't show a window");
}

// When the user turns it on in your app's settings, on a background thread:
match autostart.set_enabled(true)? {
    Status::Enabled => println!("it starts at the next login"),
    // The user turned it off in the system's settings before, so only they can turn it on again.
    Status::NeedsApproval => open_settings()?,
    _ => println!("it doesn't start at login"),
}
# Ok::<(), robius_autostart::Error>(())
```

## Platforms

| Platform | How your app starts | Requirements |
| --- | --- | --- |
| macOS | ✅ as a login item (`SMAppService`), or through a launch agent before macOS 13 and for an executable without an app bundle | a signed app bundle; a sandboxed one needs macOS 13 |
| Windows | ✅ through the registry's `Run` key, or a `StartupTask` in an MSIX package | a path to your app of at most about 240 characters |
| Linux | ✅ through an [XDG autostart](https://specifications.freedesktop.org/autostart-spec/latest/) entry, or the Background portal in a Flatpak | a desktop that starts these, e.g., GNOME, KDE, Xfce, or Cinnamon |
| iOS, Android, others | ❌ | `Error::Unsupported` |

## What to keep in mind

* It's off until your app turns it on, which it should only do when the user asks for that.
* The user can also change it elsewhere: in System Settings > General > Login Items on macOS, in Task Manager or Settings > Apps > Startup on Windows, and in the settings of desktops like KDE, Xfce, and Cinnamon. So ask `get_status()` whenever your app shows the setting, rather than storing it.
* If your app moves, e.g., since an AppImage has a new name, `init()` makes the login start the copy that runs now.
* The login passes `--autostart` to your app on Windows, on Linux, and without an app bundle on macOS. If your app's argument parser refuses arguments that it doesn't know, teach it this one, or choose another with `set_argument()`.
* On Windows and Linux, the login can start your app while it's already running, e.g., since the desktop restored it. If your app only runs once at a time, its window shouldn't come to the front then. In `robius-notifications`, `AppIdentity::set_background_launch()` takes care of that.

## Packaging

* **Windows installer:** your uninstaller has to turn it off. It can run your app with an argument that makes it call `set_enabled(false)`, or delete the value with your app's id from both of these keys in `HKEY_CURRENT_USER`: `Software\Microsoft\Windows\CurrentVersion\Run` and `Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run`.
* **MSIX:** your package's manifest needs a [startup task](https://learn.microsoft.com/uwp/schemas/appxpackage/uapmanifestschema/element-desktop-startuptask) with `Enabled="false"`, and your app has to pass its `TaskId` to `set_startup_task_id()`.
* **Linux package or AppImage:** the entry does nothing once your app is gone. If your app's desktop entry isn't named after its id, pass its name to `set_desktop_entry()`, so the settings of the desktop show your app's icon, and don't list it twice.
* **Snap:** `snapcraft.yaml` needs an `autostart` key for your app, with the file name of its entry, e.g., `autostart: org.example.App.desktop`.
* **Flatpak:** your app needs no permission. The system may ask the user whether your app may run in the background, and can't say later whether it's still on.
