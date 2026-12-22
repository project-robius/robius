# `robius-url-handler`

[![Latest Version](https://img.shields.io/crates/v/robius-url-handler.svg)](https://crates.io/crates/robius_url_handler)
[![Docs](https://docs.rs/robius-url-handler/badge.svg)](https://docs.rs/robius-url-handler/latest/robius_url_handler/)
[![Project Robius Matrix Chat](https://img.shields.io/matrix/robius-general%3Amatrix.org?server_fqdn=matrix.org&style=flat&logo=matrix&label=Project%20Robius%20Matrix%20Chat&color=B7410E)](https://matrix.to/#/#robius:matrix.org)

`robius-url-handler` passes in URLs (like deep links) that the OS/platform wants to open in your
app. This includes links with your app's own custom URL schemes, like `myapp:open?item=1`, and the
web links it's verified for (universal links, Android app links), both when the OS launches the
app and also while it's already running. It works on Android, iOS, macOS, Windows and Linux. On
Windows and Linux, where each such URL starts a new process, that process passes its URLs to the
instance that's already running, and then exits.

```rust,no_run
use robius_url_handler::{AppUrls, Launch};

// Once per process, before any window (Makepad: in `AppMain::init_process`).
let urls = AppUrls::new("org.example.App").add_scheme("myapp");
if robius_url_handler::register(urls)? == Launch::Exit {
    // The running instance took this launch's URLs.
    std::process::exit(0);
}
// URLs wait until there's a handler. This brings up the UI of a process that the OS started
// without one, e.g. for a push (Makepad: `Cx::request_ui`).
robius_url_handler::set_wake_handler(|| println!("show the UI, which sets the handler"));

// Once the UI exists. Earlier URLs come right away, later ones as they arrive.
robius_url_handler::set_handler(|opened| {
    // Pass it to the UI thread (Makepad: `Cx::post_action`) and bring the window forward
    // with `opened.activation_token`.
    println!("open {}", opened.url);
});
# Ok::<(), robius_url_handler::Error>(())
```

Call `on_app_exit()` as the app exits, so that later launches stop passing their URLs to it.

## How URLs arrive

| Platform | URLs that launch the app | URLs while it runs |
| -------- | ------------------------ | ------------------ |
| macOS | a "get URL" Apple event, right after launch | the same Apple event |
| iOS | the app delegate's `application:openURL:options:`, or with scenes, the connection options of the scene delegate's `scene:willConnectToSession:options:` | the app delegate, or the scene delegate's `scene:openURLContexts:` |
| Android | the `ACTION_VIEW` intent that starts the app's activity | the `ACTION_VIEW` intent its `onNewIntent` gets |
| Windows | the launch's command-line arguments | a later launch's arguments, which it passes to the running instance |
| Linux | the launch's command-line arguments (`%u` or `%U`) | a later launch's arguments, which it passes to the running instance |

Universal links come to the app delegate's (or scene delegate's) `continueUserActivity` methods
on iOS and macOS. Android delivers verified app links as `ACTION_VIEW` intents, like any other.

- **macOS** and **iOS**: the crate adds its methods to the app's delegate classes at runtime, and
  also calls any methods they replace, so the app, or its toolkit, still gets every call. On iOS,
  it then sets the app delegate again, since UIKit only checks which methods a delegate has when
  it's set. Files that the OS opens in the app (documents) still go only to the app's own methods.
  The crate's Apple event handler replaces AppKit's, so `application:openURLs:` no longer gets
  URLs with your schemes, but still gets files.
- **Android**: this needs a toolkit that passes on its activity's intents through
  `robius-android-env`, as Makepad does. With other toolkits, the crate only gets the URL that the
  activity was started with.
- **Windows** and **Linux**: a launch whose arguments include URLs with your schemes passes them to
  the running instance and gets `Launch::Exit`. The running instance takes them while it runs,
  until it calls `on_app_exit()`. If it doesn't take them within 30 s (e.g. it's frozen), the
  launch starts normally beside it and handles its URLs itself, and once the first one exits, it
  takes over. On Linux, the URL comes with the launch's activation token, which the running
  instance needs to bring its window forward; on Windows, the launch lets the running instance
  come forward.

`AppUrls::is_url_to_open` tells your own argument parser which arguments are URLs.

## Single instances

Only launches with URLs pass anything to the running instance. Others start normally, so an app
that wants one instance in all cases also needs a single instance of its own, e.g.
`robius-notifications`' `set_single_instance(true)`. Call `register` before that, since it takes a
launch over without its URLs. The two use different files and windows, so they work together or
alone.

## Login redirects

`opens_this_app(scheme)` tells whether the OS opens URLs with that scheme in this very app. Use it
before you send a browser login to a redirect URL with your scheme, e.g. for OAuth 2.0 on a
desktop. Where it's `false`, the URL would go to another app (or another copy of this one), or
nowhere: e.g. a macOS build that doesn't run from its app bundle, a Windows build that isn't the
installed one, or a Linux one without a desktop entry. Fall back to a loopback redirect
(`http://127.0.0.1:<port>`) there.

## App packaging requirements

The OS only opens the URLs that the app is registered for, which its packaging does.

### macOS and iOS

List your schemes in the app's `Info.plist`:

```xml
<key>CFBundleURLTypes</key>
<array>
    <dict>
        <key>CFBundleURLName</key>
        <string>org.example.App</string>
        <key>CFBundleURLSchemes</key>
        <array>
            <string>myapp</string>
        </array>
    </dict>
</array>
```

`cargo packager`'s `deep_link_protocols` adds this for a macOS app. macOS only registers an app
bundle, so a `cargo run` build gets no URLs. For universal links, the app needs the Associated
Domains entitlement (`applinks:example.org`), and the domain an
`apple-app-site-association` file that lists the app.

### Android

The app's activity needs an intent filter for each scheme or web address, with
`android.intent.action.VIEW` and the `DEFAULT` and `BROWSABLE` categories. With Makepad,
`cargo makepad` adds them from the app's `Cargo.toml`:

```toml
[package.metadata.android-manifest]
## URLs the app opens: a scheme, or a scheme and host, with an optional path prefix.
deep-links = ["myapp:", "https://example.org/share"]
## Web addresses that Android verifies against the domain's `assetlinks.json` (App Links).
app-links = ["https://example.org/app"]
```

Since Android 12, a web address that isn't verified only opens in the app once the user allows it
in the app's settings (Open by default).

### Windows

Register each scheme for the app's executable under `Software\Classes\<scheme>` in
`HKEY_CURRENT_USER` (or `HKEY_LOCAL_MACHINE` for all users), with an empty `URL Protocol` value
and the command `"C:\path\to\app.exe" "%1"` in `shell\open\command`. `cargo packager`'s
`deep_link_protocols` does this in its NSIS and WiX installers.

### Linux

The app's desktop entry lists each scheme as a MIME type, and passes URLs to it:

```ini
Exec=myapp %u
MimeType=x-scheme-handler/myapp;
```

`cargo packager`'s `deep_link_protocols` adds both. Desktops pick an entry for each scheme with
`xdg-mime default`, or on their own once the entry is installed.

## Threads

`register` comes first, once, before any window, on the thread that will make the windows. The
handlers run on the thread a URL arrives on, or on the thread that sets them, so keep them quick
and pass the URL on to your UI's thread. `opens_this_app` may block for a moment, so call it off
the UI thread.
