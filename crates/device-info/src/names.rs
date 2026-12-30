//! Turns what a device says about itself into names that people know.

#![allow(dead_code)] // Each platform needs only some of these.

/// Tidies up a text that a maker put in its device: single spaces between the words, and nothing around them.
pub(crate) fn tidy(text: &str) -> Option<String> {
    let words = text.split(|character: char| character.is_whitespace() || character.is_control());
    let text = words.filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Returns whether this is only a code, like "SM-G525F" or "21CBCTO1WW": one word with a digit, in capital letters.
pub(crate) fn is_code(text: &str) -> bool {
    text.is_ascii()
        && text.contains(|character: char| character.is_ascii_digit())
        && !text.contains(|character: char| character == ' ' || character.is_ascii_lowercase())
}

/// Returns the brand that people know a maker by, e.g., "Dell" for "Dell Inc.".
pub(crate) fn brand_of(maker: &str) -> String {
    /// What companies add to their brand.
    const COMPANY_WORDS: &[&str] = &[
        "", "co", "computer", "corp", "corporation", "electronics", "gmbh", "inc", "international", "limited", "ltd",
        "technology",
    ];

    let first_word = maker.split(|character: char| !character.is_alphanumeric() && character != '-').next();
    let brand = match first_word.unwrap_or_default().to_lowercase().as_str() {
        "asus" | "asustek" => "ASUS",
        "chuwi" => "CHUWI",
        "fujitsu" => "Fujitsu",
        "gigabyte" => "Gigabyte",
        "google" => "Google",
        "hewlett-packard" => "HP",
        "htc" => "HTC",
        "intel" => "Intel",
        "lenovo" => "Lenovo",
        "lge" => "LG",
        "micro-star" => "MSI",
        "samsung" => "Samsung",
        "timi" | "xiaomi" => "Xiaomi",
        "toshiba" => "Toshiba",
        _ => {
            let mut brand = maker;
            while let Some((start, last_word)) = brand.rsplit_once([' ', ',']) {
                if !COMPANY_WORDS.contains(&last_word.trim_matches('.').to_lowercase().as_str()) {
                    break;
                }
                brand = start;
            }
            // Android devices often have their brand in lowercase letters, but only these brands write it that way.
            if !brand.contains(char::is_uppercase) && !["itel", "nubia", "realme", "vivo"].contains(&brand) {
                let mut characters = brand.chars();
                return characters.next().into_iter().flat_map(char::to_uppercase).chain(characters).collect();
            }
            brand
        }
    };
    brand.to_owned()
}

/// Returns whether a name starts with a brand, however it's capitalized.
pub(crate) fn has_brand(name: &str, brand: &str) -> bool {
    name.get(..brand.len()).is_some_and(|start| start.eq_ignore_ascii_case(brand))
}

/// Puts the brand in front of a name that doesn't have it yet.
///
/// The brand's first word is enough, e.g., in a "Raspberry Pi 4 Model B" by the Raspberry Pi Foundation.
pub(crate) fn with_brand(brand: &str, name: &str) -> String {
    let first_word = brand.split(' ').next().unwrap_or_default();
    if has_brand(name, first_word) { name.to_owned() } else { format!("{brand} {name}") }
}

/// Returns which kind of Apple device has this code, e.g., a "MacBook Pro" for "MacBookPro16,1".
///
/// The codes of newer Macs, like "Mac17,9", don't tell more than that it's a Mac.
pub(crate) fn apple_name(code: &str) -> Option<&'static str> {
    let kind = code.trim_end_matches(|character: char| character.is_ascii_digit() || character == ',');
    Some(match kind {
        "Mac" => "Mac",
        "MacBook" => "MacBook",
        "MacBookAir" => "MacBook Air",
        "MacBookPro" => "MacBook Pro",
        "Macmini" => "Mac mini",
        "MacPro" => "Mac Pro",
        "iMac" => "iMac",
        "iMacPro" => "iMac Pro",
        "iPad" => "iPad",
        "iPhone" => "iPhone",
        "iPod" => "iPod touch",
        _ => return None,
    })
}
