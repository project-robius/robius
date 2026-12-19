//! The D-Bus service file that lets the session bus start the app when a distributor calls it.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use zbus::blocking::{fdo::DBusProxy, Connection};

/// Starts the files we write, so we only ever change or remove our own.
const MARKER: &str =
    "# Written by robius-push, so that UnifiedPush distributors can start the app.";

/// Writes `$XDG_DATA_HOME/dbus-1/services/<app_id>.service`, which runs this executable with
/// `--background-launch`, unless another file provides the name. Updates ours when the executable
/// moved, and removes it once a package provides one, since ours would come first.
pub(super) fn install(connection: &Connection, app_id: &str) {
    match update(app_id) {
        Ok(false) => {}
        // dbus-broker only reads service files again when asked to.
        Ok(true) => {
            let reloaded = DBusProxy::new(connection)
                .map_err(zbus::fdo::Error::from)
                .and_then(|proxy| proxy.reload_config());
            if let Err(error) = reloaded {
                log_warn!("couldn't have D-Bus read the app's new service file: {error}");
            }
        }
        Err(error) => log_warn!(
            "couldn't write the D-Bus service file that lets push services start the app: {error}"
        ),
    }
}

/// Writes, updates or removes our file, and returns whether it changed anything.
fn update(app_id: &str) -> io::Result<bool> {
    // A Flatpak's or Snap's data folder is its own, which the bus doesn't read. Their packages
    // ship the file.
    if env::var_os("FLATPAK_ID").is_some() || env::var_os("SNAP").is_some() {
        return Ok(false);
    }
    let Some(dir) = super::get_data_home().map(|dir| dir.join("dbus-1/services")) else {
        return Ok(false);
    };
    let file_name = format!("{app_id}.service");
    let path = dir.join(&file_name);
    let existing = match fs::read_to_string(&path) {
        Ok(existing) => Some(existing),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let is_ours = existing
        .as_deref()
        .is_some_and(|existing| existing.starts_with(MARKER));
    if existing.is_some() && !is_ours {
        // The user's own.
        return Ok(false);
    }
    if get_other_dirs(&dir).any(|other| other.join(&file_name).is_file()) {
        if is_ours {
            fs::remove_file(&path)?;
        }
        return Ok(is_ours);
    }
    let Some(program) = get_program() else {
        return Ok(false);
    };
    let contents =
        format!("{MARKER}\n[D-BUS Service]\nName={app_id}\nExec={program} --background-launch\n");
    if existing.as_deref() == Some(contents.as_str()) {
        return Ok(false);
    }
    fs::create_dir_all(&dir)?;
    // Written whole, then renamed over the old one, so the bus never reads half of it. The bus
    // ignores the temporary file, whose name doesn't end with `.service`.
    let temp_path = dir.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let written = fs::write(&temp_path, contents).and_then(|()| fs::rename(&temp_path, &path));
    if written.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    written.map(|()| true)
}

/// The session bus's other service folders. dbus-daemon also reads the one it was built for,
/// almost always `/usr/share`'s, whatever `XDG_DATA_DIRS` says.
fn get_other_dirs(ours: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    let data_dirs = env::var_os("XDG_DATA_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let data_dirs: Vec<PathBuf> = env::split_paths(&data_dirs)
        .filter(|dir| dir.is_absolute())
        .chain([PathBuf::from("/usr/share")])
        .collect();
    runtime_dir
        .into_iter()
        .chain(data_dirs)
        .map(|dir| dir.join("dbus-1/services"))
        .filter(move |dir| dir != ours)
}

/// The program for `Exec`: the AppImage this runs from, else this executable, quoted if needed.
fn get_program() -> Option<String> {
    let executable = match env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            log_warn!("couldn't find the app's executable for its D-Bus service file: {error}");
            return None;
        }
    };
    // An AppImage's executable is in a mount that goes away when it quits. A child of another
    // AppImage inherits its `APPIMAGE`, so it's only ours if we run from `APPDIR`.
    let appimage = env::var_os("APPIMAGE").map(PathBuf::from).filter(|_| {
        env::var_os("APPDIR")
            .and_then(|dir| fs::canonicalize(dir).ok())
            .is_some_and(|dir| executable.starts_with(dir))
    });
    let program = appimage.unwrap_or(executable);
    // E.g. one that an update replaced while it ran, which Linux names "... (deleted)".
    if !program.is_file() {
        log_warn!("the app's executable {} is gone", program.display());
        return None;
    }
    let quoted = program.to_str().and_then(quote);
    if quoted.is_none() {
        log_warn!(
            "the app's executable {} has characters that a D-Bus service file can't hold",
            program.display()
        );
    }
    quoted
}

/// `program` as the first argument of `Exec`, which the bus splits like a shell does, or `None` if
/// it has characters that we won't risk there.
fn quote(program: &str) -> Option<String> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@=~".contains(c);
    if program.chars().all(is_plain) {
        Some(program.to_owned())
    } else if program
        .chars()
        .any(|c| c.is_control() || "\\\"$`%".contains(c))
    {
        None
    } else {
        Some(format!("\"{program}\""))
    }
}
