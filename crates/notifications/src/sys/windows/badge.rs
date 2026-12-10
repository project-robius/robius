//! The app badge: a packaged app's numeric badge, or for an unpackaged app a count the crate draws
//! over its taskbar button.

use std::{
    cell::RefCell,
    panic::catch_unwind,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, TRUE, WPARAM},
        System::{
            Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
            Threading::GetCurrentProcessId,
        },
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{ITaskbarList3, TaskbarList},
            WindowsAndMessaging::{
                CallNextHookEx, CreateIconFromResourceEx, DestroyIcon, EnumWindows, GetWindow,
                GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible, RegisterWindowMessageW,
                SetWindowsHookExW, UnhookWindowsHookEx, CWPSTRUCT, GWL_EXSTYLE, GW_OWNER,
                HC_ACTION, HHOOK, HICON, LR_DEFAULTCOLOR, MSG, PM_REMOVE, SM_CXSMICON,
                WH_CALLWNDPROC, WH_GETMESSAGE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            },
        },
    },
    UI::Notifications::{BadgeNotification, BadgeUpdateManager},
};

use super::{identity, keep_first_error, worker::parse_xml_document};
use crate::{dispatch, Result};

/// The overlays for 1 to 9 and then "9+": 32 px each, which Windows scales to the small icon size.
const OVERLAYS: [&[u8]; 10] = [
    include_bytes!("badges/1.png"),
    include_bytes!("badges/2.png"),
    include_bytes!("badges/3.png"),
    include_bytes!("badges/4.png"),
    include_bytes!("badges/5.png"),
    include_bytes!("badges/6.png"),
    include_bytes!("badges/7.png"),
    include_bytes!("badges/8.png"),
    include_bytes!("badges/9.png"),
    include_bytes!("badges/9plus.png"),
];
/// The icon format version `CreateIconFromResourceEx` wants.
const ICON_FORMAT_VERSION: u32 = 0x0003_0000;
const DEFAULT_DPI: u32 = 96;

/// What the taskbar sends a window once its button exists, and again after Explorer restarts.
static TASKBAR_BUTTON_CREATED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static BADGE: RefCell<Badge> = RefCell::new(Badge::default());
}

/// On the OS thread: shows `count` on the app's badge, or clears it at 0.
pub(super) fn set_app_badge(count: u32) -> Result<()> {
    let identity = identity::get_or_derive_identity();
    if !identity.packaged {
        return BADGE.with_borrow_mut(|badge| badge.set(count, identity.ui_thread));
    }
    // A packaged app's own badge, which Windows only gives apps with package identity.
    let updater = BadgeUpdateManager::CreateBadgeUpdaterForApplication()?;
    if count == 0 {
        updater.Clear()?;
        return Ok(());
    }
    let xml = parse_xml_document(&format!(r#"<badge value="{count}"/>"#))?;
    updater.Update(&BadgeNotification::CreateBadgeNotification(&xml)?)?;
    Ok(())
}

/// The taskbar overlay of an unpackaged app, which Windows forgets whenever a button is recreated.
#[derive(Default)]
struct Badge {
    count: u32,
    taskbar: Option<ITaskbarList3>,
    /// The hooks watching for `TaskbarButtonCreated`, with the thread each one watches.
    hooks: Vec<(u32, HHOOK)>,
}

impl Badge {
    fn set(&mut self, count: u32, ui_thread: Option<u32>) -> Result<()> {
        self.count = count;
        let windows = if count == 0 {
            // Nothing to put back, so the app's threads pay nothing for the hooks either.
            for (_, hook) in self.hooks.drain(..) {
                let _ = unsafe { UnhookWindowsHookEx(hook) };
            }
            find_taskbar_windows()
        } else {
            if let Some(thread) = ui_thread {
                self.hook(thread);
            }
            // Each thread gets hooked before we look for its windows, so a button made in between
            // still gets the count. A window on a newly hooked thread means looking again.
            loop {
                let windows = find_taskbar_windows();
                let mut hooked_new_thread = false;
                for &(_, thread) in &windows {
                    hooked_new_thread |= self.hook(thread);
                }
                if !hooked_new_thread {
                    break windows;
                }
            }
        };
        keep_first_error(windows.into_iter().map(|(window, _)| self.apply(window)))
    }

    /// Puts the current count on `window`'s taskbar button, or clears it.
    fn apply(&mut self, window: HWND) -> Result<()> {
        let count = self.count;
        let taskbar = match &self.taskbar {
            Some(taskbar) => taskbar.clone(),
            None => {
                let taskbar: ITaskbarList3 =
                    unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }?;
                unsafe { taskbar.HrInit() }?;
                self.taskbar.insert(taskbar).clone()
            }
        };
        if count == 0 {
            unsafe { taskbar.SetOverlayIcon(window, HICON::default(), PCWSTR::null()) }?;
            return Ok(());
        }
        let overlay = OVERLAYS[count.min(10) as usize - 1];
        let dpi = match unsafe { GetDpiForWindow(window) } {
            0 => DEFAULT_DPI,
            dpi => dpi,
        };
        let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
        let icon = unsafe {
            CreateIconFromResourceEx(
                overlay,
                TRUE,
                ICON_FORMAT_VERSION,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
        }?;
        // Screen readers read the description, so it's the exact count.
        let description = HSTRING::from(count.to_string());
        let applied = unsafe { taskbar.SetOverlayIcon(window, icon, &description) };
        // The taskbar keeps a copy of its own.
        let _ = unsafe { DestroyIcon(icon) };
        Ok(applied?)
    }

    /// Watches `thread`'s windows for `TaskbarButtonCreated`, sent or posted, so a new or recreated
    /// button gets the count. Returns whether it started watching `thread` just now.
    fn hook(&mut self, thread: u32) -> bool {
        if self.hooks.iter().any(|&(hooked, _)| hooked == thread) {
            return false;
        }
        if TASKBAR_BUTTON_CREATED.load(Relaxed) == 0 {
            let message = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
            TASKBAR_BUTTON_CREATED.store(message, Relaxed);
        }
        let hook_count = self.hooks.len();
        // This process's own threads can be hooked without a module.
        for (kind, hook_proc) in [
            (WH_CALLWNDPROC, on_sent_message as HookProc),
            (WH_GETMESSAGE, on_posted_message as HookProc),
        ] {
            match unsafe { SetWindowsHookExW(kind, Some(hook_proc), None, thread) } {
                Ok(hook) => self.hooks.push((thread, hook)),
                Err(error) => log_warn!("couldn't watch for the app's taskbar buttons: {error}"),
            }
        }
        self.hooks.len() > hook_count
    }
}

type HookProc = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;

/// Runs on a hooked thread for every message sent to its windows, so it only looks for the one.
unsafe extern "system" fn on_sent_message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let message = &*(lparam.0 as *const CWPSTRUCT);
        handle_window_message(message.message, message.hwnd);
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Like `on_sent_message`, for each message a hooked thread takes off its queue.
unsafe extern "system" fn on_posted_message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam.0 == PM_REMOVE.0 as usize {
        let message = &*(lparam.0 as *const MSG);
        handle_window_message(message.message, message.hwnd);
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Queues the count for a window whose taskbar button just appeared.
fn handle_window_message(message: u32, window: HWND) {
    let wanted = TASKBAR_BUTTON_CREATED.load(Relaxed);
    if message == 0 || message != wanted {
        return;
    }
    // This runs on the app's UI thread, so a panic mustn't unwind out of the hook.
    let _ = catch_unwind(|| {
        dispatch::submit(move || {
            BADGE.with_borrow_mut(|badge| {
                if let Err(error) = badge.apply(window) {
                    log_warn!("couldn't put the badge back on a taskbar button: {error}");
                }
            })
        })
    });
}

/// This process's windows with a taskbar button, with the threads that own them.
fn find_taskbar_windows() -> Vec<(HWND, u32)> {
    unsafe extern "system" fn collect(window: HWND, windows: LPARAM) -> BOOL {
        let windows = &mut *(windows.0 as *mut Vec<(HWND, u32)>);
        let mut process = 0;
        let thread = GetWindowThreadProcessId(window, Some(&mut process));
        if process != GetCurrentProcessId() {
            return TRUE;
        }
        // The taskbar's own rule: a visible window that's marked as an app window, or that's
        // unowned and not a tool window.
        let style = GetWindowLongW(window, GWL_EXSTYLE) as u32;
        let is_unowned = GetWindow(window, GW_OWNER).0 == 0;
        let has_button = IsWindowVisible(window).as_bool()
            && ((style & WS_EX_APPWINDOW.0) != 0
                || (is_unowned && (style & WS_EX_TOOLWINDOW.0) == 0));
        if has_button {
            windows.push((window, thread));
        }
        TRUE
    }
    let mut windows: Vec<(HWND, u32)> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut windows as *mut Vec<_> as isize)) };
    windows
}
