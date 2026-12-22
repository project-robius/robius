//! Prints each URL that opens this example (Windows and Linux).
//!
//! Register the `robius-example` scheme for the built example, then run it once and leave it
//! running. Each later `hello_world robius-example:hi` passes its URL to that first instance and
//! exits, as opening a `robius-example:` link in a browser does.
//!
//! On Apple platforms and Android, URLs only reach an app bundle or package whose Info.plist or
//! manifest lists the scheme, through the event loop of its UI toolkit, so this plain executable
//! never gets any there.

use robius_url_handler::{AppUrls, Launch};

fn main() {
    let urls = AppUrls::new("rs.robius.UrlHandlerExample").add_scheme("robius-example");
    match robius_url_handler::register(urls) {
        Ok(Launch::Exit) => {
            println!("the running instance took this launch's URLs");
            return;
        }
        Ok(_) => {}
        Err(error) => eprintln!("couldn't register the app's URLs: {error}"),
    }
    robius_url_handler::set_handler(|opened| println!("opened {}", opened.url));
    println!("waiting for URLs; press Ctrl+C to exit");
    loop {
        std::thread::park();
    }
}
