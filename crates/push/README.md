# robius-push

`robius-push` gets a push endpoint from the platform's push service and delivers
the messages sent to it, also when the OS starts the app in the background for
them. It uses UnifiedPush and Google Play services on Android, APNs on iOS and
macOS, UnifiedPush over D-Bus on Linux, and WNS on Windows.

```rust,no_run
use robius_push::{PushEvent, RegisterOptions};

// Once per process, as early as possible (Makepad: in `AppMain::init_process`),
// because the OS may start the process just to deliver a push.
robius_push::init("org.example.App", |event| match event {
    // The handler must return quickly. The process keeps running while the app
    // holds an event's `hold` (or the message), so do the work elsewhere and drop
    // that when done.
    PushEvent::NewEndpoint { instance, endpoint, hold, .. } => {
        std::thread::spawn(move || {
            // Send it to the app server, replacing the instance's old endpoint.
            println!("{instance} now gets pushes at {endpoint:?}");
            drop(hold);
        });
    }
    PushEvent::RegistrationFailed { instance, error, .. } => eprintln!("{instance}: {error}"),
    PushEvent::Unregistered { instance, .. } => println!("{instance} has no endpoint anymore"),
    PushEvent::Message(message) => {
        std::thread::spawn(move || {
            println!("{} bytes for {:?}", message.data().len(), message.instance());
            drop(message);
        });
    }
    _ => {}
})?;

// On every start, for each account (or whatever else the app registers).
robius_push::register("@alice:example.org", RegisterOptions::new().description("alice"))?;
# Ok::<(), robius_push::Error>(())
```

## Concepts

- An **instance** is a registration, under a name the app picks, e.g. one per
  account. Each has its own endpoint, and messages say which instance they're
  for where the provider tells (APNs doesn't).
- A **provider** is the push service an instance is registered with: a
  UnifiedPush distributor, Google Play services, APNs or WNS.
  `get_providers()` lists those usable now, the default first, and
  `RegisterOptions::provider` picks one by its id. Without one, `register`
  keeps an instance's saved provider, and registers a new instance with the
  default. When a saved provider is gone, Android forgets the instance
  (`PushEvent::Unregistered`), while Linux waits for a distributor that isn't
  on the session bus, since it may not have started yet: until it's back,
  `register` brings a `PushEvent::RegistrationFailed` with
  `Error::ProviderUnavailable`. Apps move an instance by passing a `provider`,
  e.g. when the one in `get_registration(instance)` isn't in `get_providers()`.
- An **endpoint** is what the app server needs to send pushes to an instance:
  a Web Push URL and keys (UnifiedPush, Google Play services), an APNs device
  token, or a WNS channel URI. It arrives as `PushEvent::NewEndpoint`, and can
  change at any time, so send every new one to the app server.
- A **message** is a push that arrived, as `PushEvent::Message`. The OS gives
  the app limited time for it (see below), which the `PushMessage` holds until
  it drops. Providers keep messages for a device that's offline, but not
  forever, and only Google Play services tells that it dropped some, as
  `PushEvent::MessagesDropped`: after more than 100 of them, or a month
  offline. Ask the app server then what they were about.

Register every instance on every start: providers may have changed the
endpoint meanwhile, and refreshing tells them the app still uses it.
`get_registration` returns what the crate saved for an instance.

## Platforms

| Platform | Providers | Endpoint | Messages while the app isn't running |
| -------- | --------- | -------- | ------------------------------------ |
| Android | UnifiedPush distributors (e.g. ntfy, Sunup, NextPush), and Google Play services through its Web Push support, without the Firebase SDK | Web Push | The OS starts the app's process for them, without UI |
| iOS | APNs | APNs | Silent pushes (`content-available`) start the app in the background; visible ones are shown by the OS, or by the app's notification service extension |
| macOS | APNs | APNs | Visible pushes are shown by the OS, or by the app's notification service extension |
| Windows | WNS, for apps with package identity | WNS | Raw notifications arrive while the app runs |
| Linux | UnifiedPush distributors on the session bus (e.g. KUnifiedPush) | Web Push | D-Bus activation starts the app with `--background-launch` |

Other platforms, e.g. the web, support none of these: every call fails with
`Error::Unsupported`.

On Android and Linux, the default provider, first in `get_providers()`, is:

1. the UnifiedPush distributor the user picked: Android's `unifiedpush://link`
   default, or Linux's `UNIFIEDPUSH_DISTRIBUTOR`;
2. else the only distributor;
3. else Google Play services, on Android;
4. else the first distributor by name. On Linux, running ones come before
   those the session bus can start.

With no provider at all, `register` fails with `Error::NoProvider`.

### Android

The minimum API level is 26 (Android 8.0). Distributors and Google Play
services deliver pushes as broadcasts to receivers in the app's manifest, which
then forward them to the crate, also in a process the OS started just for them.
So the app needs these components, which cargo-makepad (with support for the
`exported-intent-receiver`, `cloud-messaging-receiver` and `bind-service`
roles) adds from this crate's `[package.metadata.android-manifest]`:

- an exported receiver for UnifiedPush's `org.unifiedpush.android.connector.*`
  actions, which forwards only those;
- an exported receiver for Google Play services' `com.google.android.c2dm.intent.*`
  actions, guarded by `com.google.android.c2dm.permission.SEND`;
- an exported service for UnifiedPush's `RAISE_TO_FOREGROUND`, which
  distributors bind to let the app start work in the background;
- `<queries>` entries, so the app can see distributors and Google Play
  services, and the `WAKE_LOCK` and `com.google.android.c2dm.permission.RECEIVE`
  permissions.

Makepad provides the components' classes through `robius-use-makepad`. Hosts
without them get no pushes.

Google Play services only takes Web Push registrations with a VAPID key, and
FCM only delivers requests signed with it. So with Google Play services, the
endpoint is:

- with `RegisterOptions::fcm_gateway`, on that Web Push proxy for FCM, which
  signs for app servers that don't, like Matrix homeservers;
- else with `RegisterOptions::vapid_public_key`, FCM's own, for an app server
  that signs with that key;
- else on UnifiedPush's public `wpfcm` proxy at
  `fcm.distributor.unifiedpush.org`. Host your own (UnifiedPush's
  `common-proxies`) and pass it as the `fcm_gateway` to avoid depending on it.

### iOS and macOS

APNs needs the app to be signed with the `aps-environment` entitlement
(`com.apple.developer.aps-environment` on macOS), which its provisioning profile
must grant (enable Push Notifications for the App ID, then regenerate the
profile). With cargo-makepad, list it in the app's
entitlements file (`[package.metadata.makepad.ios] entitlements = "..."`). Without
it, registration fails with the OS's error. The endpoint's `environment` comes
from the profile's `aps-environment`: `Development` for development profiles
and the simulator, else `Production`. Its `topic` is the app's bundle id.

Silent pushes (`content-available: 1`) start or wake the app in the background
for about 30 seconds on iOS. They need `remote-notification` in the app's
`UIBackgroundModes`, which cargo-makepad adds from this crate's
`[package.metadata.ios-info-plist]`. Their message has no instance, and its
data is the push's payload (APNs' `userInfo`) as JSON. iOS limits how often it
delivers them, so use visible pushes for anything the user must see.

Visible pushes are shown by the OS without starting the app. To change what
they show, e.g. to decrypt them, use a notification service extension: see
`robius-notifications`' `run_service_extension`.

### Linux

Pushes come from a UnifiedPush distributor on the session bus, e.g.
KUnifiedPush. If there are several, `UNIFIEDPUSH_DISTRIBUTOR` names the user's
choice.

- `app_id` must be a valid D-Bus name: the app owns it while it runs, and
  distributors send its pushes there.
- To deliver a push while the app isn't running, a distributor has the session
  bus start the app through a D-Bus service file for `app_id`. Packages should
  install one as `/usr/share/dbus-1/services/<app_id>.service` (Flatpak:
  `/app/share/dbus-1/services/`):

  ```ini
  [D-BUS Service]
  Name=org.example.App
  Exec=/usr/bin/example-app --background-launch
  ```

  Without one, `init` writes one to `$XDG_DATA_HOME/dbus-1/services/` that
  runs the current executable with `--background-launch`. A file the app
  installs replaces it: one in another services folder, or one in that folder
  that robius-push didn't write.
- So the app's command-line parser must accept `--background-launch` (or the
  argument its own service file passes, e.g. GTK's `--gapplication-service`),
  and an app started with it must open no window and exit once it has handled
  its pushes. Makepad does this for `--background-launch`: it starts without a
  window until the app calls `Cx::request_ui()`, and exits on
  `Cx::quit_background_launch()`. An app that shows notifications with
  `robius-notifications` can leave the exit to it instead, so that the process
  also waits for the notifications it showed: take
  `robius_notifications::hold_process()` in the handler, keep it until the
  push is handled, then call `robius_notifications::set_quits_when_idle(true)`.
- A Flatpak app needs `--talk-name=org.unifiedpush.Distributor.*`.

### Windows

WNS needs the app to have package identity (MSIX, or a sparse package). Without
it, `get_providers()` returns an empty list and `register` fails with
`Error::Unsupported`. An app has one WNS channel, so every instance gets the
same channel URI, and messages have no instance. Raw notifications arrive as
messages while the app runs. Windows drops those that come while it doesn't,
since the crate registers no background task for them.

## Messages and background time

The handler gets each event on some thread, and must return quickly. The
process keeps running until a message drops, within the time the OS allows:

- Android: up to about 25 seconds for a UnifiedPush message, which a
  distributor may extend by raising the app to the foreground.
- iOS: about 30 seconds for a silent push.

`PushMessage::on_expiring` runs a callback when that time is about to run out,
so the app can save its progress and drop the message.

`PushEvent::NewEndpoint`, `PushEvent::Unregistered`, and
`PushEvent::MessagesDropped` come with a `Hold`, which keeps the process running
the same way and has its own `on_expiring`: on Android, a distributor or Google
Play services may start the app's process for one of them. Keep it until the app
server knows of the change, or the app has what the dropped messages were about.
That time can be short, so `register` gives the endpoint again on the app's next
start. Events that came with no time from the OS, like an endpoint the app asked
for while running, have a hold that keeps nothing. `PushMessage::into_hold`
turns a message into one, once the app has read it.

## Encryption

Each Web Push instance gets its own P-256 key pair and auth secret, which its
`Endpoint::WebPush` carries for the app server. Messages encrypted for them
(RFC 8291, `aes128gcm`) arrive decrypted. Senders that can't encrypt send
plaintext, which arrives as sent: Matrix homeservers do this through their
push gateway.

The crate saves each instance's registration, keys included, in a file only the
user can read, where backups don't take it on Android.

## Threads

Any thread can call these functions. The handler runs on an arbitrary thread.
Hand messages, and endpoint changes the app server must hear about, to the
app's own thread or async runtime, as in the example above. A UI toolkit's
event loop may not be running in a process the OS started for a push: on
Android such a process has no Makepad event loop, and on every platform
Makepad drops actions posted before `Event::Startup`, as in a background launch
before the app asks for its UI. So use `Cx::post_action()` only for UI updates.

On Linux, if any crate in the app turns on zbus's `tokio` feature, don't call
these functions from a D-Bus method that zbus's blocking API serves: they can
hang there.
