//! A toast's XML, its arguments and its tag, and the 5 KB that all of it has to fit in.

use std::{
    fmt::Write as _,
    time::{Duration, UNIX_EPOCH},
};

use crate::{
    escape_xml, get_escaped_xml_prefix, hash_fnv1a, normalize_xml_attribute,
    notification::{ActionKind, NotificationOptions, MESSAGE_ID_SEPARATOR},
    split, Error, Progress, Result, Sound, Urgency,
};

/// Windows rejects toast XML over 5 KB, which the crate counts in UTF-8 bytes.
const MAX_XML_LEN: usize = 5 * 1024;
/// Windows shows at most 5 buttons and 5 inputs.
const MAX_ACTIONS: usize = 5;
/// Tags hold 64 characters since the Creators Update (1703, build 15063), 16 before.
const MAX_TAG_LEN: usize = 64;
/// Starts the tag of an id that can't be its own tag.
const HASHED_TAG_PREFIX: char = '#';
/// The arguments' format version, followed by their base64url payload.
const ARGUMENTS_PREFIX: &str = "v=1&p=";
/// Version 2 adds a message toast's fingerprint: `v=2&f=<16 hex digits>&p=<payload>`.
const FINGERPRINT_PREFIX: &str = "v=2&f=";
const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const ELLIPSIS: &str = "…";
const SILENT_AUDIO: &str = r#"<audio silent="true"/>"#;
/// A timeout at least this long keeps the banner up the long way.
const LONG_DURATION: Duration = Duration::from_secs(25);

/// What a toast's click or button press carries back to the app.
pub(super) struct Arguments {
    pub(super) id: String,
    /// Empty for a click on the toast itself.
    pub(super) action_id: String,
    pub(super) metadata: Vec<(String, String)>,
    /// Only a message toast's launch arguments have one.
    pub(super) fingerprint: Option<u64>,
}

/// Builds the toast's XML, cutting images, then text, then details it can do without until it fits.
/// `logo`, `hero` and `inline_image` are its pictures' URIs, `quiet` silences it, and
/// `urgent_scenario` says whether this Windows takes `scenario="urgent"`. Only a message toast has
/// a `fingerprint`.
pub(super) fn build_toast_xml(
    options: &NotificationOptions,
    fingerprint: Option<u64>,
    logo: Option<String>,
    hero: Option<String>,
    inline_image: Option<String>,
    quiet: bool,
    urgent_scenario: bool,
) -> Result<String> {
    let mut content = Content::new(
        options,
        fingerprint,
        logo,
        hero,
        inline_image,
        quiet,
        urgent_scenario,
    );
    let mut xml = content.to_xml();
    let actions = 0..content.actions.len();
    let cuts = [
        Cut::Hero,
        Cut::InlineImage,
        Cut::Logo,
        Cut::LongBody,
        Cut::HeaderTitle,
        Cut::Header,
        Cut::Body,
        Cut::Subtitle,
        Cut::Attribution,
        Cut::Title,
    ]
    .into_iter()
    .chain(
        actions
            .clone()
            .flat_map(|i| [Cut::ActionTitle(i), Cut::Placeholder(i)]),
    )
    .chain([Cut::Timestamp, Cut::LongDuration])
    .chain(actions.map(Cut::InputBesideButton));
    for cut in cuts {
        let overflow = xml.len().saturating_sub(MAX_XML_LEN);
        if overflow == 0 {
            break;
        }
        content.apply(cut, overflow);
        xml = content.to_xml();
    }
    if xml.len() <= MAX_XML_LEN {
        Ok(xml)
    } else {
        Err(Error::InvalidNotification)
    }
}

/// Packs what an interaction needs into one argument string: base64url never needs escaping, so
/// every copy costs the same whatever the text.
pub(super) fn encode_arguments(
    id: &str,
    action_id: &str,
    metadata: &[(String, String)],
    fingerprint: Option<u64>,
) -> String {
    // Validation keeps NUL out of all of these, so it can separate them.
    let mut fields = Vec::new();
    fields.extend_from_slice(id.as_bytes());
    fields.push(0);
    fields.extend_from_slice(action_id.as_bytes());
    for (key, value) in metadata {
        fields.push(0);
        fields.extend_from_slice(key.as_bytes());
        fields.push(0);
        fields.extend_from_slice(value.as_bytes());
    }
    let mut encoded = String::with_capacity(fields.len().div_ceil(3) * 4);
    for chunk in fields.chunks(3) {
        let bits = chunk.iter().enumerate().fold(0u32, |bits, (i, byte)| {
            bits | (u32::from(*byte) << (16 - 8 * i))
        });
        // Without padding, 1, 2 or 3 bytes take 2, 3 or 4 characters.
        for i in 0..=chunk.len() {
            encoded.push(char::from(
                BASE64URL[((bits >> (18 - 6 * i)) & 63) as usize],
            ));
        }
    }
    match fingerprint {
        None => format!("{ARGUMENTS_PREFIX}{encoded}"),
        Some(fingerprint) => format!(
            "{FINGERPRINT_PREFIX}{}&p={encoded}",
            split::encode_fingerprint(fingerprint)
        ),
    }
}

/// The inverse of [`encode_arguments`]. Anything else, an empty string included, gives `None`.
pub(super) fn decode_arguments(arguments: &str) -> Option<Arguments> {
    let (fingerprint, payload) = match arguments.strip_prefix(ARGUMENTS_PREFIX) {
        Some(payload) => (None, payload),
        None => {
            let (fingerprint, payload) = arguments
                .strip_prefix(FINGERPRINT_PREFIX)?
                .split_once("&p=")?;
            (Some(split::decode_fingerprint(fingerprint)?), payload)
        }
    };
    let mut bytes = Vec::with_capacity(payload.len() / 4 * 3 + 2);
    for chunk in payload.as_bytes().chunks(4) {
        // A lone character can't hold a whole byte.
        if chunk.len() == 1 {
            return None;
        }
        let mut bits = 0u32;
        for (i, &character) in chunk.iter().enumerate() {
            let value = match character {
                b'A'..=b'Z' => character - b'A',
                b'a'..=b'z' => character - b'a' + 26,
                b'0'..=b'9' => character - b'0' + 52,
                b'-' => 62,
                b'_' => 63,
                _ => return None,
            };
            bits |= u32::from(value) << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            bytes.push((bits >> (16 - 8 * i)) as u8);
        }
    }
    let fields = String::from_utf8(bytes).ok()?;
    let mut fields = fields.split('\0');
    let id = fields.next().filter(|id| !id.is_empty())?.to_owned();
    let action_id = fields.next()?.to_owned();
    let rest: Vec<&str> = fields.collect();
    if rest.len() % 2 != 0 {
        return None;
    }
    let metadata = rest
        .chunks_exact(2)
        .map(|pair| (pair[0].to_owned(), pair[1].to_owned()))
        .collect();
    Some(Arguments {
        id,
        action_id,
        metadata,
        fingerprint,
    })
}

/// The toast tag for `id`: the id itself when it fits, else a hash of it, which `is_hashed` spots.
/// A message toast's id is always hashed: Windows doesn't promise a tag keeps its separator.
pub(super) fn get_tag(id: &str) -> String {
    if id.encode_utf16().count() <= MAX_TAG_LEN
        && !id.starts_with(HASHED_TAG_PREFIX)
        && !id.contains(MESSAGE_ID_SEPARATOR)
    {
        id.to_owned()
    } else {
        format_hash(id)
    }
}

pub(super) fn is_hashed(tag: &str) -> bool {
    tag.starts_with(HASHED_TAG_PREFIX)
}

fn format_hash(text: &str) -> String {
    format!("{HASHED_TAG_PREFIX}{:016x}", hash_fnv1a(text.bytes()))
}

/// What a progress toast's bar shows: "indeterminate" or a fraction from 0 to 1.
pub(super) fn format_progress_value(progress: Progress) -> String {
    match progress {
        Progress::Indeterminate => "indeterminate".to_owned(),
        // Validation keeps `total` above zero, and past the end counts as done.
        Progress::Determinate { current, total } => {
            format!("{:.4}", f64::from(current.min(total)) / f64::from(total))
        }
    }
}

/// The id a quick reply's text comes back under: `action_id` as Windows parses it from the XML.
pub(super) fn get_input_id(action_id: &str) -> String {
    normalize_xml_attribute(action_id)
}

/// What a toast shows, kept apart from its XML so the budget can cut it and build it again.
struct Content {
    launch: String,
    scenario: Option<&'static str>,
    long_duration: bool,
    timestamp: Option<String>,
    header: Option<Header>,
    title: Option<String>,
    body: Option<String>,
    subtitle: Option<String>,
    attribution: Option<String>,
    logo: Option<String>,
    hero: Option<String>,
    /// A message's picture, shown after the text.
    inline_image: Option<String>,
    progress: Option<String>,
    actions: Vec<ActionContent>,
    audio: Option<String>,
}

/// The header a message toast stacks under, with the rest of its conversation's.
struct Header {
    id: String,
    title: String,
    arguments: String,
}

struct ActionContent {
    title: String,
    arguments: String,
    activation_type: &'static str,
    /// A quick reply's input, with its action's id as [`get_input_id`] gives it.
    input: Option<Input>,
}

struct Input {
    id: String,
    placeholder: Option<String>,
    /// Puts the reply's send button right next to it.
    is_beside_button: bool,
}

/// What the budget gives up, in order: images, the end of a long body, the header, other text, then
/// details. Text left no longer than an ellipsis goes, where the toast can do without it.
#[derive(Clone, Copy)]
enum Cut {
    Hero,
    InlineImage,
    Logo,
    LongBody,
    HeaderTitle,
    Header,
    Body,
    Subtitle,
    Attribution,
    Title,
    ActionTitle(usize),
    Placeholder(usize),
    Timestamp,
    LongDuration,
    InputBesideButton(usize),
}

impl Content {
    fn new(
        options: &NotificationOptions,
        fingerprint: Option<u64>,
        logo: Option<String>,
        hero: Option<String>,
        inline_image: Option<String>,
        quiet: bool,
        urgent_scenario: bool,
    ) -> Self {
        // A message toast stacks under its conversation's header, keyed like Apple's threads. A tap
        // on the header is one on the conversation's notification, without metadata.
        let header = match (fingerprint, &options.conversation) {
            (Some(_), Some(conversation)) => Some(Header {
                id: format_hash(options.group.as_deref().unwrap_or(&conversation.id)),
                title: conversation.name.clone(),
                arguments: encode_arguments(split::get_parent_id(&options.id), "", &[], None),
            }),
            _ => None,
        };
        // With messages, a group's name is the attribution rather than a third line of text.
        let (subtitle, attribution) = match options.display_subtitle() {
            Some(name) if !options.messages.is_empty() => (None, Some(name.to_owned())),
            subtitle => (subtitle.map(str::to_owned), None),
        };
        let scenario = if urgent_scenario && options.urgency == Some(Urgency::Critical) {
            Some("urgent")
        } else if options.persistent {
            // Windows keeps a reminder up, but only with a button that runs in the background.
            Some("reminder")
        } else {
            None
        };
        let progress = options
            .progress
            .map(|progress| match options.scheduled_time {
                // Bound to the toast's data, so `update_progress` can move the bar in place.
                None => {
                    r#"<progress value="{progressValue}" status="{progressStatus}"/>"#.to_owned()
                }
                // Scheduled toasts can't carry data, so the bar shows the value it had.
                Some(_) => format!(
                    r#"<progress value="{}" status=""/>"#,
                    format_progress_value(progress)
                ),
            });
        let audio = match &options.sound {
            Some(Sound::Silent) => Some(SILENT_AUDIO.to_owned()),
            _ if quiet => Some(SILENT_AUDIO.to_owned()),
            Some(Sound::Named(name))
                if name.starts_with("ms-winsoundevent:") || name.starts_with("ms-appx:") =>
            {
                Some(format!(r#"<audio src="{}"/>"#, escape_xml(name)))
            }
            // Windows plays its default sound for anything else.
            _ => None,
        };
        let actions = options
            .actions
            .iter()
            .take(MAX_ACTIONS)
            .map(|action| ActionContent {
                title: action.title.clone(),
                arguments: encode_arguments(&options.id, &action.id, &options.metadata, None),
                activation_type: if action.foreground {
                    "foreground"
                } else {
                    "background"
                },
                input: (action.kind == ActionKind::Reply).then(|| Input {
                    id: get_input_id(&action.id),
                    placeholder: action.placeholder.clone(),
                    is_beside_button: true,
                }),
            })
            .collect();
        // ISO 8601 UTC, as `displayTimestamp` wants it, and none before 1970 or after 9999.
        let timestamp = options.display_timestamp().and_then(|time| {
            let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
            // The date, by Howard Hinnant's `civil_from_days`.
            let days = seconds / 86_400 + 719_468;
            let era = days / 146_097;
            let day_of_era = days % 146_097;
            let year_of_era =
                (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
            let day_of_year =
                day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
            let shifted_month = (5 * day_of_year + 2) / 153;
            let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
            let month = if shifted_month < 10 {
                shifted_month + 3
            } else {
                shifted_month - 9
            };
            let year = era * 400 + year_of_era + u64::from(month <= 2);
            if year > 9999 {
                return None;
            }
            let second_of_day = seconds % 86_400;
            Some(format!(
                "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
                second_of_day / 3600,
                second_of_day % 3600 / 60,
                second_of_day % 60,
            ))
        });

        Self {
            launch: encode_arguments(&options.id, "", &options.metadata, fingerprint),
            scenario,
            long_duration: !options.persistent
                && options
                    .timeout
                    .is_some_and(|timeout| timeout >= LONG_DURATION),
            timestamp,
            header,
            title: options.display_title().map(str::to_owned),
            body: options.display_body().map(str::to_owned),
            subtitle,
            attribution,
            logo,
            hero,
            inline_image,
            progress,
            actions,
            audio,
        }
    }

    fn apply(&mut self, cut: Cut, overflow: usize) {
        match cut {
            Cut::Hero => self.hero = None,
            Cut::InlineImage => self.inline_image = None,
            Cut::Logo => self.logo = None,
            Cut::LongBody => {
                if let Some(body) = &mut self.body {
                    let mut shortened = body.clone();
                    shorten(&mut shortened, overflow);
                    // Only if some of it stays, so a short message gives up its header first.
                    if shortened != ELLIPSIS {
                        *body = shortened;
                    }
                }
            }
            Cut::HeaderTitle => {
                if let Some(header) = &mut self.header {
                    shorten(&mut header.title, overflow);
                    if escape_xml(&header.title).len() <= ELLIPSIS.len() {
                        self.header = None;
                    }
                }
            }
            Cut::Header => self.header = None,
            Cut::Body => {
                if let Some(body) = &mut self.body {
                    shorten(body, overflow);
                }
            }
            Cut::Subtitle => shorten_or_drop(&mut self.subtitle, overflow),
            Cut::Attribution => shorten_or_drop(&mut self.attribution, overflow),
            Cut::Title => {
                if let Some(title) = &mut self.title {
                    shorten(title, overflow);
                }
            }
            Cut::ActionTitle(i) => {
                if let Some(action) = self.actions.get_mut(i) {
                    shorten(&mut action.title, overflow);
                }
            }
            Cut::Placeholder(i) => {
                if let Some(input) = self.get_input_mut(i) {
                    shorten_or_drop(&mut input.placeholder, overflow);
                }
            }
            Cut::Timestamp => self.timestamp = None,
            Cut::LongDuration => self.long_duration = false,
            Cut::InputBesideButton(i) => {
                if let Some(input) = self.get_input_mut(i) {
                    input.is_beside_button = false;
                }
            }
        }
    }

    fn get_input_mut(&mut self, action: usize) -> Option<&mut Input> {
        self.actions
            .get_mut(action)
            .and_then(|action| action.input.as_mut())
    }

    fn to_xml(&self) -> String {
        let mut xml = String::with_capacity(MAX_XML_LEN);
        let _ = write!(xml, r#"<toast launch="{}""#, escape_xml(&self.launch));
        if let Some(scenario) = self.scenario {
            let _ = write!(xml, r#" scenario="{scenario}""#);
        }
        if self.long_duration {
            xml.push_str(r#" duration="long""#);
        }
        if let Some(timestamp) = &self.timestamp {
            let _ = write!(xml, r#" displayTimestamp="{timestamp}""#);
        }
        xml.push('>');
        if let Some(header) = &self.header {
            let _ = write!(
                xml,
                r#"<header id="{}" title="{}" arguments="{}"/>"#,
                header.id,
                escape_xml(&header.title),
                escape_xml(&header.arguments)
            );
        }
        xml.push_str(r#"<visual><binding template="ToastGeneric">"#);
        for text in [&self.title, &self.body, &self.subtitle]
            .into_iter()
            .flatten()
        {
            let _ = write!(xml, "<text>{}</text>", escape_xml(text));
        }
        if let Some(attribution) = &self.attribution {
            let _ = write!(
                xml,
                r#"<text placement="attribution">{}</text>"#,
                escape_xml(attribution)
            );
        }
        if let Some(logo) = &self.logo {
            let _ = write!(
                xml,
                r#"<image placement="appLogoOverride" hint-crop="circle" src="{}"/>"#,
                escape_xml(logo)
            );
        }
        if let Some(hero) = &self.hero {
            let _ = write!(
                xml,
                r#"<image placement="hero" src="{}"/>"#,
                escape_xml(hero)
            );
        }
        // Without a placement, Windows shows it after the text, filling the toast's width.
        if let Some(inline_image) = &self.inline_image {
            let _ = write!(xml, r#"<image src="{}"/>"#, escape_xml(inline_image));
        }
        if let Some(progress) = &self.progress {
            xml.push_str(progress);
        }
        xml.push_str("</binding></visual>");

        if !self.actions.is_empty() {
            xml.push_str("<actions>");
            // Windows wants every input before the first button.
            for input in self
                .actions
                .iter()
                .filter_map(|action| action.input.as_ref())
            {
                let _ = write!(xml, r#"<input id="{}" type="text""#, escape_xml(&input.id));
                if let Some(placeholder) = &input.placeholder {
                    let _ = write!(xml, r#" placeHolderContent="{}""#, escape_xml(placeholder));
                }
                xml.push_str("/>");
            }
            for action in &self.actions {
                let _ = write!(
                    xml,
                    r#"<action content="{}" arguments="{}" activationType="{}""#,
                    escape_xml(&action.title),
                    escape_xml(&action.arguments),
                    action.activation_type,
                );
                if let Some(input) = action.input.as_ref().filter(|input| input.is_beside_button) {
                    let _ = write!(xml, r#" hint-inputId="{}""#, escape_xml(&input.id));
                }
                xml.push_str("/>");
            }
            xml.push_str("</actions>");
        }
        if let Some(audio) = &self.audio {
            xml.push_str(audio);
        }
        xml.push_str("</toast>");
        xml
    }
}

/// Like [`shorten`], dropping text the toast can do without once it's no longer than the ellipsis.
fn shorten_or_drop(text: &mut Option<String>, overflow: usize) {
    if let Some(shortened) = text {
        shorten(shortened, overflow);
        if escape_xml(shortened).len() <= ELLIPSIS.len() {
            *text = None;
        }
    }
}

/// Cuts `text` by at least `overflow` bytes of escaped XML, marking the cut with an ellipsis.
fn shorten(text: &mut String, overflow: usize) {
    let escaped_len = escape_xml(text).len();
    // Escaped, even a short text can outweigh the ellipsis.
    if escaped_len <= ELLIPSIS.len() {
        return;
    }
    let end =
        get_escaped_xml_prefix(text, escaped_len.saturating_sub(overflow + ELLIPSIS.len())).len();
    text.truncate(end);
    let trimmed = text.trim_end().len();
    text.truncate(trimmed);
    text.push_str(ELLIPSIS);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, InteractionKind, Notification};

    /// The value of the attribute that starts after `prefix` in `xml`, with its entities undone.
    fn read_attribute(xml: &str, prefix: &str) -> String {
        let start = xml.find(prefix).unwrap() + prefix.len();
        let end = start + xml[start..].find('"').unwrap();
        // `&amp;` goes last, so `&amp;lt;` becomes `&lt;`, not `<`.
        xml[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }

    #[test]
    fn escaped_text_is_cut_to_fill_the_budget() {
        // U+FFFE escapes to a single byte, so it takes more of them to overflow.
        for (ch, count) in [('<', 2000), ('&', 2000), ('"', 2000), ('\u{FFFE}', 6000)] {
            let escaped = escape_xml(&ch.to_string());
            let options = Notification::new()
                .set_id("id")
                .set_title("T")
                .set_body(ch.to_string().repeat(count))
                .options;
            let xml = build_toast_xml(&options, None, None, None, None, false, false).unwrap();
            assert!(xml.len() <= MAX_XML_LEN);
            // Not even one more of them would have fit.
            assert!(MAX_XML_LEN - xml.len() < escaped.len());
            assert!(xml.contains(&format!("<text>{escaped}")));
        }
    }

    #[test]
    fn message_picture_shows_after_the_text() {
        let options = Notification::new()
            .set_id("id")
            .set_title("T")
            .set_body("B")
            .options;
        let image = "file:///C:/pictures/photo.png";
        let inline_image = Some(image.to_owned());
        let xml = build_toast_xml(&options, None, None, None, inline_image, false, false).unwrap();
        let image_at = xml.find(&format!(r#"<image src="{image}"/>"#)).unwrap();
        assert!(xml.rfind("</text>").unwrap() < image_at);
    }

    #[test]
    fn message_picture_goes_before_the_avatar_to_fit() {
        let logo = Some("file:///C:/avatars/pat.png".to_owned());
        let build = |body: &str, inline_image: Option<String>| {
            let options = Notification::new()
                .set_id("id")
                .set_title("T")
                .set_body(body)
                .options;
            build_toast_xml(
                &options,
                None,
                logo.clone(),
                None,
                inline_image,
                false,
                false,
            )
            .unwrap()
        };
        // A body that leaves less room than the picture takes.
        let body = "a".repeat(MAX_XML_LEN - 10 - build("", None).len());
        let fits = build(&body, None);
        assert_eq!(fits.len(), MAX_XML_LEN - 10);
        let image = Some("file:///C:/pictures/photo.png".to_owned());
        assert_eq!(build(&body, image), fits);
    }

    #[test]
    fn escaped_subtitle_is_cut_rather_than_dropped() {
        let options = Notification::new()
            .set_id("id")
            .set_title("T")
            .set_subtitle("&".repeat(2000))
            .options;
        let xml = build_toast_xml(&options, None, None, None, None, false, false).unwrap();
        // The launch arguments have an `&amp;` of their own.
        assert!(xml.contains("<text>&amp;"));
    }

    #[test]
    fn reply_text_comes_back_under_any_action_id() {
        let ids = [
            "reply",
            "x\u{1}y",
            "a\tb",
            "a\r\nb",
            "a\r\r\nb",
            "x\u{FFFE}y",
            "a&b<c>\"d'e",
            "ünï 😀",
        ];
        for id in ids {
            let options = Notification::new()
                .set_id("n")
                .set_title("t")
                .add_action(Action::reply(id, "Reply"))
                .options;
            let xml = build_toast_xml(&options, None, None, None, None, false, false).unwrap();
            let input_id = read_attribute(&xml, r#"<input id=""#);
            // Windows would read these as spaces, if its parser took them at all.
            assert!(!input_id.contains(|c: char| c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}'));
            let arguments = read_attribute(&xml, r#" arguments=""#);
            let interaction = super::super::activator::parse_interaction(&arguments, |key| {
                (key == input_id).then(|| "hi".to_owned())
            });
            assert_eq!(
                interaction.kind,
                InteractionKind::Reply {
                    action_id: id.to_owned(),
                    text: "hi".to_owned(),
                }
            );
        }
    }
}
