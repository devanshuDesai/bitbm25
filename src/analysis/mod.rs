//! The analysis pipeline behind `Analyzer`: a tokenizer streams raw words to one filter chain.
//! Every tokenizer is a generic function and the chain is one concrete type, so each analyzer's
//! path is monomorphic: no per-token dynamic dispatch, and scratch buffers are reused per value.

pub(crate) mod unicode;

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

/// What a tokenizer hands the filters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// A word: every filter applies.
    Word,
    /// A non-word grapheme the tokenizer kept (an emoji): only accent folding and the long policy.
    Grapheme,
}

/// How text is split before filtering.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Tokenizer {
    /// UAX #29 words, and the emoji between them (`standard`).
    Standard,
    /// Runs of non-whitespace.
    Whitespace,
}

/// The filters every token goes through, in the spec's order.
#[derive(Clone)]
pub(crate) struct Filters {
    pub(crate) case_fold: bool,
    pub(crate) accent_fold: bool,
    pub(crate) max_token: Option<usize>,
    pub(crate) stem: Option<Algorithm>,
    pub(crate) stops: Arc<HashSet<&'static str>>,
}

/// One value's run through the filters: the pending position increment and reused buffers.
pub(crate) struct Chain<'a, F> {
    f: &'a Filters,
    stemmer: Option<Stemmer>,
    inc: u32,
    lower: String,
    folded: String,
    out: F,
}

impl<'a, F: FnMut(&str, Range<usize>, u32)> Chain<'a, F> {
    pub(crate) fn new(f: &'a Filters, out: F) -> Self {
        Chain { f, stemmer: f.stem.map(Stemmer::create), inc: 1, lower: String::new(), folded: String::new(), out }
    }

    /// Runs `word` (the bytes `span` of the value) through the filters and emits what is left.
    #[inline]
    pub(crate) fn push(&mut self, word: &str, span: Range<usize>, kind: Kind) {
        let f = self.f;
        if kind == Kind::Grapheme {
            if f.accent_fold && !word.is_ascii() {
                fold_into(word, &mut self.folded);
                let term = std::mem::take(&mut self.folded);
                self.emit(&term, span);
                self.folded = term;
            } else {
                self.emit(word, span);
            }
            return;
        }
        self.lower.clear();
        if word.is_ascii() {
            self.lower.push_str(word);
            if f.case_fold {
                self.lower.make_ascii_lowercase();
            }
        } else if f.case_fold {
            self.lower.push_str(&word.to_lowercase());
        } else {
            self.lower.push_str(word);
        }
        if !f.stops.is_empty() && f.stops.contains(self.lower.as_str()) {
            self.inc += 1;
            return;
        }
        let mut term = std::mem::take(&mut self.lower);
        if let Some(s) = &self.stemmer {
            if let std::borrow::Cow::Owned(stemmed) = s.stem(&term) {
                term = stemmed;
            }
        }
        if f.accent_fold && !term.is_ascii() {
            fold_into(&term, &mut self.folded);
            let folded = std::mem::take(&mut self.folded);
            self.emit(&folded, span);
            self.folded = folded;
        } else {
            self.emit(&term, span);
        }
        self.lower = term;
    }

    /// `term` as `maxtoken` cuts it: its pieces, the first with `span`, the rest empty at its end.
    fn emit(&mut self, term: &str, span: Range<usize>) {
        if term.is_empty() {
            return;
        }
        let Some(max) = self.f.max_token else {
            let inc = std::mem::replace(&mut self.inc, 1);
            return (self.out)(term, span, inc);
        };
        let (mut rest, mut span) = (term, span);
        while !rest.is_empty() {
            let mut cut = rest.len().min(max);
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            let inc = std::mem::replace(&mut self.inc, 1);
            (self.out)(&rest[..cut], span.clone(), inc);
            rest = &rest[cut..];
            span = span.end..span.end;
        }
    }
}

/// `text` without its accents (canonically decomposed, combining marks dropped, recomposed),
/// written over `out`.
pub(crate) fn fold_into(text: &str, out: &mut String) {
    out.clear();
    out.extend(text.nfd().filter(|c| !is_combining_mark(*c)).nfc());
}

#[cfg(test)]
mod tests;
