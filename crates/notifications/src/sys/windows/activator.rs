//! The COM toast activator, which Windows calls for clicks, buttons and replies (starting the app
//! first when it isn't running), and the election of which of the app's processes takes them.

use std::{
    cell::RefCell,
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::Sender,
        Condvar, Mutex, PoisonError,
    },
    thread,
    time::{Duration, Instant},
};

use uuid::Uuid;
use windows::{
    core::{w, IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            GetLastError, SetLastError, BOOL, CLASS_E_NOAGGREGATION, CO_E_SERVER_STOPPING,
            ERROR_ALREADY_EXISTS, ERROR_SUCCESS, E_NOINTERFACE, E_POINTER, FALSE, HANDLE,
            REGDB_E_CLASSNOTREG, RPC_E_DISCONNECTED, S_OK, TRUE, WAIT_ABANDONED_0, WAIT_FAILED,
            WAIT_OBJECT_0,
        },
        System::{
            Com::{
                CoAllowSetForegroundWindow, CoCreateInstance, CoRegisterClassObject,
                CoRevokeClassObject, IClassFactory, IClassFactory_Vtbl, CLSCTX_LOCAL_SERVER,
                REGCLS, REGCLS_MULTIPLEUSE, REGCLS_SINGLEUSE,
            },
            Threading::{
                CreateEventW, CreateMutexW, ResetEvent, SetEvent, WaitForMultipleObjects,
                WaitForSingleObject, INFINITE,
            },
        },
        UI::Notifications::{
            INotificationActivationCallback, INotificationActivationCallback_Vtbl,
            NOTIFICATION_USER_INPUT_DATA,
        },
    },
};

use super::{
    identity::{self, Identity},
    toast_xml, CompletionInner,
};
use crate::{
    completion::{self, Completion},
    dispatch,
    identity::Launch,
    interaction::{self, Interaction, InteractionKind},
    lifetime::{self, Pause},
    lock, split,
};

/// How long a launch waits for the primary to take its hand-off, or to exit.
const ELECTION_WAIT: Duration = Duration::from_secs(30);
/// How long COM gives a server it started to register, so how long that server's click can take.
const SERVER_START_WAIT: Duration = Duration::from_secs(60);
/// A pause between hand-offs the primary refused, so a stuck one can't keep this thread spinning.
const HAND_OFF_RETRY_DELAY: Duration = Duration::from_millis(100);
/// What the app's processes pass for the AUMID when they hand clicks to one another. No real AUMID
/// has a space, so a process can tell these from the shell's clicks.
const HAND_OFF_AUMID: PCWSTR = w!("robius-notifications hand-off");
/// The same for a background launch, which only asks whether the primary has a UI.
const BACKGROUND_LAUNCH_AUMID: PCWSTR = w!("robius-notifications background launch");
/// A pause before a background launch asks again, since nobody waits for it.
const BACKGROUND_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Whether this process takes clicks, which `on_app_exit` waits to see end, the calls running
/// right now, which pausing waits out, the references COM holds to our activator, which
/// `on_app_exit` waits for COM to let go of, the calls let in after it stopped, and the clicks
/// still on their way to another instance.
static CALLS: Mutex<Calls> = Mutex::new(Calls {
    is_open: false,
    running: 0,
    activators: 0,
    arriving: 0,
    passing_on: 0,
});
static CALLS_CHANGED: Condvar = Condvar::new();
/// Whether COM can't bring this app's clicks anywhere, so each toast's own events have to.
static NEEDS_TOAST_EVENTS: AtomicBool = AtomicBool::new(false);
/// A COM-started process keeps its clicks here while it finds out whether it's the primary.
static CAPTURED: Mutex<Option<Vec<Activation>>> = Mutex::new(None);
static CAPTURED_ONE: Condvar = Condvar::new();
/// Clicks that reached this process once it hands new ones to the next launch, in order, for the
/// OS thread to pass on.
static TO_PASS_ON: Mutex<Vec<Activation>> = Mutex::new(Vec::new());

thread_local! {
    static REGISTRATION: RefCell<Registration> = RefCell::new(Registration::default());
}

/// How this process takes clicks, as the OS thread sees it.
#[derive(Default)]
struct Registration {
    /// The class this process registers whenever it takes the app's clicks.
    clsid: Option<GUID>,
    /// Live registrations of our class object.
    cookies: Vec<u32>,
    /// Set while this process takes clicks, which tells later launches they can hand off to it.
    ready: Option<HANDLE>,
    paused: bool,
    /// Whether Windows knows our class as the app's activator, from the registry or a manifest.
    is_activator_known: bool,
    /// Whether Windows can start the app for a click while no process has our class registered.
    has_server: bool,
}

impl Registration {
    /// Toasts bring their own clicks while COM can't bring them anywhere: Windows doesn't know our
    /// class, or registering it failed and there's no server to start instead.
    fn update_toast_events(&self, has_failed_to_register: bool) {
        let needs_toast_events =
            !self.is_activator_known || (has_failed_to_register && !self.has_server);
        NEEDS_TOAST_EVENTS.store(needs_toast_events, Relaxed);
    }
}

struct Calls {
    /// Closes once our class object is revoked and no call is running, so a client still holding
    /// our activator gets refused, unless this process hands clicks on. An idle check leaves it
    /// open until the process decides to exit, and registering our class again opens it, as when
    /// a UI handler set after the idle handler ran takes that end back.
    is_open: bool,
    running: usize,
    /// References COM holds to our activator, through any of which a click may still come.
    activators: u32,
    /// Calls let in while closed, since this process hands clicks on, until they return.
    arriving: usize,
    /// Clicks this process took to pass on that haven't left it yet.
    passing_on: usize,
}

/// A click as COM hands it over: the toast's arguments and anything the user typed.
/// Empty arguments mean "open the app".
#[derive(Default)]
struct Activation {
    arguments: String,
    inputs: Vec<(String, String)>,
}

/// What the user did, from a toast's arguments and what they typed into its inputs.
pub(super) fn parse_interaction(
    arguments: &str,
    input: impl FnOnce(&str) -> Option<String>,
) -> Interaction {
    let Some(toast_xml::Arguments {
        id,
        action_id,
        metadata,
        ..
    }) = toast_xml::decode_arguments(arguments)
    else {
        // No arguments, like a click on the app's name in Notification Center: open the app.
        return Interaction {
            notification_id: String::new(),
            kind: InteractionKind::Activated,
            metadata: Vec::new(),
            activation_token: None,
        };
    };
    let kind = if action_id.is_empty() {
        InteractionKind::Activated
    } else {
        // A quick reply's input has its action's id, as the toast's XML could hold it.
        match input(&toast_xml::get_input_id(&action_id)) {
            Some(text) => InteractionKind::Reply { action_id, text },
            None => InteractionKind::Action { id: action_id },
        }
    };
    // Windows hands the activated app the right to come forward itself, so there's no token.
    Interaction {
        // A message's toast reports the conversation notification's id.
        notification_id: split::get_parent_id(&id).to_owned(),
        kind,
        metadata,
        activation_token: None,
    }
}

/// On the OS thread: decides whether this process takes the app's clicks, and tells `register_app`
/// as soon as it knows. A mutex picks the primary, and an event says while it takes clicks.
pub(super) fn elect(
    identity: &'static Identity,
    clsid: Uuid,
    launch: Launch,
    reply: Sender<Launch>,
) {
    let name = identity::format_braced_clsid(&clsid);
    let clsid = identity::to_guid(&clsid);
    let instance_name = HSTRING::from(format!(r"Local\{name}-instance"));
    let ready_name = HSTRING::from(format!(r"Local\{name}-ready"));
    let objects = unsafe {
        SetLastError(ERROR_SUCCESS);
        let instance = CreateMutexW(None, TRUE, &instance_name);
        let is_first = GetLastError() != ERROR_ALREADY_EXISTS;
        let ready = CreateEventW(None, TRUE, FALSE, &ready_name);
        instance.and_then(|instance| ready.map(|ready| (instance, ready, is_first)))
    };
    let (instance, ready, is_first) = match objects {
        Ok(objects) => objects,
        Err(error) => {
            log_warn!("couldn't hold the instance election, so this process takes clicks: {error}");
            return become_primary(identity, clsid, None, Some((reply, launch)), Vec::new());
        }
    };
    // Neither handle is ever closed, since closing the mutex would give up this process's claim.
    if is_first {
        return become_primary(
            identity,
            clsid,
            Some(ready),
            Some((reply, launch)),
            Vec::new(),
        );
    }
    let outcome = if launch == Launch::Notification {
        contest_click(&clsid, instance, ready)
    } else if identity.single_instance && identity.background_launch {
        wait_for_ui_or_exit(&clsid, instance, ready)
    } else if identity.single_instance {
        // A normal launch hands the primary "open the app", or takes over if it exits.
        let deadline = Instant::now() + ELECTION_WAIT;
        loop {
            match wait_for_election(instance, ready, deadline) {
                Wake::Primary => break Outcome::Primary(Vec::new()),
                Wake::Ready => match hand_off(&clsid, &mut vec![Activation::default()]) {
                    Ok(()) => break Outcome::HandedOff,
                    Err(error) => {
                        log_warn!("couldn't hand this launch to the running instance: {error}");
                        thread::sleep(HAND_OFF_RETRY_DELAY);
                    }
                },
                Wake::Timeout => break Outcome::Beside(Vec::new()),
            }
        }
    } else {
        // Clicks keep going to the primary while it runs.
        Outcome::Beside(Vec::new())
    };
    match outcome {
        Outcome::Primary(clicks) => {
            become_primary(identity, clsid, Some(ready), Some((reply, launch)), clicks)
        }
        Outcome::HandedOff => {
            let _ = reply.send(Launch::Exit);
        }
        Outcome::Beside(clicks) => {
            let _ = reply.send(launch);
            for click in clicks {
                deliver(click);
            }
            // A thread of its own waits for the primary to exit, then this process takes over.
            let spawned = thread::Builder::new()
                .name("robius-notifications-election".to_owned())
                .spawn(move || {
                    let woke = unsafe { WaitForSingleObject(instance, INFINITE) };
                    if woke != WAIT_OBJECT_0 && woke != WAIT_ABANDONED_0 {
                        return;
                    }
                    dispatch::submit(move || {
                        become_primary(identity, clsid, Some(ready), None, Vec::new())
                    });
                    // A mutex belongs to the thread that took it, so this thread never exits.
                    loop {
                        thread::park();
                    }
                });
            if let Err(error) = spawned {
                log_error!("couldn't start waiting for the running instance to exit: {error}");
            }
        }
    }
}

/// On the OS thread, for an app that never called `register_app`: takes clicks for the identity
/// derived from the executable, once and without an election.
pub(super) fn register_derived(identity: &'static Identity) {
    let is_set_up = needs_toast_events()
        || REGISTRATION.with_borrow(|registration| registration.clsid.is_some());
    if is_set_up {
        return;
    }
    match identity.clsid {
        Some(clsid) => become_primary(identity, identity::to_guid(&clsid), None, None, Vec::new()),
        // A package names its activator in its manifest, and the app never said which.
        None => NEEDS_TOAST_EVENTS.store(true, Relaxed),
    }
}

/// Whether this process's toasts only get clicks through their own events.
pub(super) fn needs_toast_events() -> bool {
    NEEDS_TOAST_EVENTS.load(Relaxed)
}

/// On the OS thread: stops taking clicks, so the next one starts a new process instead. An idle
/// check still takes the ones from activators COM already holds, which keep the process busy.
pub(super) fn pause(reason: Pause) {
    let ready = REGISTRATION.with_borrow_mut(|registration| {
        registration.paused = true;
        registration.ready
    });
    // Later launches stop handing off first, so none reaches a class object that's going away.
    if let Some(ready) = ready {
        let _ = unsafe { ResetEvent(ready) };
    }
    revoke_all(reason != Pause::ForIdleCheck);
}

/// On the OS thread: takes clicks again after `pause`, if this process is the one that takes them.
pub(super) fn resume() {
    let (clsid, ready) = REGISTRATION.with_borrow_mut(|registration| {
        registration.paused = false;
        (registration.clsid, registration.ready)
    });
    let Some(clsid) = clsid else {
        return;
    };
    let registered = register(&clsid, REGCLS_MULTIPLEUSE);
    match &registered {
        Ok(()) => {
            if let Some(ready) = ready {
                let _ = unsafe { SetEvent(ready) };
            }
        }
        Err(error) => log_error!("couldn't take toast clicks again: {error}"),
    }
    REGISTRATION.with_borrow(|registration| registration.update_toast_events(registered.is_err()));
}

/// Waits up to `timeout` for this process to stop taking clicks, if it took any, for COM to let
/// go of our activator, and to pass on the clicks that still came. A client that got our
/// activator just before the pause calls it only after that, so its click is still on its way.
pub(super) fn wait_until_paused(timeout: Duration) {
    let (calls, wait) = CALLS_CHANGED
        .wait_timeout_while(lock(&CALLS), timeout, |calls| {
            calls.is_open || calls.activators > 0 || calls.arriving > 0 || calls.passing_on > 0
        })
        .unwrap_or_else(PoisonError::into_inner);
    let is_passing_on = calls.arriving > 0 || calls.passing_on > 0;
    drop(calls);
    if !wait.timed_out() {
        return;
    }
    if is_passing_on {
        log_warn!(
            "toast clicks were still on their way to another instance as this process exited"
        );
    } else {
        log_warn!("toast clicks could still reach this process as it exited");
    }
}

/// How an election ends for a process that found another primary.
enum Outcome {
    /// The primary exited, so this process takes the app's clicks, starting with these and any
    /// it's still capturing.
    Primary(Vec<Activation>),
    /// The primary took this launch over, so this process exits.
    HandedOff,
    /// This process runs next to the primary and delivers these clicks itself, then becomes the
    /// primary once that one exits.
    Beside(Vec<Activation>),
}

enum Wake {
    Primary,
    Ready,
    Timeout,
}

/// A process COM started for a click while another is primary. It takes the click, then hands it
/// to the primary, or delivers it itself if the primary exits or never gets ready.
fn contest_click(clsid: &GUID, instance: HANDLE, ready: HANDLE) -> Outcome {
    let started = Instant::now();
    *lock(&CAPTURED) = Some(Vec::new());
    // COM's pending launch completes with the first class object to register, so ours goes up now.
    let can_get_click = match register(clsid, REGCLS_SINGLEUSE) {
        Ok(()) => true,
        Err(error) => {
            log_warn!("couldn't register the toast activator for this click: {error}");
            false
        }
    };
    let mut clicks = Vec::new();
    loop {
        match wait_for_election(instance, ready, started + ELECTION_WAIT) {
            Wake::Primary => return Outcome::Primary(clicks),
            Wake::Ready => {
                if clicks.is_empty() && can_get_click {
                    // COM brings its click within its server start window, if it brings us one.
                    let timeout =
                        (started + SERVER_START_WAIT).saturating_duration_since(Instant::now());
                    drop(
                        CAPTURED_ONE
                            .wait_timeout_while(lock(&CAPTURED), timeout, |captured| {
                                captured.as_ref().is_some_and(Vec::is_empty)
                            })
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                }
                // Ours goes first, so the hand-off can only reach the primary.
                revoke_all(true);
                clicks.extend(stop_capturing());
                if clicks.is_empty() {
                    // COM gave the click to the primary instead.
                    return Outcome::HandedOff;
                }
                match hand_off(clsid, &mut clicks) {
                    Ok(()) => return Outcome::HandedOff,
                    Err(error) => {
                        log_warn!("couldn't hand a toast click to the running instance: {error}");
                        thread::sleep(HAND_OFF_RETRY_DELAY);
                    }
                }
            }
            Wake::Timeout => {
                clicks.extend(stop_capturing());
                return Outcome::Beside(clicks);
            }
        }
    }
}

/// A background launch while another process is primary. One with a UI makes it unnecessary, and
/// one without, e.g. one that COM started for a quick reply, finishes before this one takes over.
fn wait_for_ui_or_exit(clsid: &GUID, instance: HANDLE, ready: HANDLE) -> Outcome {
    let mut deadline = None;
    loop {
        match wait_for_election(instance, ready, Instant::now() + ELECTION_WAIT) {
            Wake::Primary => return Outcome::Primary(Vec::new()),
            Wake::Ready => match ask_for_ui(clsid) {
                Ok(()) => return Outcome::HandedOff,
                Err(error) if error.code() == RPC_E_DISCONNECTED => deadline = None,
                Err(error) => {
                    let deadline = *deadline.get_or_insert_with(|| Instant::now() + ELECTION_WAIT);
                    if Instant::now() >= deadline {
                        log_warn!(
                            "couldn't ask the running instance, so this launch ends: {error}"
                        );
                        return Outcome::HandedOff;
                    }
                }
            },
            // It doesn't take launches right now.
            Wake::Timeout => {}
        }
        thread::sleep(BACKGROUND_RETRY_DELAY);
    }
}

/// Succeeds if the primary has a UI, and fails with `RPC_E_DISCONNECTED` if it doesn't.
fn ask_for_ui(clsid: &GUID) -> windows::core::Result<()> {
    let target: INotificationActivationCallback =
        unsafe { CoCreateInstance(clsid, None, CLSCTX_LOCAL_SERVER) }?;
    unsafe { target.Activate(BACKGROUND_LAUNCH_AUMID, w!(""), &[]) }
}

/// Waits until this process owns the instance mutex or, before `deadline`, the primary is ready
/// for a hand-off.
fn wait_for_election(instance: HANDLE, ready: HANDLE, deadline: Instant) -> Wake {
    let left = deadline.saturating_duration_since(Instant::now());
    let timeout = u32::try_from(left.as_millis()).unwrap_or(INFINITE - 1);
    // The mutex comes first, so a crashed primary's event, still set, can't hide that it's gone.
    let woke = unsafe { WaitForMultipleObjects(&[instance, ready], FALSE, timeout) };
    if woke == WAIT_OBJECT_0 || woke == WAIT_ABANDONED_0 {
        Wake::Primary
    } else if woke.0 == WAIT_OBJECT_0.0 + 1 && !left.is_zero() {
        Wake::Ready
    } else {
        if woke == WAIT_FAILED {
            log_warn!("waiting for the instance election failed");
        }
        Wake::Timeout
    }
}

/// Hands `clicks` in order to the process COM brings our class from, the primary or a new
/// instance, through its own activator, dropping each one it took.
fn hand_off(clsid: &GUID, clicks: &mut Vec<Activation>) -> windows::core::Result<()> {
    let target: INotificationActivationCallback =
        unsafe { CoCreateInstance(clsid, None, CLSCTX_LOCAL_SERVER) }?;
    // Lets it come forward, a right this process has as the user's launch or COM's click.
    let _ = unsafe { CoAllowSetForegroundWindow(&target, None) };
    while let Some(click) = clicks.first() {
        let keys: Vec<HSTRING> = click.inputs.iter().map(|(key, _)| key.into()).collect();
        let values: Vec<HSTRING> = click.inputs.iter().map(|(_, value)| value.into()).collect();
        let inputs: Vec<NOTIFICATION_USER_INPUT_DATA> = keys
            .iter()
            .zip(&values)
            .map(|(key, value)| NOTIFICATION_USER_INPUT_DATA {
                Key: PCWSTR(key.as_ptr()),
                Value: PCWSTR(value.as_ptr()),
            })
            .collect();
        // Marked, so a process handing clicks on refuses it rather than passing it on again.
        unsafe { target.Activate(HAND_OFF_AUMID, &HSTRING::from(&click.arguments), &inputs) }?;
        clicks.remove(0);
    }
    Ok(())
}

/// Takes the app's clicks: registers the class object, answers `register_app` and delivers clicks
/// this process already holds, then writes the registry and tells later launches it's ready.
fn become_primary(
    identity: &'static Identity,
    clsid: GUID,
    ready: Option<HANDLE>,
    answer: Option<(Sender<Launch>, Launch)>,
    clicks: Vec<Activation>,
) {
    let paused = REGISTRATION.with_borrow_mut(|registration| {
        registration.clsid = Some(clsid);
        registration.ready = ready;
        registration.paused
    });
    // Clicks that come once ours is registered queue behind the ones this process holds.
    lock(&CAPTURED).get_or_insert_with(Vec::new);
    // A process that already stopped taking clicks registers only if it resumes.
    let registered = (!paused).then(|| register(&clsid, REGCLS_MULTIPLEUSE));
    if let Some((reply, launch)) = answer {
        let _ = reply.send(launch);
    }
    // A click COM brings while these go out waits on the lock, then follows them.
    let mut captured = lock(&CAPTURED);
    let still_captured = captured.take().unwrap_or_default();
    for click in clicks.into_iter().chain(still_captured) {
        deliver(click);
    }
    drop(captured);
    let written = identity::write_registration(identity);
    if let Some(Err(error)) = &registered {
        log_error!("couldn't register the toast activator: {error}");
    }
    if let Err(error) = &written {
        log_error!("couldn't register the app for notifications: {error}");
    }
    // An earlier run's entries can still name our class after a failed write.
    let is_activator_known = written.is_ok() || identity::is_activator_in_registry(identity);
    REGISTRATION.with_borrow_mut(|registration| {
        registration.is_activator_known = is_activator_known;
        registration.has_server = !identity.is_derived;
        registration.update_toast_events(matches!(registered, Some(Err(_))));
    });
    if let (Some(Ok(())), Some(ready)) = (&registered, ready) {
        let _ = unsafe { SetEvent(ready) };
    }
}

/// On the OS thread: registers our class object, so COM brings this process clicks.
fn register(clsid: &GUID, flags: REGCLS) -> windows::core::Result<()> {
    // Opened first, so COM's first call through the new registration isn't refused.
    lock(&CALLS).is_open = true;
    let factory = unsafe { IUnknown::from_raw(FACTORY.as_raw()) };
    let cookie = unsafe { CoRegisterClassObject(clsid, &factory, CLSCTX_LOCAL_SERVER, flags) }?;
    REGISTRATION.with_borrow_mut(|registration| registration.cookies.push(cookie));
    Ok(())
}

/// On the OS thread: revokes our class object and waits out the calls already running, which only
/// queue a click or hand out an activator. With `closes`, later calls are refused.
fn revoke_all(closes: bool) {
    let cookies =
        REGISTRATION.with_borrow_mut(|registration| std::mem::take(&mut registration.cookies));
    for cookie in cookies {
        // A single-use registration that took its click is already gone.
        let _ = unsafe { CoRevokeClassObject(cookie) };
    }
    close_calls_if(|| closes);
}

/// Waits out the calls already running, then refuses later ones if `should_close` holds. It's
/// judged under the lock, so no call slips in between. Returns whether it closed.
pub(super) fn close_calls_if(should_close: impl FnOnce() -> bool) -> bool {
    let mut calls = CALLS_CHANGED
        .wait_while(lock(&CALLS), |calls| calls.running > 0)
        .unwrap_or_else(PoisonError::into_inner);
    if !should_close() {
        return false;
    }
    calls.is_open = false;
    drop(calls);
    CALLS_CHANGED.notify_all();
    true
}

fn deliver(click: Activation) {
    interaction::deliver(
        get_interaction(&click),
        Completion::new(CompletionInner::default()),
    );
}

/// Delivers `click` here, unless new clicks go to the next launch. Then the shell's goes on to
/// another instance, since the shell doesn't send it again, and one from the app's own processes
/// is refused, so it retries and takes over once this process exits.
fn deliver_or_pass_on(click: Activation, is_hand_off: bool) -> HRESULT {
    let completion = || Completion::new(CompletionInner::default());
    if interaction::deliver_unless_handed_on(get_interaction(&click), completion) {
        return S_OK;
    }
    if is_hand_off {
        return RPC_E_DISCONNECTED;
    }
    lock(&CALLS).passing_on += 1;
    lock(&TO_PASS_ON).push(click);
    // Queued behind the pause that came with handing clicks on, so it finds ours revoked.
    dispatch::submit(pass_on);
    S_OK
}

/// On the OS thread: hands the clicks `deliver_or_pass_on` queued to another instance, once our
/// class object is revoked. They're delivered here instead once a UI handler is back, or when
/// no instance can take them.
fn pass_on() {
    if lock(&TO_PASS_ON).is_empty() {
        return;
    }
    let (clsid, paused, has_server) = REGISTRATION.with_borrow(|registration| {
        (
            registration.clsid,
            registration.paused,
            registration.has_server,
        )
    });
    // Read under the routing lock, so when it says so, the pause that came with it is queued.
    let hands_on = interaction::with_routing_locked(lifetime::hands_clicks_on);
    if hands_on && !paused {
        // That pause is queued behind this job, so this waits for it.
        dispatch::submit(pass_on);
        return;
    }
    let mut clicks = std::mem::take(&mut *lock(&TO_PASS_ON));
    let count = clicks.len();
    if hands_on {
        if let Some(clsid) = clsid {
            // With ours revoked, COM brings another instance that has our class registered, or
            // starts a new one where Windows can start the app.
            if let Err(error) = hand_off(&clsid, &mut clicks) {
                // Without a server to start, that only means no other instance has our class.
                if has_server || error.code() != REGDB_E_CLASSNOTREG {
                    log_warn!("couldn't pass toast clicks on to another instance: {error}");
                }
            }
        }
        // What can't go on waits here, in case a UI handler comes back.
        for click in clicks {
            deliver(click);
        }
    } else {
        // A UI handler came back, unless it's gone again, which queues them anew.
        for click in clicks {
            let _ = deliver_or_pass_on(click, false);
        }
    }
    let mut calls = lock(&CALLS);
    calls.passing_on -= count;
    if calls.passing_on == 0 {
        CALLS_CHANGED.notify_all();
    }
}

/// What the user did, from a click as COM handed it over.
fn get_interaction(click: &Activation) -> Interaction {
    parse_interaction(&click.arguments, |key| {
        click
            .inputs
            .iter()
            .find(|(input, _)| input == key)
            .map(|(_, text)| text.clone())
    })
}

fn stop_capturing() -> Vec<Activation> {
    lock(&CAPTURED).take().unwrap_or_default()
}

/// Counts a `CreateInstance` or `Activate` call while it runs.
struct CallInProgress;

/// Counts a call let in after this process stopped taking clicks, until it returns.
struct Arriving;

/// Whether a call gets in, and what counts it.
enum Entry {
    /// This process takes clicks.
    Open(CallInProgress),
    /// This process stopped taking clicks but hands them on, so a click still gets in.
    LetIn(Arriving),
    Refused,
}

impl CallInProgress {
    /// Counts a call, unless this process stopped taking clicks and doesn't hand them on. It's
    /// decided and counted under the lock `wait_until_paused` waits on, so that can't miss a click
    /// let in.
    fn enter() -> Entry {
        let mut calls = lock(&CALLS);
        if calls.is_open {
            calls.running += 1;
            Entry::Open(Self)
        } else if lifetime::hands_clicks_on() {
            calls.arriving += 1;
            Entry::LetIn(Arriving)
        } else {
            Entry::Refused
        }
    }
}

impl Drop for CallInProgress {
    fn drop(&mut self) {
        let mut calls = lock(&CALLS);
        calls.running -= 1;
        if calls.running == 0 {
            CALLS_CHANGED.notify_all();
        }
    }
}

impl Drop for Arriving {
    fn drop(&mut self) {
        let mut calls = lock(&CALLS);
        calls.arriving -= 1;
        if calls.arriving == 0 {
            CALLS_CHANGED.notify_all();
        }
    }
}

/// A COM object that's only its vtable and lives as long as the process.
#[repr(C)]
struct StaticObject<Vtable: 'static> {
    vtable: &'static Vtable,
}

impl<Vtable> StaticObject<Vtable> {
    fn as_raw(&'static self) -> *mut c_void {
        self as *const Self as *mut c_void
    }
}

static FACTORY: StaticObject<IClassFactory_Vtbl> = StaticObject {
    vtable: &IClassFactory_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: query_factory,
            AddRef: add_ref,
            Release: release,
        },
        CreateInstance: create_instance,
        LockServer: lock_server,
    },
};

/// While COM holds it, a click may still come, so it counts as pending work.
static ACTIVATOR: StaticObject<INotificationActivationCallback_Vtbl> = StaticObject {
    vtable: &INotificationActivationCallback_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: query_activator,
            AddRef: add_activator_ref,
            Release: release_activator,
        },
        Activate: activate,
    },
};

unsafe extern "system" fn activate(
    _this: *mut c_void,
    aumid: PCWSTR,
    arguments: PCWSTR,
    inputs: *const NOTIFICATION_USER_INPUT_DATA,
    input_count: u32,
) -> HRESULT {
    // A client that got our activator before we stopped taking clicks is refused, so a hand-off
    // waits for whichever process takes clicks next. Once this process hands clicks on, the
    // shell's still get through, since the shell doesn't send one again, and go on from here.
    let entry = CallInProgress::enter();
    let is_open = match entry {
        Entry::Open(_) => true,
        Entry::LetIn(_) => false,
        Entry::Refused => return RPC_E_DISCONNECTED,
    };
    // COM calls this, so a panic mustn't unwind into it.
    let taken = catch_unwind(AssertUnwindSafe(|| {
        let is_from = |sender: PCWSTR| !aumid.is_null() && aumid.as_wide() == sender.as_wide();
        if is_from(BACKGROUND_LAUNCH_AUMID) {
            return if interaction::has_ui_handler() {
                S_OK
            } else {
                RPC_E_DISCONNECTED
            };
        }
        // COM only lends these for the call, so they're copied first.
        let inputs: &[NOTIFICATION_USER_INPUT_DATA] = if inputs.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(inputs, input_count as usize)
        };
        let click = Activation {
            arguments: copy_string(arguments),
            inputs: inputs
                .iter()
                .map(|input| (copy_string(input.Key), copy_string(input.Value)))
                .collect(),
        };
        let mut captured = lock(&CAPTURED);
        match captured.as_mut() {
            Some(clicks) if is_open => {
                clicks.push(click);
                CAPTURED_ONE.notify_all();
                S_OK
            }
            _ => {
                drop(captured);
                deliver_or_pass_on(click, is_from(HAND_OFF_AUMID))
            }
        }
    }));
    taken.unwrap_or(S_OK)
}

unsafe extern "system" fn create_instance(
    _this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if !object.is_null() {
        *object = ptr::null_mut();
    }
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    // Counted, so a pause waits until the activator it hands out counts as pending work.
    let Entry::Open(_call) = CallInProgress::enter() else {
        return CO_E_SERVER_STOPPING;
    };
    query(
        ACTIVATOR.as_raw(),
        iid,
        object,
        &INotificationActivationCallback::IID,
    )
}

/// COM may lock the factory while a client holds it, which no known toast caller does, so the
/// lock is ignored. Counting it would keep a background launch alive while any client holds a
/// factory proxy.
unsafe extern "system" fn lock_server(_this: *mut c_void, _lock: BOOL) -> HRESULT {
    S_OK
}

unsafe extern "system" fn query_factory(
    this: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    query(this, iid, object, &IClassFactory::IID)
}

unsafe extern "system" fn query_activator(
    this: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    query(this, iid, object, &INotificationActivationCallback::IID)
}

/// Hands out `this` for `IUnknown` and `own`, the only interfaces a static object has.
unsafe fn query(
    this: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
    own: &GUID,
) -> HRESULT {
    if object.is_null() {
        return E_POINTER;
    }
    let is_ours = iid
        .as_ref()
        .is_some_and(|iid| *iid == IUnknown::IID || iid == own);
    *object = match IUnknown::from_raw_borrowed(&this) {
        // Cloning adds the reference that COM wants on whatever it gets handed.
        Some(unknown) if is_ours => unknown.clone().into_raw(),
        _ => ptr::null_mut(),
    };
    if (*object).is_null() {
        E_NOINTERFACE
    } else {
        S_OK
    }
}

/// The factory lives as long as the process, so it needs no count.
unsafe extern "system" fn add_ref(_this: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn add_activator_ref(_this: *mut c_void) -> u32 {
    let mut calls = lock(&CALLS);
    calls.activators += 1;
    if calls.activators == 1 {
        completion::add_pending();
    }
    calls.activators
}

unsafe extern "system" fn release_activator(_this: *mut c_void) -> u32 {
    let mut calls = lock(&CALLS);
    let Some(activators) = calls.activators.checked_sub(1) else {
        return 0;
    };
    calls.activators = activators;
    drop(calls);
    // Outside the lock, since it can queue an idle check. AddRef counts inside it, so pending
    // work never reads too low.
    if activators == 0 {
        CALLS_CHANGED.notify_all();
        completion::remove_pending();
    }
    activators
}

unsafe fn copy_string(text: PCWSTR) -> String {
    if text.is_null() {
        String::new()
    } else {
        String::from_utf16_lossy(text.as_wide())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_waits_for_a_click_let_in_after_calls_closed() {
        let delay = Duration::from_millis(100);
        let timeout = Duration::from_secs(10);
        let started = Instant::now();
        // As `CallInProgress::enter` counts a click it lets in.
        lock(&CALLS).arriving += 1;
        let arriving = Arriving;
        let returned = thread::spawn(move || {
            thread::sleep(delay);
            drop(arriving);
        });
        wait_until_paused(timeout);
        let waited = started.elapsed();
        returned.join().unwrap();
        assert!(waited >= delay);
        assert!(waited < timeout);
    }

    #[test]
    fn exit_waits_for_com_to_let_go_of_the_activator() {
        let _pending = lock(&completion::PENDING_TESTS);
        let delay = Duration::from_millis(100);
        let timeout = Duration::from_secs(10);
        let started = Instant::now();
        // As COM holds our activator for a client that got it just before the pause.
        unsafe { add_activator_ref(ptr::null_mut()) };
        let released = thread::spawn(move || {
            thread::sleep(delay);
            unsafe { release_activator(ptr::null_mut()) };
        });
        wait_until_paused(timeout);
        let waited = started.elapsed();
        released.join().unwrap();
        assert!(waited >= delay);
        assert!(waited < timeout);
    }
}
