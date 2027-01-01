//! The portal that writes the entry for a Flatpak app, once the user allowed the app to run in the
//! background. It can't tell whether an app's entry is there, so the app's own folder notes that.

use std::{
    collections::HashMap,
    fs,
    future::poll_fn,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU32, Ordering},
    thread,
};

use zbus::{
    export::futures_core::Stream,
    message::Type,
    zvariant::{OwnedValue, Value},
    Connection, MatchRule, MessageStream,
};

use crate::{Autostart, Error, Result};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const BACKGROUND: &str = "org.freedesktop.portal.Background";
const REQUEST: &str = "org.freedesktop.portal.Request";

pub(super) fn is_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

pub(super) fn is_enabled(autostart: &Autostart) -> bool {
    get_note(autostart).is_some_and(|note| note.exists())
}

pub(super) fn set_enabled(autostart: &Autostart, program: &Path, is_enabled: bool) -> Result<()> {
    let program = program.to_str().ok_or(Error::InvalidPath)?.to_owned();
    let command = [program, autostart.argument.clone()];
    // zbus can't block a thread that may run async code, such as the caller's.
    let answer = thread::Builder::new()
        .name("robius-autostart".to_owned())
        .spawn(move || zbus::block_on(ask(&command, is_enabled)))?
        .join()
        .unwrap_or_else(|_| Err(zbus::Error::InvalidReply))
        .map_err(|error| Error::Platform(error.to_string()))?;
    if answer != Some(is_enabled) {
        return Err(Error::Denied);
    }
    let Some(note) = get_note(autostart) else {
        return Ok(());
    };
    if is_enabled {
        if let Some(folder) = note.parent() {
            fs::create_dir_all(folder)?;
        }
        return Ok(fs::write(note, "")?);
    }
    match fs::remove_file(note) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn get_note(autostart: &Autostart) -> Option<PathBuf> {
    let config =
        super::find_folders("XDG_CONFIG_HOME", ".config", "XDG_CONFIG_DIRS", "/etc/xdg").next()?;
    Some(config.join("robius-autostart").join(&autostart.id))
}

/// Asks the portal, which may ask the user, and returns whether the app starts at login now, or
/// `None` if the user doesn't allow it.
async fn ask(command: &[String], is_enabled: bool) -> zbus::Result<Option<bool>> {
    static NEXT_NUMBER: AtomicU32 = AtomicU32::new(0);
    let connection = Connection::session().await?;
    let sender = connection
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
    let token = format!("robius_autostart_{number}");
    // Listens before it asks, so it can't miss the answer.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST)?
        .member("Response")?
        .path(format!("{PORTAL_PATH}/request/{sender}/{token}"))?
        .build();
    let mut answers = MessageStream::for_match_rule(rule, &connection, None).await?;
    let options = HashMap::from([
        ("handle_token", Value::from(token.as_str())),
        ("autostart", Value::from(is_enabled)),
        ("commandline", Value::from(command)),
    ]);
    connection
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(BACKGROUND),
            "RequestBackground",
            &("", options),
        )
        .await?;
    let answer = poll_fn(|cx| Pin::new(&mut answers).poll_next(cx))
        .await
        .ok_or(zbus::Error::InvalidReply)??;
    let (code, results): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize()?;
    let is_enabled = results
        .get("autostart")
        .and_then(|value| bool::try_from(value).ok());
    Ok(is_enabled.filter(|_| code == 0))
}
