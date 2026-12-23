//! Puts dictated words into a text field.
//!
//! A recognizer hands you transcripts, but a text field wants "replace these
//! bytes with this text". [`Dictation`] does the bookkeeping in between: it
//! remembers where the words go, revises the current utterance in place as
//! partial transcripts arrive, keeps a space between speech and whatever the
//! user typed, capitalizes the start of each sentence, and copes with the user
//! editing the field mid-sentence without losing or repeating a word. It knows
//! nothing about any UI toolkit; you apply the [`Replacement`]s it returns to
//! your own text field.

use std::ops::Range;

/// One edit to make to the field: replace `range` (byte offsets) with `text`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replacement {
    pub range: Range<usize>,
    pub text: String,
    /// Whether this revises what an earlier replacement wrote, rather than
    /// starting to write somewhere new. Handy for grouping undo: a whole run of
    /// revisions of one phrase reads best as a single undo step.
    pub continues: bool,
}

/// Where dictated words go in a text field, and what is there now.
///
/// The cycle is: feed each transcript to [`transcript`](Self::transcript),
/// apply the replacement it returns, then call [`applied`](Self::applied).
/// When the user is about to change the field themselves (a keystroke, a click
/// that moves the caret), call [`interrupt`](Self::interrupt) first so nothing
/// is written underneath their edit, and once it has landed call
/// [`settle`](Self::settle) with the field's new text and selection. Dictation
/// then carries on from wherever the caret is, adding only the words that
/// aren't on screen yet. Calling `settle` after every event is fine; it also
/// notices changes you didn't see coming.
#[derive(Clone, Debug)]
pub struct Dictation {
    /// The field's text when we last anchored, and the range of it we write over.
    draft: String,
    start: usize,
    end: usize,
    /// Utterances the recognizer has finished, and the one it is still revising.
    committed: String,
    current: Utterance,
    /// What has actually been written over `start..end`; `None` until the first
    /// replacement lands.
    shown: Option<String>,
    /// A replacement handed out but not yet confirmed by `applied`.
    offered: Option<String>,
    /// Set while the user is editing.
    interrupted: bool,
}

/// An utterance that the recognizer is still revising.
#[derive(Clone, Debug, Default)]
struct Utterance {
    text: String,
    /// Its text when we last wrote to the field.
    shown: String,
    /// Its text that was on screen when the user last edited the field. That part is
    /// theirs now, so we only write the words that come after it.
    kept: String,
}

impl Dictation {
    /// Speech replaces `selection` (byte offsets into `text`) and carries on from there.
    pub fn new(text: &str, selection: Range<usize>) -> Self {
        let Range { start, end } = ordered(selection);
        let start = floor_char_boundary(text, start);
        let end = floor_char_boundary(text, end);
        Self {
            draft: text.to_owned(),
            start,
            end,
            committed: String::new(),
            current: Utterance::default(),
            shown: None,
            offered: None,
            interrupted: false,
        }
    }

    /// A transcript from the recognizer. A partial revises the current utterance,
    /// a final commits it. Returns the edit that brings the field up to date, if
    /// there is one; apply it and call [`applied`](Self::applied).
    pub fn transcript(&mut self, text: &str, is_final: bool) -> Option<Replacement> {
        // Never lose words the recognizer already gave us: an empty transcript changes nothing,
        // one that starts over commits what it replaces, and one that stops short keeps the rest.
        let text = text.trim();
        if !text.is_empty() {
            if starts_over(&self.current.text, text) {
                self.commit();
            }
            let previous = std::mem::replace(&mut self.current.text, text.to_owned());
            let (left_out, changes) = words_after(text, &previous);
            if changes == 0 {
                append_words(&mut self.current.text, left_out.trim_start_matches(is_mark).trim());
            }
        }
        if is_final {
            self.commit();
        }
        if self.interrupted { None } else { self.offer() }
    }

    /// Adds the current utterance to the finished ones.
    fn commit(&mut self) {
        let words = self.current_words().to_owned();
        append_words(&mut self.committed, &words);
        self.current = Utterance::default();
    }

    /// The current utterance's words that are ours to write.
    fn current_words(&self) -> &str {
        new_words(&self.draft[..self.start], &self.current.kept, &self.current.text)
    }

    /// The replacement handed out last has been applied to the field.
    pub fn applied(&mut self) {
        if let Some(offered) = self.offered.take() {
            self.shown = Some(offered);
            self.current.shown.clone_from(&self.current.text);
        }
    }

    /// The user is changing the field or moving the caret. Nothing more is
    /// written until [`settle`](Self::settle) sees their change has landed.
    pub fn interrupt(&mut self) {
        self.interrupted = true;
        self.offered = None;
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    /// The field's text and selection now that the current event has been
    /// handled. If the user changed anything (unlike End with the caret already
    /// at the end, or a click on the caret), dictation re-anchors at the caret,
    /// even in the middle of an utterance. Returns whatever was said since that
    /// isn't on screen yet, if anything.
    pub fn settle(&mut self, text: &str, selection: Range<usize>) -> Option<Replacement> {
        let selection = ordered(selection);
        if !self.matches(text, &selection) {
            let mut anchored = Self::new(text, selection);
            let before = &anchored.draft[..anchored.start];
            anchored.committed = new_words(before, self.shown.as_deref().unwrap_or(""), &self.committed).to_owned();
            anchored.current = Utterance {
                kept: self.current.shown.clone(),
                ..std::mem::take(&mut self.current)
            };
            *self = anchored;
        }
        self.interrupted = false;
        self.offer()
    }

    fn offer(&mut self) -> Option<Replacement> {
        let insertion = self.insertion();
        let same = match &self.shown {
            Some(shown) => *shown == insertion,
            None => insertion.is_empty(),
        };
        if same {
            return None;
        }
        let range = match &self.shown {
            Some(shown) => self.start..self.start + shown.len(),
            None => self.start..self.end,
        };
        self.offered = Some(insertion.clone());
        Some(Replacement { range, text: insertion, continues: self.shown.is_some() })
    }

    /// Whether the field holds exactly what we last left in it.
    fn matches(&self, text: &str, selection: &Range<usize>) -> bool {
        let Some(shown) = &self.shown else {
            return text == self.draft && *selection == (self.start..self.end);
        };
        let caret = self.start + shown.len();
        // `get`, not indexing: after an edit, our offsets may fall inside one of the field's characters.
        *selection == (caret..caret)
            && text.len() == self.draft.len() - (self.end - self.start) + shown.len()
            && text.get(..self.start) == Some(&self.draft[..self.start])
            && text.get(self.start..caret) == Some(shown.as_str())
            && text.get(caret..) == Some(&self.draft[self.end..])
    }

    /// Everything said since the anchor, spaced off the draft around it.
    fn insertion(&self) -> String {
        let (before, after) = (&self.draft[..self.start], &self.draft[self.end..]);
        let mut spoken = self.committed.clone();
        append_words(&mut spoken, self.current_words());
        if spoken.is_empty() {
            return spoken;
        }
        spoken = capitalize_sentences(&spoken);
        let is_new_sentence = starts_sentence(before);
        if is_new_sentence {
            spoken = capitalize(&spoken);
        }
        // Recognizers may end the last words like a sentence, even if it goes on after them.
        let next = after.trim_start_matches(' ').chars().next().filter(|next| *next != '\n');
        if next.is_some_and(|next| !is_new_sentence || next.is_lowercase() || is_mark(next)) && spoken.contains(is_letter) {
            spoken.truncate(spoken.trim_end_matches(SENTENCE_MARKS).len());
        }
        if needs_space(before, &spoken) {
            spoken.insert(0, ' ');
        }
        if needs_space(&spoken, after) {
            spoken.push(' ');
        }
        spoken
    }
}

fn ordered(range: Range<usize>) -> Range<usize> {
    range.start.min(range.end)..range.start.max(range.end)
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Whether `new` starts over rather than revising `old`, like a recognizer that restarted after
/// a pause: it drops most words of a long `old`, rather than reformatting a few ("300 and" to "340"),
/// or stopping short.
fn starts_over(old: &str, new: &str) -> bool {
    let (old, new) = (loose_words(old), loose_words(new));
    if old.len() < 6 || new.len() * 2 >= old.len() || old.starts_with(&new) {
        return false;
    }
    let kept = old.iter().filter(|word| new.contains(word)).count();
    kept * 4 < old.len()
}

/// Words compared loosely, because a recognizer routinely re-cases or re-punctuates.
fn loose_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|word| !word.is_empty())
        .collect()
}

/// The words of `spoken` that come after the ones in `seen`, for writing them after `before`.
fn new_words<'a>(before: &str, seen: &str, spoken: &'a str) -> &'a str {
    if seen.is_empty() {
        return spoken;
    }
    let (words, _) = words_after(seen, spoken);
    // Punctuation in front of them follows the last word in `seen`, so it only fits here if that
    // word does come before it, and if the user hasn't seen (and maybe deleted) it already.
    let is_after_seen = before.ends_with(is_letter)
        && letters(before).rev().zip(letters(seen).rev()).take(3).all(|((_, a), (_, b))| a == b);
    if is_after_seen && !words.starts_with(|mark| seen.ends_with(mark)) {
        words.trim()
    } else {
        words.trim_start_matches(is_mark).trim()
    }
}

/// Splits off the part of `spoken` after the words in `seen`, an earlier transcript of its start.
///
/// Recognizers revise what they already sent, like "I scream" to "Ice cream", so this splits
/// `spoken` after the word where its start is the most like `seen`. Also returns how many
/// letters differ between those two (their Levenshtein distance).
fn words_after<'a>(seen: &str, spoken: &'a str) -> (&'a str, usize) {
    let seen_letters: Vec<char> = letters(seen).map(|(_, letter)| letter).collect();
    let same = seen_letters.iter().zip(letters(spoken)).take_while(|(a, (_, b))| *a == b).count();
    let revised = &seen_letters[same..];
    // How many letters differ between `spoken` up to some letter and each start of `revised`.
    let mut differences: Vec<usize> = (0..=revised.len()).collect();
    // The best split so far, starting with the one where all of `spoken` is new.
    let (mut fewest, mut nearest, mut split) = (seen_letters.len(), seen_letters.len(), 0);
    for (count, (end, letter)) in (1..).zip(letters(spoken)) {
        let different = if count <= same {
            seen_letters.len() - count
        } else {
            let mut diagonal = std::mem::replace(&mut differences[0], count - same);
            for (i, other) in revised.iter().enumerate() {
                let replaced = diagonal + usize::from(letter != *other);
                diagonal = differences[i + 1];
                differences[i + 1] = replaced.min(diagonal + 1).min(differences[i] + 1);
            }
            differences[revised.len()]
        };
        let distance = count.abs_diff(seen_letters.len());
        if (different, distance) <= (fewest, nearest) && is_word_end(letter, &spoken[end..]) {
            (fewest, nearest, split) = (different, distance, end);
        }
        // From here on, every letter adds a difference.
        if count > seen_letters.len() + fewest {
            break;
        }
    }
    // If most of what was revised is different, like "three" and "3", go by the number of words.
    if !revised.is_empty() && fewest * 4 > revised.len() * 3 {
        let seen_words = word_ends(seen).count();
        split = word_ends(spoken).nth(seen_words - 1).unwrap_or(spoken.len());
    }
    (&spoken[split..], fewest)
}

/// The letters of `text` and where each one ends, for comparing words without the case,
/// punctuation, and spaces that recognizers often revise.
fn letters(text: &str) -> impl DoubleEndedIterator<Item = (usize, char)> + '_ {
    text.char_indices()
        .filter(|(_, c)| is_letter(*c))
        .map(|(start, c)| (start + c.len_utf8(), c.to_lowercase().next().unwrap_or(c)))
}

/// Whether `c` is part of a word, e.g., a letter, digit, accent, or emoji.
fn is_letter(c: char) -> bool {
    !c.is_whitespace() && !c.is_ascii_punctuation() && !is_mark(c)
        && !matches!(c, '¡' | '¿' | '«' | '»' | '\u{2010}'..='\u{205e}' | '\u{3001}'..='\u{303f}')
}

/// Where each word of `text` ends, not counting its punctuation.
fn word_ends(text: &str) -> impl Iterator<Item = usize> + '_ {
    letters(text).filter(|(end, letter)| is_word_end(*letter, &text[*end..])).map(|(end, _)| end)
}

/// Whether a word ends between `letter` and the text after it.
fn is_word_end(letter: char, after: &str) -> bool {
    match after.chars().take_while(|c| !c.is_whitespace()).find(|c| is_letter(*c)) {
        Some(next) => is_unspaced(letter) || is_unspaced(next),
        None => true,
    }
}

/// Whether `c` is from a script that doesn't put spaces between words:
/// Thai, Lao, Burmese, Khmer, Chinese, or Japanese.
fn is_unspaced(c: char) -> bool {
    matches!(c, '\u{e00}'..='\u{eff}' | '\u{1000}'..='\u{109f}' | '\u{1780}'..='\u{17ff}'
        | '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}')
}

/// Punctuation that ends a sentence.
const SENTENCE_MARKS: [char; 11] = ['.', '!', '?', '…', '։', '؟', '۔', '।', '。', '！', '？'];

/// Whether `c` is punctuation that goes right after a word.
fn is_mark(c: char) -> bool {
    SENTENCE_MARKS.contains(&c) || matches!(c, ',' | ':' | ';' | '،' | '؛' | '、' | '，' | '：' | '；')
}

/// Adds words to the ones before them, as a new sentence if those ended one.
fn append_words(destination: &mut String, text: &str) {
    let is_new_sentence = !destination.is_empty() && starts_sentence(destination);
    let text = if is_new_sentence { capitalize(text) } else { text.to_owned() };
    if needs_space(destination, &text) {
        destination.push(' ');
    }
    destination.push_str(&text);
}

/// Whether dictated text needs a space to keep it off whatever precedes it.
///
/// Speech joins onto a draft the user may have typed, so the default is to
/// separate them. The exceptions are all cases where jamming them together is
/// what was meant: an opening bracket the user just typed, punctuation that the
/// recognizer itself supplies, and scripts that don't space their words.
/// An apostrophe is only a joiner on the right, for endings like `'s`; a draft
/// that happens to end in one still gets its space.
fn needs_space(left: &str, right: &str) -> bool {
    let (Some(left), Some(right)) = (left.chars().last(), right.chars().next()) else { return false };
    !left.is_whitespace() && !right.is_whitespace()
        && !matches!(left, '(' | '[' | '{')
        && !is_mark(right) && !matches!(right, ')' | ']' | '}' | '\'' | '\u{2019}')
        && !is_unspaced(left) && !is_unspaced(right)
}

/// Whether words that go after `text` start a sentence, rather than continue one.
fn starts_sentence(text: &str) -> bool {
    match text.rfind(char::is_alphanumeric) {
        Some(last) => ends_sentence(&text[last..]),
        None => true,
    }
}

/// Whether `ending`, a text's last letter and whatever follows it, ends a sentence.
fn ends_sentence(ending: &str) -> bool {
    let is_greek = ending.starts_with(|c| matches!(c, '\u{370}'..='\u{3ff}' | '\u{1f00}'..='\u{1fff}'));
    ending.contains(SENTENCE_MARKS)
        || ending.contains('\n')
        || is_greek && ending.contains(';') // Greek's question mark.
}

/// Capitalizes sentences in the middle of `text`, which recognizers sometimes forget to do.
fn capitalize_sentences(text: &str) -> String {
    let mut capitalized = String::with_capacity(text.len());
    let mut is_new_sentence = false;
    for word in text.split_inclusive(char::is_whitespace) {
        capitalized.push_str(&if is_new_sentence { capitalize(word) } else { word.to_owned() });
        // A period after a few letters can also belong to an abbreviation or a date, like "p.m." or "24."
        let word = word.trim_end();
        let is_short = word.chars().filter(|c| c.is_alphabetic()).count() < 4;
        is_new_sentence = word.ends_with(SENTENCE_MARKS) && !(is_short && word.ends_with('.'));
    }
    capitalized
}

/// Capitalizes the first word of `text`, unless it has capitals of its own, like "iPhone".
fn capitalize(text: &str) -> String {
    replace_first_letter(text, |_, first, rest| {
        let mut upper = first.to_uppercase();
        // Georgian has capital letters, but doesn't start sentences with them.
        let is_georgian = matches!(first, '\u{10d0}'..='\u{10ff}');
        if upper.len() != 1 || rest.contains(char::is_uppercase) || is_georgian {
            return None;
        }
        upper.next()
    })
}

/// Undoes the capital letter that recognizers start every utterance with, because an utterance
/// often continues a sentence. Words that are always capitalized, like "NASA" or "Monday", stay that way.
///
/// `is_word` returns whether a lowercase word is spelled right, like "and", but not "monday".
#[allow(dead_code)] // Not every platform has a recognizer.
pub(crate) fn uncapitalize(text: &str, is_word: impl FnOnce(&str) -> bool) -> String {
    replace_first_letter(text, |before, first, rest| {
        let mut lower = first.to_lowercase();
        // The Turkish "İ" is the one letter with a longer lowercase form. Keep it,
        // because capitalizing "i" again would turn it into "I".
        if !first.is_uppercase() || lower.len() != 1 || rest.contains(char::is_uppercase) || ends_sentence(before) {
            return None;
        }
        let lower = lower.next()?;
        let word = format!("{lower}{rest}");
        is_word(word.trim_end_matches(|c: char| !c.is_alphanumeric())).then_some(lower)
    })
}

/// Does the same after each pause in the middle of an utterance, which `text` has a zero character for.
#[allow(dead_code)] // Only Android's recognizer needs it.
pub(crate) fn uncapitalize_after_pauses(text: &str, mut is_word: impl FnMut(&str) -> bool) -> String {
    // A recognizer that doesn't capitalize the first word only capitalizes names.
    let first_word = text.split_whitespace().next().unwrap_or_default();
    if first_word.contains(char::is_lowercase) && !first_word.contains(char::is_uppercase) {
        return text.replace('\0', "");
    }
    let mut result = String::with_capacity(text.len());
    for words in text.split('\0') {
        if result.is_empty() || !starts_sentence(&result) {
            result.push_str(&uncapitalize(words, &mut is_word));
        } else {
            result.push_str(words);
        }
    }
    result
}

/// Replaces the first letter of `text` with what `replace` returns, if anything. It's called with
/// what comes before that letter, the letter, and the rest of its word.
fn replace_first_letter(text: &str, replace: impl FnOnce(&str, char, &str) -> Option<char>) -> String {
    let Some((start, first)) = text.char_indices().find(|(_, c)| c.is_alphanumeric()) else { return text.to_owned() };
    let (before, rest) = (&text[..start], &text[start + first.len_utf8()..]);
    // Dutch and Afrikaans capitalize the next word instead, like "'s Morgens".
    if before.ends_with(['\'', '\u{2019}']) {
        return text.to_owned();
    }
    let rest_of_word = rest.split(char::is_whitespace).next().unwrap_or_default();
    match replace(before, first, rest_of_word) {
        Some(letter) => format!("{before}{letter}{rest}"),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in text field: applies each replacement and reports back.
    struct Field {
        text: String,
        caret: usize,
    }

    impl Field {
        fn new(text: &str, caret: usize) -> Self {
            Self { text: text.into(), caret }
        }

        fn apply(&mut self, dictation: &mut Dictation, replacement: Option<Replacement>) {
            if let Some(replacement) = replacement {
                self.text.replace_range(replacement.range.clone(), &replacement.text);
                self.caret = replacement.range.start + replacement.text.len();
                dictation.applied();
            }
        }

        fn say(&mut self, dictation: &mut Dictation, text: &str, is_final: bool) {
            let replacement = dictation.transcript(text, is_final);
            self.apply(dictation, replacement);
        }

        /// The user types at the caret, as a toolkit event would deliver it.
        fn type_text(&mut self, dictation: &mut Dictation, text: &str) {
            dictation.interrupt();
            self.text.insert_str(self.caret, text);
            self.caret += text.len();
            self.settle(dictation);
        }

        fn settle(&mut self, dictation: &mut Dictation) {
            let replacement = dictation.settle(&self.text, self.caret..self.caret);
            self.apply(dictation, replacement);
        }
    }

    #[test]
    fn partials_replace_the_utterance_and_finals_append() {
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "I scream", false);
        assert_eq!(field.text, "I scream");
        field.say(&mut dictation, "Ice cream.", true);
        assert_eq!(field.text, "Ice cream.");
        field.say(&mut dictation, "Please", false);
        assert_eq!(field.text, "Ice cream. Please");
        field.say(&mut dictation, "Please!", true);
        assert_eq!(field.text, "Ice cream. Please!");
        assert_eq!(field.caret, field.text.len());
    }

    #[test]
    fn the_first_replacement_starts_a_run_and_later_ones_continue_it() {
        let mut dictation = Dictation::new("Hi old friend", 3..6);
        let first = dictation.transcript("new", false).unwrap();
        assert_eq!(first, Replacement { range: 3..6, text: "new".into(), continues: false });
        dictation.applied();
        let second = dictation.transcript("dear", false).unwrap();
        assert_eq!(second, Replacement { range: 3..6, text: "dear".into(), continues: true });
        // A revision that changes nothing is not an edit, nor is the final that
        // merely confirms it.
        dictation.applied();
        assert_eq!(dictation.transcript("dear", false), None);
        assert_eq!(dictation.transcript("dear", true), None);
    }

    #[test]
    fn a_replacement_that_never_landed_is_simply_offered_again() {
        let mut dictation = Dictation::new("", 0..0);
        assert_eq!(dictation.transcript("one", false).unwrap().range, 0..0);
        // Not applied, so the field still holds nothing; the next one starts over.
        let again = dictation.transcript("one two", false).unwrap();
        assert_eq!(again, Replacement { range: 0..0, text: "One two".into(), continues: false });
        dictation.applied();
        assert_eq!(dictation.transcript("one two three", true).unwrap().range, 0..7);
    }

    #[test]
    fn speech_is_spaced_off_the_draft_but_not_off_punctuation_or_brackets() {
        let after = |draft: &str, spoken: &str| {
            let mut dictation = Dictation::new(draft, draft.len()..draft.len());
            let mut field = Field::new(draft, draft.len());
            field.say(&mut dictation, spoken, true);
            field.text
        };
        assert_eq!(after("hello", "world"), "hello world");
        assert_eq!(after("hello,", "world"), "hello, world");
        assert_eq!(after("hello'", "world"), "hello' world");
        assert_eq!(after("hello ", "world"), "hello world");
        assert_eq!(after("hello\n", "world"), "hello\nWorld");
        assert_eq!(after("hello(", "world"), "hello(world");
        assert_eq!(after("你好", "世界"), "你好世界");
        assert_eq!(after("", "say enter"), "Say enter");

        // Recognizer punctuation joins onto the words before it.
        let mut dictation = Dictation::new("(", 1..1);
        let mut field = Field::new("(", 1);
        field.say(&mut dictation, "say enter", true);
        field.say(&mut dictation, ", then stop)", true);
        assert_eq!(field.text, "(Say enter, then stop)");

        // And a caret parked mid-draft gets a space on both sides.
        let mut dictation = Dictation::new("abcdef", 3..3);
        let mut field = Field::new("abcdef", 3);
        field.say(&mut dictation, "MID", true);
        assert_eq!(field.text, "abc MID def");

        // Silence replaces nothing and adds no whitespace.
        let mut dictation = Dictation::new("keep this", 0..9);
        assert_eq!(dictation.transcript(" ", false), None);
        assert_eq!(dictation.transcript("", true), None);
    }

    #[test]
    fn selection_offsets_are_ordered_and_kept_on_char_boundaries() {
        let draft = "Hi 🦀, old text today";
        let start = draft.find("old").unwrap();
        let end = draft.find(" today").unwrap();
        let mut dictation = Dictation::new(draft, end..start);
        assert_eq!(dictation.transcript("new text", false).unwrap().range, start..end);
        // Inside the crab: floored to its start. Past the end: clamped.
        let inside = draft.find('🦀').unwrap() + 1;
        assert_eq!(Dictation::new(draft, inside..inside).start, inside - 1);
        assert_eq!(Dictation::new(draft, 999..999).start, draft.len());
    }

    #[test]
    fn typing_mid_utterance_keeps_the_words_spoken_afterwards() {
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "hello world", false);
        field.type_text(&mut dictation, "X");
        assert_eq!(field.text, "Hello worldX");
        field.say(&mut dictation, "hello world and", false);
        assert_eq!(field.text, "Hello worldX and");
        // A revision of the words before the edit isn't written over it.
        field.say(&mut dictation, "Yellow world, and more", false);
        assert_eq!(field.text, "Hello worldX and more");
        field.say(&mut dictation, "Yellow world, and more.", true);
        assert_eq!(field.text, "Hello worldX and more.");
    }

    #[test]
    fn typing_between_utterances_re_anchors_at_once() {
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "first", true);
        field.type_text(&mut dictation, "X");
        assert!(!dictation.is_interrupted());
        field.say(&mut dictation, "second", true);
        assert_eq!(field.text, "FirstX second");

        // Typing before anything was recognized at all.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.type_text(&mut dictation, "typed first");
        field.say(&mut dictation, "spoken after", true);
        assert_eq!(field.text, "typed first spoken after");
    }

    #[test]
    fn a_revision_after_an_edit_never_undoes_it_or_repeats_itself() {
        // Backspace, then the same utterance again: nothing to add.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "typo here", false);
        dictation.interrupt();
        field.text.pop();
        field.caret -= 1;
        field.settle(&mut dictation);
        field.say(&mut dictation, "typo here", false);
        field.say(&mut dictation, "typo here.", true);
        field.settle(&mut dictation);
        assert_eq!(field.text, "Typo her");

        // Wiping the dictated text and typing over it.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "wipe me", false);
        dictation.interrupt();
        field.text = "fresh".into();
        field.caret = 5;
        field.settle(&mut dictation);
        field.say(&mut dictation, "wipe me", true);
        field.settle(&mut dictation);
        field.say(&mut dictation, "then more", true);
        assert_eq!(field.text, "fresh then more");

        // A wholesale revision that shares no words with what was shown is
        // dropped rather than repeated; speech resumes with the next utterance.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "keep these words", false);
        dictation.interrupt();
        field.caret = 4;
        field.settle(&mut dictation);
        field.say(&mut dictation, "stale revision", true);
        field.settle(&mut dictation);
        assert_eq!(field.text, "Keep these words");
        field.say(&mut dictation, "and more", true);
        assert_eq!(field.text, "Keep and more these words");
    }

    #[test]
    fn a_final_that_arrives_during_the_edit_waits_for_it() {
        // The final is fed before the edit lands, exactly as when both happen in
        // one event; the words it adds still go after the edit.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "keep these words", false);
        dictation.interrupt();
        assert_eq!(dictation.transcript("keep these words and more", true), None);
        field.text = "keep  words".into();
        field.caret = 5;
        field.settle(&mut dictation);
        assert_eq!(field.text, "keep and more words");

        // Two finals in the same gap both make it in.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "hello", false);
        dictation.interrupt();
        assert_eq!(dictation.transcript("hello world", true), None);
        assert_eq!(dictation.transcript("again", true), None);
        field.text = "hello!".into();
        field.caret = 6;
        field.settle(&mut dictation);
        assert_eq!(field.text, "hello! World again");
    }

    #[test]
    fn settle_notices_changes_that_arrived_without_warning() {
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "hello", false);
        // Nothing changed: not an interruption.
        field.settle(&mut dictation);
        assert!(!dictation.is_interrupted());
        // The caret moved: the next words go there.
        field.caret = 0;
        field.settle(&mut dictation);
        field.say(&mut dictation, "hello there", true);
        // The caret follows the words, including the space that keeps them apart.
        assert_eq!(field.text, "There Hello");
        assert_eq!(field.caret, 6);
    }

    #[test]
    fn an_interruption_that_changed_nothing_is_called_off() {
        // End with the caret already at the end, or a click on the caret: the
        // field is untouched, so the utterance carries on, revisions included.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "I scream", false);
        dictation.interrupt();
        assert_eq!(dictation.transcript("I scream for", false), None, "held while the edit is pending");
        field.settle(&mut dictation);
        assert!(!dictation.is_interrupted());
        assert_eq!(field.text, "I scream for", "the held revision lands as soon as nothing changed");
        field.say(&mut dictation, "Ice cream please", true);
        assert_eq!(field.text, "Ice cream please");

        // The same when the final itself arrived while the interruption was pending.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "hello world", false);
        dictation.interrupt();
        assert_eq!(dictation.transcript("Hello, world.", true), None);
        field.settle(&mut dictation);
        assert_eq!(field.text, "Hello, world.");
    }

    #[test]
    fn a_partial_that_arrives_during_an_edit_is_written_after_it() {
        // Between utterances the user types, and the next utterance's first
        // partial is fed before their edit lands. Nothing was in flight, so the
        // edit re-anchors at once and the partial goes after it.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "first", true);
        dictation.interrupt();
        assert_eq!(dictation.transcript("second", false), None);
        field.text.push('X');
        field.caret += 1;
        field.settle(&mut dictation);
        assert_eq!(field.text, "FirstX second");
        assert!(!dictation.is_interrupted());
        field.say(&mut dictation, "second one", true);
        assert_eq!(field.text, "FirstX second one");
    }

    #[test]
    fn an_edit_that_splits_a_character_at_the_anchor_is_still_an_edit() {
        // Same length and caret as what we wrote, but the anchor now falls inside the `é`.
        let mut dictation = Dictation::new("abc", 1..1);
        let mut field = Field::new("abc", 1);
        field.say(&mut dictation, "X", false);
        assert_eq!((field.text.as_str(), field.caret), ("a X bc", 4));
        dictation.interrupt();
        field.text = "éX bc".into();
        field.settle(&mut dictation);
        field.say(&mut dictation, "X", true);
        assert_eq!(field.text, "éX bc");
    }

    #[test]
    fn words_already_shown_are_never_removed() {
        // An empty transcript, partial or final, keeps what is shown.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "keep me", false);
        field.say(&mut dictation, "", false);
        field.say(&mut dictation, "", true);
        assert_eq!(field.text, "Keep me");
        // A recognizer that starts over after a pause keeps the phrase before it.
        field.say(&mut dictation, "a long phrase that took thirty seconds", false);
        field.say(&mut dictation, "Short phrase.", false);
        field.say(&mut dictation, "Short phrase.", true);
        assert_eq!(field.text, "Keep me a long phrase that took thirty seconds Short phrase.");

        // A final that stops short keeps the words it left out.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        field.say(&mut dictation, "hello world and more", false);
        field.say(&mut dictation, "Hello world.", true);
        assert_eq!(field.text, "Hello world. And more");

        // Reformatting a number as it's spoken is a revision, not a restart.
        let mut dictation = Dictation::new("", 0..0);
        let mut field = Field::new("", 0);
        for partial in ["Three", "300", "300 and", "340", "347 apples"] {
            field.say(&mut dictation, partial, false);
        }
        field.say(&mut dictation, "347 apples.", true);
        assert_eq!(field.text, "347 apples.");
    }

    #[test]
    fn new_words_only_returns_what_was_not_already_seen() {
        let new_words = |seen, spoken| super::new_words("", seen, spoken);
        assert_eq!(new_words("hello world", "hello world and more"), "and more");
        // Re-casing and re-punctuating is not new speech.
        assert_eq!(new_words("hello world", "Hello, world! And more"), "And more");
        assert_eq!(new_words("hello world", "Hello world."), "");
        assert_eq!(new_words("", "all of it"), "all of it");
        // Neither is a revision, even if it splits, joins, or adds words.
        assert_eq!(new_words("I scream", "Ice cream please"), "please");
        assert_eq!(new_words("we may be", "we maybe late"), "late");
        assert_eq!(new_words("hello world", "hello big world and more"), "and more");
        assert_eq!(new_words("at three", "at 3 in the big room"), "in the big room");
        assert_eq!(new_words("hello world", "goodbye everyone"), "");
        // A shorter final is a revision, not new speech.
        assert_eq!(new_words("hello world and more", "hello world"), "");
        // Not every script puts spaces between words.
        assert_eq!(new_words("今天天气", "今天天气很好"), "很好");
    }
}
