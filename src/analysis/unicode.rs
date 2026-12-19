//! The `standard` (Unicode words, UAX #29) and `whitespace` tokenizers.

use std::ops::{ControlFlow, Range};

use unicode_properties::{GeneralCategoryGroup as G, UnicodeGeneralCategory};
use unicode_segmentation::UnicodeSegmentation;

use super::Graphemes;

/// Each run of non-whitespace in `text`, with its bytes.
#[inline]
pub(crate) fn whitespace(text: &str, mut emit: impl FnMut(&str, Range<usize>) -> ControlFlow<()>) -> ControlFlow<()> {
    let mut at = 0;
    for word in text.split(char::is_whitespace) {
        if !word.is_empty() {
            emit(word, at..at + word.len())?;
        }
        at += word.len() + text[at + word.len()..].chars().next().map_or(0, char::len_utf8);
    }
    ControlFlow::Continue(())
}

/// Each Unicode word of `text` (`unicode_words()`'s rule), and between words each grapheme the
/// policy keeps, in text order. A word or grapheme that starts with whitespace (UAX #29 attaches
/// combining marks to the space before them) has its whitespace trimmed, as Lead does.
#[inline]
pub(crate) fn standard(text: &str, graphemes: Graphemes, mut emit: impl FnMut(&str, Range<usize>) -> ControlFlow<()>) -> ControlFlow<()> {
    let mut cursor = 0;
    for (at, raw) in text.unicode_word_indices() {
        let (word, start) = trim(raw, at);
        if cursor < start {
            gap(text, cursor..start, graphemes, &mut emit)?;
        }
        cursor = at + raw.len();
        if !word.is_empty() {
            emit(word, start..start + word.len())?;
        }
    }
    if cursor < text.len() {
        gap(text, cursor..text.len(), graphemes, &mut emit)?;
    }
    ControlFlow::Continue(())
}

/// The graphemes of `text[between]`, a stretch with no word, that the policy keeps.
#[inline]
fn gap(text: &str, between: Range<usize>, graphemes: Graphemes, emit: &mut impl FnMut(&str, Range<usize>) -> ControlFlow<()>) -> ControlFlow<()> {
    let from = between.start;
    let between = &text[between];
    // no ASCII grapheme is an emoji, but `retain` keeps ASCII symbols
    if graphemes == Graphemes::Discard || graphemes == Graphemes::Emoji && between.is_ascii() {
        return ControlFlow::Continue(());
    }
    for (off, g) in between.grapheme_indices(true) {
        let (g, at) = trim(g, from + off);
        if !g.is_empty() && keep(g, graphemes) {
            emit(g, at..at + g.len())?;
        }
    }
    ControlFlow::Continue(())
}

/// `s` (at byte `at`) without whitespace at either end, and where what is left starts.
#[inline]
fn trim(s: &str, at: usize) -> (&str, usize) {
    if !s.starts_with(char::is_whitespace) && !s.ends_with(char::is_whitespace) {
        return (s, at);
    }
    let t = s.trim_matches(char::is_whitespace);
    (t, if t.is_empty() { at + s.len() } else { at + (t.as_ptr() as usize - s.as_ptr() as usize) })
}

/// Whether the policy keeps the non-word grapheme `g`. `Retain` keeps emoji and any grapheme
/// with a symbol or mark (ZWJ and the variation selectors aside) among letters and numbers, and
/// none with punctuation, separators or other (control, format, unassigned) characters.
fn keep(g: &str, policy: Graphemes) -> bool {
    match policy {
        Graphemes::Discard => false,
        Graphemes::Emoji => is_emoji(g),
        Graphemes::Retain => {
            if is_emoji(g) {
                return true;
            }
            let mut marked = false;
            for c in g.chars().filter(|c| !matches!(c, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}')) {
                match c.general_category_group() {
                    G::Symbol | G::Mark => marked = true,
                    G::Letter | G::Number => {}
                    G::Punctuation | G::Separator | G::Other => return false,
                }
            }
            marked
        }
    }
}

/// Whether the grapheme cluster `g` is an emoji form: a sequence (ZWJ, modifier, flag, keycap,
/// tag) that starts with an emoji character or component, or a single emoji character. A single
/// emoji-presentation character with a redundant U+FE0F selector is not one (`⭐\u{fe0f}`), nor is a
/// lone component such as `#` or a skin tone. These are the forms Unicode's emoji data lists.
pub(crate) fn is_emoji(g: &str) -> bool {
    use unicode_properties::{EmojiStatus as S, UnicodeEmoji};
    let mut chars = g.chars().filter(|&c| c != '\u{fe0e}');
    let Some(first) = chars.next() else { return false };
    let rest: Vec<char> = chars.collect();
    let status = first.emoji_status();
    if rest.iter().any(|&c| c != '\u{fe0f}') {
        return first.is_emoji_char_or_emoji_component();
    }
    let presentation = matches!(status, S::EmojiPresentation | S::EmojiPresentationAndModifierBase);
    first.is_emoji_char() && !first.is_emoji_component() && !(presentation && !rest.is_empty())
}
