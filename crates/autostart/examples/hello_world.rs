//! Shows whether this example starts at login, and turns that on or off with `on` or `off`.

use robius_autostart::{Autostart, Status};

fn main() -> robius_autostart::Result<()> {
    let autostart = Autostart::new("rs.robius.AutostartExample", "Example");
    autostart.init();
    if autostart.was_started_at_login() {
        println!("The login started this process.");
    }
    let status = match std::env::args().nth(1).as_deref() {
        Some("on") => autostart.set_enabled(true)?,
        Some("off") => autostart.set_enabled(false)?,
        _ => autostart.get_status()?,
    };
    println!(
        "{}",
        match status {
            Status::Enabled => "It starts when you log in. Turn that off with `off`.",
            Status::NeedsApproval =>
                "It doesn't start when you log in, and only you can change that in the system's settings.",
            _ => "It doesn't start when you log in. Turn that on with `on`.",
        }
    );
    Ok(())
}
