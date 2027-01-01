//! Get the proxy that the system's settings choose for a URL.
//!
//! Browsers follow the system's proxy settings, and so does every app that uses the platform's
//! own HTTP stack. Most of Rust's HTTP clients don't, so an app that uses one can't connect
//! on a network where only the proxy gets through. Ask [`proxy_for_url`] each time your app
//! opens a connection, and pass its answer on to your HTTP client:
//!
//! ```no_run
//! match robius_proxy::proxy_for_url("https://robius.rs/")? {
//!     Some(proxy) => println!("Connect through {}", proxy.url()),
//!     None => println!("Connect directly"),
//! }
//! # Ok::<(), robius_proxy::Error>(())
//! ```
//!
//! The README shows how to do that with `reqwest`, and says what each platform supports.

use std::{
    env, fmt,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

mod proxy;
mod target;

#[cfg_attr(target_os = "android", path = "android.rs")]
#[cfg_attr(any(target_os = "ios", target_os = "macos"), path = "apple.rs")]
#[cfg_attr(all(target_os = "linux", not(target_env = "ohos")), path = "linux.rs")]
#[cfg_attr(target_os = "windows", path = "windows.rs")]
#[cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        all(target_os = "linux", not(target_env = "ohos")),
        target_os = "macos",
        target_os = "windows",
    )),
    path = "unsupported.rs"
)]
mod sys;

pub use proxy::{Proxy, ProxyKind};
use target::Target;

/// Why the system's proxy couldn't be determined.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// This isn't an `http`, `https`, `ws`, or `wss` URL with a host.
    InvalidUrl,
    /// This platform has no proxy settings that we know how to read.
    Unsupported,
    /// The system couldn't tell right now, e.g., because it can't download the script that chooses the proxy.
    /// The message says why.
    Unavailable(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("a proxy can only be chosen for an http, https, ws, or wss URL with a host"),
            Self::Unsupported => f.write_str("the system's proxy settings are not supported on this platform"),
            Self::Unavailable(reason) => write!(f, "the system's proxy could not be determined: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// One way to reach a URL. `None` is a direct connection.
type Route = Option<Proxy>;

/// How long the system may take to answer, e.g., to download a script that chooses the proxy.
#[allow(dead_code)] // Not every platform can take long.
const TIME_LIMIT: Duration = Duration::from_secs(5);

/// How long a proxy may take to accept a connection before the next one gets its chance.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

struct Answer {
    target: Target,
    /// The first one is the one to use.
    routes: Result<Vec<Route>>,
    /// Not an `Instant`, since those can stop while the device sleeps.
    given_at: SystemTime,
    /// How long it took to get this answer.
    took: Duration,
}

/// Returns the proxy to use for `url` right now, or `None` to connect directly.
///
/// The user can change the settings at any time, so call this again for each new connection.
///
/// * The environment variables that command line tools use come first:
///   `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY`, in upper or lower case.
/// * A URL on this very device, such as `http://localhost:8080`, never needs a proxy.
/// * If the settings name several proxies for a URL, this returns the first one that can be reached.
/// * If the settings refer to a script that can't be run, and name no other proxy, this returns an error.
///   Browsers connect directly then.
/// * Only the URL's scheme, host, and port are ever passed on to a script that chooses the proxy.
///
/// Any thread can call this. It usually takes a few milliseconds at most, but it can take several
/// seconds if the settings refer to a script on a slow network, so don't call it on your UI thread.
/// Only the first call has to wait like that: the next ones return the previous answer, while we
/// look for a new one in the background.
pub fn proxy_for_url(url: &str) -> Result<Option<Proxy>> {
    Ok(routes_for_url(url)?.into_iter().next().flatten())
}

/// Returns all the proxies that the settings name for `url`, even if they can't be reached.
/// If [`proxy_for_url`] chooses one of them, it comes first.
///
/// If the settings allow a direct connection, too, [`proxy_for_url`] returns `None` when it can't reach the proxy.
/// So if your app can't connect directly either, this tells you whether a proxy could be the reason,
/// and [`Proxy::connect_timeout`] tells you what's wrong with it.
pub fn proxies_for_url(url: &str) -> Result<Vec<Proxy>> {
    Ok(routes_for_url(url)?.into_iter().flatten().collect())
}

/// Returns every way to reach `url`, starting with the one to use. If there's none, connect directly.
fn routes_for_url(url: &str) -> Result<Vec<Route>> {
    let target = Target::parse(url).ok_or(Error::InvalidUrl)?;
    if target.is_this_device() {
        return Ok(Vec::new());
    }
    if let Some(route) = from_environment(&target, |name| env::var(name).ok()) {
        return Ok(vec![route]);
    }
    /// This also keeps two threads from asking at the same time.
    static LATEST: Mutex<Option<Answer>> = Mutex::new(None);
    latest_or_new(&LATEST, target, sys::routes)
}

/// Returns the latest answer if it's still good enough, or else asks for a new one.
fn latest_or_new(
    latest: &'static Mutex<Option<Answer>>,
    target: Target,
    ask: fn(&Target) -> Result<Vec<Route>>,
) -> Result<Vec<Route>> {
    let new = move |target: Target| {
        let started_at = Instant::now();
        let routes = ask(&target).map(reachable_first);
        Answer { target, routes, given_at: SystemTime::now(), took: started_at.elapsed() }
    };
    let mut answer = latest.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(answer) = answer.as_mut().filter(|answer| answer.target == target) {
        let age = answer.given_at.elapsed().unwrap_or(Duration::MAX);
        // The longer an answer took, the longer it's kept, for the connections that an app opens at the same time.
        let is_fresh = age < answer.took * 2;
        // A script that can't be downloaded should only hold up the first connection. The later ones get the old
        // answer, while we ask again in the background. After a longer time, the device may be in another network.
        let is_slow = answer.took >= Duration::from_secs(1) && age < Duration::from_secs(10 * 60);
        if is_slow && !is_fresh {
            answer.given_at = SystemTime::now();
            let _ = in_background(move || {
                let new = new(target);
                *latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(new);
            });
            return answer.routes.clone();
        }
        if is_fresh {
            return answer.routes.clone();
        }
    }
    let new = new(target);
    let routes = new.routes.clone();
    *answer = Some(new);
    routes
}

/// What the environment variables say about `target`, if anything.
fn from_environment(target: &Target, var: impl Fn(&str) -> Option<String>) -> Option<Route> {
    let var = |name: &str| {
        let names = [name.to_owned(), name.to_ascii_uppercase()];
        names.iter().find_map(|name| var(name).filter(|value| !value.trim().is_empty()))
    };
    let exceptions = var("no_proxy").unwrap_or_default();
    if exceptions.split([',', ' ']).any(|host| target.is_at(host)) {
        return Some(None);
    }
    let proxy = var(if target.is_https { "https_proxy" } else { "http_proxy" }).or_else(|| var("all_proxy"))?;
    Proxy::parse(&proxy, ProxyKind::Http).map(Some)
}

/// Moves the route that a browser would use to the front, because an HTTP client only takes one.
/// The ones before it can't be reached, so they go to the end.
fn reachable_first(mut routes: Vec<Route>) -> Vec<Route> {
    // One server often speaks both HTTP and SOCKS. There's no choice to make between those two.
    routes.dedup_by(|route, previous| match (route, previous) {
        (Some(proxy), Some(previous)) => proxy.host == previous.host && proxy.port == previous.port,
        (route, previous) => route == previous,
    });
    let Some((_, all_but_last)) = routes.split_last() else {
        return routes;
    };
    let is_reachable = |route: &Route| route.as_ref().map_or(true, |proxy| proxy.connect_timeout(CONNECT_TIMEOUT).is_ok());
    let first = all_but_last.iter().position(is_reachable).unwrap_or(all_but_last.len());
    routes.rotate_left(first);
    routes
}

/// Runs `ask` on a thread of its own, so that it can't hold up the caller for too long.
#[allow(dead_code)] // Not every platform can take long.
fn within_time_limit<T: Send + 'static>(ask: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (sender, answer) = std::sync::mpsc::channel();
    let thread = in_background(move || {
        let _ = sender.send(ask());
    });
    thread.map_err(|error| Error::Unavailable(format!("could not start a thread: {error}")))?;
    let timed_out = |_| Err(Error::Unavailable("the system did not answer in time".into()));
    answer.recv_timeout(TIME_LIMIT).unwrap_or_else(timed_out)
}

/// What the settings say if their script failed: another proxy in them takes over, like in a browser.
#[allow(dead_code)] // Not every platform tells us about it.
fn without_script(failure: Option<Error>, others: Vec<Route>) -> Result<Vec<Route>> {
    match failure {
        Some(Error::Unavailable(reason)) if others.iter().all(Option::is_none) => {
            Err(Error::Unavailable(format!("the script that chooses it failed: {reason}")))
        }
        _ => Ok(others),
    }
}

fn in_background(run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new().name("robius-proxy".into()).spawn(run).map(drop)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU16, Ordering};

    use super::*;

    fn target(url: &str) -> Target {
        Target::parse(url).unwrap()
    }

    fn proxy(url: &str) -> Proxy {
        Proxy::parse(url, ProxyKind::Http).unwrap()
    }

    #[test]
    fn rejects_urls_that_no_proxy_is_for() {
        for url in ["", "matrix.org", "file:///etc/hosts", "https://", "https:///path", "https://host:port/"] {
            assert_eq!(proxy_for_url(url), Err(Error::InvalidUrl), "{url}");
        }
    }

    #[test]
    fn waits_only_once_for_a_slow_answer() {
        static LATEST: Mutex<Option<Answer>> = Mutex::new(None);
        static LOOKUPS: AtomicU16 = AtomicU16::new(0);
        // The port tells which lookup the answer is from.
        let ask = |host: &str| {
            let routes = latest_or_new(&LATEST, target(&format!("https://{host}")), |_| {
                let port = LOOKUPS.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(vec![Some(proxy(&format!("10.0.0.1:{port}")))])
            });
            routes.unwrap()[0].as_ref().unwrap().port
        };
        // Pretends that the latest answer took five seconds, and that we got it this long ago.
        let set_age = |seconds| {
            let mut latest = LATEST.lock().unwrap();
            let answer = latest.as_mut().unwrap();
            answer.took = Duration::from_secs(5);
            answer.given_at = SystemTime::now() - Duration::from_secs(seconds);
        };

        assert_eq!(ask("slow"), 1);
        set_age(1);
        assert_eq!(ask("slow"), 1);
        // The answer is too old now, so this one also gets a new one for next time.
        set_age(60);
        assert_eq!(ask("slow"), 1);
        assert!((0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            LATEST.lock().unwrap().as_ref().unwrap().routes != Ok(vec![Some(proxy("10.0.0.1:1"))])
        }));
        set_age(1);
        assert_eq!(ask("slow"), 2);
        // After such a long time, the old answer isn't good enough anymore.
        set_age(3600);
        assert_eq!(ask("slow"), 3);
        // Each host has its own answer.
        set_age(1);
        assert_eq!(ask("other"), 4);
    }

    #[test]
    fn never_uses_a_proxy_for_this_device() {
        for url in ["http://localhost", "https://LOCALHOST:8448/", "ws://app.localhost/", "http://127.0.0.1:8008/", "https://[::1]:8448/"] {
            assert_eq!(proxy_for_url(url), Ok(None), "{url}");
        }
    }

    #[test]
    fn follows_the_environment_variables() {
        let route = |url: &str, vars: &[(&str, &str)]| {
            let var = |name: &str| vars.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
            from_environment(&target(url), var).map(|route| route.map(|proxy| proxy.url()))
        };
        let http = Some(Some("http://10.0.0.1:8080".to_owned()));
        let direct = Some(None);

        assert_eq!(route("https://matrix.org", &[]), None);
        assert_eq!(route("https://matrix.org", &[("https_proxy", "http://10.0.0.1:8080")]), http);
        assert_eq!(route("wss://matrix.org", &[("HTTPS_PROXY", "10.0.0.1:8080")]), http);
        assert_eq!(route("https://matrix.org", &[("http_proxy", "10.0.0.1:8080")]), None);
        assert_eq!(route("http://matrix.org", &[("http_proxy", "10.0.0.1:8080/")]), http);
        assert_eq!(route("http://matrix.org", &[("ALL_PROXY", "10.0.0.1:8080"), ("http_proxy", "")]), http);
        // The system's settings decide if a variable makes no sense.
        assert_eq!(route("https://matrix.org", &[("https_proxy", "ftp://10.0.0.1")]), None);
        assert_eq!(route("https://matrix.org", &[("no_proxy", "matrix.org")]), direct);
        assert_eq!(route("https://matrix.org", &[("NO_PROXY", "*"), ("https_proxy", "10.0.0.1:8080")]), direct);
        assert_eq!(route("https://matrix.org", &[("NO_PROXY", "example.org, .org"), ("https_proxy", "10.0.0.1:8080")]), direct);
        assert_eq!(route("https://matrix.org", &[("NO_PROXY", "localhost,,x.org"), ("https_proxy", "10.0.0.1:8080")]), http);
    }

    #[test]
    fn chooses_the_first_proxy_that_can_be_reached() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let running = proxy(&server.local_addr().unwrap().to_string());
        // Nothing listens on this port anymore once its listener is dropped.
        let stopped = proxy(&std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string());

        let (running, stopped) = (Some(running), Some(stopped));
        assert_eq!(reachable_first(vec![]), []);
        assert_eq!(reachable_first(vec![None, running.clone()]), [None, running.clone()]);
        assert_eq!(reachable_first(vec![stopped.clone(), running.clone(), None]), [running, None, stopped.clone()]);
        assert_eq!(reachable_first(vec![stopped.clone(), None]), [None, stopped.clone()]);
        // A single proxy is the answer even if it doesn't run: connecting directly would go against the settings.
        let socks = stopped.clone().map(|proxy| Proxy { kind: ProxyKind::Socks5, ..proxy });
        for routes in [vec![stopped.clone()], vec![stopped.clone(), socks]] {
            assert_eq!(reachable_first(routes), std::slice::from_ref(&stopped));
        }
    }

    #[test]
    fn reads_and_writes_proxies_as_urls() {
        for (text, url) in [
            ("127.0.0.1:10808", "http://127.0.0.1:10808"),
            (" HTTP://proxy.example ", "http://proxy.example:80"),
            ("https://proxy.example/", "https://proxy.example:443"),
            ("socks://127.0.0.1", "socks5h://127.0.0.1:1080"),
            ("socks5://[fd00::1]:1080", "socks5h://[fd00::1]:1080"),
            ("socks4://127.0.0.1:9", "socks4a://127.0.0.1:9"),
            ("me:p%40ss%2@proxy:1", "http://me:p%40ss%252@proxy:1"),
            ("http://me@proxy:1", "http://me:@proxy:1"),
        ] {
            assert_eq!(proxy(text).url(), url);
        }
        for text in ["", "ftp://proxy:21", "proxy:port", "http://:80", "http://"] {
            assert_eq!(Proxy::parse(text, ProxyKind::Http), None, "{text}");
        }
        let secret = proxy("http://me:secret@proxy:1");
        assert_eq!(secret.credentials, Some(("me".into(), "secret".into())));
        assert_eq!(format!("{secret} {secret:?}"), "http://proxy:1 Proxy(http://proxy:1)");
    }

    #[test]
    fn passes_on_only_the_scheme_host_and_port() {
        assert_eq!(target("wss://user:pass@Matrix.ORG/path?token=1#x").url(), "https://matrix.org/");
        assert_eq!(target("http://[FD00::1]:8008?query").url(), "http://[fd00::1]:8008/");
        assert_eq!(target("https://matrix.org:443").url(), "https://matrix.org/");
    }

    #[test]
    fn matches_the_exceptions_of_windows() {
        // This is the list that v2rayN sets.
        let list = "<local>;localhost;127.*;10.*;172.16.*;192.168.*";
        let is_exception = |url: &str| list.split(';').any(|entry| target(url).matches(entry));
        for url in ["https://nas", "https://10.1.2.3", "http://192.168.0.2:8080", "https://172.16.0.1"] {
            assert!(is_exception(url), "{url}");
        }
        for url in ["https://matrix.org", "https://110.1.2.3", "https://172.17.0.1", "https://[fd00::1]"] {
            assert!(!is_exception(url), "{url}");
        }
        for (entry, is_match) in [
            ("matrix.org", true),
            ("MATRIX.org:443", true),
            ("matrix.org:8448", false),
            ("https://matrix.org", true),
            ("http://matrix.org", false),
            ("*trix*rg", true),
            ("*.matrix.org", false),
            ("org", false),
            ("", false),
        ] {
            assert_eq!(target("https://matrix.org").matches(entry), is_match, "{entry}");
        }
    }

    #[test]
    fn matches_the_exceptions_of_linux() {
        for (url, entry, is_match) in [
            ("https://matrix.org", "matrix.org", true),
            ("https://www.matrix.org", "matrix.org", true),
            ("https://www.matrix.org", ".matrix.org", true),
            ("https://matrix.org", "*.matrix.org", true),
            ("https://notmatrix.org", "matrix.org", false),
            ("https://matrix.org", "*", true),
            ("https://matrix.org", "", false),
            ("https://matrix.org", " ", false),
            ("https://matrix.org:8448", "matrix.org:443", false),
            ("https://10.20.30.40", "10.0.0.0/8", true),
            ("https://11.20.30.40", "10.0.0.0/8", false),
            ("https://10.20.30.40", "0.0.0.0/0", true),
            ("https://10.20.30.40", "10.20.30.40/32", true),
            ("https://10.20.30.41", "10.20.30.40/32", false),
            ("https://10.20.30.40", "10.20.30.40", true),
            ("https://110.20.30.40", "10.20.30.40", false),
            ("https://[fe80::1:2]", "fe80::/10", true),
            ("https://[fd00::1]", "fe80::/10", false),
            ("https://[fd00::1]", "10.0.0.0/8", false),
            ("https://[fd00::1]:8448", "[fd00::1]:8448", true),
            ("https://[fd00::1]", "fd00::1", true),
            ("https://10.20.30.40", "10.0.0.0/33", false),
        ] {
            assert_eq!(target(url).is_at(entry), is_match, "{url} {entry}");
        }
    }
}
