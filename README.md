# Robius

A collection of crates for accessing system features (platform APIs) in a cross-platform manner from Rust applications.

These `robius` crates have a few design goals and major advantages compared to other platform feature abstraction crates:
* They cleanly abstract across both desktop and mobile platforms, so your app code doesn't have to worry about platform-specific code or special cases for different classes of platforms.
* They're quite easy to use from your app (or another Rust library, if desired).
   * In general, they "just work" without any special setup or plugin-like registration. You just add the crate as a dependency and start using it, especially with the [Makepad UI toolkit](https://github.com/makepad/makepad).
   * They should also easily work with other UI toolkits, but may require a small amount of setup. Feel free to file an issue if you find any of them difficult to use with your UI toolkit or Rust app setup.
* Each crate brings in minimal dependencies; we shoot for fast compile times and small object size.
   * If larger dependencies are needed for some features, we keep those optional wherever possible.
* Sane default behavior. We like to keep apps simple, so these crates are mildly opinionated and typically do what you would want by default. But you can customize their behavior as needed, too.

See the below [Summary](#summary-of-included-crates) section for more info, or look at each individual crates' docs in [`crates/`](crates/).
There's also a [status table](#platform-status-table-for-each-crate) that shows what each crate supports on each platform, and what platform API it uses under the hood.


## Summary of included crates

* [`robius-authentication`](crates/authentication/): asks the OS to show a native authentication prompt to verify the user.
  * TouchID & FaceID on Apple, Windows Hello on Windows, a BiometricPrompt on Android, and a `polkit` prompt on Linux.
  * Can also fall back to password entry on most platforms, if the OS permits it.
* [`robius-autostart`](crates/autostart/): starts your app when the user logs in to the computer, and tells it so, e.g., so that it can start with just an icon in the system tray.
  * This uses `SMAppService` or a launch agent on macOS, the registry's `Run` key on Windows, and an XDG autostart entry or the Background portal on Linux.
  * It respects what the user chose in the system's settings.
* [`robius-device-info`](crates/device-info/): gets the name of the device's model, e.g., "iPhone 17 Pro" or "Samsung Galaxy S25", and the name and version of its operating system.
  * This uses the I/O Registry on macOS, the system's own list of Apple's devices on iOS, system properties and settings on Android, and what the PC's firmware says on Windows and Linux.
  * It doesn't get anything that identifies one particular device or its owner.
* [`robius-directories`](crates/directories/): provides the canonical directory location where each platform wants your app to store its config, cache, data, downloads, etc.
  * This uses XDG defaults on Linux, Known Folders on Windows, Standard Directories on macOS/iOS, and `Context.getFilesDir()` on Android.
  * Basically just a fork of the now-archived `directories` crate, with Android support added (using our [`robius-android-env`] crate). Note that only `ProjectDirs` is implemented on Android, which is really the only thing your app probably needs.
* [`robius-file-picker`](crates/file-picker/): shows the OS's native open file, open folder, save file, or media picker dialogs/popup.
  * On desktop, this is a thin wrapper around [`rfd`].
  * On iOS, we use `UIDocumentPickerViewController` and `PHPickerViewController`.
  * On Android, it uses `ACTION_OPEN_DOCUMENT`/`ACTION_CREATE_DOCUMENT`, the system Photo Picker, or `MediaStore.Downloads` based on the current Android version (that's automatic, you don't have to pick it yourself).
* [`robius-haptics`](crates/haptics/): plays native haptic feedback, e.g., for a long press, a selection change, or a gesture that crosses its threshold, and vibrates in patterns.
  * This uses UIKit's feedback generators and Core Haptics (or the system's vibration on older iPhones) on iOS, `View.performHapticFeedback` and the `Vibrator` on Android, `NSHapticFeedbackManager` on macOS (for Force Touch trackpads), `InputHapticsManager` on Windows (for haptic touchpads, mice, and pens), and feedbackd on Linux phones, or hfd-service on Ubuntu Touch.
  * Its feedback types are named like their counterparts in the platform SDKs (e.g., `LongPress`, `Success`), and each platform plays its native haptic for each one, or else its closest one, a short pattern of vibrations on Linux phones, or nothing where its own apps play nothing.
* [`robius-location`](crates/location/): gets the device's geolocation from the OS, and handles the permission prompts for you.
  * Differentiates between an OS's cached location and a fresh (just-retrieved) location.
* [`robius-media-metadata`](crates/media-metadata/): gets the length, size, and a preview picture of a video, or the length of an audio file, e.g., to send them along with the file.
  * This uses `AVAssetImageGenerator` on macOS and iOS, `MediaMetadataRetriever` on Android, Media Foundation on Windows, and GStreamer or FFmpeg on Linux.
  * Media Foundation, GStreamer, and FFmpeg are loaded at runtime, so your app builds and starts without them.
* [`robius-notifications`](crates/notifications/): shows system notifications and handles user interactions with them: clicks/taps, button presses, quick replies, etc.
  * This uses `NotificationManager` on Android, `UNUserNotificationCenter` on iOS and macOS, WinRT toasts with a COM activator on Windows, and the `org.freedesktop.Notifications` D-Bus service on Linux.
  * Interactions still arrive even if the OS has to start your app to deliver them, e.g. a quick reply that gets sent after the app was closed.
* [`robius-open`](crates/open/): opens a URI/URL in the default system app.
  * Works with `http://`, `tel:`, `mailto:`, `file://`, custom schemes, and more.
  * This uses `NSWorkspace` on macOS, `UIApplication` on iOS, `Intent` on Android, `xdg-open` on Linux, and WinRT's `Launcher` on Windows.
* [`robius-proxy`](crates/proxy/): finds the proxy that the system's settings choose for a URL, so that your app's HTTP client can connect wherever a browser can.
  * This uses CFNetwork on macOS and iOS, `ProxySelector` on Android, WinHTTP on Windows, and the XDG portal, KDE's settings, or `gsettings` on Linux.
  * It works with HTTP and SOCKS proxies, exceptions, and scripts that choose the proxy (PAC files), which the OS runs.
* [`robius-push`](crates/push/): gets a push endpoint from the platform's push service and delivers the messages sent to it, also when the OS starts your app in the background for them.
  * This uses UnifiedPush distributors and Google Play services (as Web Push, without the Firebase SDK) on Android, APNs on iOS and macOS, UnifiedPush over D-Bus on Linux, and WNS on Windows.
  * Web Push messages encrypted for the app (RFC 8291) arrive decrypted.
* [`robius-share`](crates/share/): opens the native system share sheet so you can share a file or other content with a different app on your system.
  * This is implemented using `Intent.createChooser` on Android, `UIActivityViewController` on iOS, `NSSharingServicePicker` on macOS, and the WinRT Share UI on Windows.
  * Linux doesn't really have a system share sheet, so we wrote a custom XDG portal connection that still supports every possible type of share payload.
* [`robius-speech`](crates/speech/): streams native speech-to-text results and microphone levels on macOS, iOS, Android, and Windows.
  * Provides recording sessions with partial/final transcripts, graceful stop, and cancellation, independently of the UI toolkit.
  * Linux doesn't offer any OS-provided speech-to-text functionality, so this crate can't do anything on Linux.
* [`robius-system-tray`](crates/system-tray/): shows your app's icon with a menu in the system tray (the menu bar on macOS), and tells you whether the user can see it.
  * On Linux, this needs a desktop that supports StatusNotifierItem, e.g., KDE, or GNOME with its AppIndicator extension.
* [`robius-theme`](crates/theme/): gets the system's light or dark theme, and allows you to subscribe and receive a callback whenever it changes.
  * This reads the `AppleInterfaceStyle` preference on macOS, the main `UIScreen`'s traits on iOS, `Configuration.uiMode` on Android, the `AppsUseLightTheme` registry value on Windows, and the XDG Settings portal on Linux.
  * The system reports each change, so nothing is checked on a timer. On macOS and Windows it has no dependencies at all.
* [`robius-url-handler`](crates/url-handler/): passes in URLs (like deep links) that the OS/platform wants to open in your app. This includes links with your app's own custom URL schemes, both when the OS launches the app and also while it's already running.
  * This uses a "get URL" Apple event on macOS, the app or scene delegate on iOS, `ACTION_VIEW` intents on Android, and command-line arguments on Windows and Linux, where a later launch passes its URLs to the running instance.
  * It also tells whether a scheme's URLs open in this very app, e.g., for a login's redirect in the browser.
* [`robius-web-auth-session`](crates/web_auth_session/): runs an OAuth/SSO login process in the OS's own in-app browser session, and then sends the result back to your app.
  * Currently this is for iOS only, based on `ASWebAuthenticationSession`. There's no other safe/supported way to do web login on iOS, because otherwise iOS will suspend your app while showing the browser.

## Platform status table for each crate
Symbol legend: ✅ fully supported · ⚠️ partial, or has issues · 🚧 under construction · ❌ not supported

| Crate | macOS | iOS | Android | Windows | Linux |
| --- | --- | --- | --- | --- | --- |
| [`robius-authentication`](crates/authentication/) | ✅ `LAContext` (LocalAuthentication): TouchID + username/password | ✅ `LAContext` (LocalAuthentication): TouchID / FaceID / PIN | ✅ `BiometricPrompt` + screen lock | ✅ `UserConsentVerifier` (WinRT) for Windows Hello, with username/password fallback | ✅ `polkit` prompt via the desktop's auth agent (needs a `.policy` file) |
| [`robius-autostart`](crates/autostart/) | ✅ `SMAppService` (macOS 13+), or a launch agent | ❌ no login to start apps at | ❌ no login to start apps at | ✅ registry (`CurrentVersion\Run`), or `StartupTask` in an MSIX package | ✅ XDG autostart entry, or the XDG Background portal in a Flatpak |
| [`robius-device-info`](crates/device-info/) | ✅ I/O Registry (`product-name`), or `hw.model` on Intel Macs | ✅ `hw.machine` + the system's list of Apple's devices (`UTTypeCopyDescription`) | ✅ system properties (`ro.product.model` and those of each maker) + `Settings.Global` | ✅ registry (`HARDWARE\DESCRIPTION\System\BIOS`) + `RtlGetVersion` | ✅ DMI (`/sys/class/dmi/id`) or the device tree + `os-release` |
| [`robius-directories`](crates/directories/) | ✅ Apple Standard Directories (`~/Library/...`) | ✅ Apple Standard Directories (in app sandbox) | ✅ `Context.getFilesDir()`, `getCacheDir()` etc. via [`robius-android-env`] | ✅ Known Folders API | ✅ XDG Base Directory / User Directory |
| [`robius-file-picker`](crates/file-picker/) | ✅ `NSOpenPanel`, `NSSavePanel` (via [`rfd`]) | ✅ `UIDocumentPickerViewController`, `PHPickerViewController` | ✅ `ACTION_OPEN_DOCUMENT`, `ACTION_OPEN_DOCUMENT_TREE`, `ACTION_CREATE_DOCUMENT`, system Photo Picker, `MediaStore.Downloads` | ✅ `IFileDialog` (via [`rfd`]) | ✅ XDG portal `FileChooser` (via [`rfd`]) |
| [`robius-haptics`](crates/haptics/) | ✅ `NSHapticFeedbackManager` (Force Touch trackpads) | ✅ `UIImpactFeedbackGenerator`, `UISelectionFeedbackGenerator`, `UINotificationFeedbackGenerator`, and Core Haptics (`CHHapticEngine`), or the system's vibration before iOS 13 and on older iPhones, for vibrations | ✅ `View.performHapticFeedback`, and `Vibrator` for vibrations and weaker feedback | ✅ `InputHapticsManager` (Windows 11 24H2+, with its 2026 updates) for haptic touchpads, mice, and pens; nothing for touchscreens | ✅ feedbackd (D-Bus) on Linux phones, or hfd-service (D-Bus) on Ubuntu Touch, without vibrations; no haptics API for desktop apps |
| [`robius-location`](crates/location/) | ✅ `CLLocationManager` (CoreLocation) | ✅ `CLLocationManager` (CoreLocation) | ✅ `LocationManager` | ✅ `Geolocator` (`Windows.Devices.Geolocation`, WinRT) | ✅ XDG Location portal, with a `GeoClue` fallback |
| [`robius-media-metadata`](crates/media-metadata/) | ✅ `AVAssetImageGenerator` (AVFoundation) | ✅ `AVAssetImageGenerator` (AVFoundation) | ✅ `MediaMetadataRetriever` | ✅ `IMFSourceReader` (Media Foundation) | ✅ GStreamer's `playbin`, or FFmpeg's `libavfilter` |
| [`robius-notifications`](crates/notifications/) | ✅ `UNUserNotificationCenter` (UserNotifications) | ✅ `UNUserNotificationCenter` (UserNotifications) | ✅ `NotificationManager` + notification channels | ✅ WinRT toasts (`ToastNotificationManager`) + a COM activator | ✅ `org.freedesktop.Notifications` (D-Bus) |
| [`robius-open`](crates/open/) | ✅ `NSWorkspace.openURL` | ✅ `UIApplication.openURL` | ✅ `Intent` (`ACTION_VIEW`) | ✅ `Launcher.LaunchUriAsync` (WinRT) | ✅ `xdg-open` |
| [`robius-proxy`](crates/proxy/) | ✅ `CFNetworkCopyProxiesForURL` (CFNetwork) | ✅ `CFNetworkCopyProxiesForURL` (CFNetwork) | ✅ `ProxySelector` | ✅ `WinHttpGetIEProxyConfigForCurrentUser` and `WinHttpGetProxyForUrl` (WinHTTP) | ✅ XDG portal `ProxyResolver`, KDE's `kioslaverc`, or `gsettings`, and GLib's `PACRunner` (D-Bus) for scripts |
| [`robius-push`](crates/push/) | ✅ APNs (`NSApplication.registerForRemoteNotifications`) | ✅ APNs (`UIApplication.registerForRemoteNotifications`), with silent pushes in the background | ✅ UnifiedPush distributors (AND_3.1.0), and Google Play services' Web Push through its Messenger IPC | 🚧 WNS (`PushNotificationChannelManager`), for apps with package identity | 🚧 UnifiedPush distributors over D-Bus (DBUS_0.3.0), with D-Bus activation |
| [`robius-share`](crates/share/) | ✅ `NSSharingServicePicker` | ✅ `UIActivityViewController` | ✅ `ACTION_SEND` / `ACTION_SEND_MULTIPLE` via `Intent.createChooser` | ✅ WinRT Share UI (`DataTransferManager`) | ✅ XDG portal "Open With" chooser (`OpenURI` / `OpenFile`), or its `SaveFiles` dialog for multi-item payloads; `xdg-open` fallback |
| [`robius-speech`](crates/speech/) | ✅ `SFSpeechRecognizer` + `AVAudioEngine` | ✅ `SFSpeechRecognizer` + `AVAudioEngine` | ✅ `SpeechRecognizer` (needs an installed recognition service) | ✅ SAPI dictation (needs an installed speech language) | ❌ no OS-native speech-to-text service exists |
| [`robius-system-tray`](crates/system-tray/) | ✅ `NSStatusItem` | ❌ no system tray exists | ❌ no system tray exists | ✅ `Shell_NotifyIconW` | ✅ StatusNotifierItem and `com.canonical.dbusmenu` (D-Bus); GNOME needs its AppIndicator extension |
| [`robius-theme`](crates/theme/) | ✅ `AppleInterfaceStyle` preference + `AppleInterfaceThemeChangedNotification` | ✅ `UIScreen` traits + `registerForTraitChanges` (`traitCollectionDidChange` before iOS 17) | ✅ `Configuration.uiMode` + `ComponentCallbacks` | ✅ `AppsUseLightTheme` registry value + `RegNotifyChangeKeyValue` | ✅ XDG Settings portal (`color-scheme`) |
| [`robius-url-handler`](crates/url-handler/) | ✅ "get URL" Apple events (`NSAppleEventManager`), universal links via the app delegate | ✅ app delegate's `application:openURL:options:`, or the scene delegate's URL contexts, and universal links | ✅ `ACTION_VIEW` intents to the app's activity (with Makepad) | ✅ command-line arguments, passed to the running instance through a message window | ✅ command-line arguments, passed to the running instance through a socket |
| [`robius-web-auth-session`](crates/web_auth_session/) | ❌ not supported | ✅ `ASWebAuthenticationSession` | 🚧 planned (custom chrome tabs) | ❌ not supported | ❌ not supported |


## Version requirements

Each crate has its own Minimum Supported Rust Version (MSRV), typically 1.77, but we try to keep it as low as possible.

MSRVs are checked with this repo's `Cargo.lock`. Cargo picks the newest dependency versions whatever Rust they need, unless it's 1.84 or newer and set to fall back (`resolver = "3"`, which edition 2024 implies, or `incompatible-rust-versions = "fallback"`). So to build with an older toolchain, set your app's `rust-version` to that toolchain's version, generate the lockfile with a newer Cargo (`CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback cargo +stable generate-lockfile`), then build with the old one. Some dependency versions need a newer Rust without declaring it, so you may still need `cargo update <dependency> --precise <version>` for those.

On Android, most crates support API Level 26 and up (Android 8.0), but we're always extremely careful to check the API level at runtime and only use features that are available. So you generally don't need to worry about that at all.

| Crate | MSRV | Android API Level |
| --- | --- | --- |
| `robius-authentication` | 1.77 | 28 for biometrics, 29 for password fallback |
| `robius-autostart` | 1.77 | Unsupported |
| `robius-device-info` | 1.77 | None |
| `robius-directories` | 1.64 | None |
| `robius-file-picker` | 1.88 | 26 |
| `robius-haptics` | 1.77 | None (30 for weaker feedback) |
| `robius-location` | 1.77 | 26 |
| `robius-media-metadata` | 1.77 | None (24 for videos with non-square pixels) |
| `robius-notifications` | 1.77 | 26 |
| `robius-open` | 1.72 | None |
| `robius-proxy` | 1.77 | None |
| `robius-push` | 1.77 | 26 |
| `robius-share` | 1.77 | 26 |
| `robius-system-tray` | 1.77 | Unsupported |
| `robius-theme` | 1.77 | 26 |
| `robius-url-handler` | 1.77 | None |
| `robius-web-auth-session` | 1.71 | Unsupported |


## Common behavior/conventions in robius crates

### Calling from any thread
Any thread can call the functions in `robius` crates, though a few have rules of their own, such as:
* `robius-notifications`' `register_app()` comes first, once, before any window (on Apple platforms, before launch finishes), on the thread that will create the windows.
* `robius-notifications` runs its handlers and callbacks on a thread of its own, one at a time, so none may wait for another. Dropping its `UiHandlerGuard` on any other thread, such as the main thread, waits for a UI handler call in progress, so don't drop it on a thread that handler may be waiting for.
* `robius-push`'s `init()` comes first, once per process, as early as possible (Makepad: in `AppMain::init_process`), since the OS may start the app just to deliver a push. Its handler runs on an arbitrary thread and must return quickly. Hand its messages and endpoint changes to the app's own thread or runtime rather than to the UI, which such a process may not have.
* `robius-url-handler`'s `register()` comes first, once, before any window (on Apple platforms, before launch finishes), on the thread that will create the windows, and before `robius-notifications`' `register_app()`, since that one takes a later launch over without its URLs. Its handlers run on whatever thread a URL arrives on.
* `robius-autostart`'s `init()` comes once, on the main thread, before the event loop (on Apple platforms, before launch finishes).
* On Android and Windows, a `robius-location` `Manager` isn't `Send`, so it stays on the thread that created it.
* On Linux, if any crate in the app turns on zbus's `tokio` feature, don't call `robius` crates, or wait for their callbacks, from a D-Bus method that zbus's blocking API serves: some calls, e.g., into `robius-haptics` or `robius-location`, can hang there.

Where a platform needs some work done on its main thread, or on Windows, on the thread of one of the app's windows (usually the one in front), the crate does that work there for you, and often waits for it.
So those threads must keep running their event loops, and must not block waiting for a callback or for another thread's call into a `robius` crate, since either may need that thread.
Some calls also block their caller for a while, e.g., until a system service answers.

A callback can run on the main thread, on another thread, or on the calling thread before the call returns.
Which one depends on the crate and platform, and can change from one call of the callback to the next.
So forward what it gets to the thread that runs your UI code, e.g., with `Cx::post_action()` in Makepad, which can drop actions posted before `Event::Startup`.


[`robius-android-env`]: https://github.com/project-robius/robius-android-env
[`rfd`]: https://crates.io/crates/rfd
