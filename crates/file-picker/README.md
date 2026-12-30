# `robius-file-picker`

Rust abstractions for native file and folder picker dialogs, including dedicated image and video pickers on mobile.

## Platform behavior:
* macOS, Linux, Windows: desktop platforms are effectively a thin wrapper around [`rfd`](https://crates.io/crates/rfd).
* Android: file and folder pickers use the system document picker
  (via `ACTION_OPEN_DOCUMENT`/`ACTION_CREATE_DOCUMENT`/`ACTION_OPEN_DOCUMENT_TREE`)
   * Android media picking uses the system photo picker when available, falling back to the above doc picker.
   * On Android 10 and up, it can save directly to "Downloads" via `MediaStore.Downloads`.
   * On Android 8 an 9, it writes directly to storage when the legacy external storage write permission
     is granted, and otherwise falls back to `ACTION_CREATE_DOCUMENT`.
   * **Minimum API level: 26 (Android 8.0).** The bundled Java helper is loaded via `InMemoryDexClassLoader`,
     which requires API 26. Newer features (the system Photo Picker, `MediaStore.Downloads`) are used only
     when the device supports them, so set `minSdk` to at least 26.
* iOS: file operations use `UIDocumentPickerViewController`, media picking uses`PHPickerViewController`.

On macOS, iOS, Android, Windows, and Linux, all completion callbacks run on a background thread
(a native OS thread, not an async task), so they can easily do blocking ops
(e.g., reading the file that was picked, copying its bytes around, etc) without freezing the UI.
On macOS, iOS, and Android, though, we show the picker from the main UI thread,
so that thread must keep running its event loop, and must not block waiting for a callback.

You can use your UI toolkit's inter-thread communication primitives (like `Cx::post_action()` in Makepad)
to deliver the results from the callback that runs on background thread to your main UI thread.

## Android setup

Showing a picker or saving to Downloads needs the app's current `Activity`. Makepad apps get it through
`robius-use-makepad`. An app that uses `android-activity` 0.6.1 or newer (e.g., through winit, egui, or Bevy)
has to depend on [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits)
and pass it the `Activity` at the start of `android_main`, or else those return `Error::AndroidEnvironment`:

```rust,ignore
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    // SAFETY: `app` keeps this reference to its Activity valid.
    unsafe { robius_android_env::set_activity(app.activity_as_ptr()) }.unwrap();
    // ...
}
```

Reading or copying a picked file only needs the app's `Context`, so that works either way.

## Examples

```rust
use robius_file_picker::FileDialog;

FileDialog::new()
    .add_filter("Text", &["txt", "md"])
    .pick_file(|result| {
        if let Ok(Some(file)) = result {
            if let Some(path) = file.path() {
                println!("selected path: {path:?}");
            } else if let Some(uri) = file.uri() {
                println!("selected uri: {uri}");
            }
        }
    })
    .expect("failed to show file dialog");
```

On Android, the picked files are returned as `content://` URIs (there's no other option),
and regular fs paths on all other platforms (desktop & iOS). 
This crate offers an abstraction over that via `File::into_local_file()`, which either returns
the existing real fs path or streams the URI's content into a temp file in the app's cache dir,
so you are always able to get the files as a regular path.

```rust
use robius_file_picker::FileDialog;

FileDialog::new()
    .pick_file(|result| {
        if let Ok(Some(file)) = result {
            // Runs on a background thread; the URI is streamed to storage.
            let local = file.into_local_file().expect("failed");
            println!("local path: {:?}", local.path());
            // The `local` binding keeps the temp file copy alive.
            // Drop it when you're done with it to clean up that temp file.
        }
    })
    .expect("failed to show file dialog");
```

You can also pick an image or video using the platform's native media picker,
or restrict it to just images or just videos via `pick_image` and `pick_video`, respectively.

```rust
use robius_file_picker::FileDialog;

FileDialog::new()
    .pick_image_or_video(|result| {
        if let Ok(Some(file)) = result {
            println!("selected media: {file:?}");
        }
    })
    .expect("failed to show media picker");
```

By default, the media pickers filter using a set of common extensions;
see `DEFAULT_IMAGE_EXTENSIONS` and `DEFAULT_VIDEO_EXTENSIONS`.
Setting any filter of your own fully overrides those defaults.
Use `add_filter` to append filter groups one at a time, or `set_filters` to replace the entire set at once (in which passing an empty set will clear all filters). For example, to allow only `.tiff` files:

```rust
use robius_file_picker::FileDialog;

FileDialog::new()
    .add_filter("TIFF", &["tiff"])
    .pick_image(|result| {
        if let Ok(Some(file)) = result {
            println!("selected image: {file:?}");
        }
    })
    .expect("failed to show image picker");
```

Important: a filter only narrows the selectable files if the native picker supports it.
Desktop file dialogs do support it, but mobile image/video pickers won't do any restrictions beyond the general category of "image" or "video".

Note that this crate does not perform any filtering after the picker returns, all filtering is done by the native OS-provider picker. 
If you want additional filtering of file/mime types, you should do it in your app.


```rust
use robius_file_picker::FileDialog;

let bytes: Vec<u8> = b"report contents".to_vec();
FileDialog::new()
    .set_file_name("report.pdf")
    .set_mime_type("application/pdf")
    .save_data(
        bytes,
        |result| {
            if let Ok(Some(file)) = result {
                println!("saved to: {file:?}");
            }
        }
    )
    .expect("failed to show save dialog");
```

The `save_data` function is a clean abstraction that behaves differently under the hood on each platform:
* Desktop: it writes data directly to the chosen fs path
* Android: it writes data to the `content://` URI on Android
* iOS: write the bytes to a temporary file which is then exported by the system document picker.
   * This design is out of necessity and due to iOS's limitations, there's really not much else we can do there.

You don't really need to worry about those details, they're just here to explain why the function signature is the way it is. 

If the data isn't ready yet, e.g., because it's still being downloaded, use `save_data_with`.
It takes a function that may block until the data is ready, so the user can choose a location in the meantime.

```rust
use robius_file_picker::FileDialog;

FileDialog::new()
    .set_file_name("report.pdf")
    .save_data_with(
        // Runs on a background thread. If this returns an error, nothing is saved.
        || std::fs::read("/slow/network/drive/report.pdf"),
        |result| println!("result: {result:?}"),
    )
    .expect("failed to show save dialog");
```

You can also let the user pick a folder, and then save files in it without showing a dialog each time.
To keep using that folder after the app was restarted, store the string from `PickedFolder::to_bookmark()`:
a path alone isn't enough on iOS and in sandboxed macOS apps, as it doesn't include the permission to access the folder.

```rust
use robius_file_picker::{FileDialog, PickedFolder};

FileDialog::new()
    .pick_folder(|result| {
        if let Ok(Some(folder)) = result {
            println!("the user picked {folder}");
            let bookmark = folder.to_bookmark().expect("failed to create a bookmark");
            // Now store `bookmark` along with your app's other settings.
        }
    })
    .expect("failed to show folder dialog");

// Restoring a folder might be slow, so do this on a background thread.
fn save_report(bookmark: &str) -> robius_file_picker::Result<()> {
    let folder = PickedFolder::from_bookmark(bookmark)?;
    FileDialog::new()
        .set_file_name("report.txt")
        .save_data_to_folder(b"report contents", &folder, |result| {
            println!("saved in the folder: {result:?}");
        })
}
```

`PickedFile` has the same functions, for accessing a picked or saved file again later.
In a sandboxed macOS app, bookmarks need the `com.apple.security.files.user-selected.read-write`
and `com.apple.security.files.bookmarks.app-scope` entitlements.

Finally, there are convenience functions for saving directly to the user's Downloads directory
without showing a dialog: `save_data_to_downloads` saves bytes, and `save_to_downloads` copies an existing file.
If a file with that name already exists, the new file is given a unique name like `image (1).png`.
* Desktop: on Linux, this uses `~/Downloads` if no XDG download directory is configured.
* Android: Android 8 and 9 fall back to the system document picker unless the legacy external storage
  write permission has been granted.
* iOS: there is no shared Downloads dir that apps can write to, so these save into a `Downloads` folder
  within the app's own `Documents` dir, which users can browse in the Files app ("On My iPhone" › your app).
  For that to work, add these keys to your app's `Info.plist` to show its `Documents` dir in the Files app;
  without them, these fall back to the system document export picker.
  ```xml
  <key>UIFileSharingEnabled</key>
  <true/>
  <key>LSSupportsOpeningDocumentsInPlace</key>
  <true/>
  ```

```rust
use robius_file_picker::FileDialog;

let bytes: Vec<u8> = b"report contents".to_vec();
FileDialog::new()
    .set_file_name("report.txt")
    .save_data_to_downloads(bytes, |result| {
        if let Ok(Some(file)) = result {
            println!("saved to Downloads as {:?}", file.file_name());
        }
    })
    .expect("failed to save to Downloads");

FileDialog::new()
    .set_file_name("image.png")
    .set_mime_type("image/png")
    .save_to_downloads("/path/to/image.png", |result| {
        if let Ok(Some(file)) = result {
            println!("saved to Downloads: {file:?}");
        }
    })
    .expect("failed to save to Downloads");
```

