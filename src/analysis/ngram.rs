//! `ngram` (character n-grams of the whole folded value) and `edge_ngram` (prefixes of words).
//! Both stack tokens: every gram of one start (every prefix of one word) shares a position.

use std::ops::Range;

use unicode_properties::{GeneralCategoryGroup as G, UnicodeGeneralCategory};
use unicode_segmentation::UnicodeSegmentation;

use super::{ascii_fold, fold, Accents};

/// A value rewritten before tokenizing, and for each of its characters the bytes of the source
/// it came from (a grapheme cluster folds as a whole, so its characters share its range).
pub(crate) struct SourceMap {
    pub(crate) text: String,
    /// `(byte offset in text, source range)` per character of `text`.
    pub(crate) chars: Vec<(usize, Range<usize>)>,
}

impl SourceMap {
    /// `text` rewritten grapheme cluster by grapheme cluster by `f` (which appends a cluster's
    /// rewriting to the buffer it is given).
    #[cfg_attr(not(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko")), allow(dead_code))]
    pub(crate) fn rewrite(text: &str, mut f: impl FnMut(&str, &mut String)) -> SourceMap {
        let (mut out, mut chars, mut buf) = (String::with_capacity(text.len()), Vec::new(), String::new());
        for (at, g) in text.grapheme_indices(true) {
            buf.clear();
            f(g, &mut buf);
            for (i, _) in buf.char_indices() {
                chars.push((out.len() + i, at..at + g.len()));
            }
            out.push_str(&buf);
        }
        SourceMap { text: out, chars }
    }

    /// `text` folded (case, then accents as configured), grapheme cluster by grapheme cluster.
    pub(crate) fn fold(text: &str, case: bool, accents: Accents) -> SourceMap {
        let (mut out, mut chars, mut buf, mut tmp) = (String::with_capacity(text.len()), Vec::new(), String::new(), String::new());
        for (at, g) in text.grapheme_indices(true) {
            fold::fold_into(g, case, accents == Accents::Fold, &mut buf);
            if accents == Accents::Ascii && !buf.is_ascii() {
                ascii_fold::fold_into(&buf, &mut tmp);
                std::mem::swap(&mut buf, &mut tmp);
            }
            for (i, _) in buf.char_indices() {
                chars.push((out.len() + i, at..at + g.len()));
            }
            out.push_str(&buf);
        }
        SourceMap { text: out, chars }
    }

    /// The source bytes of the characters `from..to` of `text` (character indexes).
    pub(crate) fn source(&self, from: usize, to: usize) -> Range<usize> {
        self.chars[from].1.start..self.chars[to - 1].1.end
    }

    /// The source bytes of the bytes `r` of `text` (a token's range in the rewritten text).
    #[cfg_attr(not(any(feature = "chinese-convert", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko")), allow(dead_code))]
    pub(crate) fn source_of(&self, r: Range<usize>) -> Range<usize> {
        let from = self.chars.partition_point(|c| c.0 < r.start);
        let to = self.chars.partition_point(|c| c.0 < r.end);
        if from >= to {
            let at = self.chars.get(from).map_or_else(|| self.chars.last().map_or(0, |c| c.1.end), |c| c.1.start);
            return at..at;
        }
        self.source(from, to)
    }

    /// The bytes of `text` of the characters `from..to`.
    pub(crate) fn bytes(&self, from: usize, to: usize) -> Range<usize> {
        self.chars[from].0..self.chars.get(to).map_or(self.text.len(), |c| c.0)
    }
}

/// Each gram of `min..=max` characters of the folded value, by start and then length: the first
/// gram of each start is `first`, the others stack on it.
pub(crate) fn ngram(map: &SourceMap, min: usize, max: usize, prefix_only: bool, mut emit: impl FnMut(&str, Range<usize>, bool)) {
    let n = map.chars.len();
    let starts = if prefix_only { 0..n.min(1) } else { 0..n };
    for start in starts {
        let mut first = true;
        for len in min..=max {
            if start + len > n {
                break;
            }
            emit(&map.text[map.bytes(start, start + len)], map.source(start, start + len), first);
            first = false;
        }
    }
}

/// `token_chars=`'s classes, one bit each, in the text form's order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct TokenChars(pub(crate) u8);

pub(crate) const CLASSES: [&str; 5] = ["letter", "digit", "whitespace", "punctuation", "symbol"];

impl TokenChars {
    pub(crate) const DEFAULT: TokenChars = TokenChars(0b11);

    fn has(self, c: char) -> bool {
        let class = |i: u8| self.0 & (1 << i) != 0;
        class(0) && c.is_alphabetic()
            || class(1) && c.is_numeric()
            || class(2) && c.is_whitespace()
            || (class(3) || class(4)) && {
                let g = c.general_category_group();
                class(3) && g == G::Punctuation || class(4) && g == G::Symbol
            }
    }
}

/// Each word (a maximal run of `chars` characters) of at least `min` characters: its prefixes
/// of `min..=max` characters, cut from the original text, the shortest `first`.
pub(crate) fn edge_ngram(text: &str, min: usize, max: usize, chars: TokenChars, mut emit: impl FnMut(&str, Range<usize>, bool)) {
    fn prefixes(text: &str, start: usize, min: usize, ends: &[usize], emit: &mut impl FnMut(&str, Range<usize>, bool)) {
        for len in min..=ends.len() {
            emit(&text[start..ends[len - 1]], start..ends[len - 1], len == min);
        }
    }
    let mut word: Option<usize> = None;
    let mut ends: Vec<usize> = Vec::with_capacity(max.min(64)); // end byte of each of the word's first `max` characters
    for (i, c) in text.char_indices() {
        if chars.has(c) {
            word.get_or_insert(i);
            if ends.len() < max {
                ends.push(i + c.len_utf8());
            }
        } else if let Some(start) = word.take() {
            prefixes(text, start, min, &ends, &mut emit);
            ends.clear();
        }
    }
    if let Some(start) = word {
        prefixes(text, start, min, &ends, &mut emit);
    }
}
