# `robius-open`

[![Latest Version](https://img.shields.io/crates/v/robius-open.svg)](https://crates.io/crates/robius-open)
[![Docs](https://docs.rs/robius-open/badge.svg)](https://docs.rs/robius-open/latest/robius_open/)
[![Project Robius Matrix Chat](https://img.shields.io/matrix/robius-general%3Amatrix.org?server_fqdn=matrix.org&style=flat&logo=matrix&label=Project%20Robius%20Matrix%20Chat&color=B7410E)](https://matrix.to/#/#robius:matrix.org)

This crate provides easy Rust interfaces to open URIs across multiple platforms, including:
- macOS (via `NSWorkspace`)
- Android (via `android/content/Intent`)
- Linux (via `xdg-open`)
- Windows (via `Launcher`, or `ShellExecuteW` for local files)
- iOS (via `UIApplication`, or `UIDocumentInteractionController` for local files)

URIs take many different forms: URLs (`http://`), `tel:`, `mailto:`, `file://`, and more (see the [official list of schemes](https://www.iana.org/assignments/uri-schemes/uri-schemes.xhtml)).

## Examples

```rust
use robius_open::Uri;
Uri::new("tel:+61 123 456 789")
   .open()
   .expect("failed to open telephone URI");
```

```rust
use robius_open::Uri;
Uri::new("http://www.google.com")
   .open_with_completion(|success| {
      log!("Opened URI? {success}");
   })
   .expect("failed to open URL");
```

## Opening local files

To open a local file in the default app for its type, open its `file:` URI,
with its path percent-encoded (like the URIs that `url::Url::from_file_path()` returns),
e.g., `file:///home/me/My%20File.txt`.
If the file doesn't exist, opening it returns `Error::NotFound`.

- On iOS, other apps can't open this app's files, so this shows a preview of the file instead,
  from which the user can share it or open it in another app.
- On Android, other apps can't open `file:` URIs, so this only works for a file in shared storage,
  which this opens through its `content:` URI in the media store instead.
  When opening a `content:` URI, this lets the other app read the file if this app can,
  e.g., for a file that this app saved to the Downloads collection.

## Android setup

Opening a URI needs the app's current `Activity`, to start the other app from.
Makepad apps get it through `robius-use-makepad`.
An app that uses `android-activity` 0.6.1 or newer (e.g., through winit, egui, or Bevy) has to depend on
[`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits)
and pass it the `Activity` at the start of `android_main`, or else opening returns `Error::AndroidEnvironment`:

```rust,ignore
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    // SAFETY: `app` keeps this reference to its Activity valid.
    unsafe { robius_android_env::set_activity(app.activity_as_ptr()) }.unwrap();
    // ...
}
```
