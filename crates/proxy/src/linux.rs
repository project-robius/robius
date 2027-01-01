//! KDE keeps its proxy settings in a file. The other desktops keep theirs where GNOME does,
//! so we get those with the `gsettings` tool. In a sandbox, only the desktop's portal knows them.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use zbus::{blocking::connection, export::serde::Serialize, zvariant::DynamicType};

use crate::{target::Target, within_time_limit, without_script, Error, Proxy, ProxyKind, Result, Route, TIME_LIMIT};

/// What a desktop's own settings say about a URL.
#[derive(Debug, PartialEq, Eq)]
enum Settings {
    Routes(Vec<Route>),
    /// The URL of a script that chooses the proxies. If it's empty, the script is found automatically (WPAD).
    Script(String),
}

pub(crate) fn routes(target: &Target) -> Result<Vec<Route>> {
    let target = target.clone();
    // This also keeps zbus's blocking calls off the threads of an async runtime, on which they can panic.
    within_time_limit(move || ask(&target))
}

fn ask(target: &Target) -> Result<Vec<Route>> {
    // Flatpak and Snap.
    let is_sandboxed = Path::new("/.flatpak-info").exists() || env::var_os("SNAP").is_some();
    let settings = if is_sandboxed { None } else { desktop_settings(target) };
    match settings {
        Some(Settings::Routes(routes)) => Ok(routes),
        // GNOME runs its scripts with this, too.
        Some(Settings::Script(script)) => {
            let runner = ("org.gtk.GLib.PACRunner", "/org/gtk/GLib/PACRunner", "org.gtk.GLib.PACRunner");
            let answer = look_up(runner, &(&script, target.url()), TIME_LIMIT);
            // Most networks have no script that could be found automatically, so that's not a failure.
            let failure = answer.as_ref().err().filter(|_| !script.is_empty());
            without_script(failure.map(|error| Error::Unavailable(error.to_string())), answer.unwrap_or_default())
        }
        None => {
            let portal = ("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.ProxyResolver");
            // Outside of a sandbox, the portal hardly ever knows more than we do, and it can hang if it isn't set up right.
            let time_limit = if is_sandboxed { TIME_LIMIT } else { Duration::from_secs(1) };
            Ok(look_up(portal, &target.url(), time_limit).unwrap_or_default())
        }
    }
}

/// Calls the `Lookup` method of a D-Bus service, whose answer is a list of proxies as URLs.
fn look_up(
    (service, path, interface): (&str, &str, &str),
    arguments: &(impl Serialize + DynamicType),
    time_limit: Duration,
) -> zbus::Result<Vec<Route>> {
    let connection = connection::Builder::session()?.method_timeout(time_limit).build()?;
    let answer = connection.call_method(Some(service), path, Some(interface), "Lookup", arguments)?;
    let proxies = answer.body().deserialize::<Vec<String>>()?;
    let route = |proxy: &String| match proxy.as_str() {
        "direct://" => Some(None),
        proxy => Proxy::parse(proxy, ProxyKind::Http).map(Some),
    };
    Ok(proxies.iter().filter_map(route).collect())
}

fn desktop_settings(target: &Target) -> Option<Settings> {
    let desktops = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let kde_file = if desktops.split(':').any(|desktop| desktop == "KDE") { kde_file() } else { None };
    kde_file.map(|file| read_kde_settings(&file, target)).or_else(|| gsettings(target))
}

fn kde_file() -> Option<String> {
    let config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|dir| dir.is_absolute());
    let config_home = config_home.or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".config")))?;
    fs::read_to_string(config_home.join("kioslaverc")).ok()
}

/// Reads KDE's `kioslaverc`.
fn read_kde_settings(file: &str, target: &Target) -> Settings {
    let section = file.lines().skip_while(|line| line.trim() != "[Proxy Settings]").skip(1);
    let section = section.take_while(|line| !line.starts_with('['));
    let get = |name: &str| {
        // A key can have a suffix, such as `[$e]`.
        let mut entries = section.clone().filter_map(|line| line.split_once('='));
        entries.find(|(key, _)| key.split('[').next() == Some(name)).map(|(_, value)| value.trim())
    };
    let direct = Settings::Routes(Vec::new());
    let is_exception = get("NoProxyFor").is_some_and(|hosts| hosts.split([',', ' ']).any(|host| target.is_at(host)));
    // The exceptions can also be the only hosts that need the proxy.
    if is_exception != (get("ReversedException") == Some("true")) {
        return direct;
    }
    match get("ProxyType") {
        Some("1") => {}
        Some("2") => {
            return match get("Proxy Config Script").unwrap_or_default() {
                "" => direct,
                file if file.starts_with('/') => Settings::Script(format!("file://{file}")),
                url => Settings::Script(url.to_owned()),
            };
        }
        Some("3") => return Settings::Script(String::new()),
        // No proxy, or the one of the environment variables, which was looked for already.
        _ => return direct,
    }
    // There can be a space between the host and the port.
    let get = |name| get(name).filter(|proxy| !proxy.is_empty()).map(|proxy| proxy.replace(' ', ":"));
    let proxy = get(if target.is_https { "httpsProxy" } else { "httpProxy" }).and_then(|proxy| Proxy::parse(&proxy, ProxyKind::Http));
    // This is always a SOCKS proxy, even if it's written with another scheme.
    let socks = get("socksProxy").and_then(|proxy| Proxy::parse(proxy.rsplit("//").next()?, ProxyKind::Socks5));
    Settings::Routes([proxy, socks].into_iter().flatten().map(Some).collect())
}

fn gsettings(target: &Target) -> Option<Settings> {
    let mut command = Command::new("gsettings");
    command.args(["list-recursively", "org.gnome.system.proxy"]).stdin(Stdio::null()).stderr(Stdio::null());
    read_gsettings(&String::from_utf8_lossy(&command.output().ok()?.stdout), target)
}

/// Reads what `gsettings` prints: a schema, a key, and a value on each line.
fn read_gsettings(output: &str, target: &Target) -> Option<Settings> {
    let get = |schema: &str, name: &str| {
        let entry = format!("org.gnome.system.proxy{schema} {name} ");
        output.lines().find_map(|line| line.strip_prefix(&entry)).map(|value| value.trim_matches(['\'', '"']))
    };
    let mode = get("", "mode")?;
    let exceptions = get("", "ignore-hosts").unwrap_or_default();
    if exceptions.split(',').any(|host| target.is_at(host.trim_matches(['[', ']', ' ', '\'', '"']))) {
        return Some(Settings::Routes(Vec::new()));
    }
    match mode {
        "manual" => {}
        "auto" => return Some(Settings::Script(get("", "autoconfig-url").unwrap_or_default().into())),
        _ => return Some(Settings::Routes(Vec::new())),
    }
    let proxy = |schema, kind| {
        let host = get(schema, "host").filter(|host| !host.is_empty())?.to_owned();
        let port = get(schema, "port")?.parse().ok()?;
        let credentials = (get(schema, "use-authentication") == Some("true")).then(|| {
            let get = |name| get(schema, name).unwrap_or_default().to_owned();
            (get("authentication-user"), get("authentication-password"))
        });
        Some(Proxy { kind, host, port, credentials })
    };
    // GNOME uses the HTTP proxy for `https` URLs, too, if there's no other for those.
    let https = if target.is_https { proxy(".https", ProxyKind::Http) } else { None };
    let route = https.or_else(|| proxy(".http", ProxyKind::Http)).or_else(|| proxy(".socks", ProxyKind::Socks5));
    Some(Settings::Routes(vec![route]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes(proxies: &[&str]) -> Settings {
        Settings::Routes(proxies.iter().map(|proxy| Proxy::parse(proxy, ProxyKind::Http)).collect())
    }

    fn script(url: &str) -> Settings {
        Settings::Script(url.into())
    }

    #[test]
    fn reads_the_settings_of_kde() {
        let read = |lines: &str, url: &str| {
            read_kde_settings(&format!("[Other]\nProxyType=0\n\n[Proxy Settings]\n{lines}\n[Later]\nProxyType=0\n"), &Target::parse(url).unwrap())
        };
        // This is what v2rayN writes.
        let v2rayn = "ProxyType=1\nhttpProxy=http://127.0.0.1:10808\nhttpsProxy=http://127.0.0.1:10808\nftpProxy=http://127.0.0.1:10808\nsocksProxy=http://127.0.0.1:10808\nNoProxyFor=localhost,127.0.0.0/8,::1";
        assert_eq!(read(v2rayn, "https://matrix.org"), routes(&["http://127.0.0.1:10808", "socks5://127.0.0.1:10808"]));
        // KDE's own settings dialog writes a space before the port.
        let manual = "NoProxyFor=.example.org\nProxyType=1\nhttpProxy=http://10.0.0.1 8080\nsocksProxy[$e]=socks://10.0.0.2 1080";
        assert_eq!(read(manual, "http://matrix.org"), routes(&["10.0.0.1:8080", "socks5://10.0.0.2:1080"]));
        assert_eq!(read(manual, "https://matrix.org"), routes(&["socks5://10.0.0.2:1080"]));
        assert_eq!(read(manual, "http://www.example.org"), routes(&[]));
        let reversed = format!("{manual}\nReversedException=true");
        assert_eq!(read(&reversed, "http://matrix.org"), routes(&[]));
        assert_eq!(read(&reversed, "https://www.example.org"), routes(&["socks5://10.0.0.2:1080"]));

        assert_eq!(read("ProxyType=2\nProxy Config Script=http://10.0.0.1/proxy.pac?a=b", "https://matrix.org"), script("http://10.0.0.1/proxy.pac?a=b"));
        assert_eq!(read("ProxyType=2\nProxy Config Script=/etc/proxy.pac", "https://matrix.org"), script("file:///etc/proxy.pac"));
        assert_eq!(read("ProxyType=2\nProxy Config Script=", "https://matrix.org"), routes(&[]));
        // "Detect automatically"
        assert_eq!(read("ProxyType=3", "https://matrix.org"), script(""));
        for lines in ["", "ProxyType=0\nhttpsProxy=http://10.0.0.1 8080", "ProxyType=4\nhttpsProxy=HTTPS_PROXY"] {
            assert_eq!(read(lines, "https://matrix.org"), routes(&[]), "{lines}");
        }
    }

    #[test]
    fn reads_the_output_of_gsettings() {
        let read = |lines: &[&str], url: &str| {
            let lines = lines.iter().map(|line| format!("org.gnome.system.proxy{line}\n"));
            read_gsettings(&lines.collect::<String>(), &Target::parse(url).unwrap()).unwrap()
        };
        // This is what v2rayN sets.
        let v2rayn = [
            " autoconfig-url ''",
            " ignore-hosts ['localhost', '127.0.0.0/8', '::1']",
            " mode 'manual'",
            " use-same-proxy true",
            ".http authentication-password ''",
            ".http authentication-user ''",
            ".http enabled false",
            ".http host '127.0.0.1'",
            ".http port 10808",
            ".http use-authentication false",
            ".https host '127.0.0.1'",
            ".https port 10808",
            ".socks host '127.0.0.1'",
            ".socks port 10808",
        ];
        assert_eq!(read(&v2rayn, "https://matrix.org"), routes(&["127.0.0.1:10808"]));
        assert_eq!(read(&v2rayn, "http://matrix.org"), routes(&["127.0.0.1:10808"]));

        let http = [
            " mode 'manual'",
            " ignore-hosts ['10.0.0.0/8', '*.example.org', '[fd00::1]']",
            ".http host 'proxy'",
            ".http port 8080",
            ".http use-authentication true",
            ".http authentication-user 'me'",
            ".http authentication-password 'a:b'",
            ".https host ''",
            ".https port 0",
            ".socks host 'socks'",
            ".socks port 1080",
        ];
        assert_eq!(read(&http, "https://matrix.org"), routes(&["http://me:a%3Ab@proxy:8080"]));
        for url in ["https://10.1.2.3", "https://www.example.org", "https://[fd00::1]"] {
            assert_eq!(read(&http, url), routes(&[]), "{url}");
        }
        let socks = [" mode 'manual'", " ignore-hosts @as []", ".http host ''", ".http port 8080", ".socks host 'socks'", ".socks port 1080"];
        assert_eq!(read(&socks, "https://matrix.org"), routes(&["socks5://socks:1080"]));
        assert_eq!(read(&[" mode 'none'", ".socks host 'socks'", ".socks port 1080"], "https://matrix.org"), routes(&[]));

        assert_eq!(read(&[" mode 'auto'", " autoconfig-url 'http://10.0.0.1/pac'"], "https://matrix.org"), script("http://10.0.0.1/pac"));
        assert_eq!(read(&[" mode 'auto'", " autoconfig-url ''"], "https://matrix.org"), script(""));
        // The tool or the settings can be missing.
        assert_eq!(read_gsettings("", &Target::parse("https://matrix.org").unwrap()), None);
    }
}
