//! The analysis pipeline behind `Analyzer`: a tokenizer streams raw words to one filter chain.
//! Every tokenizer is a generic function and the chain is one concrete type, so each analyzer's
//! path is monomorphic: no per-token dynamic dispatch, and scratch buffers are reused per value.

pub(crate) mod ascii_fold;
pub(crate) mod cjk;
pub(crate) mod fold;
pub(crate) mod form;
pub(crate) mod lang;
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
pub(crate) mod lindera;
pub(crate) mod long;
pub(crate) mod ngram;
pub(crate) mod unicode;
pub(crate) mod words;

use std::collections::HashSet;
use std::cell::Cell;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use unicode_normalization::{is_nfc, UnicodeNormalization};

/// How text is split before filtering.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Tokenizer {
    /// UAX #29 words, and the graphemes between them that `graphemes` keeps (`standard`).
    Standard,
    /// Runs of non-whitespace.
    Whitespace,
    /// Runs of alphanumeric characters.
    Simple,
    /// The whole value.
    Literal,
    /// The matches of a pattern.
    Regex(words::Pattern),
    /// Identifier words (`camelCase`, `snake_case`, digits apart).
    SourceCode,
    /// CJK characters one by one, other alphanumeric runs whole.
    ChineseCompatible { convert: Option<cjk::Convert> },
    /// ICU4X word segmentation.
    #[cfg(feature = "icu")]
    Icu,
    /// Jieba's words; in search mode a long word's sub-words too, stacked on it.
    #[cfg(feature = "jieba")]
    Jieba { search: bool, convert: Option<cjk::Convert> },
    /// Lindera's morphological analysis.
    #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
    Lindera { lang: Lindera, nfkc: bool, reading: bool, keep_ws: bool },
    /// Character n-grams of the whole folded value, stacked by start.
    Ngram { min: u8, max: u8, prefix_only: bool },
    /// Prefixes of words, stacked by word.
    EdgeNgram { min: u8, max: u8, chars: ngram::TokenChars },
}

/// Lindera's languages (dictionaries).
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)] // a build may have one language's dictionary only
pub(crate) enum Lindera {
    /// CC-CEDICT, CC BY-SA 4.0: only in a build with `lindera-zh`, which holds no part of it
    /// otherwise (not even the dictionary's name; release packages check).
    #[cfg(feature = "lindera-zh")]
    Zh,
    Ja,
    Ko,
}

/// What `long` does with a term longer than `max_token` bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Long {
    /// Cut it into pieces at grapheme boundaries, each a term at the next position.
    Split,
    /// Keep its longest whole-grapheme prefix.
    Truncate,
    /// Drop it.
    Discard,
}

/// Which non-word graphemes the `standard` tokenizer keeps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Graphemes {
    Emoji,
    Retain,
    Discard,
}

/// How accents fold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Accents {
    /// TIN's: canonical decomposition, combining marks dropped, recomposed.
    Fold,
    Preserve,
    /// Lucene's ASCII folding table (`ß` to `ss`, ligatures, fullwidth and circled forms).
    Ascii,
}

/// The filters every token goes through, in the spec's order, and what the text form says of them.
#[derive(Clone)]
pub(crate) struct Filters {
    pub(crate) trim: bool,
    pub(crate) case_fold: bool,
    pub(crate) accents: Accents,
    /// An index into `lang::LANGUAGES`.
    pub(crate) stem: Option<usize>,
    /// Indexes into `lang::LANGUAGES`, ascending.
    pub(crate) stop: Vec<usize>,
    /// Custom stopwords, canonical: NFC, case-folded under `case_fold`, deduplicated, sorted.
    pub(crate) stoplist: Vec<String>,
    /// Every stopword source's words, lowercase (unless custom under `case=preserve`) and NFC.
    pub(crate) stops: Arc<HashSet<Box<str>>>,
    pub(crate) alnum_only: bool,
    pub(crate) min_token: usize,
    pub(crate) max_token: Option<usize>,
    pub(crate) long: Long,
    pub(crate) graphemes: Graphemes,
}

impl Filters {
    /// The defaults of every tokenizer but `whitespace`: TIN's.
    pub(crate) fn tin() -> Filters {
        Filters {
            trim: false,
            case_fold: true,
            accents: Accents::Fold,
            stem: None,
            stop: Vec::new(),
            stoplist: Vec::new(),
            stops: Arc::default(),
            alnum_only: false,
            min_token: 0,
            max_token: Some(256),
            long: Long::Split,
            graphemes: Graphemes::Emoji,
        }
    }

    /// Rebuilds `stops` from `stop` and `stoplist`.
    pub(crate) fn gather_stops(&mut self) {
        let mut set: HashSet<Box<str>> = HashSet::new();
        for &i in &self.stop {
            set.extend(lang::stopwords(i).iter().map(|w| w.chars().flat_map(char::to_lowercase).nfc().collect::<String>().into()));
        }
        set.extend(self.stoplist.iter().map(|w| w.as_str().into()));
        self.stops = Arc::new(set);
    }
}

thread_local! {
    /// The thread's two term buffers, lent to each `Chain` while it runs, so analyzing a value
    /// allocates none once they have grown (to at most `KEPT_BYTES` each: a longer term's buffer
    /// is let go).
    static BUFFERS: Cell<(String, String)> = const { Cell::new((String::new(), String::new())) };
}

/// The most bytes a buffer lent back to `BUFFERS` may hold: a few terms' worth, so a backend keeps
/// at most 8 KiB for them.
const KEPT_BYTES: usize = 4 << 10;

/// One value's run through the filters: the pending position increment and reused buffers.
/// `STOP`: whether `out` may say to stop (a highlight refused part way: fixes-fr2 F2). A chain that
/// can't stop checks nothing, so the builder's and every other analysis cost no more for it.
pub(crate) struct Chain<'a, F, const STOP: bool> {
    f: &'a Filters,
    stemmer: Option<lang::Stemming>,
    /// Only case and `Fold` accents, no stemmer, stopwords or drop filters: one folding pass.
    plain: bool,
    inc: u32,
    /// Whether a stacked group has started, and whether it has emitted a token.
    #[cfg_attr(not(feature = "jieba"), allow(dead_code))]
    group_open: bool,
    group_emitted: bool,
    buf: String,
    tmp: String,
    /// Whether `out` said to stop: every push after it says so too, emitting nothing.
    stopped: bool,
    out: F,
}

impl<'a, F: FnMut(&str, Range<usize>, u32) -> ControlFlow<()>, const STOP: bool> Chain<'a, F, STOP> {
    pub(crate) fn new(f: &'a Filters, out: F) -> Self {
        let plain = f.stem.is_none() && f.stops.is_empty() && !f.trim && f.accents != Accents::Ascii && !f.alnum_only && f.min_token == 0;
        let stemmer = f.stem.and_then(|i| lang::LANGUAGES[i].stem).map(lang::Stem::create);
        let (buf, tmp) = BUFFERS.take();
        Chain { f, stemmer, plain, inc: 1, group_open: false, group_emitted: false, buf, tmp, stopped: false, out }
    }

    /// `term` to `out`, which may say to stop.
    #[inline]
    fn send(&mut self, term: &str, span: Range<usize>, inc: u32) {
        let flow = (self.out)(term, span, inc);
        if STOP && flow.is_break() {
            self.stopped = true;
        }
    }

    /// Whether the tokenizer goes on: not once `out` has said to stop.
    #[inline]
    fn flow(&self) -> ControlFlow<()> {
        if STOP && self.stopped { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    }

    /// Runs `word` (the bytes `span` of the value) through the filters and emits what is left. A
    /// word that leaves nothing is a dropped token: the next term's increment counts it. Whether
    /// the tokenizer goes on (`out` may say to stop): read here, inlined, so a chain that can't
    /// stop costs its tokenizer nothing.
    #[inline(always)]
    pub(crate) fn push(&mut self, word: &str, span: Range<usize>) -> ControlFlow<()> {
        self.put(word, span);
        self.flow()
    }

    /// `push`'s filtering and emitting.
    #[inline]
    fn put(&mut self, word: &str, span: Range<usize>) {
        let f = self.f;
        let mut term = std::mem::take(&mut self.buf);
        if self.plain && !f.case_fold && f.accents == Accents::Preserve {
            // nothing to change (the whitespace tokenizer's default): no copy
            self.emit_next(word, span);
            return;
        }
        if self.plain {
            fold::fold_into(word, f.case_fold, f.accents == Accents::Fold, &mut term);
            if term.is_empty() {
                self.inc += 1;
            } else {
                self.emit_next(&term, span);
            }
        } else if self.filter(word, &mut term) {
            self.emit_next(&term, trimmed(f.trim, word, span));
        } else {
            self.inc += 1;
        }
        self.buf = term;
    }

    /// Every filter but the long policy, in order; whether a term is left (in `term`).
    #[inline(never)]
    fn filter(&mut self, word: &str, term: &mut String) -> bool {
        let f = self.f;
        let word = if f.trim { word.trim_matches(char::is_whitespace) } else { word };
        fold::fold_into(word, f.case_fold, false, term);
        if term.is_empty() || !f.stops.is_empty() && self.is_stop(term) {
            return false;
        }
        if let Some(stemmer) = &self.stemmer {
            if !term.is_ascii() && !is_nfc(term) {
                self.tmp.clear();
                self.tmp.extend(term.nfc());
                std::mem::swap(term, &mut self.tmp);
            }
            if let std::borrow::Cow::Owned(stemmed) = stemmer.stem(term) {
                *term = stemmed;
            }
        }
        if !term.is_ascii() {
            match f.accents {
                Accents::Preserve => {}
                Accents::Fold => {
                    fold::fold_into(term, false, true, &mut self.tmp);
                    std::mem::swap(term, &mut self.tmp);
                }
                Accents::Ascii => {
                    ascii_fold::fold_into(term, &mut self.tmp);
                    std::mem::swap(term, &mut self.tmp);
                }
            }
        }
        if f.alnum_only && !term.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
        !term.is_empty() && term.len() >= f.min_token
    }

    /// Whether `term`'s NFC form is a stopword.
    fn is_stop(&mut self, term: &str) -> bool {
        if term.is_ascii() || is_nfc(term) {
            return self.f.stops.contains(term);
        }
        self.tmp.clear();
        self.tmp.extend(term.nfc());
        self.f.stops.contains(self.tmp.as_str())
    }

    /// A gram, emitted as it is (`ngram` folds the value before gramming and nothing after): the
    /// first of its group at the pending increment, the others stacked on it.
    pub(crate) fn push_gram(&mut self, gram: &str, span: Range<usize>, first: bool) -> ControlFlow<()> {
        let inc = if first { std::mem::replace(&mut self.inc, 1) } else { 0 };
        self.send(gram, span, inc);
        self.group_emitted = true;
        self.flow()
    }

    /// A token stacked with others at one position (an `edge_ngram` prefix): filtered, never cut
    /// by the long-token policy; the first emitted token of a group takes the pending increment,
    /// later ones 0. A token the filters empty is not emitted and is not a drop.
    #[inline(always)]
    pub(crate) fn push_stacked(&mut self, word: &str, span: Range<usize>, first: bool) -> ControlFlow<()> {
        self.put_stacked(word, span, first);
        self.flow()
    }

    fn put_stacked(&mut self, word: &str, span: Range<usize>, first: bool) {
        if first {
            self.group_emitted = false;
        }
        let mut term = std::mem::take(&mut self.buf);
        if self.filter(word, &mut term) {
            let inc = if self.group_emitted { 0 } else { std::mem::replace(&mut self.inc, 1) };
            self.send(&term, span, inc);
            self.group_emitted = true;
        }
        self.buf = term;
    }

    /// A token of a stacked group (Jieba's search mode): filtered and cut as `push` does, but the
    /// first emitted token of a group takes the pending increment and later ones (split chunks
    /// included) 0; a group whose every token is dropped counts as one dropped position.
    #[cfg_attr(not(feature = "jieba"), allow(dead_code))]
    #[inline(always)]
    pub(crate) fn push_group(&mut self, word: &str, span: Range<usize>, first: bool) -> ControlFlow<()> {
        self.put_group(word, span, first);
        self.flow()
    }

    #[cfg_attr(not(feature = "jieba"), allow(dead_code))]
    fn put_group(&mut self, word: &str, span: Range<usize>, first: bool) {
        if first {
            if self.group_open && !self.group_emitted {
                self.inc += 1;
            }
            (self.group_open, self.group_emitted) = (true, false);
        }
        let mut term = std::mem::take(&mut self.buf);
        if self.filter(word, &mut term) {
            let inc = if self.group_emitted { 0 } else { self.inc };
            if self.emit(&term, trimmed(self.f.trim, word, span), inc, 0) && !self.group_emitted {
                (self.group_emitted, self.inc) = (true, 1);
            }
        }
        self.buf = term;
    }

    /// `term` under the long-token policy: its first piece at increment `inc`, later pieces (a
    /// split) at `cont`. Whether anything was emitted.
    fn emit(&mut self, term: &str, span: Range<usize>, inc: u32, cont: u32) -> bool {
        let max = match self.f.max_token {
            Some(max) if term.len() > max => max,
            _ => {
                self.send(term, span, inc);
                return true;
            }
        };
        match self.f.long {
            Long::Discard => false,
            Long::Truncate => match long::truncate_end(term, max) {
                0 => false,
                end => {
                    self.send(&term[..end], span, inc);
                    true
                }
            },
            Long::Split => {
                let (mut span, mut inc, out, stopped) = (span, inc, &mut self.out, &mut self.stopped);
                long::split(term, max, |chunk| {
                    if !(STOP && *stopped) {
                        let flow = out(chunk, span.clone(), std::mem::replace(&mut inc, cont));
                        if STOP && flow.is_break() {
                            *stopped = true;
                        }
                    }
                    span = span.end..span.end;
                });
                true
            }
        }
    }

    /// `term` at the pending increment, which it resets; a drop adds to it instead.
    fn emit_next(&mut self, term: &str, span: Range<usize>) {
        if self.emit(term, span, self.inc, 1) {
            self.inc = 1;
        } else {
            self.inc += 1;
        }
    }
}


/// `span` (the bytes of `word`) without the whitespace `trim=on` removes from the word's ends;
/// unchanged when the word was rewritten (its bytes aren't the span's).
fn trimmed(trim: bool, word: &str, span: Range<usize>) -> Range<usize> {
    if !trim || span.len() != word.len() {
        return span;
    }
    let lead = word.len() - word.trim_start_matches(char::is_whitespace).len();
    let kept = word.trim_matches(char::is_whitespace).len();
    span.start + lead..span.start + lead + kept
}

impl<F, const STOP: bool> Drop for Chain<'_, F, STOP> {
    /// Lends the buffers back to the thread, unless one grew past `KEPT_BYTES`.
    fn drop(&mut self) {
        if self.buf.capacity().max(self.tmp.capacity()) <= KEPT_BYTES {
            let (mut buf, mut tmp) = (std::mem::take(&mut self.buf), std::mem::take(&mut self.tmp));
            buf.clear();
            tmp.clear();
            BUFFERS.set((buf, tmp));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BUFFERS, KEPT_BYTES};
    use crate::Analyzer;

    /// The bytes the thread's term buffers hold between values.
    fn kept() -> usize {
        let (buf, tmp) = BUFFERS.take();
        let n = buf.capacity() + tmp.capacity();
        BUFFERS.set((buf, tmp));
        n
    }

    /// A term past `KEPT_BYTES` lets the thread's buffers go, and a thread keeps at most 8 KiB for
    /// them, whatever the terms: folded only, or stemmed as well (both buffers).
    #[test]
    fn term_buffers_kept_at_most_8_kib() {
        for form in ["standard maxtoken=none", "standard maxtoken=none stem=english"] {
            let a: Analyzer = form.parse().unwrap();
            let terms = |text: &str| {
                let mut n = 0;
                a.for_each_token(text, |_, _, _| n += 1);
                n
            };
            assert_eq!(terms("Running Small Words"), 3, "{form}");
            assert!((1..=8 << 10).contains(&kept()), "{form}: {} bytes kept", kept());
            assert_eq!(terms(&format!("Running {}s", "A".repeat(KEPT_BYTES))), 2, "{form}");
            assert_eq!(kept(), 0, "{form}: a term past KEPT_BYTES lets the buffers go");
            for len in [100, 1000, KEPT_BYTES / 2, KEPT_BYTES - 1] {
                assert_eq!(terms(&format!("Running {} {}s", "B".repeat(len), "c".repeat(len))), 3, "{form}");
                assert!(kept() <= 8 << 10, "{form}, terms of {len} bytes: {} bytes kept", kept());
            }
        }
    }
}
