//! Linux: a desktop entry in the user's autostart folder, which the desktop starts at login, as the
//! [autostart spec](https://specifications.freedesktop.org/autostart-spec/latest/) says. A Flatpak
//! app can't write there, so it asks a portal to.

mod portal;

use std::{
    env,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use crate::{Autostart, Error, Result, Status};

pub(crate) fn watch_launch(_: &Autostart) {}

pub(crate) fn was_started_at_login() -> bool {
    false
}

pub(crate) fn is_supported(_: &Autostart) -> bool {
    true
}

pub(crate) fn get_status(autostart: &Autostart) -> Result<Status> {
    let is_enabled = if portal::is_flatpak() {
        portal::is_enabled(autostart)
    } else {
        // A file of the user's own hides one of the same name that the system has for everyone.
        get_paths(autostart)
            .iter()
            .find_map(|path| fs::read_to_string(path).ok())
            .is_some_and(|contents| Entry::parse(&contents).is_enabled)
    };
    Ok(if is_enabled {
        Status::Enabled
    } else {
        Status::Disabled
    })
}

pub(crate) fn set_enabled(autostart: &Autostart, is_enabled: bool) -> Result<()> {
    if portal::is_flatpak() {
        return portal::set_enabled(autostart, &find_program(autostart)?, is_enabled);
    }
    let paths = get_paths(autostart);
    let (own, others) = paths.split_first().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "the user has no configuration folder",
        )
    })?;
    if is_enabled {
        write(own, &make_entry(autostart, &find_program(autostart)?)?)
    } else if others.iter().any(|path| path.exists()) {
        write(own, "[Desktop Entry]\nType=Application\nHidden=true\n")
    } else {
        match fs::remove_file(own) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

pub(crate) fn refresh(autostart: &Autostart) -> Result<()> {
    // A Flatpak app is always started by its id.
    if portal::is_flatpak() {
        return Ok(());
    }
    let Some(own) = get_paths(autostart).into_iter().next() else {
        return Ok(());
    };
    let Ok(contents) = fs::read_to_string(&own) else {
        return Ok(());
    };
    let entry = Entry::parse(&contents);
    let program = find_program(autostart)?;
    // One without our argument isn't ours, so it stays as the user or the desktop wrote it.
    let is_ours = entry.command.contains(&autostart.argument);
    let starts_this_copy = entry
        .command
        .iter()
        .any(|word| find_in_path(word).is_some_and(|path| is_same_file(&path, &program)));
    if entry.is_enabled && is_ours && !starts_this_copy {
        write(&own, &make_entry(autostart, &program)?)?;
    }
    Ok(())
}

pub(crate) fn open_settings() -> Result<()> {
    Err(Error::Unsupported)
}

/// Where the app's entry can be, the user's own file first.
fn get_paths(autostart: &Autostart) -> Vec<PathBuf> {
    let file_name = get_file_name(autostart);
    let folders = find_folders("XDG_CONFIG_HOME", ".config", "XDG_CONFIG_DIRS", "/etc/xdg");
    folders
        .map(|folder| folder.join("autostart").join(&file_name))
        .collect()
}

fn get_file_name(autostart: &Autostart) -> String {
    let name = autostart.desktop_entry.as_ref().unwrap_or(&autostart.id);
    format!("{}.desktop", name.strip_suffix(".desktop").unwrap_or(name))
}

/// The user's folder and then the system's, as the XDG base directory spec has them: each in a
/// variable of its own, or else the default one. It says to ignore relative paths.
fn find_folders(
    home_variable: &str,
    home_default: &str,
    system_variable: &str,
    system_default: &str,
) -> impl Iterator<Item = PathBuf> {
    let home = env::var_os(home_variable)
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .or_else(|| Some(Path::new(&env::var_os("HOME")?).join(home_default)));
    let system = env::var_os(system_variable)
        .filter(|folders| !folders.is_empty())
        .unwrap_or_else(|| system_default.into());
    let system: Vec<PathBuf> = env::split_paths(&system).collect();
    home.into_iter()
        .chain(system)
        .filter(|folder| folder.is_absolute())
}

/// The file that starts the app.
fn find_program(autostart: &Autostart) -> Result<PathBuf> {
    if let Some(program) = &autostart.program {
        return Ok(program.clone());
    }
    let mut program = env::current_exe()?;
    // What's in an AppImage is only there while it runs. Programs that an AppImage starts get its
    // variables, too, so they only count if this one is in it.
    if let (Some(image), Some(folder)) = (env::var_os("APPIMAGE"), env::var_os("APPDIR")) {
        if fs::canonicalize(folder).is_ok_and(|folder| program.starts_with(folder)) {
            return Ok(image.into());
        }
    }
    // Linux adds this once an update replaced the running executable.
    if let Some(path) = program
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
    {
        program = path.into();
    }
    // Nix has a script in front of a program that needs an environment of its own.
    let wrapper = program
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix('.')?.strip_suffix("-wrapped"))
        .map(|name| program.with_file_name(name));
    if let Some(wrapper) = wrapper.filter(|wrapper| wrapper.exists()) {
        program = wrapper;
    }
    // A link in `PATH` still works after an update, while it may lead to another folder then.
    let link = program.file_name().and_then(find_in_path);
    Ok(link
        .filter(|link| is_same_file(link, &program))
        .unwrap_or(program))
}

/// The file that running `program` starts, if there is one.
fn find_in_path(program: impl AsRef<Path>) -> Option<PathBuf> {
    let program = program.as_ref();
    if program.is_absolute() {
        return Some(program.to_owned());
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|folder| folder.join(program))
        .find(|path| path.is_absolute() && path.is_file())
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    a == b || fs::canonicalize(a).is_ok_and(|a| fs::canonicalize(b).is_ok_and(|b| a == b))
}

fn make_entry(autostart: &Autostart, program: &Path) -> Result<String> {
    let program = program.to_str().ok_or(Error::InvalidPath)?;
    // `Exec` has its own quotes, and a `%` starts one of its codes. Then it's a string like others.
    let mut quoted = String::new();
    for c in program.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    let icon = find_icon(autostart)
        .map(|icon| format!("Icon={}\n", escape(&icon)))
        .unwrap_or_default();
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={} {}\nTryExec={}\n{icon}",
        escape(&autostart.name),
        escape(&format!("\"{quoted}\"")),
        autostart.argument,
        escape(program),
    ))
}

/// The icon of the app's installed desktop entry, for the desktop's list of automatic starts.
fn find_icon(autostart: &Autostart) -> Option<String> {
    let file_name = get_file_name(autostart);
    let folders = find_folders(
        "XDG_DATA_HOME",
        ".local/share",
        "XDG_DATA_DIRS",
        "/usr/local/share:/usr/share",
    );
    folders
        .map(|folder| folder.join("applications").join(&file_name))
        .find_map(|path| fs::read_to_string(path).ok())
        .and_then(|contents| Entry::parse(&contents).icon)
}

/// Writes it at once, since the desktop may read it at any time.
fn write(path: &Path, contents: &str) -> Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let new = path.with_extension("desktop.new");
    fs::write(&new, contents)?;
    fs::rename(&new, path)?;
    Ok(())
}

/// What we need to know of a desktop entry.
struct Entry {
    is_enabled: bool,
    command: Vec<String>,
    icon: Option<String>,
}

impl Entry {
    fn parse(contents: &str) -> Self {
        let mut entry = Self {
            is_enabled: false,
            command: Vec::new(),
            icon: None,
        };
        let mut is_in_group = false;
        let mut is_turned_off = false;
        for line in contents.lines().map(str::trim) {
            if line.starts_with('[') {
                is_in_group = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| is_in_group) else {
                continue;
            };
            let (key, value) = (key.trim_end(), unescape(value.trim_start()));
            match key {
                "Exec" => {
                    entry.command = split_command(&value);
                    entry.is_enabled = true;
                }
                "Icon" => entry.icon = Some(value),
                "Hidden" => is_turned_off |= value == "true",
                // How the settings of GNOME, MATE, and Cinnamon turn one off.
                key if key.starts_with("X-") && key.ends_with("-Autostart-enabled") => {
                    is_turned_off |= value == "false";
                }
                _ => {}
            }
        }
        entry.is_enabled &= !is_turned_off;
        entry
    }
}

fn escape(text: &str) -> String {
    text.replace('\\', r"\\").replace('\n', r"\n")
}

fn unescape(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            unescaped.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => unescaped.push(' '),
            Some('n') => unescaped.push('\n'),
            Some('t') => unescaped.push('\t'),
            Some('r') => unescaped.push('\r'),
            Some('\\') | None => unescaped.push('\\'),
            // Others aren't of this kind, e.g., in quotes.
            Some(other) => unescaped.extend(['\\', other]),
        }
    }
    unescaped
}

/// The words of an `Exec` value, without their quotes.
fn split_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut is_quoted = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                is_quoted = !is_quoted;
                word.get_or_insert_with(String::new);
            }
            '\\' if is_quoted => word.get_or_insert_with(String::new).extend(chars.next()),
            ' ' | '\t' if !is_quoted => words.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}
