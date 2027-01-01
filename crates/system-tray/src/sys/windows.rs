//! Windows: an icon in the taskbar's notification area, through `Shell_NotifyIconW`.
//!
//! Each icon has its own thread, `robius-system-tray`, with a hidden window that hears of its clicks
//! and opens its menu. That's a normal window, not a message-only one, which would miss the
//! taskbar's `TaskbarCreated` broadcast. An icon has to be added again after it, e.g., when
//! Explorer restarted.

use std::{
    cell::{Cell, OnceCell},
    io, mem, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard, PoisonError,
    },
    thread,
};

use windows::{
    core::{s, w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            CloseHandle, FALSE, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_FAILED,
            WAIT_OBJECT_0, WPARAM,
        },
        Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTOPRIMARY},
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Threading::{OpenProcess, INFINITE, PROCESS_SYNCHRONIZE},
        },
        UI::{
            HiDpi::{
                GetDpiForMonitor, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
            },
            Input::KeyboardAndMouse::{GetKeyState, VK_ESCAPE},
            Shell::{
                SHRestricted, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
                NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION, NIN_SELECT,
                NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICON_VERSION_4, NOTIFY_ICON_MESSAGE,
                REST_NOTRAYITEMSDISPLAY,
            },
            WindowsAndMessaging::{
                AppendMenuW, ChangeWindowMessageFilterEx, CreateIcon, CreatePopupMenu,
                CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
                DispatchMessageW, FindWindowW, GetSystemMetrics, GetWindowThreadProcessId,
                KillTimer, MsgWaitForMultipleObjectsEx, PeekMessageW, PostMessageW,
                PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
                SetTimer, TrackPopupMenuEx, HICON, HMENU, MF_CHECKED, MF_GRAYED, MF_POPUP,
                MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, MWMO_INPUTAVAILABLE, PM_REMOVE,
                QS_ALLINPUT, SM_MENUDROPALIGNMENT, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTALIGN,
                TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE,
                WM_NULL, WM_QUIT, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
};

use crate::{menu::Kind, Handler, Icon, MenuItem, Result, TrayEvent, TrayIconBuilder};

const CLASS: PCWSTR = w!("RobiusSystemTray");

/// The taskbar tells us what the user does with the icon.
const ICON_EVENT: u32 = WM_APP;
/// The app changed the icon or its tooltip.
const UPDATE: u32 = WM_APP + 1;
/// The app dropped the icon.
const CLOSE: u32 = WM_APP + 2;

/// The user chose the icon with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

/// While the taskbar is gone or busy, we try to show the icon this often, in milliseconds.
const RETRY_DELAY_MS: u32 = 2_000;
/// The failure at which the icon counts as gone, 10 seconds after the first. Explorer can restart.
const FAILURES_UNTIL_GONE: u32 = 6;
/// The same while there is a taskbar, 30 seconds after the first. When Explorer restarts, it can take
/// 12 seconds from showing its taskbar until it takes icons.
const FAILURES_UNTIL_GONE_WITH_TASKBAR: u32 = 16;
/// The failure after which we only wait for the taskbar's broadcast, a minute after the first.
const MAX_FAILURES: u32 = 31;
const RETRY_TIMER: usize = 1;

pub(crate) struct TrayIcon {
    shared: Arc<Shared>,
    window: HWND,
}

impl TrayIcon {
    pub(crate) fn show(builder: TrayIconBuilder, handler: Handler) -> Result<Self> {
        let shared = Arc::new(Shared {
            number: hash(&builder.id),
            is_visible: AtomicBool::new(false),
            content: Mutex::new(Content {
                icon: builder.icon,
                tooltip: builder.tooltip,
                menu: builder.menu,
            }),
        });
        let worker_shared = shared.clone();
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("robius-system-tray".to_owned())
            .spawn(move || {
                use_real_pixels();
                let window = create_window(&HSTRING::from(builder.title));
                let made = window.as_ref().ok().copied();
                let _ = sender.send(window);
                if let Some(window) = made {
                    run(window, worker_shared, handler);
                }
            })?;
        let window = receiver.recv().map_err(io::Error::other)??;
        Ok(Self { shared, window })
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.shared.is_visible.load(Ordering::Acquire)
    }

    pub(crate) fn set_icon(&self, icon: Icon) {
        self.shared.lock().icon = icon;
        self.post(UPDATE);
    }

    pub(crate) fn set_tooltip(&self, tooltip: String) {
        self.shared.lock().tooltip = tooltip;
        self.post(UPDATE);
    }

    pub(crate) fn set_menu(&self, menu: Vec<MenuItem>) {
        // The menu is made anew each time it opens.
        self.shared.lock().menu = menu;
    }

    fn post(&self, message: u32) {
        // SAFETY: our own window's private message. It fails harmlessly once the window is gone.
        let _ = unsafe { PostMessageW(self.window, message, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        // Right here too, as the app may be about to exit, and Windows leaves the icons of an app
        // that has exited where they are, until the pointer passes over them.
        notify(NIM_DELETE, &make_data(self.window, self.shared.number));
        self.post(CLOSE);
    }
}

/// What the icon's thread shares with the app's.
struct Shared {
    /// Windows remembers where the user wants the icon by the app's path and this number.
    number: u32,
    is_visible: AtomicBool,
    content: Mutex<Content>,
}

struct Content {
    icon: Icon,
    tooltip: String,
    menu: Vec<MenuItem>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Content> {
        self.content.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A number that's always the same for this id (FNV-1a). The taskbar's messages have 16 bits for it.
fn hash(id: &str) -> u32 {
    let hash = id.bytes().fold(0x811C_9DC5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    (hash >> 16) ^ (hash & 0xFFFF)
}

/// Lets this thread see the display's real pixels, which the taskbar's messages count in, even if
/// the app leaves it to Windows to scale its windows.
fn use_real_pixels() {
    type SetContext = unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> DPI_AWARENESS_CONTEXT;
    // Windows 10 only has this since version 1607, so an app that links to it won't start before.
    // SAFETY: looks up a function of a library that each program with a window has loaded, and
    // its type is the documented one.
    let set_context = unsafe {
        GetModuleHandleW(w!("user32.dll"))
            .ok()
            .and_then(|user32| GetProcAddress(user32, s!("SetThreadDpiAwarenessContext")))
            .map(|function| mem::transmute::<_, SetContext>(function))
    };
    if let Some(set_context) = set_context {
        // SAFETY: both are contexts that Windows defines. The first, which scales the menu too, is
        // unknown before version 1703, which returns null then.
        unsafe {
            if set_context(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).0 == 0 {
                set_context(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
            }
        }
    }
}

fn create_window(title: &HSTRING) -> io::Result<HWND> {
    // SAFETY: the module that started this process.
    let instance = HINSTANCE::from(unsafe { GetModuleHandleW(PCWSTR::null()) }?);
    let class = WNDCLASSEXW {
        cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is complete, and its name is static. This fails for the app's second icon,
    // which uses the same class.
    unsafe { RegisterClassExW(&class) };
    // SAFETY: a window of the class above, which never gets shown.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            title,
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )
    };
    if window.0 == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(window)
}

/// Shows the icon, and runs its window until the app drops it.
fn run(window: HWND, shared: Arc<Shared>, handler: Handler) {
    // SAFETY: registers a static name.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    for message in [taskbar_created, ICON_EVENT] {
        // An app with admin rights wouldn't hear from the taskbar, which has none.
        // SAFETY: our own window.
        let _ = unsafe { ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, None) };
    }
    WORKER.with(|worker| {
        let worker = worker.get_or_init(|| Worker {
            window,
            shared,
            handler,
            taskbar_created,
            taskbar: Cell::new(None),
            icon: Cell::default(),
            failures: Cell::new(0),
            is_menu_open: Cell::new(false),
        });
        worker.show();
        worker.run();
    });
}

thread_local! {
    /// The icon whose thread this is. Its window's messages need it.
    static WORKER: OnceCell<Worker> = const { OnceCell::new() };
}

/// An icon, on its own thread. Windows can call `take` again while an earlier call still runs,
/// e.g., while the menu is open, so nothing here is borrowed for longer than it takes to read it.
struct Worker {
    window: HWND,
    shared: Arc<Shared>,
    handler: Handler,
    /// The number of the taskbar's broadcast.
    taskbar_created: u32,
    /// The process whose taskbar shows the icon.
    taskbar: Cell<Option<HANDLE>>,
    icon: Cell<HICON>,
    /// How often the icon couldn't be shown since it last could, where a lost taskbar counts too.
    failures: Cell<u32>,
    is_menu_open: Cell<bool>,
}

impl Worker {
    /// Takes the window's messages until `WM_QUIT`, and notices when the taskbar's process ends.
    fn run(&self) {
        let mut message = MSG::default();
        loop {
            let taskbar = self.taskbar.get();
            let handles = taskbar.as_ref().map(slice::from_ref);
            // SAFETY: the handle is a process, which stays open until `stop_watching`.
            let woke = unsafe {
                MsgWaitForMultipleObjectsEx(handles, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            if taskbar.is_some() && (woke == WAIT_OBJECT_0 || woke == WAIT_FAILED) {
                self.stop_watching();
                self.retry_later();
            }
            // SAFETY: this thread's own messages.
            while unsafe { PeekMessageW(&mut message, HWND::default(), 0, 0, PM_REMOVE) }.as_bool()
            {
                if message.message == WM_QUIT {
                    return;
                }
                // SAFETY: a message this thread got.
                unsafe { DispatchMessageW(&message) };
            }
        }
    }

    /// Takes a message, and returns whether that's all there is to do about it.
    fn take(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match message {
            ICON_EVENT => match lparam.0 as u32 & 0xFFFF {
                NIN_SELECT | NIN_KEYSELECT => {
                    self.handler.call(TrayEvent::Click {
                        activation_token: None,
                    });
                }
                // Displays left of or above the main one have negative positions.
                WM_CONTEXTMENU => {
                    self.open_menu(wparam.0 as i16 as i32, (wparam.0 >> 16) as i16 as i32);
                }
                _ => {}
            },
            UPDATE => self.show(),
            WM_TIMER if wparam.0 == RETRY_TIMER => self.show(),
            // Explorer restarted, or, on Windows 10, the main display's scale changed.
            _ if message == self.taskbar_created => self.show(),
            // On Windows 11, only this tells us about a new scale. The taskbar may also be about to
            // move to another display, so give it a moment.
            WM_DISPLAYCHANGE => {
                // SAFETY: our own window's timer.
                unsafe { SetTimer(self.window, RETRY_TIMER, RETRY_DELAY_MS, None) };
            }
            // Only the app closes this window, not a `taskkill`, which closes all of its windows.
            WM_CLOSE => {}
            CLOSE => {
                self.notify(NIM_DELETE);
                // SAFETY: our own window, on its own thread.
                let _ = unsafe { DestroyWindow(self.window) };
            }
            WM_DESTROY => {
                self.stop_watching();
                self.replace_icon(HICON::default());
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
            }
            _ => return false,
        }
        true
    }

    /// Shows the icon and its tooltip as they are now.
    fn show(&self) {
        let taskbar = find_taskbar();
        let content = self.shared.lock();
        let icon = make_icon(&content.icon, get_icon_size(taskbar));
        let tooltip = make_tooltip(&content.tooltip);
        drop(content);
        match icon {
            Ok(icon) => self.replace_icon(icon),
            Err(error) => log_warn!("couldn't make the tray icon: {error}"),
        }
        let data = NOTIFYICONDATAW {
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: ICON_EVENT,
            hIcon: self.icon.get(),
            szTip: tooltip,
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..make_data(self.window, self.shared.number)
        };
        // A busy taskbar can add an icon and still report a failure, so look for it first.
        let is_shown =
            (notify(NIM_MODIFY, &data) || notify(NIM_ADD, &data)) && notify(NIM_SETVERSION, &data);
        if !is_shown {
            self.retry_later();
            return;
        }
        self.failures.set(0);
        // SAFETY: our own window's timer, which may not run.
        let _ = unsafe { KillTimer(self.window, RETRY_TIMER) };
        self.watch(taskbar);
        // An administrator can hide all icons.
        // SAFETY: takes a constant.
        self.set_visible(unsafe { SHRestricted(REST_NOTRAYITEMSDISPLAY) } == 0);
    }

    fn retry_later(&self) {
        let failures = self.failures.get() + 1;
        self.failures.set(failures);
        let failures_until_gone = if find_taskbar().0 == 0 {
            FAILURES_UNTIL_GONE
        } else {
            FAILURES_UNTIL_GONE_WITH_TASKBAR
        };
        if failures >= failures_until_gone {
            self.set_visible(false);
        }
        // SAFETY: our own window's timer.
        unsafe {
            if failures < MAX_FAILURES {
                SetTimer(self.window, RETRY_TIMER, RETRY_DELAY_MS, None);
            } else {
                let _ = KillTimer(self.window, RETRY_TIMER);
            }
        }
    }

    fn set_visible(&self, is_visible: bool) {
        if self.shared.is_visible.swap(is_visible, Ordering::AcqRel) != is_visible {
            self.handler.call(TrayEvent::VisibilityChanged(is_visible));
        }
    }

    /// Lets `run` wait for the taskbar's process to end.
    fn watch(&self, taskbar: HWND) {
        self.stop_watching();
        let mut process_id = 0;
        // SAFETY: a window handle, which may already be gone. Then there's no such process.
        unsafe { GetWindowThreadProcessId(taskbar, Some(&mut process_id)) };
        // SAFETY: opens a process only to wait for it.
        self.taskbar
            .set(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, process_id) }.ok());
    }

    fn stop_watching(&self) {
        if let Some(process) = self.taskbar.take() {
            // SAFETY: we opened it, and only `run` uses it, which isn't waiting now.
            let _ = unsafe { CloseHandle(process) };
        }
    }

    fn replace_icon(&self, icon: HICON) {
        let old = self.icon.replace(icon);
        if !old.is_invalid() {
            // SAFETY: we made it, and the taskbar has its own copy.
            let _ = unsafe { DestroyIcon(old) };
        }
    }

    /// Opens the menu at this point, waits until it's closed, and tells the app what was chosen.
    fn open_menu(&self, x: i32, y: i32) {
        let items = self.shared.lock().menu.clone();
        if items.is_empty() || self.is_menu_open.replace(true) {
            return;
        }
        let mut ids = Vec::new();
        let menu = make_menu(&items, &mut ids);
        let chosen = menu.as_ref().map_or(0, |&menu| {
            // SAFETY: our own window and menu, on their own thread.
            unsafe {
                let align = match GetSystemMetrics(SM_MENUDROPALIGNMENT) {
                    0 => TPM_LEFTALIGN,
                    _ => TPM_RIGHTALIGN,
                };
                let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | align;
                // Otherwise, the menu stays open when the user clicks elsewhere, and without the
                // message after it, the next one would close right away.
                let _ = SetForegroundWindow(self.window);
                let chosen = TrackPopupMenuEx(menu, flags.0, x, y, self.window, None).0;
                let _ = PostMessageW(self.window, WM_NULL, WPARAM(0), LPARAM(0));
                if chosen == 0 && GetKeyState(VK_ESCAPE.0.into()) < 0 {
                    // The keyboard goes on in the taskbar, where it opened the menu.
                    self.notify(NIM_SETFOCUS);
                }
                let _ = DestroyMenu(menu);
                chosen as usize
            }
        });
        if let Err(error) = menu {
            log_warn!("couldn't make the tray icon's menu: {error}");
        }
        self.is_menu_open.set(false);
        if let Some(id) = chosen.checked_sub(1).and_then(|index| ids.get(index)) {
            self.handler.call(TrayEvent::MenuItem {
                id: id.clone(),
                activation_token: None,
            });
        }
    }

    fn notify(&self, message: NOTIFY_ICON_MESSAGE) -> bool {
        notify(message, &make_data(self.window, self.shared.number))
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let is_taken = WORKER.with(|worker| {
        // There's none yet while the window is made.
        worker
            .get()
            .is_some_and(|worker| worker.take(message, wparam, lparam))
    });
    if is_taken {
        return LRESULT(0);
    }
    // SAFETY: the default handling of the message as it came.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// What names the icon to the taskbar.
fn make_data(window: HWND, number: u32) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: number,
        ..Default::default()
    }
}

/// Asks something of the taskbar, and returns whether it did that.
fn notify(message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    // SAFETY: `data` is complete, and only read during the call.
    unsafe { Shell_NotifyIconW(message, data) }.as_bool()
}

/// The taskbar, or a null handle if there is none.
fn find_taskbar() -> HWND {
    // SAFETY: looks for the window by its class.
    unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }
}

/// The width and height of the icons in the taskbar, for its display's scale.
fn get_icon_size(taskbar: HWND) -> usize {
    let (mut dpi, mut same_dpi) = (0, 0);
    // SAFETY: without a taskbar, this is about the main display.
    let result = unsafe {
        let display = MonitorFromWindow(taskbar, MONITOR_DEFAULTTOPRIMARY);
        GetDpiForMonitor(display, MDT_EFFECTIVE_DPI, &mut dpi, &mut same_dpi)
    };
    match result {
        Ok(()) => (dpi as usize * 16 + 48) / 96,
        Err(_) => 16,
    }
}

fn make_icon(icon: &Icon, size: usize) -> windows::core::Result<HICON> {
    let mut pixels = icon.scaled_with_badge(size);
    // A bit for each transparent pixel, in rows of whole 16-bit words.
    let row_len = size.div_ceil(16) * 2;
    let mut mask = vec![0u8; row_len * size];
    for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        // Windows wants blue first.
        pixel.swap(0, 2);
        if pixel[3] == 0 {
            mask[index / size * row_len + index % size / 8] |= 0x80 >> (index % size % 8);
        }
    }
    let size = size as i32;
    // SAFETY: both have as many rows of the right length as the size asks for.
    unsafe {
        CreateIcon(
            HINSTANCE::default(),
            size,
            size,
            1,
            32,
            mask.as_ptr(),
            pixels.as_ptr(),
        )
    }
}

/// The text with a zero at its end, cut off where Windows has no more room.
fn make_tooltip(text: &str) -> [u16; 128] {
    let mut tooltip = [0; 128];
    let mut len = 0;
    for character in text.chars() {
        let end = len + character.len_utf16();
        if end >= tooltip.len() {
            break;
        }
        character.encode_utf16(&mut tooltip[len..end]);
        len = end;
    }
    tooltip
}

/// Makes the menu, whose entries get the numbers of their places in `ids`, from 1.
fn make_menu(items: &[MenuItem], ids: &mut Vec<String>) -> windows::core::Result<HMENU> {
    // SAFETY: takes nothing.
    let menu = unsafe { CreatePopupMenu() }?;
    let add = |item: &MenuItem, ids: &mut Vec<String>| {
        let (mut flags, number) = match &item.kind {
            Kind::Action(id) => {
                ids.push(id.clone());
                (MF_STRING, ids.len())
            }
            Kind::Separator => (MF_SEPARATOR, 0),
            Kind::Submenu(items) => (MF_POPUP, make_menu(items, ids)?.0 as usize),
        };
        if !item.is_enabled {
            flags |= MF_GRAYED;
        }
        if item.is_checked == Some(true) {
            flags |= MF_CHECKED;
        }
        // A single `&` underlines the letter after it.
        let label = HSTRING::from(item.label.replace('&', "&&"));
        // SAFETY: our own menus and text, which Windows copies.
        unsafe { AppendMenuW(menu, flags, number, &label) }
    };
    match items.iter().try_for_each(|item| add(item, ids)) {
        Ok(()) => Ok(menu),
        Err(error) => {
            // SAFETY: our own menu, which nothing shows. This also destroys its submenus.
            let _ = unsafe { DestroyMenu(menu) };
            Err(error)
        }
    }
}
