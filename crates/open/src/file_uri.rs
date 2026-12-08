//! Support for `file:` URIs, which refer to local files.

use std::path::PathBuf;

/// Returns the path of the local file that the given `file:` URI refers to,
/// or `None` if it isn't a valid `file:` URI for a file that this device can access.
///
/// The URI's path must be percent-encoded, like in the URIs that `url::Url::from_file_path()` returns,
/// e.g., `file:///home/me/My%20File.txt` or, on Windows, `file:///C:/Users/me/My%20File.txt`.
pub(crate) fn local_path(uri: &str) -> Option<PathBuf> {
    if !uri.get(..5)?.eq_ignore_ascii_case("file:") {
        return None;
    }
    // A query or fragment isn't part of the path.
    let rest = uri[5..].split(['?', '#']).next().unwrap_or_default();
    let (host, path) = match rest.strip_prefix("//") {
        Some(rest) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
        None => ("", rest),
    };
    if path.is_empty() {
        return None;
    }
    let host = (!host.is_empty() && !host.eq_ignore_ascii_case("localhost")).then_some(host);
    path_from_bytes(host, percent_decode(path)?)
}

/// Decodes the percent-encoded bytes in `s`, or returns `None` if it has an invalid escape.
fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.bytes();
    while let Some(byte) = iter.next() {
        if byte == b'%' {
            let high = char::from(iter.next()?).to_digit(16)?;
            let low = char::from(iter.next()?).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    Some(bytes)
}

/// Returns the path for the given decoded path of a `file:` URI,
/// whose `host` is `None` if it refers to this device.
#[cfg(unix)]
fn path_from_bytes(host: Option<&str>, path: Vec<u8>) -> Option<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    // Only Windows has paths for files on other devices.
    host.is_none().then(|| PathBuf::from(OsString::from_vec(path)))
}

#[cfg(windows)]
fn path_from_bytes(host: Option<&str>, path: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(path).ok().map(|path| PathBuf::from(windows_path(host, &path)))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(host: Option<&str>, path: Vec<u8>) -> Option<PathBuf> {
    host.is_none().then(|| String::from_utf8(path).ok().map(PathBuf::from)).flatten()
}

/// Returns the Windows path for the given decoded path of a `file:` URI,
/// whose `host` is `None` if it refers to this device.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_path(host: Option<&str>, path: &str) -> String {
    let path = path.replace('/', "\\");
    match host {
        // A UNC path to a file on another device, e.g., `\\server\share\file.txt`.
        Some(host) => format!(r"\\{host}{path}"),
        None => match path.strip_prefix('\\') {
            // Drop the slash before a drive letter, e.g., in `\C:\Users`.
            Some(rest) if matches!(rest.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()) => {
                rest.to_owned()
            }
            _ => path,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn local_path_decodes_file_uris() {
        use std::path::Path;
        assert_eq!(local_path("file:///home/me/My%20File.txt").as_deref(), Some(Path::new("/home/me/My File.txt")));
        assert_eq!(local_path("FILE://localhost/tmp/caf%C3%A9.txt?q=1#top").as_deref(), Some(Path::new("/tmp/café.txt")));
        assert_eq!(local_path("file:/tmp/notes.txt").as_deref(), Some(Path::new("/tmp/notes.txt")));
        assert_eq!(local_path("file://server/share/notes.txt"), None);
    }

    #[test]
    fn local_path_rejects_other_uris() {
        assert_eq!(local_path("https://example.com/notes.txt"), None);
        assert_eq!(local_path("content://media/external/downloads/42"), None);
        assert_eq!(local_path("file://"), None);
        assert_eq!(local_path("file:///bad%2"), None);
        assert_eq!(local_path("file:///bad%zz"), None);
        assert_eq!(local_path("fi"), None);
        assert_eq!(local_path("filé:///x"), None);
    }

    #[test]
    fn windows_path_handles_drives_and_hosts() {
        assert_eq!(windows_path(None, "/C:/Users/me/My File.txt"), r"C:\Users\me\My File.txt");
        assert_eq!(windows_path(Some("server"), "/share/notes.txt"), r"\\server\share\notes.txt");
        assert_eq!(windows_path(None, "/no/drive.txt"), r"\no\drive.txt");
    }
}
