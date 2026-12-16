# `robius-location`

A Rust library to access system-provided location/GPS data across Linux, Android, iOS, macOS, and
Windows.

## Location "freshness": cached vs live locations

The `update_once()` function will typically invoke your handler callback twice:
1. First, it'll provide a cached location that the OS already had, if one was available.
2. Then, it'll provide a new fresh location value that was just obtained.

To know which type of location value you got, use `Location::freshness()` or `is_cached()` for short.

* A cached location is never more than one hour old, on any platform. 
* `Location::time()` tells you how old it is. Every platform reports that as the same type of time value, the wall-clock UTC since the Unix epoch.


## Usage on Linux

Linux picks one of two paths automatically, and needs no setup from you:
* [XDG Desktop Portal Location API][location-portal] (v1), always preferred.
  Works sandboxed or not, and the desktop handles the permission prompt.
* [GeoClue] directly, only if the session bus, portal, or Location interface is missing at startup.
  * Never used after a portal denial, and never for Flatpak/Snap apps.

There's no C library or `-dev` package to link against. You just need a running GeoClue service,
which is already handled by the majority of distros.
* If you ship a `.deb`/`.rpm`, add a dependency on `geoclue-2.0` (Debian/Ubuntu), `geoclue2` (Fedora/RHEL),
  or `geoclue` (Arch/Alpine). Flatpaks don't need that, just use the host portal.

[GeoClue]: https://gitlab.freedesktop.org/geoclue/geoclue
[location-portal]: https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Location.html

## Usage on iOS
To use this crate on iOS, you must add the following to your app's `Info.plist`:
```xml
  <key>NSLocationAlwaysAndWhenInUseUsageDescription</key>
	<string>Insert your usage description here.</string>
	<key>NSLocationWhenInUseUsageDescription</key>
	<string>Insert your usage description here.</string>
	<key>NSLocationUsageDescription</key>
	<string>Insert your usage description here.</string>
	<key>NSLocationDefaultAccuracyReduced</key>
	<false/>
```
Note that the last `NSLocationDefaultAccuracyReduced` key isn't required unless you always need fine-grained location detail. 

## Usage on Android
To use this crate on Android, you must add the following to your app's `AndroidManifest.xml`:
```xml
<manifest ... >
  <!-- Always include this permission -->
  <uses-permission android:name="android.permission.ACCESS_COARSE_LOCATION" />

  <!-- Include only if your app benefits from precise location access. -->
  <uses-permission android:name="android.permission.ACCESS_FINE_LOCATION" />
</manifest>
```
As specified in the [Android documentation][android-docs].

Note that these go in the `manifest` key section, not the `application` section.

The permission dialog needs the app's current `Activity`. Makepad apps get it through `robius-use-makepad`.
An app that uses `android-activity` 0.6.1 or newer (e.g., through winit, egui, or Bevy) has to depend on
[`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits)
and pass it the `Activity` at the start of `android_main`:

```rust,ignore
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    // SAFETY: `app` keeps this reference to its Activity valid.
    unsafe { robius_android_env::set_activity(app.activity_as_ptr()) }.unwrap();
    // ...
}
```

Without it, `request_authorization`, `update_once`, and `start_updates` return `Error::AndroidEnvironment`
whenever they need to ask for permission. Everything else only needs the app's `Context`, so it works either way,
e.g., dropping the `Manager` still stops its updates while the app closes.

### Minimum API level
The minimum supported Android API level is **26 (Android 8.0)**: the bundled Java helper is loaded via
`InMemoryDexClassLoader`, which requires API 26. Newer location APIs (e.g. `getCurrentLocation`) are used only
when the device supports them, with a fallback for older versions, so set `minSdk` to at least 26 in your app.

[android-docs]: https://developer.android.com/develop/sensors-and-location/location/permissions
