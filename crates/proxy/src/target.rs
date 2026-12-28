use std::net::IpAddr;

/// The parts of a URL that a proxy is chosen by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) is_https: bool,
    /// In lowercase, and without the brackets of an IPv6 address.
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Target {
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once("://")?;
        // No platform has settings for WebSocket URLs, whose connections start out as HTTP ones.
        let is_https = match scheme.to_ascii_lowercase().as_str() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return None,
        };
        let server = rest.split(['/', '?', '#']).next()?;
        let server = server.rsplit_once('@').map_or(server, |(_, server)| server);
        let (host, port) = split_port(server)?;
        let port = port.unwrap_or(if is_https { 443 } else { 80 });
        (!host.is_empty()).then(|| Self { is_https, host: host.to_ascii_lowercase(), port })
    }

    /// The URL to ask the system about. It has no path, since that can contain secrets.
    #[allow(dead_code)] // Not every platform has a system to ask.
    pub(crate) fn url(&self) -> String {
        let (scheme, default_port) = if self.is_https { ("https", 443) } else { ("http", 80) };
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        let port = if self.port == default_port { String::new() } else { format!(":{}", self.port) };
        format!("{scheme}://{host}{port}/")
    }

    pub(crate) fn is_this_device(&self) -> bool {
        let is_local_name = self.host == "localhost" || self.host.ends_with(".localhost");
        is_local_name || self.address().is_some_and(|address| address.is_loopback())
    }

    /// Whether `entry` of a list of exceptions is about this host. This is for the lists of Linux
    /// desktops and of `NO_PROXY`, in which a domain stands for all of its subdomains, too.
    pub(crate) fn is_at(&self, entry: &str) -> bool {
        let domain = entry.trim().trim_start_matches('*').trim_start_matches('.');
        self.matches(entry) || (!domain.is_empty() && self.matches(&format!("*.{domain}"))) || self.matches(domain)
    }

    /// Whether `entry` of a list of exceptions is about this host. This is for the list of Windows,
    /// in which `*` stands for any text, and `<local>` for all names without a dot.
    ///
    /// An entry can also have a scheme or a port, or be a range of addresses, such as `10.0.0.0/8`.
    pub(crate) fn matches(&self, entry: &str) -> bool {
        let entry = entry.trim().to_ascii_lowercase();
        if entry == "<local>" {
            return !self.host.contains(['.', ':']);
        }
        let entry = match entry.split_once("://") {
            Some((scheme, _)) if (scheme == "https") != self.is_https => return false,
            Some((_, entry)) => entry.trim_end_matches('/'),
            None => &entry,
        };
        if let Some((start, length)) = entry.split_once('/') {
            return self.is_in_range(start, length).unwrap_or(false);
        }
        match split_port(entry) {
            Some((host, port)) => port.map_or(true, |port| port == self.port) && is_like(&self.host, host),
            None => false,
        }
    }

    fn address(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }

    /// Whether the first `length` bits of this host's address are the same as those of `start`.
    fn is_in_range(&self, start: &str, length: &str) -> Option<bool> {
        let bits = |address: IpAddr| match address {
            IpAddr::V4(address) => (u128::from(u32::from(address)) << 96, 32),
            IpAddr::V6(address) => (u128::from(address), 128),
        };
        let start = start.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().ok()?;
        let address = self.address()?;
        let ((address_bits, size), (start_bits, start_size)) = (bits(address), bits(start));
        let length = length.parse::<u32>().ok().filter(|length| *length <= size)?;
        let differing = (address_bits ^ start_bits).checked_shr(128 - length).unwrap_or(0);
        Some(size == start_size && differing == 0)
    }
}

/// Splits `host:port`. An IPv6 address needs brackets to have a port, and loses them here.
pub(crate) fn split_port(text: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(text) => text.split_once(']')?,
        // An IPv6 address without brackets has several colons.
        None => text.split_at(text.find(':').filter(|colon| !text[colon + 1..].contains(':')).unwrap_or(text.len())),
    };
    match port.strip_prefix(':') {
        Some("") => Some((host, None)),
        Some(port) => Some((host, Some(port.parse().ok()?))),
        None => port.is_empty().then_some((host, None)),
    }
}

/// Whether `text` is like `pattern`, in which each `*` stands for any text.
fn is_like(text: &str, pattern: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = parts.next().and_then(|start| text.strip_prefix(start)) else {
        return false;
    };
    let Some(end) = parts.next_back() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(index) => rest = &rest[index + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(end)
}
