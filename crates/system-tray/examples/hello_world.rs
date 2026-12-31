//! Shows an icon in the system tray, and prints what happens to it, until its menu quits it.

use robius_system_tray::{Icon, MenuItem, TrayEvent, TrayIcon};

fn main() -> robius_system_tray::Result<()> {
    let menu = [
        MenuItem::new("open", "Open Example"),
        MenuItem::separator(),
        MenuItem::new("quit", "Quit Example"),
    ];
    let _tray = TrayIcon::builder("rs.robius.TrayExample", "Example", make_icon()?)
        .menu(menu)
        .show(|event| {
            println!("{event:?}");
            if matches!(event, TrayEvent::MenuItem { id, .. } if id == "quit") {
                std::process::exit(0);
            }
        })?;
    run();
    Ok(())
}

/// macOS only shows icons of an app that runs its event loop.
#[cfg(target_os = "macos")]
fn run() {
    let mtm = objc2::MainThreadMarker::new().expect("this is the main thread");
    objc2_app_kit::NSApplication::sharedApplication(mtm).run();
}

#[cfg(not(target_os = "macos"))]
fn run() {
    loop {
        std::thread::park();
    }
}

/// A blue disc.
fn make_icon() -> robius_system_tray::Result<Icon> {
    const SIZE: i32 = 128;
    let mut pixels = Vec::new();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (x, y) = (2 * x + 1 - SIZE, 2 * y + 1 - SIZE);
            let is_inside = x * x + y * y < SIZE * SIZE;
            pixels.extend(if is_inside {
                [0x20, 0x80, 0xF0, 0xFF]
            } else {
                [0; 4]
            });
        }
    }
    Icon::from_rgba(SIZE as u32, SIZE as u32, pixels)
}
