//! The URLs among a launch's command-line arguments (Windows and Linux), where the OS passes the
//! URLs it opens in the app.

use std::env;

use crate::AppUrls;

/// The longest URL a launch hands over. Longer arguments aren't URLs from a browser or a
/// launcher, which keep them far shorter.
pub(crate) const MAX_URL_LEN: usize = 32 * 1024;

/// This process's arguments that are URLs to open, in order.
pub(crate) fn find_urls_to_open(urls: &AppUrls) -> Vec<String> {
    env::args_os()
        .skip(1)
        .filter_map(|argument| argument.into_string().ok())
        .filter(|argument| is_url_to_hand_over(urls, argument))
        .collect()
}

/// Whether `argument` is a URL to open that fits a hand-off: one with the app's schemes, short
/// enough, and without control characters, which no valid URL has.
pub(crate) fn is_url_to_hand_over(urls: &AppUrls, argument: &str) -> bool {
    urls.is_url_to_open(argument)
        && argument.len() <= MAX_URL_LEN
        && !argument.chars().any(char::is_control)
}
