//! Prints the proxy that the system's settings choose for each URL on the command line.

fn main() {
    let mut urls = std::env::args().skip(1).collect::<Vec<_>>();
    if urls.is_empty() {
        urls.push("https://robius.rs/".into());
    }
    for url in urls {
        match robius_proxy::proxy_for_url(&url) {
            Ok(Some(proxy)) => println!("{url}: {proxy}"),
            Ok(None) => println!("{url}: no proxy"),
            Err(error) => println!("{url}: {error}"),
        }
    }
}
