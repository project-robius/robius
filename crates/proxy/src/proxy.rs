use std::{
    fmt::{self, Write},
    io,
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

use crate::target::split_port;

/// The protocol that a [`Proxy`] speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProxyKind {
    /// HTTP, for both `http` and `https` URLs. By far the most common kind.
    Http,
    /// HTTP over a TLS connection to the proxy itself.
    Https,
    /// SOCKS 4, with its extension for passing on host names (4a).
    Socks4,
    /// SOCKS 5.
    Socks5,
}

/// A proxy server.
///
/// Its `Debug` and `Display` output leave out the user name and password, so it's safe to log.
#[derive(Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Proxy {
    pub kind: ProxyKind,
    /// A host name or IP address. An IPv6 address has no brackets here.
    pub host: String,
    pub port: u16,
    /// The user name and password, if the settings include them.
    pub credentials: Option<(String, String)>,
}

impl Proxy {
    /// Returns this proxy as a URL, which is how most HTTP clients take it, e.g., `reqwest` and curl.
    ///
    /// For example: `http://127.0.0.1:8080`, or `socks5h://user:password@proxy.example:1080`.
    /// The `h` means that the proxy looks up the address of the host that your app connects to.
    /// That's what browsers do, and your app often can't do it itself on a network that needs a proxy.
    pub fn url(&self) -> String {
        let scheme = match self.kind {
            ProxyKind::Http => "http",
            ProxyKind::Https => "https",
            ProxyKind::Socks4 => "socks4a",
            ProxyKind::Socks5 => "socks5h",
        };
        let mut url = format!("{scheme}://");
        if let Some((user, password)) = &self.credentials {
            encode(&mut url, user);
            url.push(':');
            encode(&mut url, password);
            url.push('@');
        }
        let (open, close) = if self.host.contains(':') { ("[", "]") } else { ("", "") };
        let _ = write!(url, "{open}{}{close}:{}", self.host, self.port);
        url
    }

    /// Reads a proxy that is written as `host:port` or as a URL. `kind` is for one without a scheme.
    pub(crate) fn parse(text: &str, kind: ProxyKind) -> Option<Self> {
        let text = text.trim();
        let (kind, text) = match text.split_once("://") {
            None => (kind, text),
            Some((scheme, text)) => match scheme.to_ascii_lowercase().as_str() {
                "http" => (ProxyKind::Http, text),
                "https" => (ProxyKind::Https, text),
                "socks4" | "socks4a" => (ProxyKind::Socks4, text),
                "socks" | "socks5" | "socks5h" => (ProxyKind::Socks5, text),
                _ => return None,
            },
        };
        let (credentials, server) = match text.split('/').next()?.rsplit_once('@') {
            None => (None, text.split('/').next()?),
            Some((credentials, server)) => {
                let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
                (Some((decode(user), decode(password))), server)
            }
        };
        let (host, port) = split_port(server)?;
        let port = port.unwrap_or(match kind {
            ProxyKind::Http => 80,
            ProxyKind::Https => 443,
            ProxyKind::Socks4 | ProxyKind::Socks5 => 1080,
        });
        (!host.is_empty()).then(|| Self { kind, host: host.to_owned(), port, credentials })
    }

    /// Connects to the proxy itself, which tells you whether your app can reach it, or else what the problem is.
    ///
    /// For example, on macOS and iOS, the error is `HostUnreachable` if the user doesn't let your app access their local network.
    ///
    /// The `timeout` is for each of the proxy's addresses. Don't call this on your UI thread, because it waits.
    pub fn connect_timeout(&self, timeout: Duration) -> io::Result<TcpStream> {
        let mut result = Err(io::ErrorKind::AddrNotAvailable.into());
        for address in (self.host.as_str(), self.port).to_socket_addrs()? {
            result = TcpStream::connect_timeout(&address, timeout);
            if result.is_ok() {
                break;
            }
        }
        result
    }
}

impl fmt::Display for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&Self { credentials: None, ..self.clone() }.url())
    }
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Proxy({self})")
    }
}

/// Percent-encodes everything in `text` that could have a meaning in a URL.
fn encode(url: &mut String, text: &str) {
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            url.push(byte.into());
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
}

fn decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let code = tail.get(..2).filter(|_| first == b'%').and_then(|code| std::str::from_utf8(code).ok());
        match code.and_then(|code| u8::from_str_radix(code, 16).ok()) {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            None => {
                bytes.push(first);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
