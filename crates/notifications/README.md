# robius-notifications

`robius-notifications` shows system notifications from an app and handles the
user's interactions with them: tapping/clicking a notification itself,
pressing one of its action buttons, typing a quick reply, dismissing it, etc.
It works the same way on Android, iOS, macOS, Windows and Linux,
and always keeps working even when the OS has to start the app just to deliver
a response to a notification interaction.

```rust,no_run
use robius_notifications::{
    Action, AppIdentity, Delivery, Interaction, InteractionKind, Launch, Notification,
    PermissionOptions,
};

// Once per process, before any window (Makepad: in `AppMain::init_process`).
let identity = AppIdentity::new("org.example.App", "Example");
if robius_notifications::register_app(identity)? == Launch::Exit {
    std::process::exit(0);
}
// Ends a launch without a UI once nothing is left to do (see Background launches).
robius_notifications::set_idle_handler(|| {
    robius_notifications::on_app_exit();
    std::process::exit(0);
})?;
robius_notifications::set_interaction_handler(|interaction: Interaction, completion| {
    match interaction.kind {
        // Work that needs no UI happens here, and `completion` drops once it's done.
        InteractionKind::Reply { text, .. } => {
            std::thread::spawn(move || {
                println!("sending {text}");
                drop(completion);
            });
            Delivery::Handled
        }
        // Everything else waits for the UI. A background launch has none until the app asks
        // its toolkit for one, so ask first.
        _ => Delivery::DeferToUi(interaction),
    }
})?;

// Once the UI exists. Keep the guard while the UI lives: dropping it removes this handler.
let _guard = robius_notifications::set_ui_interaction_handler(|interaction| {
    println!("open the conversation of notification {:?}", interaction.notification_id);
})?;

robius_notifications::request_permission(PermissionOptions::new(), |allowed| {
    if !matches!(allowed, Ok(true)) {
        return;
    }
    let shown = Notification::new()
        .set_id("new-message")
        .set_title("New message")
        .set_body("Hello from Robius!")
        .add_action(Action::button("mark-read", "Mark as read"))
        .add_action(Action::reply("reply", "Reply").set_placeholder("Type a reply…"))
        .add_metadata("conversation", "robius")
        .show();
    if let Err(e) = shown {
        eprintln!("{e}");
    }
})?;
# Ok::<(), robius_notifications::Error>(())
```

The metadata you attach with `add_metadata` comes back with every interaction,
so you can route it (e.g. which conversation to open) without keeping your own
bookkeeping. Only a tap on a Windows conversation header carries none (see
Message layout below).

## Platform behavior

- **Android** posts through `NotificationManager` with notification channels.
  With Makepad (see Android integration), buttons and quick replies go to its
  manifest receiver, so a reply typed after the app's process died still
  arrives, while taps and foreground ones go through its non-exported router
  activity. The minimum API level is 26 (Android 8.0).
- **iOS and macOS** use `UNUserNotificationCenter`, with buttons and quick
  replies through notification categories. Interactions also arrive when they
  launched the app. The minimum iOS version is 13: the crate links Apple's
  BackgroundTasks framework, and older iOS can't start an app that does.
- **Windows** uses WinRT toasts with a COM activator, so a click reaches the
  app even after it exited: Windows starts it again, and `register_app` returns
  `Launch::Notification`.
- **Linux** uses the `org.freedesktop.Notifications` D-Bus service, on X11 and
  Wayland alike. Interactions arrive while the app runs.

`show()` returning `Ok` means the notification was valid and handed on, not
that it was displayed: the OS may still hold it back (Do Not Disturb, a missing
permission, and so on). `show_then` reports the OS's answer.

## Terminology

Notification APIs use overlapping words for different things, so here's how
this crate's names map onto each platform's:

| This crate | What it is | Native name |
| ---------- | ---------- | ----------- |
| `NotificationChannel` / `set_channel` | a kind of notification users can tune | Android "notification channel", shown to users as a notification **"category"** |
| `NotificationChannel::set_group` | a titled **section of categories** in the system settings (e.g. one per account) | Android "notification channel group" |
| `Notification::set_group` | visual stacking of related notifications | iOS/macOS "thread identifier", Android "notification group" |
| `Conversation` / `set_conversation` | an ongoing chat with a person or a group | Android "conversation", the conversation id in Apple's communication notifications |
| `Urgency` | how strongly a notification interrupts | Android channel "importance", Apple "interruption level", Linux "urgency" hint |

One caution: iOS's `UNNotificationCategory` is *not* the "category" above. It's
Apple's action-set descriptor, which this crate manages when you `add_action`;
it never appears in this API.

## Conversations

Give a notification a `Conversation` and its messages, oldest first:

```rust,no_run
use std::time::SystemTime;
use robius_notifications::{Conversation, Message, Notification, Person};

let riley = Person::new("@riley:example.org", "Riley");
Notification::new()
    .set_id("room-42")
    .set_conversation(Conversation::new("room-42", "Team chat").set_group_conversation(true))
    .add_message(Message::new(riley.clone(), "Are we still on?", SystemTime::now()))
    .add_message(Message::new(riley, "See you at 10", SystemTime::now()))
    .show()?;
# Ok::<(), robius_notifications::Error>(())
```

- Messages need a conversation. With at least one, the crate builds the title,
  subtitle, body and the conversation's label from the conversation's name and
  the newest message, and ignores `set_title`, `set_subtitle` and `set_body`,
  so the conversation always shows.
- `set_timestamp` defaults to the newest message's time.
- Each notification keeps the newest `MAX_CONVERSATION_MESSAGES` (25)
  messages, and the crate keeps no history of its own: show the messages you
  want every time.
- A conversation without messages shows the title and body, and still carries
  the conversation's identity (Android's shortcut, Apple's thread).
- `Message::set_image` attaches a picture to a message, like the photo an
  image message carries. A notification that shows one picture shows its
  newest message's, else the notification's own `set_image`, and never an
  older message's, which would go with newer text. Android 9 and newer show
  each message's picture with it instead (see Android integration). A message
  with a picture still needs its text, like "Sent a photo", which stands in for
  the picture where it can't show.
- Avatars (`Conversation::set_icon`, `Person::set_icon`) and messages'
  pictures are left out when they can't be read, or on Android and Linux when
  their path isn't valid UTF-8, so they never fail a show. An unreadable
  `Notification::set_image` file fails the show with `Error::Io` instead, even
  a scheduled one, and on Android and Linux its path (on Linux, with symlinks
  resolved) must also be valid UTF-8, or the show fails with
  `Error::InvalidNotification`. A progress update, a reply notice or anything
  else the crate shows for the app leaves out an image it can't use instead.
  So keep each file while its notification shows: you may still update it,
  and Linux daemons and Windows read the file itself.
- PNG, JPEG and GIF pictures work everywhere. WebP works on Android, and on
  Linux only where the notification daemon can decode it: GNOME Shell, dunst
  and mako decode through gdk-pixbuf, which needs a WebP loader such as
  webp-pixbuf-loader, or a gdk-pixbuf built with glycin. On iOS, macOS and
  Windows a message's picture of another type is left out, and on iOS and
  macOS so is one over UserNotifications' 10 MB limit. The crate doesn't scale
  or convert pictures, so pass thumbnails rather than full-size photos.
- `remove_conversation` removes what the OS keeps about a conversation: its
  Android shortcut and channels, and with `apple-communication` the
  interactions donated under its id. Call it when the user leaves the
  conversation, not when they read it. `remove_all_conversations`, for logout,
  does that for the whole app, even what it published outside the crate:
  every conversation shortcut it published (disabling pinned ones), every
  per-conversation channel, and with that feature every interaction it
  donated. When one of several accounts logs out, call `remove_conversation`
  for each of its conversations instead.

How a conversation looks on each platform:

| | Group chat | One-to-one chat |
| - | ---------- | --------------- |
| Android | MessagingStyle with the conversation's title, one person per sender | MessagingStyle |
| iOS, macOS | title = sender, subtitle = conversation name; communication rendering with the `apple-communication` feature | title = sender |
| Windows | title = sender, the conversation name as attribution, its icon as the logo | title = sender, the conversation's or sender's icon as the logo |
| Linux | summary = conversation name, body = "Sender: text" | summary = sender |

### Message layout

Messaging apps on iOS, macOS and Windows show each message as its own
notification, stacked by conversation. `MessageLayout::Native` does the same
there, and shows one notification elsewhere, like the default
`MessageLayout::Combined`. Every message needs an id then, and each one can
carry metadata of its own:

```rust,no_run
use std::time::SystemTime;
use robius_notifications::{Conversation, Message, MessageLayout, Notification, Person};

let riley = Person::new("@riley:example.org", "Riley");
Notification::new()
    .set_id("room-42")
    .set_conversation(Conversation::new("room-42", "Team chat").set_group_conversation(true))
    .set_message_layout(MessageLayout::Native)
    .add_metadata("room", "room-42")
    .add_message(
        Message::new(riley.clone(), "Are we still on?", SystemTime::now())
            .set_id("$event-1")
            .add_metadata("event", "$event-1"),
    )
    .add_message(
        Message::new(riley, "See you at 10", SystemTime::now())
            .set_id("$event-2")
            .add_metadata("event", "$event-2"),
    )
    .show()?;
# Ok::<(), robius_notifications::Error>(())
```

- A message's metadata goes on top of the notification's, replacing its pairs
  with the same keys. A message's own notification carries its message's, and
  one that combines messages carries its newest message's, in either layout.
  Pairs you add with `add_combined_metadata` go on top of that where one
  notification combines the messages. So a tap can open the message it was on
  where each has a notification, and the oldest one where they share one: add
  `.add_combined_metadata("event", "$event-1")` above.
- Interactions with a message's notification report the conversation
  notification's id (`room-42` above), with that message's metadata, and a tap
  on the conversation's header on Windows reports that id with no metadata.
  `get_active_notification_ids` reports that id once, and `cancel` and
  `update_after_reply` take it for all of the messages.
- As with one notification, show every message you want shown each time. The
  crate removes the notifications of messages that are gone, updates the ones
  that changed without alerting, and posts the new ones, of which only the
  newest alerts. One the user dismissed stays gone while the app runs: the
  crate remembers the messages each show still includes until you cancel the
  id, call `cancel_all`, or a combined show of the id replaces them. So cancel
  a conversation's id once it's done, which frees that, and give each
  conversation one stable id with `set_id`.
- Each message's notification shows its message's picture, else the
  notification's image.
- A message's notification counts as changed when its text, metadata,
  actions, conversation, sender, the path of the picture it shows, or its group
  does. Anything else, like its time, stays as it was posted, so give a changed
  picture or avatar a new path. A message's picture that's left out counts as
  none, so its notification is updated without it. `set_badge_count` applies
  only when a message's notification is posted or updated, so with this layout
  set the badge with `set_app_badge`.
- `set_only_alert_once` and `set_replace_only` go by the whole conversation:
  the newest new message doesn't alert if any of its notifications was showing,
  and nothing shows once none of them is showing or queued.
- Each message's notification takes its message's time, which Windows shows,
  and otherwise the notification's options. iOS and macOS show when it was
  posted or last updated instead, and posting or updating an older message's
  notification updates the newer ones too, so the newest stays on top. It
  never reports a dismissal and never has a progress bar.
- Scheduled notifications stay combined, and so does everything before iOS 15
  and macOS 12, which can't post an older message without a banner. A combined
  show of an id replaces its message notifications, and a scheduled one takes
  them down right away, not when it shows.
- Windows stacks a conversation's toasts under a header with its name, and
  keeps about 20 toasts per app, so a busy conversation can push out other
  conversations' toasts.

## Quiet updates

Re-posting a notification the user already heard about shouldn't alert again,
and a quiet update shouldn't bring back one the user dismissed:

- `set_only_alert_once(true)` alerts only if nothing with this id is showing.
- `set_replace_only(true)` shows it only if a notification with this id is
  still showing or queued, and otherwise shows nothing. It needs an id set with
  `set_id`.
- For a scheduled notification, Android and Linux check both of these when it's
  due, but Apple and Windows check them when `show` is called.
- On Android, a notification dismissed soon after a `show` that isn't
  replace-only can come back with a quiet update made within about a second
  of that `show`.

## Progress, scheduling, and other modes

Every option below is safe to use anywhere: it maps to the native feature where
one exists, and does nothing where the platform has no such concept.

```rust,no_run
use std::time::{Duration, SystemTime};
use robius_notifications::{Notification, Progress};

// A download notification with a progress bar...
let id = Notification::new()
    .set_title("Downloading report.pdf")
    .set_progress(Progress::Determinate { current: 0, total: 100 })
    .show()?;
// ...moved quietly in place as bytes arrive (an error only means it's gone)...
let progress = Progress::Determinate { current: 30, total: 100 };
let _ = robius_notifications::update_progress(&id, progress);
// ...and shown again without the bar once it's done.
Notification::new()
    .set_id(&id)
    .set_title("Downloaded report.pdf")
    .show()?;

// A reminder shown 5 minutes from now:
Notification::new()
    .set_title("Meeting in 5 minutes")
    .set_scheduled_time(SystemTime::now() + Duration::from_secs(300))
    .show()?;
# Ok::<(), robius_notifications::Error>(())
```

- **Progress** (`set_progress`, `update_progress`): real progress bars on
  Android and Windows, updated without alerting again. Linux daemons that
  support the `value` hint show the percentage; Apple has no progress UI.
  Updating often is fine, since a later update replaces one still waiting,
  though each one that goes out redraws the notification. An update is dropped
  while the notification isn't showing, or while a later showing of its id
  waits for its time (which then shows the progress it was scheduled with),
  and so is one still waiting when its id is shown again or cancelled. One for
  an id that has no progress bar, or was cancelled or closed since, returns
  `Error::InvalidNotification`, where the crate hears of the close: on Android
  and Linux, and on Windows for a dismissal while the app runs. A show that
  fails, even because notifications are off, counts as a close, so when
  `update_progress` returns that error, stop updating rather than fail the
  work. Once the work is done, cancel the notification or show it again
  without progress, which frees what the crate keeps for its updates.
- **Scheduling** (`set_scheduled_time`): Apple and Windows schedule with the OS,
  so the notification shows even after the app exited. Android and Linux use
  the crate's own scheduler, which dies with the process. Past times show at
  once, and `cancel` also cancels a pending showing. Failures at the scheduled
  time are logged (with the `log` feature) and dropped, except that Android and
  Linux just leave out an image that's gone by then.
- **Timeouts** (`set_timeout`): the notification is removed after that long on
  Android, Windows and most Linux daemons (GNOME ignores it).
- **Persistent** (`set_persistent`): Android "ongoing", a Windows reminder (which
  Windows honors only with a button), Linux "resident"; Apple has none.
- **Lock screen** (`set_lock_screen_visibility`): Android only; elsewhere the OS
  decides.
- **Suggested actions** (`set_suggested_actions`): Android 10 and newer add
  buttons they suggest from the text, like "Open link" for what looks like a
  web address in it, or "Call" for a phone number. `false` turns those off for
  the notification, but not suggested replies, which go by the reply action.
  Other platforms suggest none.
- **Do Not Disturb** (`set_bypass_do_not_disturb`): Apple critical alerts (with
  `PermissionOptions::set_critical_alerts` and the entitlement) and Android
  channels that bypass it (with the user's grant).
- **Active notifications** (`get_active_notification_ids`): which of the
  app's notifications are still showing, counting the shows and cancels made
  before the call. On Android, a `cancel` or `cancel_all` made while the
  answer is pending can already count.
- **Stacking** (`set_group`): notifications with the same group stack together.
  On Android, the ones without a group stack too, except persistent ones, ones
  with a progress bar, which a stack would hide, and below Android 16, ones with
  a timeout. To keep one apart, give it a group of its own. Android needs a
  summary for each stack, so the crate posts and removes one itself. Tapping a
  stack opens the app, and isn't reported as an interaction.

## Handling interactions

Set both handlers once:

- `set_interaction_handler` at process start, before any UI (Makepad:
  `AppMain::init_process`; on iOS it must run before launch finishes). It gets
  every interaction together with a `Completion`, and returns
  `Delivery::Handled` or `Delivery::DeferToUi` for the ones that need the UI.
- `set_ui_interaction_handler` whenever a UI exists. It gets what the first
  handler deferred, including what came before the UI did, and everything when
  there's no first handler. Dropping its guard makes interactions queue again,
  e.g. while an Android process has no UI. On Windows, new clicks then go to
  the next launch with `register_app`, and don't reach an unpackaged app
  without it, until a UI handler is set again.

Interactions that come before a handler is set wait for one, in order, and are
kept until one is set. So an app that shows notifications sets a handler at
process start, even one that ignores everything. Setting the first handler
installs the OS listeners.

`OpenConversation` comes from a system surface that can outlive the
conversation, like an Android launcher shortcut, so treat it as "open this
conversation if it still exists".

`Completion` holds whatever the OS gives the app to finish one interaction (an
iOS background task and completion block, Android's keep-alive or job). Keep it
until the work is done, e.g. until a quick reply was sent, then drop it.
Dropping it lets the OS go only after every crate call made before the drop
has reached the OS, so a final status update is never lost to a frozen
process. If the OS might take the time back first,
`Completion::set_unfinished_notice` sets what to show then, and
`clear_unfinished_notice` takes it back once it no longer applies:

| Platform | When the OS takes the time back |
| -------- | ------------------------------- |
| iOS | the notice shows about 10 s after iOS suspends or ends the app |
| Android | the notice's first line becomes the status line of the notification the interaction came from, or the notice shows by itself |
| macOS, Windows, Linux | never shown: nothing expires while a desktop app runs |

The notice needs an id set with `set_id`, so the app can cancel it once it has
shown; `cancel` and `cancel_all` don't take back one that hasn't. On iOS it
waits with the system under that id until it shows: setting it replaces a
scheduled notification with that id, and clearing it or dropping the
`Completion` removes whatever is scheduled under that id. Give it an id that no
scheduled notification and no other live `Completion`'s notice uses. When iOS
takes the time back, the crate waits for the system at most about half a
second, so on a slow device a notice cleared, or a `Completion` dropped, just
before can still show, and a notice can show beside its id's message
notifications instead of replacing them.

`Completion::on_expiring` runs a callback when the OS takes the time back, for
what the app itself has to do by then. For example, iOS kills an app that it
suspends in the middle of writing to a database in an app group's container, so
an app that shares one with its extension has to stop writing there. The
callback usually runs on the main thread, and iOS suspends the app only once it
returns, which mustn't take longer than a few seconds.

After a quick reply, call `update_after_reply` (or show or cancel that id) once
there's news, since Android keeps the reply spinner going until the
notification changes. Android puts the reply on the notification ("You: …")
and shows `status` as its status line; the other platforms show `notice` as its
own notification and remove the notification once `is_sent`, though Linux
closes one that isn't persistent as soon as the user replies.

A quick reply the platform can't take text for (a Linux daemon without inline
replies) arrives as `Activated`, so the app opens the conversation instead.

## Threads and blocking

- Both handlers and every callback run on the crate's callback thread
  (`robius-notifications-callbacks`), one at a time, never on the caller's
  thread or an OS thread, so none may wait for another. A panic in one doesn't
  stop the next, though with `panic = "abort"` it ends the process.
  Interactions and callbacks (such as `show_then`'s) aren't ordered relative to
  each other. Long work belongs on the app's own threads, together with its
  `Completion`.
- OS calls run on the crate's OS thread (`robius-notifications-os`), in the
  order the app made them, also across threads: one task's calls across
  awaits, or a UI action handled after a task's message. The exception is a
  progress update still waiting its turn: a later one for the same
  notification replaces it, and showing or cancelling its id drops it.
- No call waits on the OS, except `register_app` (up to 30 s in a
  single-instance launch, and on Windows 60 s in one for a click, longer only
  while the running instance is frozen), `unregister_app` (for uninstallers)
  and `on_app_exit` (at most 2 seconds). Everything else checks its arguments
  and returns.
- Dropping a `UiHandlerGuard` anywhere but on the callback thread waits for a
  UI handler call in progress, so no interaction lands in a UI that's going
  away. Don't drop it on a thread the UI handler may be waiting for, e.g. the
  main thread while the handler calls another `robius` crate that waits for it.
- `Ok` means the call was valid and its work is queued. The OS's answer goes to
  the call's callback (`show_then`, `request_permission`,
  `get_notification_settings`, `get_active_notification_ids`) or, for calls
  without one, to the log with the `log` feature.

## Bringing your window forward

When a tap should bring your window forward, do it in the same turn the
interaction reaches your UI, before any other work:

- **Linux**: pass `Interaction::activation_token` to your toolkit's window
  activation (Makepad: `WindowRef::activate`). A click brings one, and so does
  a later launch's hand-off (see `set_single_instance`). The desktop accepts a
  token once, and only for a short while.
- **Windows**: raise your window from the interaction. The click gives your
  process the right to come forward, and a second launch hands that right on.
- **Apple and Android** bring the app forward themselves for body taps and for
  actions with `set_foreground(true)`, though a macOS launch for one starts
  without a window (see below).

## Background launches

Some interactions start the app without showing it: a Windows click on a toast
of an app that isn't running (one that calls `register_app`), or a macOS button
or reply, even a foreground one. The app can also start itself that way, e.g.
for a push (see `robius-push`). The process should then do its work without a
window and end once nothing is left to do:

- `get_launch()` (and `register_app`'s result) says `Launch::Notification` for
  a process started for an interaction. On macOS it can turn from `Normal` to
  `Notification` once launch finishes, going by the notification response
  macOS hands the launch; a launch that comes without one starts normally,
  with its window. Until launch finishes (or 60 s pass), a macOS process
  doesn't end through the idle handler.
- `set_idle_handler` runs its callback when such a process has nothing left to
  do: no live `Completion` or `ProcessHold`, nothing in a handler or waiting
  for the UI, no pending work, and at least one interaction came (or 60 s
  passed). End the process there. For a launch the OS started for
  interactions, the crate has already done what `on_app_exit` does. It never
  runs once a UI handler was set.
- `set_quits_when_idle(true)` ends a launch the app started itself the same
  way once that work is done, without waiting for an interaction, but leaves
  `on_app_exit` to the app's exit: a launch whose UI hasn't set its UI handler
  yet looks like one without a UI, and a UI handler set later takes the end
  back. So the idle handler should only end a launch without a UI, as
  Makepad's `Cx::quit_background_launch` does. `set_quits_when_idle(false)`
  keeps the process running until `true` again, a `Launch::Notification` one
  too. On Android and iOS, where the OS ends the app's processes, it does
  nothing.
- `hold_process()` keeps the process running until the `ProcessHold` it
  returns drops, whatever `set_quits_when_idle` says. Take one on the thread
  that gets new work, before handing the work on (e.g. in `robius-push`'s
  handler, for each push), and move it along with the work until that's done.
  Then the process can't end while the work is on its way, even if the app
  says `true` for earlier work meanwhile. It returns `None` once the process
  is ending (its idle handler runs or ran, `on_app_exit` was called, or
  `register_app` returned `Launch::Exit`), so the work came too late. It's
  cheap and safe on any thread. On Android and iOS it keeps nothing running,
  since there the OS's time for the work does (a `Completion`, a push's hold).
- `begin_work()` asks the OS for time to finish work of the app's own, like
  sending the message that the user wrote just before leaving the app. Call it
  as the app goes to the background, or once such work comes up there, and drop
  the `Completion` it returns when that's done. An unfinished notice on it tells
  the user what wasn't, and `Completion::has_expired` says whether the OS took
  the time back. iOS gives an app about 30 seconds, where it otherwise gets
  about 5, and Android a minute or more (with Makepad, see Android
  integration). Desktop apps keep running anyway, so there it only keeps a
  background launch from ending.
- `set_has_pending_work(true)` tells the OS the app has notification work it
  couldn't finish (e.g. a reply without a network). Android runs a job for it
  that survives reboots (with Makepad, see Android integration), iOS a
  background task where the app's Info.plist permits it, and a desktop
  background launch stays alive. On iOS, and on Android with Makepad, the OS
  then starts the app again with `InteractionKind::ResumeWork`. Handle that in
  the first handler and keep its `Completion` until the work is done, since
  deferring it lets the OS's time go at once.

On Linux, only the process that showed a notification gets its interactions,
and GNOME removes an app's notifications once that process leaves the bus. So
there the idle handler also waits until each notification the process showed
is closed (dismissed, expired on a daemon other than GNOME, which keeps them in
its list, or acted on, which closes one that isn't persistent), and until each
one it scheduled has shown, counting each from its `show` call. Elsewhere the
OS keeps an app's notifications after the app exits, and starts the app again
for their interactions, though on Windows only for an app that calls
`register_app` (see Windows integration).

On macOS, a button or reply that goes to the delegate the crate replaced (see
iOS and macOS integration) also launches the app without a window. The crate
waits for that delegate to finish before it runs the idle handler, but the app
isn't told.

A UI toolkit must not open a window in such a launch until the app asks for
one (Makepad does this on Windows and macOS, and on Linux for
`--background-launch`). So ask for one before deferring an interaction to the
UI handler there: a deferred interaction keeps the process alive until a UI
handler takes it.

Call `on_app_exit()` last as the app exits. It hands new clicks to the next
launch on Windows with `register_app` and removes this run's notifications on
Linux, since nothing could click them after the exit. On Windows with
`register_app`, dropping the UI handler's guard already hands new clicks to the
next launch, so a click during the rest of the shutdown starts a fresh process,
and one that Windows had already sent to the exiting process is passed on to a
fresh one, which `on_app_exit` waits for within its 2 seconds. One it can't
pass on in time is lost (logged with the `log` feature). On macOS and Linux, a
click that comes during the shutdown is lost.

## App identity

`register_app` comes first, once, before any window (on Apple platforms, before
launch finishes), on the thread that will create the windows:

```rust,no_run
use robius_notifications::{AppIdentity, Launch};

const STATUS_ICON: &[u8] = b"\x89PNG\r\n\x1a\n..."; // e.g. include_bytes!("status_icon.png")

let identity = AppIdentity::new("org.example.App", "Example")
    .set_status_icon(STATUS_ICON)
    .set_single_instance(true);
if robius_notifications::register_app(identity)? == Launch::Exit {
    std::process::exit(0);
}
# Ok::<(), robius_notifications::Error>(())
```

- The id names the app where the OS has no package or bundle id: the Windows
  AppUserModelID and the Linux desktop entry (the id of your installed
  `.desktop` file without the suffix, e.g. `org.example.App`; an entry named
  after your executable is found too). It's at most 128 characters (UTF-16
  units), with no whitespace, control characters or any of `<>:"/\|?*`, and
  doesn't end with a dot, since on Windows it also names the app's folder and
  registry key. Those ignore case, so don't tell two apps apart by case alone.
- The status icon is Android's status bar icon: a white mark on a transparent
  background, as a 96 x 96 PNG (24 dp at the densest screens). Only its alpha
  channel is drawn.
- `set_single_instance(true)` makes a later launch hand off to the running one
  (Windows and Linux; the other platforms keep one instance anyway), which gets
  `Activated` with an empty id; the later launch gets `Launch::Exit`. The
  running one takes hand-offs while it has a UI handler or never had one (a
  background launch), until it ends through the idle handler or calls
  `on_app_exit`, and makes them wait a moment while it checks whether it's
  idle. If it neither takes the hand-off nor exits within 30 s, the later
  launch starts normally beside it and takes its place once it exits (on
  Windows, it takes over clicks then too). The hand-off itself is quick,
  unless the running process is frozen (in a debugger, or while a crash dump
  is written), which `register_app` then waits out, logging after 5 s on Linux
  that it waits. `register_app` doesn't pass on the launch's arguments, so for
  a launch with URLs (deep links), call `robius-url-handler`'s `register`
  first, which does.
- `set_background_launch(true)` is for a launch that stays in the background,
  e.g. one that the login started (see `robius-autostart`'s
  `was_started_at_login`). If an instance with a UI handler is running, that one
  hears nothing of it, and the launch gets `Launch::Exit`. One without, e.g. a
  background launch for a push, finishes first, and then this launch takes its
  place. On Linux, a launch with `--background-launch` always is one.
- On Windows the crate also takes the app's icon from the executable. An MSIX
  package's manifest names the app and its icon instead; pass its
  `ToastActivatorCLSID` to `set_activator_clsid` (see App packaging
  requirements).

Command-line parsers must tolerate the arguments the OS and uninstallers add:
`-ToastActivated` and `-Embedding` (or `/Embedding`) on Windows, and
`--unregister-notifications`.

## Uninstalling

An uninstaller runs the app with `--unregister-notifications` before removing
it. `register_app` then removes what it stored in the OS and this app's
notifications, and returns `Launch::Exit`. Only Windows has anything to remove;
elsewhere the flag just returns `Launch::Exit`. The crate declares this step in
its `[package.metadata.uninstaller]` Cargo metadata, but packagers don't run it
on their own, so add it to your uninstaller before it deletes the app's files.
With NSIS, that's `ExecWait '"$INSTDIR\app.exe" --unregister-notifications'`.

## Badges

`set_app_badge(count)` sets the app's badge, and 0 clears it:

| Platform | Badge |
| -------- | ----- |
| iOS, macOS | the app icon badge |
| Windows | a packaged app's badge; for an unpackaged one, a count on the taskbar button ("1" to "9", then "9+") |
| Linux | the launcher entry's count, on docks that show one (KDE Plasma, Ubuntu Dock, Dash to Dock) |
| Android | nothing: launchers count notifications themselves |

## Pushed notifications

On iOS and macOS, the app's notification service extension can show a pushed
notification the way the app would, even while the app isn't running. The OS
hands it each push whose payload has `"mutable-content": 1` and an alert. The
extension is a small binary of its own, whose `main` calls
`run_service_extension`:

```rust,no_run
use robius_notifications::{Notification, PushedNotification};

fn main() {
    let result = robius_notifications::run_service_extension(|pushed: PushedNotification| {
        // Fetch what the push is about, e.g. by an id in `pushed.payload()`.
        let notification = Notification::new()
            .set_id("conversation-1")
            .set_title("Alice")
            .set_body("Are you coming?");
        if let Err(e) = pushed.show(&notification) {
            eprintln!("{e}");
        }
    });
    // It only returns when this process can't be an extension, and at once off Apple platforms.
    eprintln!("{result:?}");
}
```

- Each push gets its own thread for the handler. Answer it with `show`,
  `show_original` or `hide`; dropping it shows what was pushed. The OS gives
  the extension about 30 seconds and little memory (about 24 MB on iOS).
  `on_expiring` runs when the time is nearly up, and the original shows a
  second later unless the push is answered by then.
- `show` shows a notification as `Notification::show` would: it takes the
  place of the one showing with its id. The app knows it by that id
  afterwards: `get_active_notification_ids`, `cancel`, `show`,
  `update_after_reply` and interactions treat it like the app's own.
- `show_all` shows several, the last one on top. While Apple can't reach a
  device, it only keeps the newest push of each app, so this lets the next
  push also show what the device missed. The push itself becomes the first new
  notification, since the OS lists it by when it came, below whatever shows
  after it. The same goes for new messages with `MessageLayout::Native`.
- `hide` shows nothing. iOS only lets an extension do that with the
  `com.apple.developer.usernotifications.filtering` entitlement, which Apple
  grants on request. Without it, the push goes into the notification list
  without a banner or a sound, and is taken down again right away. `can_hide`
  says whether it stays out of the list altogether.
- `set_badge` sets the app's badge with the answer, unless the shown
  notification has a badge count of its own.
- The extension needs no `register_app` or handlers, since interactions go to
  the app. Other calls work there too, like `cancel`, and reach the OS before
  the push's answer.
- On macOS, the app can't see or remove anything the extension posts besides
  the push's answer. So `show_all` only shows the last notification there,
  which `can_show_several` says, and only takes down the messages that the
  others no longer include. With `MessageLayout::Native`, only the newest
  message shows, next to those that show already.
- The extension can't tell a message whose notification the user dismissed
  from a new one, so with `MessageLayout::Native` it shows such a message
  again, quietly, as the app does after a restart. Leave out messages the user
  has seen.
- The app and the extension share files only through an app group's
  directory (`robius_directories::app_group_dir`).
- An app that shows notifications itself while it's active (say, from a live
  connection) calls `set_present_pushed_while_active(false)` to avoid
  duplicates. While the app is active, a push that shows as it came then isn't
  presented at all, and one the extension showed only goes to the notification
  list, since it may have taken the place of one the app showed. Before iOS 14
  and macOS 11, where only a banner puts it in the list, it shows a banner
  without sound.

The extension's packaging:

- An `.appex` bundle in the app's `PlugIns` folder (`Contents/PlugIns` on
  macOS), with its own bundle id under the app's (e.g. `org.example.App.nse`),
  App ID and provisioning profile.
- In its Info.plist, `CFBundlePackageType` `XPC!` and an `NSExtension`
  dictionary with `NSExtensionPointIdentifier`
  `com.apple.usernotifications.service` and `NSExtensionPrincipalClass`
  `RobiusNotificationService`. On macOS, also `Subsystems`, an array with
  `NSExtensionService_Subsystem`, or macOS ends the extension after 2 seconds
  and shows the original. `run_service_extension` checks these three.
- The app group in the entitlements of both the app and the extension. On
  macOS, the extension also needs the App Sandbox, with
  `com.apple.security.network.client` to fetch anything.
- With the `apple-communication` feature, the extension shows communication
  notifications too. Their entitlement and `NSUserActivityTypes` go on the app
  (see App packaging requirements).

## Notification preferences

The OS owns notification preferences, but apps can read them back and open
them:

- `get_notification_settings(scope, ..)` reports the user's settings for the
  app, one channel, or one conversation. Android reports real per-channel and
  per-conversation state; iOS, macOS and Windows report the app's; Linux has no
  per-app permission, so it reports notifications as enabled, or
  `Error::NoService` without a notification daemon.
- `open_notification_settings(scope)` opens the OS settings: on Android down to
  one channel or conversation, on iOS the app's page, on macOS and Windows the
  system's notification settings. Linux has none and returns
  `Error::Unsupported`.
- `PermissionOptions::set_provides_app_settings(true)` tells Apple's settings
  UI that the app has its own notification settings screen. The user choosing
  that link arrives as `InteractionKind::OpenSettings`.

## Permission

Call `request_permission` before showing notifications. Android 13 and newer
and Apple show the system prompt once, then report the user's decision;
`PermissionOptions::set_provisional(true)` never prompts and gets Apple's quiet
delivery instead. Older Android versions and Windows report whether
notifications are enabled for the app, and Linux reports `Ok(true)`, or
`Error::NoService` without a notification daemon.
On Android, a request made while the app has no activity at all (a process
started for a button or a job) reports whether notifications are enabled. One
made while the app's activity is in the background prompts when that activity
comes back, and the callback waits until then.

## Metadata budget

A notification carries at most 16 metadata pairs, with no NUL in keys or
values, and at most `MAX_PORTABLE_METADATA_LEN` (512) bytes of keys and values
together, and so does each of its messages' metadata on top of it. Every
platform checks this, so a notification that works on one works on all. Windows
sets the number: it copies the metadata into the toast's arguments and each
button's, inside a 5 KB payload, and 512 bytes always fit with an id of up to
255 bytes, up to three buttons or quick replies whose ids are at most 32 bytes
(an `&`, `<`, `>`, `"` or `'` counts as its XML escape), and one of Windows'
own sounds. A message's own toast (`MessageLayout::Native`) has the
notification's id, one separator byte and the message's id as its id, and a
conversation header that carries no metadata, so 512 bytes fit there when the
two ids take at most 254 bytes together. The crate trims text and shortens or
drops that header to fit, and as a last resort drops the timestamp, the longer
banner duration, and the send button next to a quick reply's field.

## App packaging requirements

Most of this crate works with no app configuration. Everything that needs some
is listed here:

| Requirement | Needed for | Where |
| ----------- | ---------- | ----- |
| `minSdk` 26, compile SDK (`android.jar`) 33 or newer | the whole crate on Android | Android build config |
| iOS 13 or newer as the app's minimum version (`MinimumOSVersion` in Info.plist, `IPHONEOS_DEPLOYMENT_TARGET` for the build) | the whole crate on iOS (older iOS can't start an app that links BackgroundTasks) | iOS build config |
| `POST_NOTIFICATIONS`, `RECEIVE_BOOT_COMPLETED` and `ACCESS_NETWORK_STATE` permissions, plus the toolkit's four components | notifications on Android 13+, and interactions and retries after the process died | added by cargo-makepad from this crate's `[package.metadata.android-manifest]`, and Makepad fills the components for an app that depends on `robius-use-makepad`; other hosts add the permissions by hand and get the fallback (see Android integration) |
| `SCHEDULE_EXACT_ALARM` permission (optional) | scheduled notifications on time on Android 12+ | Android manifest |
| `ACCESS_NOTIFICATION_POLICY` permission, plus the user's grant | `set_bypass_do_not_disturb` on Android | Android manifest and the user |
| A provider with the authority `<package name>.robius.notifications` for the cache dir's `robius-notifications` folder | message images, and the `Notification::set_image` of a notification with messages, on Android 9+ (left out without it) | Android manifest (see Android integration) |
| `processing` in `UIBackgroundModes`, and `<bundle id>.robius-notifications.pending-work` in `BGTaskSchedulerPermittedIdentifiers` | retrying pending work in the background on iOS | added by cargo-makepad from this crate's `[package.metadata.ios-info-plist]` |
| `com.apple.developer.usernotifications.time-sensitive` | the full `Urgency::Critical` on Apple (downgraded without it) | Apple entitlements |
| `com.apple.developer.usernotifications.critical-alerts` (granted by Apple) | `set_bypass_do_not_disturb` on Apple | Apple entitlements |
| `com.apple.developer.usernotifications.communication`, plus `INSendMessageIntent` in `NSUserActivityTypes` | the `apple-communication` feature (plain rendering without them) | Apple entitlements and Info.plist |
| Running from a bundled `.app` | the whole crate on macOS (`Error::NoAppBundle` otherwise) | macOS packaging |
| A notification service extension: an `.appex` whose Info.plist names the `com.apple.usernotifications.service` extension point and the `RobiusNotificationService` class | `run_service_extension` (see Pushed notifications) | Apple packaging |
| `com.apple.developer.usernotifications.filtering` (granted by Apple) on the extension | `PushedNotification::hide` keeping a push out of the notification list altogether on iOS (without it, the push is there for a moment) | Apple entitlements |
| An installed `.desktop` file | the app's name, icon and badge on Linux | Linux packaging |
| The package manifest's `ToastActivatorCLSID`, passed to `set_activator_clsid` | `register_app` in an MSIX-packaged Windows app (`Error::InvalidAppIdentity` otherwise) | the app's `AppIdentity` |
| Running the app with `--unregister-notifications` before uninstalling it | removing the app's registration, icon, picture copies and notifications on Windows | the app's uninstaller |

## Android integration

The crate names the components it needs as roles in its Cargo metadata:
`intent-receiver`, `intent-activity`, `keep-alive-service` and `job-service`,
all non-exported. The UI toolkit names the classes that fill them at runtime
(through `robius-android-env`). Makepad does once the app depends on
`robius-use-makepad`, which a Makepad app needs for any Android call anyway,
since Makepad doesn't initialize `ndk-context`. Other toolkits don't. Without
the receiver or the router, the crate falls back to the app's launcher
activity: taps, replies and foreground buttons open the app, and background
buttons only reach a running process. Without the job service, `begin_work`
keeps nothing running, and `set_has_pending_work` can't start the app again, so
no `ResumeWork` comes: check for unfinished work when the app starts.

Asking for permission needs the app's current `Activity`, and so does the
fallback's check for a tap that started the app. Makepad provides it. An app
that uses `android-activity` 0.6.1 or newer (e.g., through winit, egui, or Bevy)
has to depend on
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

Without it, `request_permission` only reports whether notifications are
enabled, so Android 13 and newer never show the prompt.

- Every notification belongs to a channel. Without `set_channel`, each urgency
  gets its own default channel: "Quiet notifications", "Notifications",
  "Important notifications" and "Urgent notifications" (in English), and
  notifications asking to bypass Do Not Disturb get their own, like
  "Notifications that override Do Not Disturb". Android applies a channel's
  importance only when it's created; after that, only the user can change it.
- `Sound::Silent` silences just that notification, in its usual channel, except
  right after a replace-only show of its id with neither `Sound::Silent` nor
  `set_only_alert_once`: while that one still waits its turn (see below), the
  two can go out as one, which alerts even when nothing with that id is showing.
- `set_bypass_do_not_disturb` applies to the whole channel, from Android 9 on
  and only once the user gives the app Do Not Disturb access, until the user
  edits that channel.
- Conversations publish a long-lived launcher shortcut each, and a conversation
  the user customized posts in its own channel.
- Someone without an avatar shows as the first letter of their name in a circle,
  or as a silhouette if it has no letters. Android draws these itself, except in
  one-to-one chats on Android 15 and newer, so there the crate does.
- From Android 9 on, a message's image (`Message::set_image`) shows inline, or
  its text where the image can't (like on low-RAM devices), and a
  conversation's `set_image` goes on the newest message unless that has its
  own. A file Android can't decode is left out. System UI reads a copy of each
  image in `<cache dir>/robius-notifications/`, as
  `content://<package name>.robius.notifications/robius-notifications/<name>`,
  through the app's provider with that authority. The crate checks that the
  provider is the app's own, isn't exported, can grant access to the copy and
  serves it; otherwise it leaves these images out, a conversation's `set_image`
  included, and logs why, once. With Makepad, declare `MakepadFileProvider` in
  the app's `AndroidManifest.xml.template`, or add the authority (after a `;`)
  and the folder (after a `,`) to the one it has:

  ```xml
  <provider
      android:name="dev.makepad.android.MakepadFileProvider"
      android:authorities="{package_id}.robius.notifications"
      android:exported="false"
      android:grantUriPermissions="true">
      <meta-data
          android:name="dev.makepad.android.MakepadFileProvider.cacheDirs"
          android:value="robius-notifications" />
  </provider>
  ```

  androidx's `FileProvider` works too, with that authority and
  `<cache-path name="robius-notifications" path="robius-notifications/" />` in
  its paths. Copies stay while a notification shows them or is about to, and
  the rest are deleted once they've been unused for an hour, checked at most
  every 10 minutes when a message image is shared. `cancel_all` also deletes
  every copy that no post still waiting to go out uses, so call it at logout.
  `cancel` deletes none, so when one of several accounts logs out, its copies
  go once they've been unused for an hour and a message image is shared, or at
  the next `cancel_all`. Android 8.x draws no message images, so there the
  newest message's image, else `set_image`, is the large icon.
- A quick reply leaves the notification in place: call `update_after_reply`.
  The reply then shows as the user's own message, labelled "You" (in English).
- Every interaction intent carries a secret that only the app knows, so
  another app can't fake a tap, button or reply. That matters below Android
  13, where the receiver the crate registers at runtime is visible to other
  apps.
- In fallback mode, taps, quick replies and conversation shortcuts reach a
  running activity only if it calls `setIntent()` in `onNewIntent` (Makepad's
  does).
- The job ids `0x524E5057` and `0x524E4157` belong to this crate; don't use
  them for other jobs.
- Posts are paced under Android's 5-per-second limit, and at its cap of 50 per
  app (25 on Android 10 and 11), the least recently posted notification makes
  room. When more than about 30 scheduled ones fall due at once (each new
  group's summary counts, and slow image decodes lower the number), the rest may
  show only when the device next wakes.
- An immediate show's `show_then` answers once its post went out, after its
  turn; a scheduled one answers once it's scheduled, so a failure when it falls
  due is logged instead (see Scheduling). Shows of an id that went out as one
  get that post's answer, and one that a `cancel` or `cancel_all` took back
  before its turn gets `Ok`, as does a replace-only show with nothing to
  replace.

## iOS and macOS integration

- The app must run from a bundled `.app`, and its notification service
  extension from its `.appex`; a bare binary (`cargo run` on macOS) gets
  `Error::NoAppBundle` from every call that would reach the OS, while setting
  the handlers still succeeds.
- At its first show, permission request or handler setup, the crate becomes
  `UNUserNotificationCenter`'s delegate. A delegate it replaces, which it logs
  with the `log` feature, still gets the taps, buttons, replies, foreground
  presentations and settings links of notifications the crate didn't post or
  show through `PushedNotification::show`, such as other push notifications
  and other SDKs', where it implements them. The
  crate gets the rest, including the Settings app's settings link, until the
  app or an SDK sets another delegate, which takes them all from the crate for
  the rest of the run. On macOS, a button or reply that goes to the replaced
  delegate also launches the app without a window (see Background launches).
  The crate waits for that delegate to finish, but the app isn't told.
- `BGTaskSchedulerPermittedIdentifiers` in Info.plist, which cargo-makepad adds
  for this crate, turns off iOS's deprecated background fetch
  (`setMinimumBackgroundFetchInterval:` and
  `application:performFetchWithCompletionHandler:`). An app that still uses it
  should move to `BGAppRefreshTask`.
- `Urgency::High` is more prominent (a higher relevance score) and
  `Urgency::Critical` is time-sensitive, which needs its entitlement.
- Dismissals are never reported, since a dismiss action would launch the app.
- Keep action titles fixed: each set of actions becomes a notification category
  that the system keeps.
- Before iOS 16, clearing the badge with `set_app_badge(0)` also clears the
  app's delivered notifications.
- Images must be a type and size UserNotifications accepts (PNG, JPEG or GIF,
  up to about 10 MB), or they're left out. A file without an extension is typed
  by its first bytes, and the crate attaches a copy, so your file stays put.
- While the app is in the foreground, notifications still show, except that
  quiet ones (`Urgency::Low` or a quiet update) only go to the notification
  list, and pushes follow `set_present_pushed_while_active`.
- Before iOS 15 and macOS 12, quiet ones still show a banner while the app is
  in the background, and `Urgency::Low` still plays its sound. Before iOS 14
  and macOS 11 they also show a banner in the foreground, without a sound.
- An iOS unfinished notice shows without its image.

## Windows integration

- Call `register_app` first: it registers the AppUserModelID, the COM activator
  that starts the app for clicks, and the app's icon, all under
  `HKCU\Software\Classes` (an MSIX package's manifest has them instead).
  Without it, the crate derives an identity from the executable, and clicks
  reach the app only while it runs, and an unpackaged app's not while its UI
  handler's guard is dropped.
- With `register_app`, clicks, buttons and replies on toasts of an app that
  isn't running start it with `Launch::Notification`, scheduled toasts
  included (their dismissals aren't reported). A launch for a click while
  another instance runs, such as one that's exiting, can spend up to 60 s in
  `register_app` (longer only while that one is frozen) before it hands the
  click over or takes it itself.
- Elevated (administrator) runs get no notifications (`Error::Unsupported`),
  though a click that starts one still reports `Launch::Notification`, so the
  idle handler can end it.
- The taskbar count is put back when a window gets its taskbar button again or
  Explorer restarts. The crate watches for that with a message hook on the
  app's window threads, only while a count shows.
- A message's picture shows after the text, filling the toast's width. The
  notification's image shows at the top (as the hero image), only when no
  message's picture does.
- A picture whose name doesn't say its type (PNG, JPEG or GIF), like an avatar
  file without an extension, shows through a copy named for the type its first
  bytes call for, under `%LOCALAPPDATA%\robius-notifications`. A copy stays
  while one of the app's toasts shows it.
- Windows 10 1809 or newer.
- `set_badge_count` does nothing on Windows, and `set_group` only picks the
  header that message toasts stack under.

## Linux integration

- Buttons and body taps need a daemon with the `actions` capability (GNOME, KDE
  and most others), and quick replies the `inline-reply` capability (KDE
  Plasma). Without it, a quick reply shows as a button that opens the app.
- Timeouts and persistence depend on the daemon. GNOME ignores timeouts, and
  keeps a persistent notification through clicks and actions, with no banner
  while the app is focused. After a click, button or reply, the crate closes a
  notification that isn't persistent, as most daemons do themselves.
- KDE Plasma ignores the `value` hint and refuses the same text twice within
  about a second, and the crate quietly drops the progress updates it refuses.
  On Plasma 6.8 and earlier, a show that replaces a notification just as it
  closes can end up not showing, though `show_then` reported `Ok`.
- KDE Plasma 6.4 and later keep a notification with buttons in the history once
  its popup times out, where replacing it shows no popup. So there, a show that
  should alert again posts a new notification and then closes the earlier one.
- `on_app_exit` closes this run's notifications, since their clicks can't reach
  a later run. After a crash, KDE, dunst and mako keep them; GNOME removes them
  once the app's connection is gone. That's why a launch that
  `set_quits_when_idle` ends stays while they're open (see Background
  launches).
- After the notification daemon restarts, what the old one showed counts as
  gone: it leaves `get_active_notification_ids` without a `Dismissed`
  interaction, `update_progress` returns `Error::InvalidNotification` for it,
  and showing its id again posts a new notification. Closes and updates only
  go to the daemon that showed a notification, since a new one hands out the
  same ids to other notifications, even other apps'.
- GNOME can't replace a notification quietly, so a quiet update shows the
  banner again, without a sound.
- Conversations play the `message-new-instant` sound (GNOME plays nothing
  without one), except at `Urgency::Low`.
- Daemons show one picture, at icon size: the newest message's, else the
  notification's image, else the conversation's or the sender's avatar.
- Without `register_app`, the app's name is the executable's, and there's no
  desktop entry, so no app icon and no badge.
- A single instance's hand-off goes through a socket in the user's runtime
  folder (`$XDG_RUNTIME_DIR/robius-notifications`, in a Flatpak under
  `$XDG_RUNTIME_DIR/app/$FLATPAK_ID`), so it needs no permission in a Flatpak
  or a Snap, and leaves the app id's D-Bus name to the app (robius-push takes
  it). The interaction carries the later launch's activation token
  (`XDG_ACTIVATION_TOKEN`, else `DESKTOP_STARTUP_ID`). Without a runtime
  folder, every launch starts normally, and so it does where the
  `robius-notifications` folder there isn't the user's own, or others can
  change it.

## What maps where

| Option | Android | iOS/macOS | Windows | Linux |
| ------ | ------- | --------- | ------- | ----- |
| `Urgency` Low/Normal/High/Critical | channel importance low/default/high/high | passive/active/active (more relevant)/time-sensitive | no popup/normal/high priority/urgent (or high priority) | urgency 0/1/1/2 |
| `Sound::Silent` | silent for this notification | no sound | silent audio | `suppress-sound` |
| `set_only_alert_once` | ✓ | ✓ | ✓ | ✓ |
| `set_replace_only` | ✓ | ✓ | ✓ | ✓ |
| `set_reports_dismissal` | while the app runs | never | while the app runs | while the app runs |
| `set_timeout` | ✓ | – | ✓ | daemon-dependent |
| `set_timestamp` | ✓ | – | ✓ | – |
| `set_persistent` | ongoing | – | reminder (needs a button) | resident |
| `set_badge_count` | – | ✓ | – | – |
| `set_group` | ✓ | ✓ | message toasts' header | – |
| `MessageLayout::Native` | one notification | one per message (iOS 15+, macOS 12+) | one toast per message, under a conversation header | one notification |
| `set_image` | big picture; with messages, on the newest message (9+, needs the provider) or the large icon (8.x) | attachment | hero image | `image-path` |
| `Message::set_image` | with its message (9+, needs the provider); the newest message's is the large icon (8.x) | attachment | inline image | `image-path` |
| progress bars | ✓ | – | ✓ | `value` hint |
| scheduling | in the app | by the OS | by the OS | in the app |
| `set_authentication_required` | Android 12+ | ✓ | – | – |
| `set_semantic_action` | ✓ | – | – | – |
| `activation_token` | – | – | – | ✓ |
| `set_unfinished_notice` | ✓ | iOS | – | – |
| channels and channel groups | ✓ | – | – | – |
| lock-screen visibility | ✓ | – | – | – |
| `set_suggested_actions` | Android 10+ | – | – | – |
| `run_service_extension`, `set_present_pushed_while_active` | – | ✓ | – | – |
