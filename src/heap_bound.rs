//! The most heap one highlight call can use (fixes-fr2 F2), so a host refuses one past its budget
//! before it allocates, as Postgres refuses work past a setting. The bound is a function of the
//! call's inputs: the bytes and elements of the value read, the analyzer's worst case for them,
//! the query's shape, and what the caller builds from the marks (`Downstream`).
//!
//! Two products the document decides are not known from those inputs, and are charged exactly,
//! before they are allocated, against what the budget has left past the bound: the marks of a
//! phrase or span part (one per interval and element run; how many intervals overlap depends on
//! the document, up to the square of its tokens for a pinned gap) and the terms copied into each
//! mark for a snippet (their lengths are the document's). Everything else is in the bound.
//!
//! The bound counts requested bytes, as an allocator sees them: a vector grown by doubling holds
//! up to twice its items, three times while it moves; a hash table up to its bucket count, twice
//! while it grows. Its terms are proved in the comments beside them; `tests/memory.rs` measures
//! the real peak against it on adversarial inputs.

use std::mem::size_of;
use std::ops::Range;

use crate::analysis::{Long, Tokenizer};
use crate::span::Span;
use crate::{Analyzer, Query};

/// What a highlight's caller builds from its result, per unit, on top of the engine's own heap:
/// a merge, a rendering, a JSON tree, scores, fragments. Each a bound the caller derives.
#[derive(Clone, Copy, Debug, Default)]
pub struct Downstream {
    /// Bytes whatever the marks: an output the size of the value, say.
    pub fixed: u64,
    /// Bytes per token read (fragments are cut at tokens).
    pub per_token: u64,
    /// Bytes per mark (merged, rendered, scored).
    pub per_mark: u64,
    /// Bytes per term a mark holds, and per byte of it (a snippet's scoring copies them).
    pub per_term: u64,
    pub per_term_byte: u64,
}

/// A host's budget for one highlight: its bytes, and what the host builds from the result.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub bytes: u64,
    pub then: Downstream,
}

impl Budget {
    /// No limit (a caller with no budget of its own).
    pub const NONE: Budget = Budget { bytes: u64::MAX, then: Downstream { fixed: 0, per_token: 0, per_mark: 0, per_term: 0, per_term_byte: 0 } };
}

/// The most an analyzer yields for a value read: tokens, and bytes over its distinct terms. The
/// placement holds the value to both (a token or a term past them is refused, never stored), so
/// the bound's own premises hold however the analyzer behaves: as a bitbm25 bug where they were
/// proved (`proven`), as past the budget where they were taken from it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Most {
    pub(crate) tokens: usize,
    pub(crate) term_bytes: usize,
    pub(crate) proven: bool,
}

impl Most {
    /// No most (a caller that holds the analyzer to nothing).
    #[cfg(test)]
    pub(crate) const UNBOUNDED: Most = Most { tokens: usize::MAX, term_bytes: usize::MAX, proven: true };
}

impl Analyzer {
    /// The most tokens and distinct-term bytes `text` bytes of tokenized text yield (the value
    /// read, or under `convert=` its conversion: `tokenized_len`); None where that can't be shown.
    ///
    /// Tokens: at most `tokens_per_byte` (proved there, per tokenizer and filter); and tighter,
    /// the tokenizer's own W tokens holding H bytes: one per byte holding the text (its words are
    /// disjoint and non-empty), but `whitespace` and `simple` at most (text + elements) / 2 (runs
    /// apart by at least a byte), `literal` one per element, Jieba's search mode 2 holding 6 per
    /// byte (`JIEBA_SEARCH_TOKENS`, `JIEBA_SEARCH_BYTES`), Lindera's NFKC form 11 holding 11
    /// (`NFKC_BYTES`). Under `long=split` a token of n bytes filters to at most c n + d
    /// (`STEMMED_BYTES`, the stemmer's `Stem::growth`), and splits into k chunks with
    /// floor(k/2) P <= c n + d, P = maxtoken - 2 (`stemmed_bytes`' pairing), so
    /// k <= 1 + 2 (c n + d) / P; and each chunk is at least a byte, so k <= c n + d. Summed:
    /// T <= W + 2 (c H + d W) / P, and T <= c H + d W.
    /// Terms: each token's term is its word filtered, at most c n + d bytes for a word of n; the
    /// words hold at most H bytes per byte, or `stack_width` times that for stacked prefixes; and
    /// each term is at most `max_term_bytes`. Lindera's reading forms are the dictionary's, of no
    /// length shown: only the cut bounds them.
    pub(crate) fn most(&self, text: u64, elements: u64) -> Option<Most> {
        let (t, d) = self.f.stem.and_then(|i| crate::analysis::lang::LANGUAGES[i].stem).map_or((0, 0), crate::analysis::lang::Stem::growth);
        let (c, den) = crate::analyzer::stemmed_bytes(t);
        // W and H, H None for reading forms (their bytes unbounded); stacked grams: neither
        let (w, h): (u64, Option<u64>) = match self.tok {
            Tokenizer::Ngram { .. } | Tokenizer::EdgeNgram { .. } => (u64::MAX, None),
            Tokenizer::Whitespace | Tokenizer::Simple => ((text + elements) / 2, Some(text)),
            Tokenizer::Literal => (elements, Some(text)),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search: true, .. } => (2 * text, Some(6 * text)),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { reading: true, nfkc, .. } => (if nfkc { 11 * text } else { text }, None),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { nfkc: true, .. } => (11 * text, Some(11 * text)),
            _ => (text, Some(text)),
        };
        let split = match self.f.max_token {
            Some(m) if self.f.long == Long::Split => Some(m as u64),
            _ => None,
        };
        let mut tokens = self.tokens_per_byte().map(|k| k.saturating_mul(text));
        if let Tokenizer::Ngram { min, max, .. } = self.tok {
            // `max - min + 1` grams at each character of the folded value, which has at most one
            // character per byte, two under ASCII folding (`folding_keeps_a_character_per_byte`)
            tokens = Some((u64::from(max - min) + 1) * ngram_chars(self, text));
        }
        match (split, h) {
            // unsplit: W
            (None, _) if w != u64::MAX => tokens = Some(tokens.map_or(w, |k| k.min(w))),
            (Some(m), Some(h)) => {
                // the filtered bytes of every token, times den
                let f = (c * h).saturating_add(d.saturating_mul(den).saturating_mul(w));
                let mut most = f.div_ceil(den);
                if m > 2 {
                    let p = m - 2;
                    most = most.min(w.saturating_add((2 * f).div_ceil(p * den)));
                }
                tokens = Some(tokens.map_or(most, |k| k.min(most)));
            }
            _ => {}
        }
        let tokens = tokens?;
        let words: Option<u64> = match self.tok {
            Tokenizer::Ngram { .. } => None,
            Tokenizer::EdgeNgram { .. } => Some(self.stack_width() as u64 * text),
            _ => h,
        };
        let filtered = words.map(|w| (c * w).div_ceil(den).saturating_add(d.saturating_mul(tokens)));
        let cut = self.max_term_bytes().map(|m| (m as u64).saturating_mul(tokens));
        let term_bytes = match (filtered, cut) {
            (Some(f), Some(m)) => f.min(m),
            (f, m) => f.or(m)?,
        };
        Some(Most { tokens: cap(tokens), term_bytes: cap(term_bytes), proven: true })
    }

    /// The analyzer's own heap while it runs over one element of at most `bytes` bytes (`text`
    /// tokenized): its term buffers, each a word's filtered forms (at most c n + d bytes,
    /// `most`), a few at once; an `ngram` value's folded copy and character map (24 bytes a
    /// character, at most 2 characters a byte, grown by doubling); OpenCC's converted copy;
    /// Lindera's and Jieba's token lists for the element, a few words a token.
    pub(crate) fn transient(&self, bytes: u64, text: u64, m: &Most) -> u64 {
        let (t, d) = self.f.stem.and_then(|i| crate::analysis::lang::LANGUAGES[i].stem).map_or((0, 0), crate::analysis::lang::Stem::growth);
        let (c, den) = crate::analyzer::stemmed_bytes(t);
        let word = (c * text.max(bytes)).div_ceil(den) + d;
        let map = |chars: u64| 3 * chars * (1 + size_of::<(usize, Range<usize>)>() as u64);
        let tokens = m.tokens as u64;
        4 * word.min(m.term_bytes as u64 + d)
            + 3 * text
            + match self.tok {
                Tokenizer::Ngram { .. } => map(ngram_chars(self, bytes)),
                #[cfg(feature = "jieba")]
                Tokenizer::Jieba { .. } => 3 * 64 * tokens,
                #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
                Tokenizer::Lindera { .. } => 3 * 256 * tokens + map(text),
                _ => {
                    let _ = tokens;
                    0
                }
            }
    }
}

/// The most characters an `ngram` analyzer's folded value has for `bytes` bytes: one a byte,
/// two under ASCII folding (`folding_keeps_a_character_per_byte`, `folding_at_most_doubles`).
fn ngram_chars(a: &Analyzer, bytes: u64) -> u64 {
    if a.f.accents == crate::analysis::Accents::Ascii { 2 * bytes } else { bytes }
}

fn cap(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// A query set's shape, as the marking walk sees it: what the bound needs of the queries.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shape {
    /// Distinct parts, and the bytes of their texts.
    parts: u64,
    part_bytes: u64,
    longest: u64,
    /// The most times one term is a term part's leaf: a term's tokens are marked once each time.
    term_times: u64,
    /// Pattern and fuzzy parts, each counted by its leaves: each leaf marks each token once at most.
    pattern_leaves: u64,
    /// The most leaves one pattern or fuzzy part's walk appends (its temporary token list).
    pattern_temp: u64,
    /// The most one compiled pattern and its state take, of every pattern leaf the queries hold
    /// (the matcher and the walk each use one at a time: `pattern_heap`).
    pattern_heap: u64,
    /// Over every interval walk of every phrase and span part: the most slot leaves and slots one
    /// has, its program's heap per position (`Prog::heap`), and its fixed bytes (the program's,
    /// the witness span's).
    span_leaves: u64,
    span_slots: u64,
    span_lists: u64,
    span_bytes: u64,
    /// For the matcher: over every span the queries hold, the most slot leaves, and its program's
    /// heap per position and fixed; a phrase copies one position list.
    match_leaves: u64,
    match_lists: u64,
    match_bytes: u64,
}

impl Shape {
    /// The shape of `qs`, walked as `highlight::Walk` walks them.
    pub(crate) fn of(qs: &[Query]) -> Shape {
        let mut s = Shape::default();
        let mut parts: Vec<String> = Vec::new();
        let mut terms: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
        for q in qs {
            s.walk(q, &mut parts, &mut terms);
            s.matcher(q);
            s.patterns(q);
        }
        s.parts = parts.len() as u64;
        s.part_bytes = parts.iter().map(|p| p.len() as u64).sum();
        s.longest = parts.iter().map(|p| p.len() as u64).max().unwrap_or(0);
        s.term_times = terms.values().copied().max().unwrap_or(0);
        s
    }

    pub(crate) fn parts_size(&self) -> (usize, usize, usize) {
        (self.parts as usize, self.part_bytes as usize, self.longest as usize)
    }

    fn part(parts: &mut Vec<String>, text: String) {
        if !parts.contains(&text) {
            parts.push(text);
        }
    }

    fn walk<'q>(&mut self, q: &'q Query, parts: &mut Vec<String>, terms: &mut std::collections::HashMap<&'q str, u64>) {
        match q {
            Query::Term(t) => {
                Self::part(parts, t.clone());
                *terms.entry(t.as_str()).or_default() += 1;
            }
            Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => {
                Self::part(parts, crate::explain::render(q));
                self.pattern_leaves += 1;
                self.pattern_temp = self.pattern_temp.max(1);
            }
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => self.walk(inner, parts, terms),
            Query::Or(qs) if crate::explain::fuzzy_literal(qs).is_some() => {
                Self::part(parts, crate::explain::render(q));
                let n = leaves(q);
                self.pattern_leaves += n;
                self.pattern_temp = self.pattern_temp.max(n);
            }
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| self.walk(q, parts, terms)),
            Query::Not(_) | Query::All | Query::AnyTerm => {}
            Query::Phrase(ws) => {
                Self::part(parts, crate::explain::render(q));
                if !ws.is_empty() {
                    let s = crate::highlight::phrase_span(ws);
                    let _ = crate::highlight::for_each_witness(&s, &s, &mut |p| self.interval_walk(p));
                }
            }
            Query::Span(sp) => {
                Self::part(parts, crate::explain::render(q));
                let _ = crate::highlight::for_each_witness(sp, sp, &mut |p| self.interval_walk(p));
            }
        }
    }

    /// One interval walk, over the witness span `part`.
    fn interval_walk(&mut self, part: &Span) -> std::io::Result<()> {
        let slots = part.slot_queries();
        let (lists, fixed) = program(part);
        self.span_slots = self.span_slots.max(slots.len() as u64);
        self.span_leaves = self.span_leaves.max(slots.iter().map(|q| leaves(q)).sum());
        self.span_lists = self.span_lists.max(lists);
        // the program, the witness span (a clone of the part under it), the slot queries' list
        self.span_bytes = self.span_bytes.max(fixed + part.nodes() as u64 * 2 * size_of::<Span>() as u64 + slots.len() as u64 * 8);
        Ok(())
    }

    /// The matcher's spans and phrases, wherever they stand.
    fn matcher(&mut self, q: &Query) {
        match q {
            Query::Span(sp) => {
                let (lists, fixed) = program(sp);
                self.match_leaves = self.match_leaves.max(sp.slot_queries().iter().map(|q| leaves(q)).sum());
                self.match_lists = self.match_lists.max(lists);
                self.match_bytes = self.match_bytes.max(fixed);
            }
            Query::Phrase(_) => self.match_leaves = self.match_leaves.max(1),
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| self.matcher(q)),
            Query::Not(q) | Query::Unscored { inner: q, .. } | Query::Boost(q, _) => self.matcher(q),
            _ => {}
        }
    }
}

impl Shape {
    /// Every pattern leaf of `q`, wherever it stands.
    fn patterns(&mut self, q: &Query) {
        match q {
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| self.patterns(q)),
            Query::Not(q) | Query::Unscored { inner: q, .. } | Query::Boost(q, _) => self.patterns(q),
            Query::Span(sp) => sp.slot_queries().into_iter().for_each(|q| self.patterns(q)),
            q => self.pattern_heap = self.pattern_heap.max(pattern_heap(q)),
        }
    }
}

/// One compiled pattern and the state it builds as it tests terms (`Query::pattern`,
/// `Pattern::matches`): a regex's program and caches, under the `regex` crate's default limits
/// (`size_limit` 10 MiB, `dfa_size_limit` 2 MiB; counted twice over for its meta engine's other
/// caches); a fuzzy term's edit rows (`Edits`), one row of at most 2m + 1 cells per character
/// read of a term, and reading stops past L + m characters (no cell within m then), with the
/// characters and bytes read, grown; a prefix, wildcard or range's bytes (`glob` allocates
/// nothing).
fn pattern_heap(q: &Query) -> u64 {
    match q {
        Query::Regex(p) => 24 * (1 << 20) + 4 * p.len() as u64,
        Query::Fuzzy { term, distance, .. } => {
            let (l, m) = (term.chars().count() as u64, u64::from(*distance).min(u64::from(u32::MAX)));
            let read = l + m + 1;
            3 * (4 * read * (2 * m + 1) + 8 * read + 4 * read) + 8 * l + 256
        }
        Query::Prefix(t) | Query::Wildcard(t) => 3 * t.len() as u64 + 256,
        Query::Range { lower, upper } => 2 * (lower.as_ref().map_or(0, String::len) + upper.as_ref().map_or(0, String::len)) as u64 + 256,
        _ => 0,
    }
}

/// A span's program's heap (`Prog::heap`): per position, and fixed. One that doesn't compile is
/// never evaluated (the matcher refuses it when built; the walk marks nothing for it).
fn program(s: &Span) -> (u64, u64) {
    let mut n = 0;
    s.compile(&mut |_| {
        n += 1;
        n - 1
    })
    .map_or((0, 0), |p| p.heap())
}

/// A slot query's leaves: each appends a term's or a pattern's tokens.
fn leaves(q: &Query) -> u64 {
    match q {
        Query::Or(qs) | Query::And(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().map(leaves).sum(),
        Query::Unscored { inner, .. } | Query::Boost(inner, _) | Query::Not(inner) => leaves(inner),
        _ => 1,
    }
}

/// A hash table of `n` entries of `entry` bytes, as hashbrown sizes it: buckets a power of two
/// at most 7/8 full (4 or 8 for few), a control byte each plus a group's width. While it grows to
/// that, the table half its size is live too: 3/2 of this.
fn table(n: u64, entry: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let buckets = if n < 4 {
        4
    } else if n < 8 {
        8
    } else {
        (n * 8 / 7).next_power_of_two()
    };
    buckets * (entry + 1) + 16
}

/// A vector of `n` items of `size` grown by doubling: twice its items, three times as it moves.
fn grown(n: u64, size: usize) -> u64 {
    3 * (n + 4) * size as u64
}

/// The bound of one highlight that reads `bytes` bytes (`text` once tokenized: `tokenized_len`)
/// in `elements` elements with `a` over the queries of `shape`, with marks' tokens and terms kept
/// or not (`with_tokens`), and the caller's `then`; and the most the analyzer may yield, which
/// the placement holds it to. Where `Analyzer::most` shows no bound, the most is taken from the
/// budget (`budget` bytes): the largest the bound fits in, refused past it as the budget is.
pub(crate) fn bound(a: &Analyzer, shape: &Shape, bytes: usize, text: u64, elements: usize, with_tokens: bool, then: &Downstream, budget: u64) -> (u64, Most) {
    let cost = |m: &Most| cost(a, shape, bytes as u64, text, elements as u64, with_tokens, then, m);
    if let Some(m) = a.most(text, elements as u64) {
        return (cost(&m), m);
    }
    // the bound grows with the tokens: the most it allows within the budget, at least none
    let at = |k: u64| Most { tokens: cap(k), term_bytes: cap(k.saturating_mul(a.max_term_bytes().unwrap_or(1 << 10) as u64)), proven: false };
    let (mut lo, mut hi) = (0u64, text.max(1).saturating_mul(1 << 10));
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if cost(&at(mid)) <= budget { lo = mid } else { hi = mid - 1 }
    }
    let m = at(lo);
    (cost(&m), m)
}

/// The bound for `most`. Its phases, each the heap live at its peak (T tokens, D distinct terms
/// of E bytes, R marks of term and pattern parts, H their tokens kept):
/// - placement: the placed tokens (a vector capped at T, under twice T while it grows), the term
///   table and the terms' bytes, the elements, the analyzer's own buffers;
/// - matching: those, the terms by number, and the matcher's row (each term's positions, the
///   term sequence of up to 2T entries, a table of D) and its evaluation (each span's slot
///   lists and interval lists, a phrase's copied positions, a pattern);
/// - marking: those but the matcher's, the marker's row (each term's tokens), the parts, R raw
///   marks and their H tokens, and the walk's scratch (a pattern and its tokens; a span's slot
///   lists, matched tokens, node lists, intervals and program);
/// - finish: those, the R marks built and the scratch of their tokens;
/// - after: the marks, the parts, the tokens kept (and the placed ones they are copied from),
///   and what the caller builds from them.
#[allow(clippy::too_many_arguments)]
fn cost(a: &Analyzer, shape: &Shape, bytes: u64, text: u64, n: u64, with_tokens: bool, then: &Downstream, most: &Most) -> u64 {
    let (t, e) = (most.tokens as u64, most.term_bytes as u64);
    let d = t.min(e);
    let placed = 2 * t * size_of::<Placed>() as u64;
    let terms = table(d, size_of::<(Box<str>, u32)>() as u64) * 3 / 2 + e;
    let held = placed + terms;
    let place = held + n * size_of::<&str>() as u64 + a.transient(bytes, text, most);
    let names = d * size_of::<&str>() as u64;
    // Row::of_numbered: counts, each term's list (exact), the sequence (exact), the table (one
    // reservation of D entries)
    let row = 4 * d + d * size_of::<Vec<u32>>() as u64 + 4 * t + 2 * t * size_of::<&str>() as u64 + table(d, (size_of::<&str>() + size_of::<Vec<u32>>()) as u64);
    // Query::eval: a span's slot lists (each leaf's positions, grown, all kept) and its program's
    // lists; a phrase's copied first list; one pattern
    let eval = 3 * 4 * shape.match_leaves * t + shape.match_lists * t + shape.match_bytes + 4 * t + shape.pattern_heap;
    let matching = held + names + row + eval;
    // Row::of: counts, each term's tokens (exact)
    let marker = 4 * d + d * size_of::<Vec<u32>>() as u64 + 4 * t;
    let parts = grown(shape.parts, size_of::<String>()) + 2 * shape.part_bytes;
    let r = t * (shape.term_times + shape.pattern_leaves);
    let h = if with_tokens { r } else { 0 };
    let raw = grown(r, size_of::<RawMark>()) + grown(h, 4);
    let pattern = grown(shape.pattern_temp * t, 4) + shape.pattern_heap;
    // slot_lists: one slot's leaf tokens (grown), each slot's positions (exact, a leaf's tokens
    // each), every matched token (grown), the lists (grown); the program's node lists (an OR's
    // kids' intervals, grown); the intervals (grown); a pattern; the witness span and program
    let st = shape.span_leaves * t;
    let span = if shape.span_slots == 0 { 0 } else { grown(st, 4) + 4 * st + grown(st, 4) + grown(shape.span_slots, size_of::<Vec<u32>>()) + shape.span_lists * t + grown(t, 8) + shape.pattern_heap + shape.span_bytes };
    let marking = held + names + marker + parts + raw + pattern.max(span);
    let marks = r * (size_of::<Mark>() as u64 + 4);
    let finish = held + names + marker + parts + raw + marks + grown(h, 4);
    let tokens = if with_tokens { t * size_of::<(u32, Range<usize>)>() as u64 + placed } else { 0 };
    let after = marks + parts + tokens + then.fixed + then.per_token * t + then.per_mark * r;
    place.max(matching).max(marking).max(finish).max(after)
}

/// The cost of one mark the walk adds past the bound (a phrase or span part's), charged before
/// it is added: its raw mark (grown), the mark built from it and its part, and the caller's.
pub(crate) fn mark_charge(then: &Downstream) -> u64 {
    3 * size_of::<RawMark>() as u64 + size_of::<Mark>() as u64 + 4 + then.per_mark
}

/// The cost of one token a phrase or span mark holds, for a snippet's marks: its entry in the
/// walk's token list (grown) and in the finish's scratch (grown).
pub(crate) const HELD_CHARGE: u64 = 3 * 4 + 3 * 4;

/// The cost of one term copied into a mark (a snippet's): the string and its bytes, and the
/// caller's.
pub(crate) fn term_charge(len: usize, then: &Downstream) -> u64 {
    size_of::<String>() as u64 + len as u64 + then.per_term + then.per_term_byte * len as u64
}

use crate::highlight::{Mark, Placed, RawMark};
