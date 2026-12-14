//! Lets code that runs off the app's UI thread do the work that Windows wants done on it.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Mutex, PoisonError,
    },
};

use windows::{
    core::w,
    Win32::{
        Foundation::{BOOL, FALSE, HWND, LPARAM, LRESULT, TRUE, WPARAM},
        System::Threading::{GetCurrentProcessId, GetCurrentThreadId},
        UI::WindowsAndMessaging::{
            CallNextHookEx, EnumWindows, GetForegroundWindow, GetWindowThreadProcessId,
            IsWindowVisible, PostThreadMessageW, RegisterWindowMessageW, SetWindowsHookExW,
            UnhookWindowsHookEx, HC_ACTION, HHOOK, MSG, PM_REMOVE, WH_GETMESSAGE, WM_NULL,
        },
    },
};

type Job<'a> = Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>;

/// The message that carries a job, or 0 until it's registered.
static RUN_MESSAGE: AtomicU32 = AtomicU32::new(0);

/// Runs `f` on the thread that owns this app's window, passing it that window, and waits for it.
/// With no window, or no way to reach that thread, `f` runs right here instead.
pub fn run_on_ui_thread<R: Send>(f: impl FnOnce(Option<HWND>) -> R + Send) -> R {
    // The foreground window if it's ours, else our topmost visible one.
    let mut window = unsafe { GetForegroundWindow() };
    if !is_own_window(window) {
        window = HWND::default();
        // This goes from the top of the Z order down, and stops at the first window we take.
        let _ = unsafe { EnumWindows(Some(take_if_own_window), LPARAM(&mut window as *mut HWND as isize)) };
    }
    if window.0 == 0 {
        return f(None);
    }
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    if thread == unsafe { GetCurrentThreadId() } {
        return f(Some(window));
    }

    let (sender, receiver) = mpsc::channel();
    let job: Job<'_> = Mutex::new(Some(Box::new(move || {
        let _ = sender.send(panic::catch_unwind(AssertUnwindSafe(|| f(Some(window)))));
    })));
    let mut message = RUN_MESSAGE.load(Ordering::Relaxed);
    if message == 0 {
        message = unsafe { RegisterWindowMessageW(w!("robius-common run_on_ui_thread")) };
        RUN_MESSAGE.store(message, Ordering::Relaxed);
    }
    // Posted, not sent: a thread handling a sent message can't make COM calls.
    let hook = unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(run_posted_job), None, thread) }.ok();
    let job_pointer = LPARAM(&job as *const Job<'_> as isize);
    let is_posted = message != 0
        && hook.is_some()
        && unsafe { PostThreadMessageW(thread, message, WPARAM(0), job_pointer) }.is_ok();
    if !is_posted {
        if let Some(run) = take_job(&job) {
            run();
        }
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

/// Takes the job to run it, unless something else already took it.
fn take_job<'a>(job: &Job<'a>) -> Option<Box<dyn FnOnce() + Send + 'a>> {
    job.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Runs a posted job on the hooked thread as it takes the job's message off its queue.
unsafe extern "system" fn run_posted_job(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam.0 == PM_REMOVE.0 as usize {
        let message = &mut *(lparam.0 as *mut MSG);
        let run_message = RUN_MESSAGE.load(Ordering::Relaxed);
        if run_message != 0 && message.message == run_message && message.hwnd.0 == 0 {
            // SAFETY: `run_on_ui_thread` posted this, and it waits until the job has run.
            if let Some(run) = take_job(&*(message.lParam.0 as *const Job<'_>)) {
                run();
            }
            message.message = WM_NULL;
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

unsafe extern "system" fn take_if_own_window(window: HWND, found: LPARAM) -> BOOL {
    if !IsWindowVisible(window).as_bool() || !is_own_window(window) {
        return TRUE;
    }
    *(found.0 as *mut HWND) = window;
    FALSE
}

fn is_own_window(window: HWND) -> bool {
    let mut process = 0;
    window.0 != 0
        && unsafe { GetWindowThreadProcessId(window, Some(&mut process)) } != 0
        && process == unsafe { GetCurrentProcessId() }
}
