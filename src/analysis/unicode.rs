//! The `standard` (Unicode words, UAX #29) and `whitespace` tokenizers.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use super::Kind;

/// Each run of non-whitespace in `text`, with its bytes.
#[inline]
pub(crate) fn whitespace(text: &str, mut emit: impl FnMut(&str, Range<usize>, Kind)) {
    let mut at = 0;
    for word in text.split(char::is_whitespace) {
        if !word.is_empty() {
            emit(word, at..at + word.len(), Kind::Word);
        }
        at += word.len() + text[at + word.len()..].chars().next().map_or(0, char::len_utf8);
    }
}

/// Each Unicode word of `text`, and each emoji grapheme between words.
#[inline]
pub(crate) fn standard(text: &str, mut emit: impl FnMut(&str, Range<usize>, Kind)) {
    for (at, seg) in text.split_word_bound_indices() {
        if !seg.chars().any(char::is_alphanumeric) {
            for (off, g) in seg.grapheme_indices(true).filter(|(_, g)| is_emoji(g)) {
                emit(g, at + off..at + off + g.len(), Kind::Grapheme);
            }
            continue;
        }
        emit(seg, at..at + seg.len(), Kind::Word);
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
