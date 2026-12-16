//! Lets code that runs off the app's UI thread do the work that Windows wants done on it.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Mutex, MutexGuard, PoisonError,
    },
};

use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, BOOL, FALSE, HANDLE, HWND, LPARAM, LRESULT, TRUE, WPARAM},
        System::Threading::{
            CreateEventW, GetCurrentProcessId, GetCurrentThreadId, OpenThread, SetEvent,
            WaitForMultipleObjects, INFINITE, THREAD_SYNCHRONIZE,
        },
        UI::WindowsAndMessaging::{
            CallNextHookEx, EnumWindows, GetClassNameW, GetForegroundWindow,
            GetWindowThreadProcessId, IsWindowVisible, PostThreadMessageW, RegisterWindowMessageW,
            SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK, MSG, PM_REMOVE,
            WH_GETMESSAGE, WM_NULL,
        },
    },
};

/// A closure for another thread to run. Some older versions of this crate run the job that any thread
/// message with our name points to, when a thread they hook takes that message off its queue. So a version
/// that changes this type, or frees a posted job before its thread takes the message or exits, must also
/// rename the message.
type Job<'a> = Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>;

/// The message that carries a job, or 0 until it's registered.
static RUN_MESSAGE: AtomicU32 = AtomicU32::new(0);

/// The addresses of our jobs, each listed from before its message is posted until our hook or its caller
/// unlists it, and alive while it's listed. Other apps, and other copies of this crate in this app, can post
/// the same message, so a hook only runs the jobs listed here.
static POSTED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Runs `f` right here if the calling thread has a visible top-level window, passing it the
/// foreground window if that's this thread's, or else this thread's frontmost visible top-level
/// window. Otherwise, this runs `f` on the thread that owns this app's foreground window, or else
/// its frontmost visible top-level window, passing it that window, and waits for it, however long
/// that thread takes. If the app has neither, `f` runs right here instead and gets `None`. If this
/// can't post `f` to that thread, or that thread exits before it runs `f`, `f` also runs right
/// here, but still gets that window. If `f` gets another thread's window, that window may be
/// destroyed by then, as it always is if that thread exited. This never picks a console window,
/// though Windows can report one as this app's.
pub fn run_on_ui_thread<R: Send>(f: impl FnOnce(Option<HWND>) -> R + Send) -> R {
    let current_thread = unsafe { GetCurrentThreadId() };
    let foreground = unsafe { GetForegroundWindow() };
    // The foreground window if it's this thread's, else this thread's frontmost visible one, since
    // another of our threads can have a window in front, like a file dialog. Else the foreground
    // window if it's ours, else our frontmost visible one.
    let window = if unsafe { GetWindowThreadProcessId(foreground, None) } == current_thread
        && !is_console_window(foreground)
    {
        foreground
    } else if let Some(window) = frontmost_window(Some(current_thread)) {
        window
    } else if is_own_window(foreground) {
        foreground
    } else if let Some(window) = frontmost_window(None) {
        window
    } else {
        return f(None);
    };
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    if thread == current_thread {
        return f(Some(window));
    }

    // Signaled once the job has run.
    let ran = unsafe { CreateEventW(None, TRUE, FALSE, PCWSTR::null()) }.ok().map(Handle);
    // Signaled once the thread exits, which it can do before it takes the job.
    let exited = unsafe { OpenThread(THREAD_SYNCHRONIZE, FALSE, thread) }.ok().map(Handle);
    let ran_event = ran.as_ref().map(|ran| ran.0);
    let (sender, receiver) = mpsc::channel();
    let job: Job<'_> = Mutex::new(Some(Box::new(move || {
        let result = panic::catch_unwind(AssertUnwindSafe(|| f(Some(window))));
        // Before the result, since we close the event once we get it.
        if let Some(ran) = ran_event {
            let _ = unsafe { SetEvent(ran) };
        }
        let _ = sender.send(result);
    })));
    let address = &job as *const Job<'_> as usize;
    lock(&POSTED).push(address);
    let mut message = RUN_MESSAGE.load(Ordering::Relaxed);
    if message == 0 {
        message = unsafe { RegisterWindowMessageW(w!("robius-common run_on_ui_thread")) };
        RUN_MESSAGE.store(message, Ordering::Relaxed);
    }
    let mut hook = None;
    if let (Some(ran), Some(exited)) = (&ran, &exited) {
        // Posted, not sent: COM refuses outgoing calls from a single-threaded-apartment thread while it
        // handles a message sent from another thread.
        hook = unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(run_posted_job), None, thread) }.ok();
        let is_posted = message != 0
            && hook.is_some()
            && unsafe { PostThreadMessageW(thread, message, WPARAM(0), LPARAM(address as isize)) }.is_ok();
        if is_posted {
            // This returns once the job has run, or once the thread exits, maybe without having taken it.
            let _ = unsafe { WaitForMultipleObjects(&[ran.0, exited.0], FALSE, INFINITE) };
        }
    }
    // Unless the thread took the job by now, it runs here, and the thread can no longer take it.
    if let Some(run) = take_posted_job(address, || &job) {
        run();
    }
    let result = receiver.recv();
    if let Some(hook) = hook {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    match result {
        Ok(Ok(value)) => value,
        Ok(Err(panic)) => panic::resume_unwind(panic),
        Err(_) => unreachable!("a job always sends its result before it's dropped"),
    }
}

/// Unlists our job at `address` and takes it, so that no hook of ours can take it after this. Returns
/// `None` if it wasn't listed, or if an older copy of this crate already took it. This calls `job`, which
/// returns that job, only if the job is still listed. The job is alive then, since `run_on_ui_thread`
/// unlists its job before it returns, and that needs our lock.
fn take_posted_job<'j, 'a: 'j>(
    address: usize,
    job: impl FnOnce() -> &'j Job<'a>,
) -> Option<Box<dyn FnOnce() + Send + 'a>> {
    let mut posted = lock(&POSTED);
    let index = posted.iter().position(|&posted| posted == address)?;
    posted.swap_remove(index);
    let run = lock(job()).take();
    run
}

/// Runs a job that we posted on the hooked thread as it takes the job's message off its queue.
unsafe extern "system" fn run_posted_job(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam.0 == PM_REMOVE.0 as usize {
        let message = &mut *(lparam.0 as *mut MSG);
        let run_message = RUN_MESSAGE.load(Ordering::Relaxed);
        if run_message != 0 && message.message == run_message && message.hwnd.0 == 0 {
            let address = message.lParam.0 as usize;
            // SAFETY: `take_posted_job` only reads a job that we still list, which is alive.
            if let Some(run) = take_posted_job(address, || &*(address as *const Job<'_>)) {
                message.message = WM_NULL;
                run();
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Returns our frontmost visible top-level window, or the given thread's, if there is one.
fn frontmost_window(thread: Option<u32>) -> Option<HWND> {
    let mut search = Search { thread, window: HWND::default() };
    // This goes from the top of the Z order down, and stops at the first window we take.
    let _ = unsafe { EnumWindows(Some(take_if_own_window), LPARAM(&mut search as *mut Search as isize)) };
    Some(search.window).filter(|window| window.0 != 0)
}

/// The thread whose window `take_if_own_window` takes, or `None` for any of ours, and the window it took.
struct Search {
    thread: Option<u32>,
    window: HWND,
}

unsafe extern "system" fn take_if_own_window(window: HWND, search: LPARAM) -> BOOL {
    let search = &mut *(search.0 as *mut Search);
    let is_wanted = match search.thread {
        Some(thread) => GetWindowThreadProcessId(window, None) == thread,
        None => is_own_window(window),
    };
    if !IsWindowVisible(window).as_bool() || !is_wanted || is_console_window(window) {
        return TRUE;
    }
    search.window = window;
    FALSE
}

fn is_own_window(window: HWND) -> bool {
    let mut process = 0;
    window.0 != 0
        && unsafe { GetWindowThreadProcessId(window, Some(&mut process)) } != 0
        && process == unsafe { GetCurrentProcessId() }
        && !is_console_window(window)
}

/// A console host owns each console window, but Windows can report one as owned by a process
/// attached to that console, and by the thread that attached it.
fn is_console_window(window: HWND) -> bool {
    let mut class = [0u16; 32];
    let len = unsafe { GetClassNameW(window, &mut class) };
    let class = &class[..len.max(0) as usize];
    // Conhost's own window, and the stand-in window it makes for a terminal like Windows Terminal.
    ["ConsoleWindowClass", "PseudoConsoleWindow"]
        .iter()
        .any(|name| class.iter().copied().eq(name.encode_utf16()))
}

/// Locks a mutex, even if a thread panicked while it held it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A handle that we close when we're done with it.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
