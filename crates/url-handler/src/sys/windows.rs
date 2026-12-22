//! Windows: the shell runs the app's registered command for each URL it opens in the app, with
//! the URL as an argument, so each starts a new process. The first process takes later ones' URLs
//! through a hidden message window, as browsers keep a single instance, and a mutex keeps two
//! launches from both taking that role.

use std::{
    env, fs,
    path::{Path, PathBuf},
    slice, str,
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, FALSE, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
            WAIT_ABANDONED_0, WAIT_OBJECT_0, WPARAM,
        },
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateMutexW, GetCurrentProcessId, OpenProcess, ReleaseMutex, WaitForSingleObject,
                INFINITE, PROCESS_SYNCHRONIZE,
            },
        },
        UI::{
            Shell::{
                AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCF_NOTRUNCATE, ASSOCSTR_EXECUTABLE,
            },
            WindowsAndMessaging::{
                AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW,
                DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
                GetWindowThreadProcessId, PostMessageW, PostQuitMessage, RegisterClassExW,
                SendMessageTimeoutW, HMENU, HWND_MESSAGE, MSG, MSGFLT_ALLOW, SMTO_ABORTIFHUNG,
                SMTO_BLOCK, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COPYDATA, WM_DESTROY,
                WNDCLASSEXW,
            },
        },
    },
};

use crate::{args, catch_panic, delivery, hash_fnv1a, AppUrls, Error, Launch, OpenedUrl, Result};

/// How long a launch waits for the running instance to take its URLs, or to exit.
const ELECTION_WAIT: Duration = Duration::from_secs(30);
/// A pause between requests that didn't go through.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// How long a launch waits for the running instance to answer one request.
const ANSWER_WAIT_MS: u32 = 5_000;
/// Marks our `WM_COPYDATA` messages, among others a window may get.
const REQUEST_TAG: usize = 0x5255_524C;
/// The running instance's answer to URLs it took.
const TAKEN: isize = 1;
/// A request is this line, then a `url=` line for each URL. A process ignores lines it doesn't
/// know, so later versions can add their own.
const REQUEST_HEADER: &str = "robius-url-handler request\n";
const URL_KEY: &str = "url=";
const MAX_REQUEST_LEN: usize = 256 * 1024;

/// Set once the app exits, which refuses later launches' URLs.
static IS_EXITING: AtomicBool = AtomicBool::new(false);
/// Our message window, while this process takes later launches' URLs, as a raw handle.
static WINDOW: AtomicIsize = AtomicIsize::new(0);

/// The names of the app's election mutex and message window class: the app id's hash, since
/// the id may have characters a name can't, in the session's own namespace.
#[derive(Clone)]
struct Names {
    mutex: HSTRING,
    class: HSTRING,
}

impl Names {
    fn new(id: &str) -> Self {
        // Windows ignores case in app ids, as in the registry keys they name.
        let hash = hash_fnv1a(id.to_lowercase().bytes());
        Self {
            mutex: HSTRING::from(format!(r"Local\robius-url-handler-{hash:016x}")),
            class: HSTRING::from(format!("RobiusUrlHandler-{hash:016x}")),
        }
    }
}

pub(crate) fn register(urls: &AppUrls) -> Result<Launch> {
    let to_open = args::find_urls_to_open(urls);
    let names = Names::new(&urls.id);
    // SAFETY: a named mutex, which this process never owns at first.
    let mutex = match unsafe { CreateMutexW(None, FALSE, &names.mutex) } {
        Ok(mutex) => ElectionMutex(mutex),
        Err(error) => {
            log_warn!(
                "couldn't hold the instance election, so this launch starts normally: {error}"
            );
            deliver_all(&to_open);
            return Ok(Launch::Normal);
        }
    };
    let deadline = Instant::now() + ELECTION_WAIT;
    let mut has_logged_failure = false;
    loop {
        let primary = {
            let Some(_guard) = mutex.lock(deadline) else {
                log_warn!("another launch held the instance election for 30 s, so this one starts normally");
                deliver_all(&to_open);
                return Ok(Launch::Normal);
            };
            match find_primary(&names) {
                Some(primary) => primary,
                None => {
                    if let Err(error) = serve(&names) {
                        log_error!("can't take later launches' URLs: {error}");
                    }
                    deliver_all(&to_open);
                    return Ok(Launch::Normal);
                }
            }
        };
        if to_open.is_empty() {
            take_over_later(names, mutex, primary.process_id);
            return Ok(Launch::Normal);
        }
        match pass_to_running_instance(&primary, &to_open) {
            Ok(true) => return Ok(Launch::Exit),
            // It refused, as it's exiting.
            Ok(false) => {}
            Err(error) => {
                if !has_logged_failure {
                    log_warn!("couldn't pass this launch's URLs to the running instance: {error}");
                    has_logged_failure = true;
                }
            }
        }
        if Instant::now() >= deadline {
            log_warn!("the running instance didn't take this launch's URLs within 30 s, so it starts beside it");
            deliver_all(&to_open);
            take_over_later(names, mutex, primary.process_id);
            return Ok(Launch::Normal);
        }
        thread::sleep(RETRY_DELAY);
    }
}

fn deliver_all(urls: &[String]) {
    for url in urls {
        delivery::deliver(OpenedUrl::new(url.clone()));
    }
}

/// The election's mutex, which a launch holds only while it looks for the running instance and,
/// if there's none, becomes it. Its handle stays open, since a later takeover needs it.
#[derive(Clone, Copy)]
struct ElectionMutex(HANDLE);
// SAFETY: a mutex handle may be used on any thread.
unsafe impl Send for ElectionMutex {}

impl ElectionMutex {
    /// Holds the mutex until the guard drops, or returns `None` if that didn't happen in time.
    fn lock(&self, deadline: Instant) -> Option<MutexGuard> {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
        // SAFETY: the handle is a mutex, and stays open.
        let woke = unsafe { WaitForSingleObject(self.0, timeout_ms) };
        // An abandoned mutex belonged to a launch that crashed mid-election, and is ours now.
        (woke == WAIT_OBJECT_0 || woke == WAIT_ABANDONED_0).then_some(MutexGuard(self.0))
    }
}

struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: this thread holds the mutex.
        let _ = unsafe { ReleaseMutex(self.0) };
    }
}

/// The instance that takes later launches' URLs.
struct Primary {
    window: HWND,
    process_id: u32,
}

fn find_primary(names: &Names) -> Option<Primary> {
    // SAFETY: looks for a message-only window of our class on this desktop.
    let window =
        unsafe { FindWindowExW(HWND_MESSAGE, HWND::default(), &names.class, PCWSTR::null()) };
    if window.0 == 0 {
        return None;
    }
    let mut process_id = 0;
    // SAFETY: `window` is a window handle, which may already be gone.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    // SAFETY: takes nothing and can't fail.
    let is_ours = process_id == unsafe { GetCurrentProcessId() };
    (process_id != 0 && !is_ours).then_some(Primary { window, process_id })
}

/// Passes `urls` to the running instance, and returns whether it took them.
fn pass_to_running_instance(primary: &Primary, urls: &[String]) -> Result<bool> {
    // The shell let this launch come forward, and this lets the running instance do so instead.
    // It fails harmlessly for a launch that may not.
    // SAFETY: takes a process id.
    let _ = unsafe { AllowSetForegroundWindow(primary.process_id) };
    let mut request = REQUEST_HEADER.to_owned();
    for url in urls {
        request.push_str(URL_KEY);
        request.push_str(url);
        request.push('\n');
    }
    if request.len() > MAX_REQUEST_LEN {
        return Err(Error::Platform(
            "this launch's URLs are too long to pass to the running instance".to_owned(),
        ));
    }
    let data = COPYDATASTRUCT {
        dwData: REQUEST_TAG,
        cbData: request.len() as u32,
        lpData: request.as_ptr().cast_mut().cast(),
    };
    let mut answer = 0usize;
    // SAFETY: `data` and the bytes it points to live until the call returns, and the receiving
    // window only reads them during it.
    let sent = unsafe {
        SendMessageTimeoutW(
            primary.window,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            ANSWER_WAIT_MS,
            Some(&mut answer),
        )
    };
    if sent.0 == 0 {
        // SAFETY: takes nothing.
        let error = unsafe { GetLastError() };
        return Err(Error::Platform(format!(
            "the running instance didn't answer: {}",
            windows::core::Error::from(error.to_hresult())
        )));
    }
    Ok(answer as isize == TAKEN)
}

/// Waits on a thread of its own for the running instance to exit, then takes later launches'
/// URLs, unless another launch did first, whose exit it then waits for in turn.
fn take_over_later(names: Names, mutex: ElectionMutex, mut process_id: u32) {
    let spawned = thread::Builder::new()
        .name("robius-url-handler-election".to_owned())
        .spawn(move || loop {
            // SAFETY: opens a process only to wait for it.
            // Opening it fails once it has exited.
            if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, process_id) } {
                // SAFETY: the handle is a process, which we close right after.
                unsafe {
                    WaitForSingleObject(process, INFINITE);
                    let _ = CloseHandle(process);
                }
            }
            if IS_EXITING.load(SeqCst) {
                return;
            }
            let far_future = Instant::now() + Duration::from_secs(60 * 60 * 24 * 365);
            let Some(_guard) = mutex.lock(far_future) else {
                return;
            };
            match find_primary(&names) {
                Some(primary) => process_id = primary.process_id,
                None => {
                    if let Err(error) = serve(&names) {
                        log_error!("can't take later launches' URLs: {error}");
                    }
                    return;
                }
            }
        });
    if let Err(error) = spawned {
        log_error!("couldn't start waiting for the running instance to exit: {error}");
    }
}

/// Makes our message window, on a thread of its own that keeps it, and returns once it exists.
fn serve(names: &Names) -> Result<()> {
    let class = names.class.clone();
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("robius-url-handler".to_owned())
        .spawn(move || {
            let window = create_window(&class);
            let is_made = window.is_ok();
            let _ = sender.send(window.map(|_| ()));
            if is_made {
                run_message_loop();
            }
        })?;
    receiver
        .recv()
        .map_err(|_| Error::Platform("the message window's thread ended".to_owned()))?
}

fn create_window(class: &HSTRING) -> Result<HWND> {
    // SAFETY: the module that started this process.
    let instance = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|error| Error::Platform(error.to_string()))?;
    let class_info = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE::from(instance),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `class_info` is complete, and its name lives as long as the process (in `Names`'
    // clone that this thread keeps). Registering twice fails, which the window creation below
    // then reports if the class is missing.
    unsafe { RegisterClassExW(&class_info) };
    // SAFETY: a message-only window of the class above.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("robius-url-handler"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            HMENU::default(),
            HINSTANCE::from(instance),
            None,
        )
    };
    if window.0 == 0 {
        // SAFETY: takes nothing.
        let error = unsafe { GetLastError() };
        return Err(Error::Platform(format!(
            "couldn't make the message window: {}",
            windows::core::Error::from(error.to_hresult())
        )));
    }
    // A launch without admin rights passes its URLs to an instance that has them, which Windows
    // would otherwise refuse.
    // SAFETY: our own window.
    let _ = unsafe { ChangeWindowMessageFilterEx(window, WM_COPYDATA, MSGFLT_ALLOW, None) };
    WINDOW.store(window.0, SeqCst);
    if IS_EXITING.load(SeqCst) {
        close_window();
    }
    Ok(window)
}

fn run_message_loop() {
    let mut message = MSG::default();
    // SAFETY: this thread's messages, until `WM_QUIT` or an error.
    while unsafe { GetMessageW(&mut message, HWND::default(), 0, 0) }.0 > 0 {
        // SAFETY: a message this thread got.
        unsafe { DispatchMessageW(&message) };
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COPYDATA => {
            // Nothing may unwind into the OS, which calls this.
            // SAFETY: Windows passes the data, valid during this call.
            let answer = catch_panic(|| unsafe { take_request(lparam) }).unwrap_or(0);
            LRESULT(answer)
        }
        WM_CLOSE => {
            // SAFETY: our own window, on its own thread.
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            WINDOW.store(0, SeqCst);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default handling of the message as it came.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Takes a later launch's URLs, unless the app is exiting, and returns the answer.
///
/// # Safety
/// `lparam` must be a `WM_COPYDATA` message's, during its handling.
unsafe fn take_request(lparam: LPARAM) -> isize {
    // SAFETY: the caller passes the message's data.
    let Some(data) = (unsafe { (lparam.0 as *const COPYDATASTRUCT).as_ref() }) else {
        return 0;
    };
    let len = data.cbData as usize;
    if data.dwData != REQUEST_TAG || len > MAX_REQUEST_LEN || data.lpData.is_null() {
        return 0;
    }
    // SAFETY: Windows copied `cbData` bytes there for this call.
    let bytes = unsafe { slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
    let Some(fields) = str::from_utf8(bytes)
        .ok()
        .and_then(|request| request.strip_prefix(REQUEST_HEADER))
    else {
        return 0;
    };
    if IS_EXITING.load(SeqCst) {
        return 0;
    }
    for url in fields.lines().filter_map(|line| line.strip_prefix(URL_KEY)) {
        delivery::deliver(OpenedUrl::new(url.to_owned()));
    }
    TAKEN
}

pub(crate) fn on_app_exit() {
    IS_EXITING.store(true, SeqCst);
    close_window();
}

/// Takes our message window down, so later launches stop finding this process and take over.
fn close_window() {
    let window = WINDOW.load(SeqCst);
    if window != 0 {
        // SAFETY: our window, which its own thread destroys.
        let _ = unsafe { PostMessageW(HWND(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

pub(crate) fn opens_this_app(scheme: &str) -> Result<bool> {
    let Some(command) = get_handler_executable(scheme)? else {
        return Ok(false);
    };
    let current = env::current_exe()?;
    Ok(is_same_file(&command, &current))
}

/// The executable that the scheme's registered command runs, as the shell finds it (the user's
/// choice in Default apps first), or `None` if there's none.
fn get_handler_executable(scheme: &str) -> Result<Option<PathBuf>> {
    let scheme = HSTRING::from(scheme);
    let flags = ASSOCF_IS_PROTOCOL | ASSOCF_NOTRUNCATE;
    let mut len = 0u32;
    // SAFETY: with no buffer, it only reports the length the answer needs, NUL included.
    let measured = unsafe {
        AssocQueryStringW(
            flags,
            ASSOCSTR_EXECUTABLE,
            &scheme,
            w!("open"),
            PWSTR::null(),
            &mut len,
        )
    };
    // A scheme without an association fails here.
    if measured.is_err() || len == 0 {
        return Ok(None);
    }
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` has room for `len` characters.
    unsafe {
        AssocQueryStringW(
            flags,
            ASSOCSTR_EXECUTABLE,
            &scheme,
            w!("open"),
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()
    .map_err(|error| Error::Platform(error.to_string()))?;
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Ok(Some(PathBuf::from(String::from_utf16_lossy(
        &buffer[..end],
    ))))
}

/// Whether both paths lead to the same file, ignoring case as Windows does.
fn is_same_file(a: &Path, b: &Path) -> bool {
    let normalize = |path: &Path| {
        fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_owned())
            .to_string_lossy()
            .to_lowercase()
    };
    normalize(a) == normalize(b)
}
