# robius-proxy

Find out which proxy the system's settings choose for a URL,
without depending on any particular HTTP client or UI toolkit.

The proxy in the system's settings is only a setting: every app has to look it up and use it.
Browsers do that, and so does any app that uses the platform's own networking APIs.
Many Rust apps don't, so if only the proxy gets through a network, they just can't connect.

```rust,no_run
match robius_proxy::proxy_for_url("https://robius.rs/")? {
    // For example, "http://127.0.0.1:8080".
    Some(proxy) => println!("Connect through {}", proxy.url()),
    None => println!("Connect directly"),
}
# Ok::<(), robius_proxy::Error>(())
```

* It works with HTTP and SOCKS proxies, with the exceptions in the settings, and with scripts that choose the proxy (PAC files).
* The environment variables that command line tools use come first: `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY`, in upper or lower case. `NO_PROXY` also applies to the system's proxies.
* URLs on the device itself, like `http://localhost:8080`, never get a proxy.
* If the settings name several proxies for a URL, you get the first one that accepts connections. A browser tries them one after another, but most HTTP clients only take one.
* If the settings name a proxy that can't be reached, but allow a direct connection, too, you get `None`. If your app can't connect directly either, `proxies_for_url()` still returns that proxy, so you can tell the user to check it.
* If the settings refer to a script that can't be downloaded or run, and don't name another proxy, you get an error. A browser connects directly then, and so can your app. If that doesn't work either, tell the user to check their proxy settings.
* A script only gets to see the scheme, host, and port of your URLs. Their paths can contain secrets, so we leave them out.
* You can log a `Proxy` without worrying: its `Display` and `Debug` output don't have the password in it.

Any thread can call `proxy_for_url()`.
It usually takes a few milliseconds at most, but it can take several seconds if the settings refer to a script on a slow network.
So don't call it on the thread that runs your UI.
Only the first call has to wait like that: the next ones return the previous answer, while we look for a new one in the background.

## How do I use it with my HTTP client?

The settings can change at any time, for example, when the user starts or quits a proxy app.
So don't just ask once when your app starts, ask again for each new connection.
With [`reqwest`](https://crates.io/crates/reqwest), that looks like this:

```rust,ignore
let client = reqwest::Client::builder()
    // reqwest calls this for each new connection.
    .proxy(reqwest::Proxy::custom(|url| {
        // This can take a while, so let the thread's other tasks go on in the meantime.
        let proxy = tokio::task::block_in_place(|| robius_proxy::proxy_for_url(url.as_str()));
        // If there's an error, connect directly, like a browser does.
        proxy.inspect_err(|error| log::warn!("{error}")).ok().flatten().map(|proxy| proxy.url())
    }))
    .build()?;
```

You also need reqwest's `socks` feature, or else it can't use SOCKS proxies, and tokio's multi-threaded runtime for `block_in_place()`.
Connections that are already open stay the way they are when the settings change.

The URL of a SOCKS proxy starts with `socks5h://`, in which the `h` means that the proxy looks up the server's address.
Browsers do it that way, too, because an app often can't do that itself on a network that needs a proxy.

## Platforms

| Platform | Settings | Scripts |
| --- | --- | --- |
| macOS, iOS | ✅ CFNetwork (`CFNetworkCopyProxiesForURL`) | ✅ CFNetwork (`CFNetworkExecuteProxyAutoConfigurationURL`) |
| Android | ✅ `ProxySelector` | ✅ Android runs them for `ProxySelector` |
| Windows | ✅ WinHTTP (`WinHttpGetIEProxyConfigForCurrentUser`) | ✅ WinHTTP (`WinHttpGetProxyForUrl`) |
| Linux | ✅ KDE's `kioslaverc`, `gsettings` on other desktops, or the XDG portal (`ProxyResolver`) in a sandbox | ✅ GLib's script runner (`org.gtk.GLib.PACRunner`) |
| others | ❌ `Error::Unsupported` | ❌ |

On Android, Makepad apps need no setup, and other apps have to set up [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits).

There are a few things to know:

* **Windows**: we ignore the setting "Automatically detect settings", just like Firefox does by default. It's on unless the user turns it off, and it lets any device on the local network choose the proxy.
* **Windows**: a script can only choose HTTP proxies, because `WinHttpGetProxyForUrl` doesn't include the SOCKS ones.
* **macOS, iOS**: a script has to write `SOCKS` instead of `SOCKS5`, because Apple's own code ignores the latter.
* **macOS, iOS**: if the proxy is on the local network, the system asks the user whether your app may access that network, and refuses your app's connections until they allow it (since macOS 15 and iOS 14). So explain why you need this in your app's `NSLocalNetworkUsageDescription`, and try again when your app becomes active.
* **Android, Linux**: if the system can't download a script, it usually connects directly without telling us, so you get `None` instead of an error.
* **Linux**: most desktops keep their proxy settings in the same place as GNOME, so `gsettings` finds those, too. On older distributions, scripts may need an extra package, like `libproxy1-plugin-webkit` on Ubuntu 22.04.
* Some proxies want a user name and password. `Proxy::credentials` has them if they're part of the settings, but many systems keep them to themselves.

## How does this compare to other crates?

There are some great crates around this topic, and one of them might suit your app better than ours!
Here's how they looked to us in December 2026:

| Crate | Pick it if you want... | Good to know |
| --- | --- | --- |
| [`reqwest`](https://crates.io/crates/reqwest) 0.13 by itself | nothing else to think about. Its `system-proxy` feature is on by default. | It only reads the settings when you create a client. It doesn't run scripts, and it doesn't know about SOCKS proxies on macOS, or about any settings on Linux, Android, and iOS. |
| [`proxy-watch`](https://crates.io/crates/proxy-watch) 0.4 | to hear about it when the settings change, or to read all of them yourself. It works on the same five platforms, and in Node.js, Python, and C, too. | It's a lot bigger, and it needs Rust 1.88. |
| [`proxyres`](https://crates.io/crates/proxyres) 1.5 | to look up proxies in the background, or to find scripts on the local network automatically (WPAD). | It doesn't work on Android, and it needs Rust 1.85. |
| [`proxy_cfg`](https://crates.io/crates/proxy_cfg) 0.4 | the basics, for Windows and macOS. | It doesn't run scripts, and it doesn't know the settings of Linux desktops. |
| [`sysproxy`](https://crates.io/crates/sysproxy) 0.3 | to *change* the system's proxy, like a proxy app does. | It doesn't run scripts, and it's only for desktops. |

So why did we make another one?
We wanted a chat app to connect wherever your browser connects, on all five platforms, and without making the app much bigger.
The OS already knows how to choose a proxy, and even how to run those scripts, so this crate just asks it nicely.

The downside is that it can't tell you when the settings change. That's why you ask again for each new connection.

## Example

This prints the proxy for each URL that you give it:

```sh
cargo run -p robius-proxy --example proxy_for_url https://robius.rs/ http://localhost:8080/
```
