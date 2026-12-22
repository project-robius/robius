//! Linux (and other desktops with XDG launchers): a launcher runs the app's desktop entry for
//! each URL it opens in the app, with the URL as an argument (`%u` or `%U`), so each starts a new
//! process. The first one takes later ones' URLs through a socket in the user's runtime folder,
//! and a lock file next to it says which process serves it. Like `robius-notifications`' single
//! instance, it keeps the session bus free for the app and needs no permission in a Flatpak or
//! a Snap. The two use different files, so either works without the other.

use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    args::{self, MAX_URL_LEN},
    catch_panic, delivery, hash_fnv1a, lock, AppUrls, Error, Launch, OpenedUrl, Result,
};

/// How long a launch waits for the running instance to take its URLs, or to exit.
const ELECTION_WAIT: Duration = Duration::from_secs(30);
/// A pause between requests that didn't go through, and after a failed `accept`.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// How long the running instance waits for a launch that connected to send its URLs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a launch waits for the running instance's answer before it logs that it's waiting.
const ANSWER_WAIT_BEFORE_LOG: Duration = Duration::from_secs(5);
const MAX_REQUEST_LEN: u64 = 256 * 1024;
const MAX_TOKEN_LEN: usize = 1024;
/// A request is this line, then `key=value` lines. A process ignores keys it doesn't know, so
/// later versions can add their own.
const REQUEST_HEADER: &str = "robius-url-handler request\n";
const ACTIVATION_TOKEN_KEY: &str = "activation-token=";
const URL_KEY: &str = "url=";
const TAKEN: u8 = b'y';
const REFUSED: u8 = b'n';

/// Set once the app exits, which refuses later launches' URLs.
static IS_EXITING: AtomicBool = AtomicBool::new(false);
/// The lock file, open while this process takes later launches' URLs, since closing it gives
/// up the lock.
static LOCK_FILE: Mutex<Option<File>> = Mutex::new(None);

pub(crate) fn register(urls: &AppUrls) -> Result<Launch> {
    let to_open = args::find_urls_to_open(urls);
    Ok(elect(&urls.id, &to_open))
}

/// Decides whether this process takes later launches' URLs, or passes its own to the process that
/// does, which makes it `Launch::Exit`.
fn elect(id: &str, to_open: &[String]) -> Launch {
    let Some(files) = InstanceFiles::find(id) else {
        log_warn!(
            "found no runtime folder for the instance election, so this launch starts normally"
        );
        deliver_all(to_open);
        return Launch::Normal;
    };
    let lock_file = match files.open_lock() {
        Ok(lock_file) => lock_file,
        Err(error) => {
            log_warn!(
                "couldn't hold the instance election, so this launch starts normally: {error}"
            );
            deliver_all(to_open);
            return Launch::Normal;
        }
    };
    let deadline = Instant::now() + ELECTION_WAIT;
    let mut last_error = None;
    loop {
        match take_lock(&lock_file, false) {
            Ok(true) => {
                serve(&files, lock_file);
                deliver_all(to_open);
                return Launch::Normal;
            }
            Ok(false) => {}
            Err(error) => {
                log_warn!(
                    "couldn't hold the instance election, so this launch starts normally: {error}"
                );
                deliver_all(to_open);
                return Launch::Normal;
            }
        }
        if to_open.is_empty() {
            break;
        }
        // The running one may not listen yet, refuse as it's exiting, or have just exited.
        match pass_to_running_instance(&files, to_open) {
            Ok(true) => return Launch::Exit,
            Ok(false) => {}
            Err(error) => last_error = Some(error),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let why = last_error
                .map(|error| format!(": {error}"))
                .unwrap_or_default();
            log_warn!("the running instance didn't take this launch's URLs within 30 s, so it starts beside it{why}");
            deliver_all(to_open);
            break;
        }
        thread::sleep(left.min(RETRY_DELAY));
    }
    // A thread of its own waits for the running instance to exit, then this process takes over.
    let waiting = thread::Builder::new()
        .name("robius-url-handler-election".to_owned())
        .spawn(move || match take_lock(&lock_file, true) {
            Ok(_) if !IS_EXITING.load(SeqCst) => serve(&files, lock_file),
            Ok(_) => {}
            Err(error) => log_error!("couldn't wait for the running instance to exit: {error}"),
        });
    if let Err(error) = waiting {
        log_error!("couldn't start waiting for the running instance to exit: {error}");
    }
    Launch::Normal
}

fn deliver_all(urls: &[String]) {
    for url in urls {
        delivery::deliver(OpenedUrl::new(url.clone()));
    }
}

/// Takes later launches' URLs for as long as the process runs, on a thread of its own, and keeps
/// `lock_file` open until the app exits. If that can't start, the lock goes, so later launches
/// take it themselves instead of waiting for this process.
fn serve(files: &InstanceFiles, lock_file: File) {
    let listener = match files.listen() {
        Ok(listener) => listener,
        Err(error) => {
            log_error!("can't take later launches' URLs: {error}");
            return;
        }
    };
    let accepting = thread::Builder::new()
        .name("robius-url-handler".to_owned())
        .spawn(move || accept_requests(&listener));
    match accepting {
        Ok(_) => *lock(&LOCK_FILE) = Some(lock_file),
        Err(error) => log_error!("can't take later launches' URLs: {error}"),
    }
}

fn accept_requests(listener: &UnixListener) {
    let mut is_failing = false;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                is_failing = false;
                // Later launches wait for this thread, so a panic mustn't end it.
                catch_panic(|| answer(&stream));
            }
            Err(error) => {
                // E.g. out of file descriptors for now, which this thread waits out.
                if !is_failing {
                    log_warn!("couldn't take a later launch's URLs: {error}");
                }
                is_failing = true;
                thread::sleep(RETRY_DELAY);
            }
        }
    }
}

/// Reads a request, and answers whether this process took its URLs.
fn answer(stream: &UnixStream) {
    let mut bytes = Vec::new();
    let read = stream
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .and_then(|()| stream.take(MAX_REQUEST_LEN + 1).read_to_end(&mut bytes));
    if read.is_err() || bytes.len() as u64 > MAX_REQUEST_LEN {
        return;
    }
    let Some(request) = Request::decode(&bytes) else {
        return;
    };
    let answer = if IS_EXITING.load(SeqCst) {
        REFUSED
    } else {
        for url in request.urls {
            delivery::deliver(OpenedUrl {
                url,
                activation_token: request.activation_token.clone(),
            });
        }
        TAKEN
    };
    // A launch that doesn't get the answer asks again, or takes over once this process exits.
    let _ = send_all(stream, &[answer]);
}

/// Passes `urls` to the running instance, and returns whether it took them.
fn pass_to_running_instance(files: &InstanceFiles, urls: &[String]) -> io::Result<bool> {
    let stream = files.with_socket_path(UnixStream::connect)?;
    let request = Request {
        activation_token: get_activation_token(),
        urls: urls.to_vec(),
    };
    send_all(&stream, request.encode().as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut answer = [0];
    // A running instance that's frozen (in a debugger, or while a crash dump is written) answers
    // once it thaws, or closes the socket as it dies, so after a while the wait goes on without a
    // timeout, saying why the launch is held up.
    stream.set_read_timeout(Some(ANSWER_WAIT_BEFORE_LOG))?;
    let mut read = (&stream).read_exact(&mut answer);
    let has_timed_out = read.as_ref().is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    });
    if has_timed_out {
        log_warn!(
            "the running instance hasn't answered this launch's request in 5 s, so it may be \
             frozen (e.g. in a debugger); waiting for it"
        );
        stream.set_read_timeout(None)?;
        read = (&stream).read_exact(&mut answer);
    }
    match read {
        Ok(()) => Ok(answer == [TAKEN]),
        // It closed without answering, e.g. as it exited.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// The token the launcher gave this launch for bringing the app's window forward: the Wayland
/// one, else the X11 startup id, as GTK reads them.
fn get_activation_token() -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|token| {
            !token.is_empty()
                && token.len() <= MAX_TOKEN_LEN
                && !token.chars().any(char::is_control)
        })
}

/// What a later launch passes to the running instance.
struct Request {
    activation_token: Option<String>,
    urls: Vec<String>,
}

impl Request {
    fn encode(&self) -> String {
        let mut request = REQUEST_HEADER.to_owned();
        if let Some(token) = &self.activation_token {
            request.push_str(ACTIVATION_TOKEN_KEY);
            request.push_str(token);
            request.push('\n');
        }
        for url in &self.urls {
            request.push_str(URL_KEY);
            request.push_str(url);
            request.push('\n');
        }
        request
    }

    /// The request in `bytes`, or `None` if they aren't one.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let fields = std::str::from_utf8(bytes)
            .ok()?
            .strip_prefix(REQUEST_HEADER)?;
        let activation_token = fields
            .lines()
            .find_map(|line| line.strip_prefix(ACTIVATION_TOKEN_KEY))
            .filter(|token| !token.is_empty() && token.len() <= MAX_TOKEN_LEN)
            .map(str::to_owned);
        let urls = fields
            .lines()
            .filter_map(|line| line.strip_prefix(URL_KEY))
            .filter(|url| !url.is_empty() && url.len() <= MAX_URL_LEN)
            .map(str::to_owned)
            .collect();
        Some(Self {
            activation_token,
            urls,
        })
    }
}

/// Where the app's processes find the one that takes URLs: a lock file, whose holder serves a
/// socket.
struct InstanceFiles {
    dir: PathBuf,
    /// Both files' name before the extension: the app id's hash, so any id fits a socket's short
    /// path. The folder is the user's (or the Flatpak's), so only that user's apps share it.
    stem: String,
}

impl InstanceFiles {
    /// The files for the app `id`, in the runtime folder that all of the app's processes share.
    fn find(id: &str) -> Option<Self> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            // logind's folder, for a launch whose environment lost the variable.
            .or_else(|| {
                // SAFETY: takes nothing and can't fail.
                let dir = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
                dir.is_dir().then_some(dir)
            })?;
        // Each instance of a Flatpak has its own runtime folder, but they all share this one. A
        // Snap's runtime folder is already its own, shared by its processes.
        let dir = if Path::new("/.flatpak-info").exists() {
            let app_id = env::var_os("FLATPAK_ID")
                .filter(|app_id| Path::new(app_id).file_name() == Some(app_id.as_os_str()))?;
            runtime_dir.join("app").join(app_id)
        } else {
            runtime_dir
        };
        Some(Self {
            dir: dir.join("robius-url-handler"),
            stem: format!("{:016x}", hash_fnv1a(id.bytes())),
        })
    }

    /// Opens the lock file, not through a link, in a folder that has to be this user's own: where
    /// the runtime folder lets others in, someone else could have made the folder first, or put a
    /// link there, to take this app's URLs or have it make files elsewhere.
    fn open_lock(&self) -> io::Result<File> {
        match DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let folder = fs::symlink_metadata(&self.dir)?;
        // SAFETY: takes nothing and can't fail.
        let uid = unsafe { libc::getuid() };
        if !folder.is_dir() || folder.uid() != uid || folder.mode() & 0o022 != 0 {
            return Err(io::Error::other(format!(
                "{} isn't a folder that only this user can change",
                self.dir.display()
            )));
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join(format!("{}.lock", self.stem)))
    }

    /// Serves the socket, for the lock's holder.
    fn listen(&self) -> io::Result<UnixListener> {
        // A crashed instance leaves its socket behind, and only the lock's holder replaces it.
        match fs::remove_file(self.dir.join(self.get_socket_name())) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        self.with_socket_path(UnixListener::bind)
    }

    /// Runs `f` with a path to the socket that fits a socket address: its own, or for a long one
    /// (e.g. in a Flatpak with a long id), the same file through a handle on its folder.
    fn with_socket_path<T>(&self, f: impl FnOnce(PathBuf) -> io::Result<T>) -> io::Result<T> {
        let path = self.dir.join(self.get_socket_name());
        if SocketAddr::from_pathname(&path).is_ok() {
            return f(path);
        }
        let dir = File::open(&self.dir)?;
        let path = format!(
            "/proc/self/fd/{}/{}",
            dir.as_raw_fd(),
            self.get_socket_name()
        );
        f(path.into())
    }

    fn get_socket_name(&self) -> String {
        format!("{}.socket", self.stem)
    }
}

/// Takes `lock_file`'s lock, waiting for it if `wait` is set. Returns whether it got it.
fn take_lock(lock_file: &File, wait: bool) -> io::Result<bool> {
    // An `flock` belongs to the open file, so the process holds it until it exits or closes the
    // file, and no child inherits it, since std opens files close-on-exec.
    let operation = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    loop {
        // SAFETY: `lock_file` keeps the descriptor open during the call.
        if unsafe { libc::flock(lock_file.as_raw_fd(), operation) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) if !wait => return Ok(false),
            _ => return Err(error),
        }
    }
}

/// Writes all of `bytes`, without the SIGPIPE that a closed peer would raise.
fn send_all(stream: &UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is valid for its length, and `stream` keeps the socket open.
        let sent = unsafe {
            libc::send(
                stream.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        match usize::try_from(sent) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(sent) => bytes = bytes.get(sent..).unwrap_or_default(),
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn on_app_exit() {
    IS_EXITING.store(true, SeqCst);
    // Giving up the lock lets a later launch take over right away. Ours still refuses the ones
    // that reach this process's socket meanwhile, so they try again.
    drop(lock(&LOCK_FILE).take());
}

pub(crate) fn opens_this_app(scheme: &str) -> Result<bool> {
    let Some(desktop_id) = query_default_desktop_entry(scheme)? else {
        return Ok(false);
    };
    let Some(entry) = find_desktop_entry(&desktop_id) else {
        return Ok(false);
    };
    let contents = fs::read_to_string(&entry)?;
    let Some(exec) = get_exec_line(&contents) else {
        return Ok(false);
    };
    Ok(does_exec_run_this_app(&exec, &desktop_id))
}

/// The id of the desktop entry that opens `scheme` URLs by default, as `xdg-open` picks it.
fn query_default_desktop_entry(scheme: &str) -> Result<Option<String>> {
    let output = Command::new("xdg-mime")
        .args(["query", "default", &format!("x-scheme-handler/{scheme}")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        // Without xdg-utils, `xdg-open` doesn't exist either, so nothing opens URLs in the app.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::Io(error)),
    };
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((output.status.success() && id.ends_with(".desktop") && !id.contains('/')).then_some(id))
}

/// The file of desktop entry `id`, in the XDG data folders, most important first. An id's dashes
/// may also stand for subfolders (`org-example-app.desktop` in `org/example-app.desktop`).
fn find_desktop_entry(id: &str) -> Option<PathBuf> {
    let data_home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")));
    let data_dirs = env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    let dirs = data_home.into_iter().chain(
        data_dirs
            .split(':')
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute()),
    );
    for dir in dirs {
        let applications = dir.join("applications");
        if let Some(path) = find_in_applications(&applications, id) {
            return Some(path);
        }
    }
    None
}

fn find_in_applications(dir: &Path, id: &str) -> Option<PathBuf> {
    let direct = dir.join(id);
    if direct.is_file() {
        return Some(direct);
    }
    // Try each dash as a folder separator, from the first.
    let (prefix, rest) = id.split_once('-')?;
    find_in_applications(&dir.join(prefix), rest)
}

/// The `Exec` key of the desktop entry's main group.
fn get_exec_line(contents: &str) -> Option<String> {
    let mut is_main_group = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            is_main_group = line == "[Desktop Entry]";
            continue;
        }
        if !is_main_group {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "Exec" {
                return Some(value.trim().to_owned());
            }
        }
    }
    None
}

/// Whether the desktop entry's `Exec` line runs this app: this executable, the AppImage this
/// process runs from, or the Snap or Flatpak it's part of.
fn does_exec_run_this_app(exec: &str, desktop_id: &str) -> bool {
    let arguments = split_exec(exec);
    let Some(program) = arguments.first() else {
        return false;
    };
    // A Flatpak's exported entry runs `flatpak run ... <app id>`.
    if let Ok(flatpak_id) = env::var("FLATPAK_ID") {
        let is_flatpak = Path::new(program)
            .file_name()
            .is_some_and(|name| name == "flatpak");
        if is_flatpak && arguments.contains(&flatpak_id) {
            return true;
        }
        return desktop_id.strip_suffix(".desktop") == Some(flatpak_id.as_str());
    }
    let Some(program) = resolve_program(program) else {
        return false;
    };
    // A Snap's entry runs its app through `/snap/bin/<snap>` or `/snap/bin/<snap>.<app>`.
    if let Ok(snap_name) = env::var("SNAP_NAME") {
        let file_name = program
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let is_snap_bin = program.parent() == Some(Path::new("/snap/bin"));
        let is_ours = file_name == snap_name
            || file_name
                .strip_prefix(snap_name.as_str())
                .is_some_and(|rest| rest.starts_with('.'));
        if is_snap_bin && is_ours {
            return true;
        }
    }
    // An AppImage runs from a new mount each time, so its entry names the AppImage itself.
    let this_app = env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .or_else(|| env::current_exe().ok());
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    this_app.is_some_and(|this_app| canonical(&program) == canonical(&this_app))
}

/// The arguments of an `Exec` line, unquoted as the Desktop Entry spec says.
fn split_exec(exec: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut has_argument = false;
    let mut chars = exec.chars();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has_argument = true;
            }
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ' ' | '\t' if !in_quotes => {
                if has_argument || !current.is_empty() {
                    arguments.push(std::mem::take(&mut current));
                }
                has_argument = false;
            }
            _ => current.push(c),
        }
    }
    if has_argument || !current.is_empty() {
        arguments.push(current);
    }
    arguments
}

/// The program's path: as given if it has a slash, else found in `PATH` as a launcher would.
fn resolve_program(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program));
    }
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}
