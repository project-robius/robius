//! Finds the app's desktop entry, which notification daemons and docks know the app by.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

/// What the crate uses from the app's `.desktop` file.
#[derive(Clone)]
pub(super) struct DesktopEntry {
    /// The file name without `.desktop`.
    pub(super) id: String,
    /// A theme icon name or an absolute path.
    pub(super) icon: Option<String>,
}

/// Finds the entry Flatpak exported for the app, else one named after `app_id` or the executable,
/// else for an AppImage one whose `Exec` runs it. The first directory in XDG order wins.
pub(super) fn find(app_id: &str) -> Option<DesktopEntry> {
    let app_id = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    let flatpak_id = env::var("FLATPAK_ID").ok();
    let exe_name = get_executable_name();
    let appdir = env::var_os("APPDIR").and_then(|dir| fs::canonicalize(dir).ok());
    let data_home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(Path::new(&env::var_os("HOME")?).join(".local/share")));
    let data_dirs = env::var_os("XDG_DATA_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    // The XDG `applications` directories, most important first.
    let dirs: Vec<PathBuf> = data_home
        .into_iter()
        .chain(env::split_paths(&data_dirs))
        // The XDG spec says to ignore relative paths.
        .filter(|dir| dir.is_absolute())
        // AppRun puts the AppImage's share dir first, but the daemon and docks never look there.
        .filter(|dir| {
            appdir.as_deref().map_or(true, |appdir| {
                !fs::canonicalize(dir).is_ok_and(|dir| dir.starts_with(appdir))
            })
        })
        .map(|dir| dir.join("applications"))
        .collect();
    let named = flatpak_id
        .as_deref()
        .into_iter()
        .chain([app_id])
        .chain(exe_name.as_deref())
        // A desktop file id never has a `/`, so one can't point anywhere else.
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .find_map(|id| {
            dirs.iter().find_map(|dir| {
                let contents = fs::read_to_string(dir.join(format!("{id}.desktop"))).ok()?;
                Some(DesktopEntry {
                    id: id.to_owned(),
                    icon: Keys::parse(&contents).icon,
                })
            })
        });
    if named.is_some() {
        return named;
    }
    // A child of another AppImage inherits its APPIMAGE, so it's only ours if we run from APPDIR.
    let runs_from_appdir =
        appdir.is_some_and(|appdir| env::current_exe().is_ok_and(|exe| exe.starts_with(appdir)));
    if !runs_from_appdir {
        return None;
    }
    let appimage = PathBuf::from(env::var_os("APPIMAGE")?);
    dirs.iter().find_map(|dir| {
        let mut paths: Vec<PathBuf> = fs::read_dir(dir)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "desktop")
            })
            .collect();
        // Within a directory, the first entry by file name wins.
        paths.sort();
        paths.into_iter().find_map(|path| {
            let keys = Keys::parse(&fs::read_to_string(&path).ok()?);
            // The program an `Exec` value runs is its first argument, without its quotes.
            let runs_appimage = keys
                .exec
                .as_deref()
                .and_then(|exec| {
                    let Some(quoted) = exec.strip_prefix('"') else {
                        return exec
                            .split(' ')
                            .next()
                            .filter(|program| !program.is_empty())
                            .map(str::to_owned);
                    };
                    let mut program = String::new();
                    let mut chars = quoted.chars();
                    loop {
                        match chars.next()? {
                            '"' => return Some(program),
                            '\\' => program.push(chars.next()?),
                            c => program.push(c),
                        }
                    }
                })
                .is_some_and(|program| Path::new(&program) == appimage);
            if !runs_appimage {
                return None;
            }
            Some(DesktopEntry {
                id: path.file_stem()?.to_str()?.to_owned(),
                icon: keys.icon,
            })
        })
    })
}

pub(super) fn get_executable_name() -> Option<String> {
    Some(
        env::current_exe()
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

/// The keys the crate reads from a desktop file's `[Desktop Entry]` group.
#[derive(Default)]
struct Keys {
    icon: Option<String>,
    exec: Option<String>,
}

impl Keys {
    fn parse(contents: &str) -> Self {
        let mut keys = Self::default();
        let mut in_entry_group = false;
        for line in contents.lines().map(str::trim) {
            if line.starts_with('[') {
                in_entry_group = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| in_entry_group) else {
                continue;
            };
            // Undoes the escapes a desktop file allows in any string value.
            let mut unescaped = String::with_capacity(value.len());
            let mut chars = value.trim_start().chars();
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
                    Some('\\') => unescaped.push('\\'),
                    // Others belong to the value's own syntax, like `Exec`'s quoting.
                    Some(other) => {
                        unescaped.push('\\');
                        unescaped.push(other);
                    }
                    None => unescaped.push('\\'),
                }
            }
            // Values go to the daemon, and a NUL would get the connection dropped.
            let value = Some(unescaped).filter(|value| !value.is_empty() && !value.contains('\0'));
            match key.trim_end() {
                "Icon" => keys.icon = value,
                "Exec" => keys.exec = value,
                _ => {}
            }
        }
        keys
    }
}
