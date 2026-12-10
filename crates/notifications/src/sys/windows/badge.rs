//! The app badge: a packaged app's numeric badge, or for an unpackaged app a count the crate draws
//! over its taskbar button.

use std::{
    cell::RefCell,
    panic::catch_unwind,
    ptr,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, TRUE, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{D2D1_COLOR_F, D2D_POINT_2F},
                D2D1CreateFactory, ID2D1Factory, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
                D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            },
            DirectWrite::{
                DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED,
                DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
            },
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA,
                GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapCacheOnLoad,
                WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
            },
        },
        System::{
            Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
            Threading::GetCurrentProcessId,
        },
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{ITaskbarList3, TaskbarList},
            WindowsAndMessaging::{
                CallNextHookEx, CreateIcon, DestroyIcon, EnumWindows, GetWindow, GetWindowLongW,
                GetWindowThreadProcessId, IsWindowVisible, RegisterWindowMessageW,
                SetWindowsHookExW, UnhookWindowsHookEx, CWPSTRUCT, GWL_EXSTYLE, GW_OWNER,
                HC_ACTION, HHOOK, HICON, MSG, PM_REMOVE, SM_CXSMICON, WH_CALLWNDPROC,
                WH_GETMESSAGE, WM_DPICHANGED, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            },
        },
    },
    UI::Notifications::{BadgeNotification, BadgeUpdateManager},
};

use super::{identity, keep_first_error, worker::parse_xml_document};
use crate::{dispatch, Result};

/// The red Windows 11 uses for errors, #C42B1C.
const RED: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 196.0 / 255.0,
    g: 43.0 / 255.0,
    b: 28.0 / 255.0,
    a: 1.0,
};
const WHITE: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};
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
    factories: Option<Factories>,
    /// The hooks watching for a new taskbar button or DPI, with the thread each one watches.
    hooks: Vec<(u32, HHOOK)>,
}

/// Kept between overlays, since they're slow to make.
struct Factories {
    direct2d: ID2D1Factory,
    direct_write: IDWriteFactory,
    imaging: IWICImagingFactory,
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
        let factories = match &self.factories {
            Some(factories) => factories,
            None => self.factories.insert(Factories {
                direct2d: unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?,
                direct_write: unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?,
                imaging: unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                }?,
            }),
        };
        let dpi = match unsafe { GetDpiForWindow(window) } {
            0 => DEFAULT_DPI,
            dpi => dpi,
        };
        let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
        // Font sizes as a share of the icon's, with "9+" smaller so it fits.
        let (text, font_size) = match count {
            1..=9 => (count.to_string(), size as f32 * 0.625),
            _ => ("9+".to_owned(), size as f32 * 0.53),
        };
        let text: Vec<u16> = text.encode_utf16().collect();
        let icon = unsafe {
            let bitmap = factories.imaging.CreateBitmap(
                size as u32,
                size as u32,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?;
            // At 96 DPI, a DIP is a pixel.
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                dpiX: DEFAULT_DPI as f32,
                dpiY: DEFAULT_DPI as f32,
                ..Default::default()
            };
            let target = factories
                .direct2d
                .CreateWicBitmapRenderTarget(&bitmap, &properties)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let format = factories.direct_write.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size,
                w!(""),
            )?;
            let layout = factories.direct_write.CreateTextLayout(
                &text,
                &format,
                size as f32,
                size as f32,
            )?;
            // Each digit goes where a centered 0 would, since they're all one width, so a 1's flag
            // can't push it right and the baseline doesn't jump between counts.
            let overhangs = match count {
                1..=9 => factories
                    .direct_write
                    .CreateTextLayout(&[u16::from(b'0')], &format, size as f32, size as f32)?
                    .GetOverhangMetrics()?,
                _ => layout.GetOverhangMetrics()?,
            };
            let red = target.CreateSolidColorBrush(&RED, None)?;
            let white = target.CreateSolidColorBrush(&WHITE, None)?;
            let radius = size as f32 / 2.0;
            target.BeginDraw();
            target.Clear(None);
            target.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: radius,
                        y: radius,
                    },
                    radiusX: radius,
                    radiusY: radius,
                },
                &red,
            );
            // Centers the ink, not the line it sits on.
            let origin = D2D_POINT_2F {
                x: (overhangs.left - overhangs.right) / 2.0,
                y: (overhangs.top - overhangs.bottom) / 2.0,
            };
            target.DrawTextLayout(origin, &layout, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
            target.EndDraw(None, None)?;
            // Icons take straight alpha, but Direct2D draws premultiplied.
            let converter = factories.imaging.CreateFormatConverter()?;
            converter.Initialize(
                &bitmap,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let mut pixels = vec![0; size as usize * size as usize * 4];
            converter.CopyPixels(ptr::null(), size as u32 * 4, &mut pixels)?;
            // The alpha decides what shows, so the mask stays empty.
            let mask = vec![0; (size as usize).div_ceil(16) * 2 * size as usize];
            CreateIcon(None, size, size, 1, 32, mask.as_ptr(), pixels.as_ptr())?
        };
        // Screen readers read the description, so it's the exact count.
        let description = HSTRING::from(count.to_string());
        let applied = unsafe { taskbar.SetOverlayIcon(window, icon, &description) };
        // The taskbar keeps a copy of its own.
        let _ = unsafe { DestroyIcon(icon) };
        Ok(applied?)
    }

    /// Watches what's sent or posted to `thread`'s windows for a new taskbar button or DPI, so the
    /// count's put back at the right size. Returns whether it started watching `thread` just now.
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

/// Runs on a hooked thread for every message sent to its windows, so it only looks for the two.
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

/// Queues the count for a window whose taskbar button just appeared or whose DPI changed.
fn handle_window_message(message: u32, window: HWND) {
    let button_created = message != 0 && message == TASKBAR_BUTTON_CREATED.load(Relaxed);
    let dpi_changed = message == WM_DPICHANGED;
    if !button_created && !dpi_changed {
        return;
    }
    // This runs on the app's UI thread, so a panic mustn't unwind out of the hook.
    let _ = catch_unwind(|| {
        dispatch::submit(move || {
            // Popups get a new DPI too, but only a window with a button has an overlay.
            if dpi_changed && !has_taskbar_button(window) {
                return;
            }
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
        if process == GetCurrentProcessId() && has_taskbar_button(window) {
            windows.push((window, thread));
        }
        TRUE
    }
    let mut windows: Vec<(HWND, u32)> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut windows as *mut Vec<_> as isize)) };
    windows
}

/// The taskbar's own rule: a visible window that's marked as an app window, or that's unowned and
/// not a tool window.
fn has_taskbar_button(window: HWND) -> bool {
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    let is_unowned = unsafe { GetWindow(window, GW_OWNER) }.0 == 0;
    unsafe { IsWindowVisible(window) }.as_bool()
        && ((style & WS_EX_APPWINDOW.0) != 0 || (is_unowned && (style & WS_EX_TOOLWINDOW.0) == 0))
}
