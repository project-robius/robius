//! A single instance: a later launch hands "open the app" to the running one through a socket in
//! the user's runtime folder, and a lock file next to it says which process serves it. That keeps
//! the session bus name for the app id free for the app (robius-push serves pushes there), and
//! needs no permission in a Flatpak or a Snap.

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
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use super::CompletionInner;
use crate::{
    completion::Completion,
    hash_fnv1a,
    identity::Launch,
    interaction::{self, Interaction, InteractionKind},
    lazy_thread::catch_panic,
    lock,
};

/// How long a launch waits for the running instance to take its hand-off, or to exit.
const ELECTION_WAIT: Duration = Duration::from_secs(30);
/// A pause between hand-offs that didn't go through, and after a failed `accept`.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// The same for a background launch, which nobody waits for.
const BACKGROUND_RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long the running instance waits for a launch that connected to send its hand-off.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a launch waits for the running instance's answer before it logs that it's waiting.
const ANSWER_WAIT_BEFORE_LOG: Duration = Duration::from_secs(5);
const MAX_REQUEST_LEN: u64 = 4096;
const MAX_TOKEN_LEN: usize = 1024;
/// A hand-off is this line, then `key=value` lines. A process ignores keys it doesn't know, so
/// later versions can add their own.
const REQUEST_HEADER: &str = "robius-notifications hand-off\n";
const ACTIVATION_TOKEN_KEY: &str = "activation-token=";
const BACKGROUND_LINE: &str = "background-launch=yes";
const TAKEN: u8 = b'y';
const REFUSED: u8 = b'n';

/// Set while hand-offs are paused. Held while one is taken, so a pause or the idle check's last
/// look comes before or after it.
static PAUSED: Mutex<bool> = Mutex::new(false);

/// Decides whether this process runs, or hands its launch to the running instance, which makes
/// it `Launch::Exit`. A background launch lets one without a UI finish instead, then runs.
pub(super) fn elect(id: &str, is_background: bool) -> Launch {
    let Some(files) = InstanceFiles::find(id) else {
        log_warn!(
            "found no runtime folder for the instance election, so this launch starts normally"
        );
        return Launch::Normal;
    };
    let lock_file = match files.open_lock() {
        Ok(lock_file) => lock_file,
        Err(error) => {
            log_warn!(
                "couldn't hold the instance election, so this launch starts normally: {error}"
            );
            return Launch::Normal;
        }
    };
    let deadline = Instant::now() + ELECTION_WAIT;
    let last_error = loop {
        match take_lock(&lock_file, false) {
            Ok(true) => {
                serve(&files, lock_file);
                return Launch::Normal;
            }
            Ok(false) => {}
            Err(error) => {
                log_warn!(
                    "couldn't hold the instance election, so this launch starts normally: {error}"
                );
                return Launch::Normal;
            }
        }
        // The running one may not listen yet, refuse while it has no UI handler or is exiting, or
        // have just exited.
        let error = match hand_off(&files, is_background) {
            Ok(true) => return Launch::Exit,
            Ok(false) => None,
            Err(error) => Some(error),
        };
        if is_background {
            thread::sleep(BACKGROUND_RETRY_DELAY);
            continue;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break error;
        }
        thread::sleep(left.min(RETRY_DELAY));
    };
    let why = last_error
        .map(|error| format!(": {error}"))
        .unwrap_or_default();
    log_warn!(
        "the running instance didn't take this launch within 30 s, so it starts beside it{why}"
    );
    // A thread of its own waits for the running instance to exit, then this process takes over.
    let waiting = thread::Builder::new()
        .name("robius-notifications-election".to_owned())
        .spawn(move || match take_lock(&lock_file, true) {
            Ok(_) => serve(&files, lock_file),
            Err(error) => log_error!("couldn't wait for the running instance to exit: {error}"),
        });
    if let Err(error) = waiting {
        log_error!("couldn't start waiting for the running instance to exit: {error}");
    }
    Launch::Normal
}

/// On the OS thread: refuses hand-offs until `resume`, once the one being taken (if any) is in.
pub(super) fn pause() {
    *lock(&PAUSED) = true;
}

/// On the OS thread: takes hand-offs again, also after `close_if` closed them.
pub(super) fn resume() {
    *lock(&PAUSED) = false;
}

/// Refuses hand-offs until `resume` if `is_idle` holds, judged so that none is taken in between.
pub(super) fn close_if(is_idle: impl FnOnce() -> bool) -> bool {
    let mut paused = lock(&PAUSED);
    let closes = is_idle();
    if closes {
        *paused = true;
    }
    closes
}

/// Takes later launches' hand-offs for as long as the process runs, on a thread that keeps
/// `lock_file` open, since closing it gives up the lock. If that can't start, the lock goes, so
/// later launches take it themselves instead of waiting for this process.
fn serve(files: &InstanceFiles, lock_file: File) {
    let listener = match files.listen() {
        Ok(listener) => listener,
        Err(error) => {
            log_error!("can't take later launches' hand-offs: {error}");
            return;
        }
    };
    let accepting = thread::Builder::new()
        .name("robius-notifications-instances".to_owned())
        .spawn(move || {
            let _lock_file = lock_file;
            accept_hand_offs(&listener);
        });
    if let Err(error) = accepting {
        log_error!("can't take later launches' hand-offs: {error}");
    }
}

fn accept_hand_offs(listener: &UnixListener) {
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
                    log_warn!("couldn't take a later launch's hand-off: {error}");
                }
                is_failing = true;
                thread::sleep(RETRY_DELAY);
            }
        }
    }
}

/// Reads a hand-off, and answers whether this process took it.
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
    let answer = if take(request) { TAKEN } else { REFUSED };
    // A launch that's gone hands off again, or takes over once this process exits.
    let _ = send_all(stream, &[answer]);
}

/// Delivers "open the app", unless hand-offs are paused or go to the next launch. A background
/// launch only needs to know whether this process has a UI.
fn take(request: Request) -> bool {
    let paused = lock(&PAUSED);
    if *paused {
        return false;
    }
    if request.is_background {
        return interaction::has_ui_handler();
    }
    let interaction = Interaction {
        notification_id: String::new(),
        kind: InteractionKind::Activated,
        metadata: Vec::new(),
        activation_token: request.activation_token,
    };
    let taken = interaction::deliver_unless_handed_on(interaction, || {
        Completion::new(CompletionInner::default())
    });
    drop(paused);
    taken
}

/// Hands this launch to the running instance, and returns whether it took it.
fn hand_off(files: &InstanceFiles, is_background: bool) -> io::Result<bool> {
    let stream = files.with_socket_path(UnixStream::connect)?;
    let request = Request {
        activation_token: get_activation_token(),
        is_background,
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
            "the running instance hasn't answered this launch's hand-off in 5 s, so it may be \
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

/// What a later launch hands over.
struct Request {
    activation_token: Option<String>,
    is_background: bool,
}

impl Request {
    fn encode(&self) -> String {
        let mut request = REQUEST_HEADER.to_owned();
        if let Some(token) = &self.activation_token {
            request.push_str(ACTIVATION_TOKEN_KEY);
            request.push_str(token);
            request.push('\n');
        }
        if self.is_background {
            request.push_str(BACKGROUND_LINE);
            request.push('\n');
        }
        request
    }

    /// The hand-off in `bytes`, or `None` if they aren't one.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let fields = std::str::from_utf8(bytes)
            .ok()?
            .strip_prefix(REQUEST_HEADER)?;
        let activation_token = fields
            .lines()
            .find_map(|line| line.strip_prefix(ACTIVATION_TOKEN_KEY))
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        Some(Self {
            activation_token,
            is_background: fields.lines().any(|line| line == BACKGROUND_LINE),
        })
    }
}

/// Where the app's processes find the one that runs: a lock file, whose holder serves a socket.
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
            dir: dir.join("robius-notifications"),
            stem: format!("{:016x}", hash_fnv1a(id.bytes())),
        })
    }

    /// Opens the lock file, not through a link, in a folder that has to be this user's own: where
    /// the runtime folder lets others in, someone else could have made the folder first, or put a
    /// link there, to take this app's hand-offs or have it make files elsewhere.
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
    // An `flock` belongs to the open file, so the process holds it until it exits, and no child
    // inherits it, since std opens files close-on-exec.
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
