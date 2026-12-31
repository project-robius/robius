//! Follows real changes of the Windows proxy settings from end to end.
#![cfg(windows)]

use std::{
    ffi::c_void,
    io::{Read, Write},
    mem::size_of,
    net::TcpListener,
    ptr,
    thread::{self, sleep},
    time::{Duration, Instant},
};

use windows::{
    core::{HSTRING, PWSTR},
    Win32::Networking::WinInet::{
        InternetQueryOptionW, InternetSetOptionW, INTERNET_OPTION_PER_CONNECTION_OPTION, INTERNET_OPTION_REFRESH,
        INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_PER_CONN, INTERNET_PER_CONN_AUTOCONFIG_URL, INTERNET_PER_CONN_FLAGS,
        INTERNET_PER_CONN_OPTIONW, INTERNET_PER_CONN_OPTIONW_0, INTERNET_PER_CONN_OPTION_LISTW, INTERNET_PER_CONN_PROXY_BYPASS,
        INTERNET_PER_CONN_PROXY_SERVER, PROXY_TYPE_AUTO_PROXY_URL, PROXY_TYPE_DIRECT, PROXY_TYPE_PROXY,
    },
};

/// How long a change may take to be followed.
const TIMEOUT: Duration = Duration::from_secs(20);

/// This changes the current user's proxy settings for a moment, so it only
/// runs when asked for, as CI does.
#[test]
#[ignore = "changes the current user's proxy settings for a moment"]
fn follows_the_settings() {
    let _restore = Restore(Settings::current());
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap().to_string();
    let http = format!("http://{address}");
    let socks = format!("socks5h://{address}");

    // The formats and exceptions that v2rayN offers.
    let exceptions = "<local>;localhost;127.*;10.*;192.168.*";
    for proxies in [address.clone(), format!("http={http};https={http}"), format!("http={address};https={address};socks={address}")] {
        Settings::with_proxies(&proxies, exceptions).apply();
        expect("https://matrix.org", Some(&http));
        expect("http://matrix.org", Some(&http));
        expect("https://10.1.2.3", None);
        expect("http://nas", None);
    }
    Settings::with_proxies(&format!("socks={address}"), "").apply();
    expect("https://matrix.org", Some(&socks));
    Settings::none().apply();
    expect("https://matrix.org", None);

    // Nothing listens on port 9, so the script's second proxy is the one to use.
    let script = serve(format!(
        r#"function FindProxyForURL(url, host) {{
            return host == "matrix.org" ? "PROXY 127.0.0.1:9; PROXY {address}; DIRECT" : "DIRECT";
        }}"#
    ));
    Settings::with_script(&script).apply();
    expect("https://matrix.org", Some(&http));
    expect("https://example.org", None);

    // There's no such script, so the settings' other proxy takes over, or else we say what's wrong.
    let missing = "http://127.0.0.1:9/proxy.pac";
    Settings::with_script(missing).apply();
    expect_error("https://matrix.org");
    Settings { flags: PROXY_TYPE_DIRECT | PROXY_TYPE_PROXY | PROXY_TYPE_AUTO_PROXY_URL, proxies: address.into(), ..Settings::with_script(missing) }.apply();
    expect("https://matrix.org", Some(&http));
}

/// Waits until `proxy_for_url` returns this proxy for this URL.
#[track_caller]
fn expect(url: &str, proxy: Option<&str>) {
    wait_until(url, &format!("{proxy:?}"), |found| found.as_ref().is_ok_and(|found| found.as_deref() == proxy));
}

#[track_caller]
fn expect_error(url: &str) {
    wait_until(url, "an error", |found| matches!(found, Err(robius_proxy::Error::Unavailable(_))));
}

#[track_caller]
fn wait_until(url: &str, wanted: &str, is_right: impl Fn(&robius_proxy::Result<Option<String>>) -> bool) {
    let started_at = Instant::now();
    loop {
        let found = robius_proxy::proxy_for_url(url).map(|proxy| proxy.map(|proxy| proxy.url()));
        if is_right(&found) {
            return;
        }
        assert!(started_at.elapsed() < TIMEOUT, "{url} should get {wanted}, but gets {found:?}");
        sleep(Duration::from_millis(50));
    }
}

/// Serves a script to anyone who asks, and returns its URL.
fn serve(script: String) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/proxy.pac", server.local_addr().unwrap());
    thread::spawn(move || {
        for connection in server.incoming() {
            let mut connection = connection.unwrap();
            let _ = connection.read(&mut [0; 4096]);
            let _ = write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{script}",
                script.len()
            );
        }
    });
    url
}

/// Puts the settings back when it's dropped, which also happens when the test fails.
struct Restore(Settings);

impl Drop for Restore {
    fn drop(&mut self) {
        self.0.apply();
    }
}

/// What Windows calls the settings of a connection.
#[derive(Default)]
struct Settings {
    flags: u32,
    proxies: HSTRING,
    exceptions: HSTRING,
    script: HSTRING,
}

impl Settings {
    fn none() -> Self {
        Self { flags: PROXY_TYPE_DIRECT, ..Self::default() }
    }

    fn with_proxies(proxies: &str, exceptions: &str) -> Self {
        Self { flags: PROXY_TYPE_DIRECT | PROXY_TYPE_PROXY, proxies: proxies.into(), exceptions: exceptions.into(), ..Self::default() }
    }

    fn with_script(url: &str) -> Self {
        Self { flags: PROXY_TYPE_DIRECT | PROXY_TYPE_AUTO_PROXY_URL, script: url.into(), ..Self::default() }
    }

    fn current() -> Self {
        let mut options = Self::default().options();
        let mut list = list(&mut options);
        let mut size = list.dwSize;
        // SAFETY: the list and its options outlive the call, which fills in the values. The strings are
        // ours to free, but there are only three of them, so this test just leaks them.
        unsafe {
            InternetQueryOptionW(None, INTERNET_OPTION_PER_CONNECTION_OPTION, Some(ptr::addr_of_mut!(list).cast()), &mut size).unwrap();
            let text = |index: usize| {
                let text = options[index].Value.pszValue;
                if text.is_null() { HSTRING::new() } else { text.to_hstring().unwrap() }
            };
            Self { flags: options[0].Value.dwValue, proxies: text(1), exceptions: text(2), script: text(3) }
        }
    }

    fn apply(&self) {
        let mut options = self.options();
        let list = list(&mut options);
        // SAFETY: the list, its options, and their strings outlive the calls, which don't change them.
        unsafe {
            InternetSetOptionW(None, INTERNET_OPTION_PER_CONNECTION_OPTION, Some(ptr::addr_of!(list).cast()), list.dwSize).unwrap();
            InternetSetOptionW(None, INTERNET_OPTION_SETTINGS_CHANGED, None::<*const c_void>, 0).unwrap();
            InternetSetOptionW(None, INTERNET_OPTION_REFRESH, None::<*const c_void>, 0).unwrap();
        }
    }

    fn options(&self) -> [INTERNET_PER_CONN_OPTIONW; 4] {
        let text = |option: INTERNET_PER_CONN, text: &HSTRING| INTERNET_PER_CONN_OPTIONW {
            dwOption: option,
            Value: INTERNET_PER_CONN_OPTIONW_0 { pszValue: PWSTR(text.as_ptr().cast_mut()) },
        };
        [
            INTERNET_PER_CONN_OPTIONW { dwOption: INTERNET_PER_CONN_FLAGS, Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: self.flags } },
            text(INTERNET_PER_CONN_PROXY_SERVER, &self.proxies),
            text(INTERNET_PER_CONN_PROXY_BYPASS, &self.exceptions),
            text(INTERNET_PER_CONN_AUTOCONFIG_URL, &self.script),
        ]
    }
}

/// The options of the default connection, whose settings are the ones that apps follow.
fn list(options: &mut [INTERNET_PER_CONN_OPTIONW]) -> INTERNET_PER_CONN_OPTION_LISTW {
    INTERNET_PER_CONN_OPTION_LISTW {
        dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
        pszConnection: PWSTR::null(),
        dwOptionCount: options.len() as u32,
        dwOptionError: 0,
        pOptions: options.as_mut_ptr(),
    }
}
