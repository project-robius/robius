//! Windows has one set of proxy settings per user, which its own HTTP stack and nearly every browser follow.
//!
//! We leave out the setting "Automatically detect settings", as Firefox does by default. It's on
//! unless the user turns it off, and then lets any device on the local network choose the proxy.
//! On a network without such a device, it only makes connections slow.

use std::ffi::c_void;

use windows::{
    core::{Error as WindowsError, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{GlobalFree, ERROR_FILE_NOT_FOUND, HGLOBAL, WIN32_ERROR},
        Networking::WinHttp::{
            WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen, ERROR_WINHTTP_LOGIN_FAILURE,
            WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
            WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
        },
    },
};

use crate::{target::Target, within_time_limit, without_script, Error, Proxy, ProxyKind, Result, Route};

pub(crate) fn routes(target: &Target) -> Result<Vec<Route>> {
    let mut settings = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: the function fills in the settings, and we own the strings in them.
    let (script, proxies, exceptions) = unsafe {
        match WinHttpGetIEProxyConfigForCurrentUser(&mut settings) {
            // This user has no such settings.
            Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(Vec::new()),
            result => result.map_err(unavailable)?,
        }
        (take(settings.lpszAutoConfigUrl), take(settings.lpszProxy), take(settings.lpszProxyBypass))
    };
    let mut failure = None;
    if !script.is_empty() {
        let url = target.url();
        // If the script can't be run, the other settings decide.
        match within_time_limit(move || run(&script, &url).map_err(unavailable)) {
            Ok(proxies) => return Ok(separate(&proxies).map(|proxy| Proxy::parse(proxy, ProxyKind::Http)).collect()),
            Err(error) => failure = Some(error),
        }
    }
    if separate(&exceptions).any(|entry| target.matches(entry)) {
        return Ok(Vec::new());
    }
    without_script(failure, vec![proxy_for(target, &proxies)])
}

/// Finds the proxy for `target` in a list such as `127.0.0.1:8080`, which is for every URL,
/// or `http=127.0.0.1:8080;https=127.0.0.1:8080;socks=127.0.0.1:1080`.
fn proxy_for(target: &Target, proxies: &str) -> Option<Proxy> {
    let of = |name: &str| {
        separate(proxies).find_map(|entry| {
            let (key, proxy) = entry.split_once('=')?;
            key.eq_ignore_ascii_case(name).then_some(proxy)
        })
    };
    if let Some(proxy) = of(if target.is_https { "https" } else { "http" }) {
        return Proxy::parse(proxy, ProxyKind::Http);
    }
    if let Some(proxy) = of("socks") {
        return Proxy::parse(proxy, ProxyKind::Socks5);
    }
    Proxy::parse(separate(proxies).find(|entry| !entry.contains('='))?, ProxyKind::Http)
}

/// Windows separates the entries of its lists by semicolons or white space.
fn separate(list: &str) -> impl Iterator<Item = &str> {
    list.split(|c: char| c == ';' || c.is_whitespace()).filter(|entry| !entry.is_empty())
}

/// Asks the script at the URL `script` for the proxies for `url`. The answer is empty for a direct connection.
fn run(script: &str, url: &str) -> windows::core::Result<String> {
    let (script, url) = (HSTRING::from(script), HSTRING::from(url));
    let mut options =
        WINHTTP_AUTOPROXY_OPTIONS { dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL, lpszAutoConfigUrl: PCWSTR(script.as_ptr()), ..Default::default() };
    let mut info = WINHTTP_PROXY_INFO::default();
    // SAFETY: the strings outlive the calls, and we own the ones in `info`.
    unsafe {
        let session = Session(WinHttpOpen(PCWSTR::null(), WINHTTP_ACCESS_TYPE_NO_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
        if session.0.is_null() {
            return Err(WindowsError::from_win32());
        }
        let mut result = WinHttpGetProxyForUrl(session.0, &url, &mut options, &mut info);
        if result.as_ref().is_err_and(|error| error.code() == WIN32_ERROR(ERROR_WINHTTP_LOGIN_FAILURE).to_hresult()) {
            // The script's server wants to know who the user is, which takes longer, so it isn't the default.
            options.fAutoLogonIfChallenged = true.into();
            result = WinHttpGetProxyForUrl(session.0, &url, &mut options, &mut info);
        }
        result?;
        take(info.lpszProxyBypass);
        let proxies = take(info.lpszProxy);
        Ok(if info.dwAccessType == WINHTTP_ACCESS_TYPE_NAMED_PROXY { proxies } else { String::new() })
    }
}

struct Session(*mut c_void);

impl Drop for Session {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we own this handle.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

/// Copies a string from WinHTTP, and frees it.
///
/// # Safety
/// `text` is null, or a string that WinHTTP passed the ownership of on to us.
unsafe fn take(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: the caller guarantees it.
    unsafe {
        let copy = String::from_utf16_lossy(text.as_wide());
        let _ = GlobalFree(HGLOBAL(text.0.cast()));
        copy
    }
}

fn unavailable(error: WindowsError) -> Error {
    Error::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_proxy_for_a_url() {
        let find = |url: &str, proxies: &str| proxy_for(&Target::parse(url).unwrap(), proxies).map(|proxy| proxy.url());
        let http = Some("http://127.0.0.1:10808".to_owned());
        let socks = Some("socks5h://127.0.0.1:10808".to_owned());
        // These are the formats that v2rayN offers.
        for proxies in [
            "127.0.0.1:10808",
            "http=127.0.0.1:10808;https=127.0.0.1:10808;ftp=127.0.0.1:10808;socks=127.0.0.1:10808",
            "http=http://127.0.0.1:10808;https=http://127.0.0.1:10808",
        ] {
            assert_eq!(find("https://matrix.org", proxies), http, "{proxies}");
            assert_eq!(find("http://matrix.org", proxies), http, "{proxies}");
        }
        assert_eq!(find("https://matrix.org", "socks=127.0.0.1:10808"), socks);
        assert_eq!(find("https://matrix.org", "http=10.0.0.1:80 SOCKS=127.0.0.1:10808"), socks);
        assert_eq!(find("https://matrix.org", "socks5://127.0.0.1:10808"), socks);
        assert_eq!(find("https://matrix.org", "http=127.0.0.1:10808"), None);
        assert_eq!(find("https://matrix.org", ""), None);
    }
}
