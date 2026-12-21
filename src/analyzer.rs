//! Text to terms, the same way at index time and at query time. The host stores the analyzer's
//! text form (`Display` / `FromStr`) with its index, and `ANALYSIS_VERSION` next to it.

use std::fmt;
use std::io;
use std::ops::Range;
use std::str::FromStr;

use crate::analysis::{self, Accents, Chain, Filters, Tokenizer};
use crate::{PositionGaps, TextValue};

/// Bumped whenever any analyzer's output for any text changes, so a host that stored terms made by
/// another version can tell (and rebuild) instead of searching them with different terms.
pub const ANALYSIS_VERSION: u32 = 2;

/// How text becomes terms. Its text form (`FromStr`, `Display`) is what a host stores:
///
/// `<tokenizer> [<tokenizer's keys>] case=fold|preserve accents=fold|preserve|ascii
/// [stem=<language>] [stop=<language>,...] [stoplist=<words>] [mintoken=<n>]
/// maxtoken=<4..2692>|none [long=truncate|discard] [graphemes=retain|discard] [alnum_only=on]
/// [trim=on]` (the analysis spec's "Storage and format"; `src/analysis/form.rs`).
///
/// - `whitespace` splits on Unicode whitespace; its bare form's defaults are `case=preserve
///   accents=preserve maxtoken=none`, so text that is already terms stays as it is. Every other
///   tokenizer's defaults are TIN's: `case=fold accents=fold maxtoken=256`.
/// - `standard` splits into Unicode words (UAX #29) and keeps the graphemes between them that
///   `graphemes=` says (emoji by default).
/// - The filters run in this order: `trim`, case folding (per character), stopwords (`stop=`
///   lists and `stoplist=`, matched on the NFC form), with a stemmer NFC and stemming, accent
///   folding, `alnum_only`, `mintoken`, and the long-token policy (`long=`, at grapheme
///   boundaries). A token a filter drops leaves a gap a `preserve` field keeps.
#[derive(Clone)]
pub struct Analyzer {
    pub(crate) tok: Tokenizer,
    pub(crate) f: Filters,
}

impl Analyzer {
    pub fn whitespace() -> Analyzer {
        "whitespace".parse().expect("the bare whitespace form")
    }

    /// The terms of `text`, in order, repeats included. A row's length is how many there are.
    pub fn terms(&self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.for_each_term(text, |t| out.push(t.to_string()));
        out
    }

    /// Whether this changes characters (case or accents) at all, so a pattern must be normalized.
    pub(crate) fn folds(&self) -> bool {
        self.f.case_fold || self.f.accents != Accents::Preserve
    }

    /// `text` lowercased if this folds case.
    pub(crate) fn lower(&self, text: &str) -> String {
        let mut out = String::new();
        analysis::fold::fold_into(text, self.f.case_fold, false, &mut out);
        out
    }

    /// `text` with its characters as terms have them: lowercased and accents folded as configured.
    /// Nothing is split, dropped or stemmed, so this suits a query pattern, which names part of a term.
    pub(crate) fn normalize(&self, text: &str) -> String {
        let mut out = String::new();
        analysis::fold::fold_into(text, self.f.case_fold, self.f.accents == Accents::Fold, &mut out);
        if self.f.accents == Accents::Ascii {
            let mut ascii = String::new();
            analysis::ascii_fold::fold_into(&out, &mut ascii);
            return ascii;
        }
        out
    }

    pub(crate) fn for_each_term(&self, text: &str, mut f: impl FnMut(&str)) {
        self.for_each_term_at(text, |term, _| f(term))
    }

    /// Calls `f` with each term of `text`, in order, and the bytes of `text` its word takes up. A
    /// word that yields no term (a stopword) is skipped. A word split by `maxtoken` yields several
    /// terms: the first with the word's bytes, the others with an empty range at its end.
    pub(crate) fn for_each_term_at(&self, text: &str, mut f: impl FnMut(&str, Range<usize>)) {
        self.for_each_token(text, |term, span, _| f(term, span))
    }

    /// Calls `f` with each term of `text`, in order, the bytes of `text` its word takes up, and its
    /// position increment: 1 normally, 1 + the number of tokens dropped (stopwords) since the term
    /// before, 0 for a term at the previous one's position. Where terms go is `try_place`'s
    /// business. The builder, the matcher, the oracle and highlights all analyze through this.
    pub fn for_each_token(&self, text: &str, f: impl FnMut(&str, Range<usize>, u32)) {
        let mut chain = Chain::new(&self.f, f);
        match self.tok {
            Tokenizer::Standard => analysis::unicode::standard(text, self.f.graphemes, |w, span| chain.push(w, span)),
            Tokenizer::Whitespace => analysis::unicode::whitespace(text, |w, span| chain.push(w, span)),
            Tokenizer::Simple => analysis::words::simple(text, |w, span| chain.push(w, span)),
            Tokenizer::Literal => analysis::words::literal(text, |w, span| chain.push(w, span)),
            Tokenizer::Regex(ref p) => analysis::words::regex(text, p, |w, span| chain.push(w, span)),
            Tokenizer::SourceCode => analysis::words::source_code(text, |w, span| chain.push(w, span)),
            Tokenizer::ChineseCompatible { convert: None } => analysis::words::chinese_compatible(text, |w, span| chain.push(w, span)),
            #[cfg(feature = "chinese-convert")]
            Tokenizer::ChineseCompatible { convert: Some(mode) } => {
                let map = analysis::cjk::convert(text, mode);
                analysis::words::chinese_compatible(&map.text, |w, span| chain.push(w, map.source_of(span)))
            }
            #[cfg(not(feature = "chinese-convert"))]
            Tokenizer::ChineseCompatible { convert: Some(_) } => unreachable!("convert= is refused without chinese-convert"),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { lang, nfkc, reading, keep_ws } => {
                analysis::lindera::lindera(text, lang, nfkc, keep_ws, reading, |w, span| chain.push(w, span))
            }
            #[cfg(feature = "icu")]
            Tokenizer::Icu => analysis::cjk::icu(text, |w, span| chain.push(w, span)),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search, convert } => {
                let run = |text: &str, map: &dyn Fn(Range<usize>) -> Range<usize>, chain: &mut Chain<_>| {
                    analysis::cjk::jieba(text, search, |w, span, first| if search { chain.push_group(w, map(span), first) } else { chain.push(w, map(span)) })
                };
                match convert {
                    None => run(text, &|r| r, &mut chain),
                    #[cfg(feature = "chinese-convert")]
                    Some(mode) => {
                        let map = analysis::cjk::convert(text, mode);
                        run(&map.text, &|r| map.source_of(r), &mut chain)
                    }
                    #[cfg(not(feature = "chinese-convert"))]
                    Some(_) => unreachable!("convert= is refused without chinese-convert"),
                }
            }
            Tokenizer::Ngram { min, max, prefix_only } => {
                let map = analysis::ngram::SourceMap::fold(text, self.f.case_fold, self.f.accents);
                analysis::ngram::ngram(&map, min.into(), max.into(), prefix_only, |g, span, first| chain.push_gram(g, span, first))
            }
            Tokenizer::EdgeNgram { min, max, chars } => {
                analysis::ngram::edge_ngram(text, min.into(), max.into(), chars, |w, span, first| chain.push_stacked(w, span, first))
            }
        }
    }

    /// This analyzer without stemming, any stopword source, `mintoken` or the long-token policy
    /// (same tokenizer and folding): how query literals that TIN never stems (wildcards, fuzzy,
    /// ranges) are tokenized; a literal fragment is part of a term, so it is never dropped or cut.
    pub(crate) fn literal(&self) -> Analyzer {
        let mut f = Filters { max_token: None, min_token: 0, stem: None, ..self.without_stop().f };
        f.gather_stops();
        Analyzer { f, ..self.clone() }
    }

    /// This analyzer with every stopword source (`stop=`, `stoplist=`) off and nothing else changed:
    /// a query word that yields terms here but none from `self` was removed by stopwords alone (it
    /// drops out of the query, where a word removed by anything else matches nothing).
    pub(crate) fn without_stop(&self) -> Analyzer {
        let mut f = Filters { stop: Vec::new(), stoplist: Vec::new(), ..self.f.clone() };
        f.gather_stops();
        Analyzer { f, ..self.clone() }
    }

    /// Whether this emits several tokens at one position (`ngram`, `edge_ngram`, Jieba's search
    /// mode): synonym runs over such tokens are undefined.
    pub fn stacks(&self) -> bool {
        match self.tok {
            Tokenizer::Ngram { .. } | Tokenizer::EdgeNgram { .. } => true,
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search, .. } => search,
            _ => false,
        }
    }

    /// The most tokens one character of text can yield (1 unless this stacks tokens): `ngram`
    /// and `edge_ngram` emit up to `max - min + 1` grams per character.
    pub(crate) fn stack_width(&self) -> usize {
        match self.tok {
            Tokenizer::Ngram { min, max, .. } | Tokenizer::EdgeNgram { min, max, .. } => usize::from(max - min) + 1,
            // a word of n characters yields at most n - 1 two-character and n - 2 three-character
            // sub-words, and itself
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search: true, .. } => 3,
            _ => 1,
        }
    }

    /// The longest term in bytes, if `maxtoken` cuts longer ones.
    #[allow(dead_code)] // the host passes it as `TinqlOptions::index_max_token`
    pub(crate) fn max_token(&self) -> Option<usize> {
        self.f.max_token
    }

    /// The longest term this analyzer's emission path can produce (C14), which the analyzed-row
    /// writer and decoder both hold terms to: `max_token` where every term goes through
    /// `Chain::emit` (which cuts, truncates or drops a longer one); for `ngram`, 4 x `ngram_max`,
    /// since `push_gram` emits a gram of up to `ngram_max` characters of the folded value uncut,
    /// each at most 4 UTF-8 bytes; `None` for `edge_ngram` (`push_stacked` filters a prefix and
    /// never cuts it, and a filter can lengthen it) and for `maxtoken=none`.
    pub fn max_term_bytes(&self) -> Option<usize> {
        match self.tok {
            Tokenizer::Ngram { max, .. } => 4usize.checked_mul(usize::from(max)),
            Tokenizer::EdgeNgram { .. } => None,
            _ => self.f.max_token,
        }
    }

    /// The most tokens one byte of a value can yield, which bounds both a field's positions and
    /// its share of the row's span total (C16; `RowAnalyzer::position_bound`), following the
    /// emission path as `max_term_bytes` does; `None` where that can't be shown. Every
    /// tokenizer's words are disjoint, non-empty pieces of the value, and a word yields one
    /// increment (a term's, or a drop's), except:
    /// - a word `maxtoken` splits (`long=split`) yields a term per chunk, each at least one byte
    ///   of the word as filtered: folding at most doubles a word (`folding_at_most_doubles`), so 2
    ///   per byte; with a stemmer, a word of n bytes filters to at most c n + d bytes, and two
    ///   consecutive chunks hold at least maxtoken - 2 bytes (one alone may hold 1), so at most n
    ///   chunks where 2 (c + d) + 2 <= maxtoken (`STEMMED_BYTES`), else no bound;
    /// - `ngram` stacks up to `max - min + 1` grams on each character of the folded value, which
    ///   has at most 2 characters per byte;
    /// - `edge_ngram` stacks at most one prefix per character on a word: 1;
    /// - Jieba's search mode (jieba-rs `cut_for_search`) yields, for each word of the default
    ///   cut, n characters in b >= n bytes, the dictionary's 2-grams and 3-grams inside it, then
    ///   the word: at most (n - 1) + (n - 2) + 1 <= 2n tokens (one for n <= 2), holding at most
    ///   2b + 3b + b = 6b bytes (a character lies in at most two 2-grams and three 3-grams). The
    ///   group's increments are at most one, its terms one per token unsplit, so 2; split, each
    ///   token is a word of its own bytes for the chunk count, so 6 times the split bound;
    /// - Lindera segments the value, or under `nfkc=on` its NFKC form, along Mode::Normal's best
    ///   path, whose nodes are disjoint and each at least one character: its tokens are words of
    ///   that text, which NFKC makes at most `NFKC_BYTES` = 11 times longer. `reading_form=on`
    ///   swaps a known token for its dictionary reading, which may be longer: split, no bound
    ///   (unsplit, a token stays one term);
    /// - a conversion (`convert=`) rewrites the text through OpenCC's phrase tables, whose
    ///   longest expansion the crate doesn't expose: no bound (per byte of the value; per byte of
    ///   the converted text, `tokens_per_byte`).
    pub fn positions_per_byte(&self) -> Option<u64> {
        match self.converts() {
            true => None,
            false => self.tokens_per_byte(),
        }
    }

    /// Whether the tokenizer converts the text (`convert=`) before tokenizing it.
    fn converts(&self) -> bool {
        self.conversion().is_some()
    }

    fn conversion(&self) -> Option<analysis::cjk::Convert> {
        match self.tok {
            Tokenizer::ChineseCompatible { convert } => convert,
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { convert, .. } => convert,
            _ => None,
        }
    }

    /// The bytes of the text `for_each_token` tokenizes for `text`: under `convert=`, its
    /// conversion's (the conversion run as `for_each_token` runs it, only counted), else its own.
    pub(crate) fn tokenized_len(&self, text: &str) -> u64 {
        match self.conversion() {
            None => text.len() as u64,
            #[cfg(feature = "chinese-convert")]
            Some(mode) => analysis::cjk::converted_len(text, mode),
            #[cfg(not(feature = "chinese-convert"))]
            Some(_) => unreachable!("convert= is refused without chinese-convert"),
        }
    }

    /// At least `tokenized_len(text)`, without converting (fixes-fr6 M2: a highlight converts its
    /// value once, to tokenize it): under `convert=`, `CONVERT_BYTES` a byte, else its own.
    pub(crate) fn tokenized_bound(&self, text: &str) -> u64 {
        match self.conversion() {
            None => text.len() as u64,
            Some(_) => CONVERT_BYTES * text.len() as u64,
        }
    }

    /// `positions_per_byte` per byte of the text the tokenizer reads: under `convert=`, the
    /// converted text, which `for_each_token` tokenizes as the same tokenizer without `convert=`
    /// tokenizes its value, through the same filters, so the same bound holds over its bytes.
    pub(crate) fn tokens_per_byte(&self) -> Option<u64> {
        let splits = self.f.max_token.is_some() && self.f.long == analysis::Long::Split;
        let words = match (splits, self.f.stem) {
            (false, _) => Some(1),
            (true, None) => Some(2),
            (true, Some(i)) => {
                let (t, d) = analysis::lang::LANGUAGES[i].stem.map_or((0, 0), analysis::lang::Stem::growth);
                let (c, den) = stemmed_bytes(t);
                let max = self.f.max_token.map_or(0, |m| m as u64);
                (2 * (c + d * den) + 2 * den <= max * den).then_some(1)
            }
        };
        match self.tok {
            Tokenizer::Ngram { min, max, .. } => Some(2 * (u64::from(max - min) + 1)),
            Tokenizer::EdgeNgram { .. } => Some(1),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search: true, .. } if splits => words.map(|w| JIEBA_SEARCH_BYTES * w),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search: true, .. } => Some(JIEBA_SEARCH_TOKENS),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { reading: true, .. } if splits => None,
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { nfkc, .. } => words.map(|w| if nfkc { NFKC_BYTES * w } else { w }),
            _ => words,
        }
    }
}

/// Jieba's search mode, per byte of a word of the default cut: at most 2 tokens, holding at most
/// 6 bytes (`positions_per_byte`; `jieba_search_groups_within_their_bound` checks both per word).
#[cfg_attr(not(feature = "jieba"), allow(dead_code))]
const JIEBA_SEARCH_TOKENS: u64 = 2;
#[cfg_attr(not(feature = "jieba"), allow(dead_code))]
const JIEBA_SEARCH_BYTES: u64 = 6;

/// The most bytes OpenCC's conversion (`convert=`, any mode) makes of one byte of its value:
/// each piece converts to a dictionary value for its key, or to itself, through each of the
/// mode's maps in turn, so the ratio is the product over the maps of each one's largest value
/// over its key (`converts_within_their_bound`). PLACEHOLDER (fixes-fr6 M2): the dictionaries are
/// unscanned; phase 2's `fr6-tools/c2-scans.sh` pins the products (the largest known single entry
/// is about 2.25) before any GREEN claim.
const CONVERT_BYTES: u64 = 4;

/// The most bytes NFKC makes of one byte of a grapheme cluster (Lindera's `nfkc=on` rewrites the
/// value cluster by cluster). NFKC(g) = NFC(NFKD(g)) is no longer than NFKD(g): composing never
/// lengthens (`stemmed_bytes`). NFKD(g) is its scalars' own NFKD forms, reordered, and one
/// scalar's is at most 11 times its bytes (U+FDFA, 3 bytes, makes 33). `nfkc_bound_constants`
/// checks both over every scalar value.
#[cfg_attr(not(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko")), allow(dead_code))]
pub(crate) const NFKC_BYTES: u64 = 11;

/// A stemmed word's bytes, for `long=split`'s chunk count (`positions_per_byte`): a word of n
/// bytes leaves `Chain::filter` (case fold, NFC, stemmer, accent fold) with at most c n + d
/// bytes, c = STEMMED_BYTES + t = 4 + t, (t, d) the stemmer's `Stem::growth`. Why, with N the bytes of
/// the word's decomposition after the case fold:
/// - case fold, then NFC: composing never lengthens (each character NFC can leave, its own NFC,
///   is no longer than its NFD, so NFC(s) is no longer than NFD(s)), and a character's case fold, decomposed, is at
///   most FOLD_NFD = 3 times its bytes (U+0390: 2 bytes, 6 decomposed); so the stemmer's input z
///   has |z| <= N <= 3n;
/// - the stemmer writes z's characters, each at most once, and its literals, and adds at most
///   t |z| / 3 + d bytes (`Stem::growth`);
/// - the accent fold maps characters one by one (ASCII) or drops the decomposition's marks and
///   recomposes (Fold): a character of z becomes at most ASCII_FOLD = 4/3 times its
///   decomposition (U+247D: 3 bytes, "(10)"), a literal character no longer than it was.
/// So the output is at most 4/3 K + (N - K) + t N / 3 + d <= (4/3 + t/3) 3n + d bytes, K the
/// decomposed bytes of z's characters the stemmer kept. `stemmed_word_bound_constants` checks
/// the three ratios over every scalar value, `stemmers_grow_within_their_bound` the whole.
///
/// Split, those G <= c n + d bytes are at most n chunks where P = maxtoken - 2 >= 2 (c + d).
/// `long::split` packs whole clusters greedily, so a chunk may hold 1 byte, but two consecutive
/// chunks hold at least P: a chunk ends either because the next cluster doesn't fit, and the
/// next chunk starts with that cluster (together more than maxtoken bytes) or with a cut piece
/// of it (at least maxtoken - 3, a character being at most 4 bytes), or as such a cut piece,
/// before a chunk of at least 1. Pairing them off, k chunks hold G >= floor(k/2) P + (k mod 2),
/// which grows with k; were k >= n + 1, then for n odd G >= (n + 1) P / 2 >= (n + 1)(c + d) >
/// c n + d (c > 0), and for n even G >= n P / 2 + 1 >= n (c + d) + 1 > c n + d, each past the
/// bound. `split_chunks_stay_within_positions_per_byte` checks the pairs and the positions.
const FOLD_NFD: (u64, u64) = (3, 1);
const ASCII_FOLD: (u64, u64) = (4, 3);
const STEMMED_BYTES: (u64, u64) = (FOLD_NFD.0 * ASCII_FOLD.0, FOLD_NFD.1 * ASCII_FOLD.1);

/// c of `STEMMED_BYTES` for a stemmer adding t bytes per 3 of its input, as a fraction:
/// STEMMED_BYTES + t FOLD_NFD / 3.
pub(crate) fn stemmed_bytes(t: u64) -> (u64, u64) {
    let ((s, sd), (f, fd)) = (STEMMED_BYTES, FOLD_NFD);
    (s * 3 * fd + t * f * sd, 3 * sd * fd)
}

/// A position past the builder's limit (I21): a field's positions reach at most 2^32 - 2, so its
/// extent (past its last position) fits a u32. `try_place` refuses with it before narrowing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PositionOverflow;

/// The builder's position limit (I21; ruling P4): a position p is placed iff p < this. 2^32 - 1,
/// unless a test lowered it for its thread (`oracle::set_position_limit`).
pub(crate) fn position_limit() -> u64 {
    #[cfg(any(test, feature = "oracle"))]
    if let Some(n) = crate::oracle::limits().0 {
        return n;
    }
    u64::from(u32::MAX)
}

/// The builder's whole-row span limit (I21; ruling P4): a row's terms over all its fields, its
/// span total, is accepted iff at most this, the permutation `commit` sorts holding u32 indexes.
/// 2^32 - 1, unless a test lowered it (`oracle::set_span_limit`, `set_position_limit`).
pub(crate) fn span_limit() -> u64 {
    #[cfg(any(test, feature = "oracle"))]
    if let Some(n) = crate::oracle::limits().1 {
        return n;
    }
    u64::from(u32::MAX)
}

/// The limit on a row's distinct term bytes: each distinct term of each field counted once, its
/// bytes summed over the row's fields, at most this (2^32 - 1, unless a test lowered it:
/// `oracle::set_term_bytes_limit`). The builder holds each new term's bytes in its dictionary, and a
/// segment's lexicon is at most 4 GiB; so a row's distinct terms are bounded by one figure that the
/// analyzed-row writer, its reader and both builder paths check alike, and a section that
/// reconstructs more (each term sharing the whole term before) is refused before it is held.
pub(crate) fn term_bytes_limit() -> u64 {
    #[cfg(any(test, feature = "oracle"))]
    if let Some(n) = crate::oracle::term_bytes_limit() {
        return n;
    }
    u64::from(u32::MAX)
}

/// The most distinct terms a segment holds: 2^32 - 1 (term ids are u32s, `u32::MAX` none), unless
/// a test lowered it (`oracle::set_distinct_term_limit`), for both builder paths.
pub(crate) fn distinct_term_limit() -> u64 {
    #[cfg(any(test, feature = "oracle"))]
    if let Some(n) = crate::oracle::distinct_term_limit() {
        return n;
    }
    u64::from(u32::MAX)
}

/// The builder's limits in force on this thread: (position, span), each 2^32 - 1 unless a test
/// lowered it. A row whose `RowAnalyzer::position_bound` is at most both is within them without
/// analysis (C16, ruling P5): a position p is placed iff p < the first, a span total S accepted
/// iff S <= the second.
pub fn row_limits() -> (u64, u64) {
    (position_limit(), span_limit())
}

/// `limit` written as the plan states the default ("2^32 - 1"), or the lowered number.
pub(crate) fn limit_text(limit: u64) -> String {
    match limit {
        n if n == u64::from(u32::MAX) => "2^32 - 1".into(),
        n => n.to_string(),
    }
}

/// The largest position the limit allows, written as `limit_text` does.
fn last_position_text() -> String {
    match position_limit() {
        n if n == u64::from(u32::MAX) => "2^32 - 2".into(),
        n => n.saturating_sub(1).to_string(),
    }
}

/// `row-positions-over-limit` (InvalidData): what `try_field_tokens` raises for a
/// `PositionOverflow`, and `RowAnalyzer::check_row` for that or a span total past its limit.
pub(crate) fn positions_over_limit(what: String) -> io::Error {
    crate::refused(io::ErrorKind::InvalidData, "row-positions-over-limit", what, None)
}

/// The message of a `PositionOverflow`, for the error each boundary raises.
pub(crate) fn position_overflow_text() -> String {
    format!("a field's positions reach at most {}", last_position_text())
}

/// The position step of `try_place` (ruling P3): where a token goes after the one at `last` (-1
/// before the first), given its increment `inc` and whether it opens an array element after the
/// first (`opens`). `Collapse` places each term one after the last kept one, stacked ones
/// (increment 0) with it; `Preserve` adds every increment, and 99 more before an element after
/// the first. Refused at `limit` and past it, before narrowing.
fn next_position(last: i64, inc: u32, gaps: PositionGaps, opens: bool, limit: u64) -> Result<u32, PositionOverflow> {
    let next = last
        + match gaps {
            PositionGaps::Collapse => i64::from(inc.min(1)),
            PositionGaps::Preserve if opens => i64::from(inc) + 99,
            PositionGaps::Preserve => i64::from(inc),
        };
    u32::try_from(next).ok().filter(|&p| u64::from(p) < limit).ok_or(PositionOverflow)
}

/// Calls `f` with each term of `elements` (a field's value) and its position, as an index stores
/// it (`next_position`): `Collapse` places each term one after the last kept one (array elements
/// follow on), the first at 0; `Preserve` counts dropped tokens too (`for_each_token`'s increments)
/// and puts 100 positions between array elements. Stops at the first position past the builder's
/// limit and says so. The builder, the analyzed-row writer, the oracle, row rechecks and TIN all
/// place terms through this, so they can't disagree.
pub(crate) fn try_place(a: &Analyzer, gaps: PositionGaps, elements: &[&str], mut f: impl FnMut(&str, u32)) -> Result<(), PositionOverflow> {
    try_place_each(a, gaps, elements, |term, p, _, _| f(term, p))
}

/// `try_place` with each token's element and byte range in it (what highlights read).
pub(crate) fn try_place_each(a: &Analyzer, gaps: PositionGaps, elements: &[&str], mut f: impl FnMut(&str, u32, u32, Range<usize>)) -> Result<(), PositionOverflow> {
    let limit = position_limit();
    let mut last = -1i64; // the last term's position
    let mut over = false;
    for (k, text) in elements.iter().enumerate() {
        let mut first = true;
        a.for_each_token(text, |term, range, inc| {
            if over {
                return;
            }
            match next_position(last, inc, gaps, first && k > 0, limit) {
                Ok(p) => {
                    last = i64::from(p);
                    f(term, p, k as u32, range);
                }
                Err(PositionOverflow) => over = true,
            }
            first = false;
        });
        if over {
            return Err(PositionOverflow);
        }
    }
    Ok(())
}

/// Calls `f` with each term of a field's `value` and its position, as an index stores it
/// (`try_place`). A position past the builder's limit stops it: `row-positions-over-limit`
/// (InvalidData), after `f` has seen the terms before it.
pub fn try_field_tokens(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str, u32)) -> io::Result<()> {
    #[cfg(any(test, feature = "oracle"))]
    crate::oracle::count_field_tokenized();
    try_place(a, gaps, elements(&value), f).map_err(|PositionOverflow| positions_over_limit(position_overflow_text()))
}

/// Calls `f` with each term of a field's `value`, in order, for callers that use no positions
/// (rescoring): it places nothing, so it never fails. `gaps` changes no term.
pub fn field_terms(a: &Analyzer, _gaps: PositionGaps, value: TextValue, mut f: impl FnMut(&str)) {
    for text in elements(&value) {
        a.for_each_token(text, |term, _, _| f(term));
    }
}

/// A value's elements: one string, or an array's.
pub(crate) fn elements<'v>(value: &'v TextValue<'v>) -> &'v [&'v str] {
    match value {
        TextValue::One(t) => std::slice::from_ref(t),
        TextValue::Many(ts) => ts,
    }
}

impl Default for Analyzer {
    fn default() -> Analyzer {
        Analyzer { tok: Tokenizer::Standard, f: Filters::tin() }
    }
}

impl FromStr for Analyzer {
    type Err = io::Error;

    fn from_str(config: &str) -> io::Result<Analyzer> {
        analysis::form::parse(config)
    }
}

impl fmt::Display for Analyzer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        analysis::form::write(self, f)
    }
}

impl fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Analyzer({self})")
    }
}

impl PartialEq for Analyzer {
    fn eq(&self, o: &Self) -> bool {
        self.to_string() == o.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn an(config: &str) -> Analyzer {
        config.parse().unwrap()
    }

    #[test]
    fn whitespace_is_todays_tokenizer() {
        let a = Analyzer::whitespace();
        assert_eq!(a.terms("  Foo-bar  ( -x\tY "), ["Foo-bar", "(", "-x", "Y"]);
    }

    #[test]
    fn standard_examples() {
        let a = Analyzer::default();
        assert_eq!(a.terms("Café, naïve RÉSUMÉ!"), ["cafe", "naive", "resume"]);
        assert_eq!(a.terms("wi-fi l'amour"), ["wi", "fi", "l'amour"]);
        assert_eq!(a.terms("東京 タワー 🚀 ... "), ["東", "京", "タワー", "🚀"]);
        assert_eq!(a.terms("e\u{301}te\u{301}"), ["ete"]);
        assert!(a.terms("!!! ... ---").is_empty());
        let en = an("standard stem=english stop=english");
        assert_eq!(en.terms("The running dogs"), ["run", "dog"]);
        let fr = an("standard stem=french");
        assert_eq!(fr.terms("été"), fr.terms("Été"));
    }

    #[test]
    fn case_and_accent_switches() {
        assert_eq!(an("standard case=preserve").terms("Café"), ["Cafe"]);
        assert_eq!(an("standard case=preserve accents=preserve").terms("Café"), ["Café"]);
        assert_eq!(an("standard accents=preserve").terms("Café"), ["café"]);
        assert_eq!(an("whitespace case=fold accents=fold").terms("Café"), ["cafe"]);
        // folding is canonical: compatibility forms stay, and Hangul stays composed
        assert_eq!(Analyzer::default().terms("ｆｕｌｌ ﬁn ½ 한국어 が"), ["ｆｕｌｌ", "ﬁn", "½", "한국어", "か"]);
    }

    #[test]
    fn emoji_are_terms() {
        let a = Analyzer::default();
        assert_eq!(a.terms("I ❤️ 🍕 pizza"), ["i", "❤", "🍕", "pizza"]);
        assert_eq!(a.terms("👩\u{200d}💻 👍🏽 🇯🇵🇺🇸"), ["👩\u{200d}💻", "👍🏽", "🇯🇵", "🇺🇸"]);
        // a presentation emoji with a redundant selector is not an emoji form; text-style ones are
        assert_eq!(a.terms("⭐ ⭐\u{fe0f} ☕\u{fe0f} ©\u{fe0f} ® ™ #\u{fe0f}\u{20e3}"), ["⭐", "©", "®", "™", "#"]);
        // symbols that are not emoji, and emoji components alone, are not terms
        assert!(a.terms("℃ 𝄞 # * …").is_empty());
        // the whitespace tokenizer has no emoji rule: an emoji is part of its word
        assert_eq!(an("whitespace").terms("pizza🍕time"), ["pizza🍕time"]);
    }

    #[test]
    fn long_tokens_split() {
        let a = Analyzer::default();
        let lens = |t: &str| a.terms(t).iter().map(|t| t.len()).collect::<Vec<_>>();
        assert_eq!(lens(&"x".repeat(600)), [256, 256, 88]);
        assert_eq!(lens(&"x".repeat(256)), [256]);
        // split after folding (ü folds to u), and never inside a character
        assert_eq!(lens(&"ü".repeat(300)), [256, 44]);
        let w = an("whitespace case=fold accents=fold maxtoken=256");
        assert_eq!(w.terms(&"𝄞".repeat(65)).iter().map(|t| t.chars().count()).collect::<Vec<_>>(), [64, 1]);
        assert_eq!(an("standard maxtoken=4").terms("abcdefghij"), ["abcd", "efgh", "ij"]);
        assert!(an("whitespace").terms(&"x".repeat(5000)).len() == 1); // whitespace's default: no split
    }

    #[test]
    fn stemmer_needs_fold() {
        assert_eq!("standard case=preserve stem=english".parse::<Analyzer>().unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn text_form_round_trips() {
        for tok in ["standard", "whitespace"] {
            for case in ["", " case=fold", " case=preserve"] {
                for accents in ["", " accents=fold", " accents=preserve"] {
                    for extra in ["", " stem=english", " stop=french", " stem=german stop=german"] {
                        for max in ["", " maxtoken=4", " maxtoken=256", " maxtoken=2692", " maxtoken=none"] {
                            let form = format!("{tok}{case}{accents}{extra}{max}");
                            let Ok(a) = form.parse::<Analyzer>() else {
                                // refused only for a stemmer without case folding (whitespace's default)
                                let preserve = case == " case=preserve" || tok == "whitespace" && case.is_empty();
                                assert!(preserve && extra.contains("stem"), "{form}");
                                continue;
                            };
                            let canonical = a.to_string();
                            assert_eq!(canonical.parse::<Analyzer>().unwrap(), a, "{form}");
                            assert_eq!(canonical.parse::<Analyzer>().unwrap().to_string(), canonical, "{form}");
                        }
                    }
                }
            }
        }
        assert_eq!(Analyzer::default().to_string(), "standard case=fold accents=fold maxtoken=256");
        assert_eq!(Analyzer::whitespace().to_string(), "whitespace case=preserve accents=preserve maxtoken=none");
        for bad in ["", "fancy", "standard stem=klingon", "whitespace stem=english", "standard stop", "standard case=up",
            "standard maxtoken=3", "standard maxtoken=2693", "standard case=fold case=fold"] {
            assert_eq!(bad.parse::<Analyzer>().unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn whitespace_unchanged() {
        // whitespace splits on Unicode whitespace, as Lead and Python's str.split do, and changes
        // nothing else: on text whose words a space apart (the benchmark's corpora), as before
        let a = Analyzer::whitespace();
        for text in crate::oracle::corpus(2000, 7, 40).iter().map(String::as_str).chain(["Ünï Cödé\u{a0}x", "🍕\u{fe0f}"]) {
            assert_eq!(a.terms(text), text.split_whitespace().collect::<Vec<_>>());
        }
    }

    #[test]
    fn terms_come_with_the_bytes_of_their_words() {
        let at = |config: &str, text: &str| {
            let mut out = Vec::new();
            an(config).for_each_term_at(text, |term, span| out.push((term.to_string(), span)));
            out
        };
        let w = |term: &str, span: Range<usize>| (term.to_string(), span);
        assert_eq!(at("whitespace", "  Foo-bar  ( -x\tY "), [w("Foo-bar", 2..9), w("(", 11..12), w("-x", 13..15), w("Y", 16..17)]);
        assert_eq!(at("whitespace", "né\u{a0}e  東京"), [w("né", 0..3), w("e", 5..6), w("東京", 8..14)]);
        assert_eq!(at("standard", "Café, naïve RÉSUMÉ!"), [w("cafe", 0..5), w("naive", 7..13), w("resume", 14..22)]);
        assert_eq!(at("standard", "東京 タワー 🚀 e\u{301}te\u{301}"), [w("東", 0..3), w("京", 3..6), w("タワー", 7..16), w("🚀", 17..21), w("ete", 22..29)]);
        assert_eq!(at("standard stem=english stop=english", "The running dogs"), [w("run", 4..11), w("dog", 12..16)]);
        // lowercasing and folding change how many bytes a word takes; the range is of the word as written
        assert_eq!(at("standard", "İstanbul ﬁn Straße"), [w("istanbul", 0..9), w("ﬁn", 10..14), w("straße", 15..22)]);
        // a split word's first piece takes the word's bytes, the others an empty range at its end
        assert_eq!(at("standard maxtoken=4", "abcdefghij x"), [w("abcd", 0..10), w("efgh", 10..10), w("ij", 10..10), w("x", 11..12)]);
        // Whatever the text: ranges ascend without overlapping, and each non-empty one cuts out one
        // whole word and nothing else, which analyzes to the same first term alone.
        let texts = [
            "",
            " \t\n",
            "!!! ... ---",
            "  Foo-bar  ( -x\tY ",
            "wi-fi l'amour can't 3.14 1,000 a.b x:y foo_bar U.S.A.",
            "Café: wi-fi l'amour can't 3.14 1,000 a.b x:y foo_bar U.S.A.",
            "東京 タワー 🚀 e\u{301}te\u{301} ｆｕｌｌ ＷＩＤＴＨ ﬁn İstanbul Straße 👍🏽❤\u{fe0f}x",
            "The running dogs aren't here; they were RUNNING.",
            "Les étés français étaient là, où ça ?",
        ];
        for config in ["whitespace", "standard", "standard stem=english stop=english", "standard stem=french stop=french", "standard maxtoken=4"] {
            let a = an(config);
            for text in texts {
                let mut end = 0;
                a.for_each_term_at(text, |term, span| {
                    assert!(end <= span.start, "{config}: {span:?} in {text:?}");
                    end = span.end;
                    if span.is_empty() {
                        return;
                    }
                    let word = &text[span.clone()];
                    let terms = a.terms(word);
                    assert_eq!(terms.first().map(String::as_str), Some(term), "{config}: {span:?} in {text:?}");
                });
            }
        }
    }
}

#[cfg(test)]
mod positions {
    use super::*;
    use crate::{PositionGaps, TextValue};

    fn tokens(a: &Analyzer, text: &str) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        a.for_each_token(text, |t, _, inc| out.push((t.to_string(), inc)));
        out
    }

    fn placed(a: &Analyzer, gaps: PositionGaps, v: TextValue) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        try_field_tokens(a, gaps, v, |t, p| out.push((t.to_string(), p))).unwrap();
        out
    }

    fn own(v: &[(&str, u32)]) -> Vec<(String, u32)> {
        v.iter().map(|&(t, p)| (t.to_string(), p)).collect()
    }

    #[test]
    fn literal() {
        let a: Analyzer = "standard stem=english stop=english".parse().unwrap();
        assert_eq!(a.terms("the running"), ["run"]);
        let l = a.literal();
        assert_eq!(l.terms("The Running Café"), ["the", "running", "cafe"]);
        let long = "x".repeat(300);
        assert_eq!(l.terms(&long), [long.clone()]);
        assert_eq!(Analyzer::default().terms(&long).len(), 2, "the field's own analyzer still splits");
        assert_eq!(Analyzer::default().max_token(), Some(256));
        // every stopword source, mintoken and the long policy are off; folding stays
        let custom: Analyzer = "standard stop=english stoplist=cat mintoken=5 maxtoken=4 long=discard".parse().unwrap();
        assert_eq!(custom.literal().terms("The Cat abcdefgh"), ["the", "cat", "abcdefgh"]);
        // without_stop: stopwords back, stemming, mintoken and the long policy still on
        let w = custom.without_stop();
        assert_eq!(w.to_string(), "standard case=fold accents=fold mintoken=5 maxtoken=4 long=discard");
        assert!(w.terms("the cat").is_empty());
        let en: Analyzer = "standard stem=english stop=english".parse().unwrap();
        assert_eq!(en.without_stop().terms("the running"), ["the", "run"]);
    }

    #[test]
    fn normalize_follows_accents() {
        // query patterns are normalized as terms are folded
        let a: Analyzer = "standard case=preserve accents=ascii".parse().unwrap();
        assert!(a.folds());
        assert_eq!((a.normalize("ß"), a.normalize("ﬁ"), a.normalize("É")), ("ss".into(), "fi".into(), "E".into()));
        let d = Analyzer::default();
        assert_eq!((d.normalize("ΟΔΟΣ"), d.normalize("Été"), d.lower("Été")), ("οδοσ".into(), "ete".into(), "été".into()));
        assert_eq!(Analyzer::whitespace().max_token(), None);
    }

    #[test]
    fn increments() {
        let a: Analyzer = "standard stop=english".parse().unwrap();
        assert_eq!(tokens(&a, "the cat of the hat"), own(&[("cat", 2), ("hat", 3)]));
        assert_eq!(tokens(&a, "cat hat"), own(&[("cat", 1), ("hat", 1)]));
        // a word maxtoken splits is several tokens, one position each
        let m: Analyzer = "whitespace maxtoken=4".parse().unwrap();
        assert_eq!(tokens(&m, "abcdefgh ij"), own(&[("abcd", 1), ("efgh", 1), ("ij", 1)]));
        // the terms are today's, increments aside
        let terms: Vec<String> = tokens(&a, "the cat of the hat").into_iter().map(|t| t.0).collect();
        assert_eq!(terms, a.terms("the cat of the hat"));
    }

    /// I21 (ruling P4): the pure position step accepts a position below the limit (2^32 - 1 by
    /// default, so 2^32 - 2 is the last) and refuses the next, before narrowing, under both gap
    /// modes, with `Preserve`'s 99 more before an element after the first.
    #[test]
    fn place_position_limit() {
        use PositionGaps::{Collapse, Preserve};
        let limit = position_limit();
        assert_eq!(limit, u64::from(u32::MAX));
        let max = i64::from(u32::MAX);
        for gaps in [Collapse, Preserve] {
            assert_eq!(next_position(max - 2, 1, gaps, false, limit), Ok(u32::MAX - 1), "{gaps:?}");
            assert_eq!(next_position(max - 1, 1, gaps, false, limit), Err(PositionOverflow), "{gaps:?}");
            assert_eq!(next_position(max - 1, 0, gaps, false, limit), Ok(u32::MAX - 1), "{gaps:?}: a stacked token stays");
            assert_eq!(next_position(-1, 1, gaps, false, limit), Ok(0), "{gaps:?}: the first token");
        }
        assert_eq!(next_position(max - 101, 1, Preserve, true, limit), Ok(u32::MAX - 1));
        assert_eq!(next_position(max - 100, 1, Preserve, true, limit), Err(PositionOverflow));
        assert_eq!(next_position(max - 2, 1, Collapse, true, limit), Ok(u32::MAX - 1), "Collapse keeps no gap");
        // a dropped token's position counts under Preserve only
        assert_eq!(next_position(max - 3, 3, Preserve, false, limit), Err(PositionOverflow));
        assert_eq!(next_position(max - 3, 3, Collapse, false, limit), Ok(u32::MAX - 2));
        // the placement stops at a lowered limit, and says so
        crate::oracle::set_position_limit(3);
        let w = Analyzer::whitespace();
        let mut seen = Vec::new();
        assert_eq!(try_place(&w, Collapse, &["a b c d e"], |t, p| seen.push((t.to_string(), p))), Err(PositionOverflow));
        assert_eq!(seen, own(&[("a", 0), ("b", 1), ("c", 2)]));
        assert!(try_place(&w, Collapse, &["a b c"], |_, _| {}).is_ok());
        let e = try_field_tokens(&w, Collapse, TextValue::One("a b c d"), |_, _| {}).unwrap_err();
        assert_eq!((e.kind(), crate::diagnostic(&e).map(|d| d.to_string())), (io::ErrorKind::InvalidData, Some("a field's positions reach at most 2 (row-positions-over-limit)".into())));
        crate::oracle::set_position_limit(0);
        assert_eq!(position_limit(), u64::from(u32::MAX));
    }

    /// `Analyzer::most`'s premise for `ngram` (fixes-fr2 F2): its folded value (`SourceMap::fold`,
    /// cluster by cluster through `fold_into`) has at most one character per byte unless it folds
    /// to ASCII. ASCII text keeps its characters; otherwise `fold_into` writes each scalar's case
    /// fold (`to_lowercase`), or the base characters of the canonical decomposition of the
    /// cluster (case folded first or not), recomposed. A cluster's decomposition is its scalars'
    /// own, marks reordered, and composing never adds a character, so the count is at most the
    /// scalars' own counts, each checked here at most its bytes.
    #[test]
    fn folding_keeps_a_character_per_byte() {
        use unicode_normalization::char::is_combining_mark;
        use unicode_normalization::UnicodeNormalization;
        let mut buf = [0u8; 4];
        let bases = |cs: Vec<char>| cs.into_iter().nfd().filter(|c| !is_combining_mark(*c)).count();
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            let n = c.encode_utf8(&mut buf).len();
            let lower: Vec<char> = c.to_lowercase().collect();
            assert!(lower.len() <= n, "{c:?}: {} characters case folded", lower.len());
            assert!(bases(vec![c]) <= n, "{c:?}: {} base characters", bases(vec![c]));
            assert!(bases(lower.clone()) <= n, "{c:?}: {} base characters case folded", bases(lower));
        }
    }

    /// The emission-path facts `positions_per_byte` rests on, over every scalar value: folding
    /// a character (case, then accents as each mode does, or the plain path's one pass) yields at
    /// most 2 characters and 2 bytes per byte of it, so `ngram`'s folded value has at most 2
    /// characters per input byte and a word filtered without a stemmer at most 2 bytes per input
    /// byte (an `ngram` gram group or a split chunk is at least one character or byte of those).
    #[test]
    fn folding_at_most_doubles() {
        use crate::analysis::{ngram::SourceMap, Accents};
        let mut buf = [0u8; 4];
        let mut out = String::new();
        let mut tmp = String::new();
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            let s: &str = c.encode_utf8(&mut buf);
            for (case, accents) in [(true, Accents::Fold), (true, Accents::Preserve), (true, Accents::Ascii), (false, Accents::Fold), (false, Accents::Ascii)] {
                let chars = SourceMap::fold(s, case, accents).chars.len();
                assert!(chars <= 2 * s.len(), "{c:?} {case} {accents:?}: {chars} characters");
                // the plain path's one pass (`Chain::push`)
                if accents != Accents::Ascii {
                    crate::analysis::fold::fold_into(s, case, accents == Accents::Fold, &mut out);
                    assert!(out.len() <= 2 * s.len(), "{c:?} {case} {accents:?}: {} bytes in one pass", out.len());
                }
                // a word's filtering: case, then accents (`Chain::filter`)
                crate::analysis::fold::fold_into(s, case, false, &mut out);
                match accents {
                    Accents::Preserve => {}
                    Accents::Fold => {
                        crate::analysis::fold::fold_into(&out, false, true, &mut tmp);
                        std::mem::swap(&mut out, &mut tmp);
                    }
                    Accents::Ascii => {
                        crate::analysis::ascii_fold::fold_into(&out, &mut tmp);
                        std::mem::swap(&mut out, &mut tmp);
                    }
                }
                assert!(out.len() <= 2 * s.len(), "{c:?} {case} {accents:?}: {} bytes", out.len());
            }
        }
    }

    /// The facts `STEMMED_BYTES` rests on, over every scalar value: composing never lengthens
    /// (each character NFC can leave, its own NFC, is no longer than its NFD, so NFC(s) is no
    /// longer than NFD(s)); a
    /// character's case fold, decomposed, is at most `FOLD_NFD` times its bytes; the ASCII fold of
    /// one NFC can leave at most `ASCII_FOLD` times its decomposition's (Fold drops marks,
    /// Preserve keeps it, both at most 1); and no character a shipped stemmer writes grows under
    /// any accent fold.
    #[test]
    fn stemmed_word_bound_constants() {
        use unicode_normalization::char::is_combining_mark;
        use unicode_normalization::UnicodeNormalization;
        let nfd = |s: &str| s.nfd().map(char::len_utf8).sum::<usize>() as u64;
        let (mut fold_nfd, mut ascii) = ((0u64, 1u64), (0u64, 1u64)); // the largest ratios seen
        let more = |r: (u64, u64), n: u64, d: u64| if n * r.1 > r.0 * d { (n, d) } else { r };
        let mut out = String::new();
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            let len = c.len_utf8() as u64;
            let mut buf = [0u8; 4];
            let s: &str = c.encode_utf8(&mut buf);
            let d = nfd(s);
            let lower: String = c.to_lowercase().collect();
            fold_nfd = more(fold_nfd, nfd(&lower).max(d), len);
            // what the stemmer's input can hold: characters that are their own NFC (singletons
            // such as U+037E, 2 bytes, NFD ';', never are)
            if !s.nfc().eq(std::iter::once(c)) {
                continue;
            }
            assert!(len <= d, "{c:?}: composing lengthens");
            crate::analysis::ascii_fold::fold_into(s, &mut out);
            ascii = more(ascii, out.len() as u64, d);
            assert!(s.nfd().filter(|c| !is_combining_mark(*c)).map(char::len_utf8).sum::<usize>() as u64 <= d);
        }
        eprintln!("fold_nfd {fold_nfd:?} ascii {ascii:?}");
        assert!(fold_nfd.0 * FOLD_NFD.1 <= FOLD_NFD.0 * fold_nfd.1, "case fold and NFD: {fold_nfd:?}");
        assert!(ascii.0 * ASCII_FOLD.1 <= ASCII_FOLD.0 * ascii.1, "ASCII fold: {ascii:?}");
        for c in crate::analysis::lang::STEM_LITERALS.chars() {
            let mut buf = [0u8; 4];
            let s: &str = c.encode_utf8(&mut buf);
            crate::analysis::ascii_fold::fold_into(s, &mut out);
            assert!(out.len() <= s.len(), "{c:?}: ASCII fold");
            assert!(s.nfd().filter(|c| !is_combining_mark(*c)).map(char::len_utf8).sum::<usize>() <= s.len(), "{c:?}: Fold");
        }
    }

    /// Every shipped stemmer over adversarial words (its suffixes chained on stems, the words
    /// that grew most in a search over them, and random words over its letters) lengthens a word
    /// by at most its `Stem::growth`; and through the whole chain, a word of n bytes yields at
    /// most c n + d bytes (`STEMMED_BYTES`), so under the default maxtoken at most n chunks.
    #[test]
    fn stemmers_grow_within_their_bound() {
        use crate::analysis::lang::{ADVERSARIAL, LANGUAGES};
        let mut r = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r % n
        };
        let (mut seen, mut most) = (0usize, (0i64, String::new()));
        for l in LANGUAGES.iter().filter(|l| l.stem.is_some()) {
            let stem = l.stem.unwrap();
            let stemmer = stem.create();
            let (t, growth) = stem.growth();
            let (c, den) = stemmed_bytes(t);
            let words = ADVERSARIAL.iter().find(|(name, _)| *name == l.name).map_or(&[][..], |(_, w)| *w);
            assert!(!words.is_empty(), "{}: no adversarial words", l.name);
            let letters: Vec<char> = words.iter().flat_map(|w| w.chars()).chain('a'..='z').collect();
            let mut all: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            for _ in 0..20_000 {
                let n = 1 + next(24) as usize;
                all.push((0..n).map(|_| letters[next(letters.len() as u64) as usize]).collect());
            }
            for w in &all {
                let s = stemmer.stem(w);
                seen += 1;
                if s.len() as i64 - w.len() as i64 > most.0 {
                    most = (s.len() as i64 - w.len() as i64, format!("{} {w:?} -> {s:?}", l.name));
                }
                assert!(3 * s.len() as u64 <= (3 + t) * w.len() as u64 + 3 * growth, "{} {w:?} -> {s:?}: more than ({t}, {growth}) longer", l.name);
            }
            // the whole chain, unsplit, then split at the default maxtoken
            let whole: Analyzer = format!("standard stem={} maxtoken=none", l.name).parse().unwrap();
            let split: Analyzer = format!("standard stem={}", l.name).parse().unwrap();
            assert_eq!(split.positions_per_byte(), Some(1), "{}", l.name);
            for w in &all {
                let n = w.len() as u64;
                let mut bytes = 0u64;
                whole.for_each_token(w, |t, _, _| bytes += t.len() as u64);
                assert!(bytes * den <= c * n + growth * den, "{} {w:?}: {bytes} bytes", l.name);
                let mut chunks = 0u64;
                split.for_each_token(w, |_, _, _| chunks += 1);
                assert!(chunks <= n, "{} {w:?}: {chunks} chunks", l.name);
            }
        }
        eprintln!("{seen} words, most growth {most:?}");
    }

    /// `long=split` cutting words of multi-byte grapheme clusters (combining sequences, Hangul
    /// jamo, ZWJ and modifier emoji) at small maxtoken values and around each stemmer's
    /// threshold: the chunker keeps `STEMMED_BYTES`'s lemma (two consecutive chunks hold at least
    /// maxtoken - 2 bytes, one alone as little as 1), and through the whole chain a value's
    /// positions stay within its bytes times `positions_per_byte`.
    #[test]
    fn split_chunks_stay_within_positions_per_byte() {
        use crate::analysis::lang::LANGUAGES;
        let small = ["a", "ŉ", "և", "ᾷ", "İ", "ß"];
        let big = ["e\u{301}\u{302}\u{303}", "o\u{308}\u{308}\u{308}\u{308}", "\u{a960}\u{d7b0}\u{d7cb}", "\u{1100}\u{1100}\u{1161}\u{11a8}", "\u{a960}\u{a961}\u{d7b0}\u{d7b1}\u{d7cb}\u{d7cc}", "ΐ\u{301}\u{301}"];
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let mut values = Vec::new();
        for s in small {
            for b in big {
                for r in [1, 2, 3, 20] {
                    values.push(format!("{s}{b}").repeat(r));
                    values.push(format!("{b}{s}").repeat(r));
                }
            }
        }
        values.extend(big.iter().map(|b| format!("{b} {family} {b}{b} {}", [family; 4].join("\u{200d}"))));
        values.push("a👋🏽".repeat(8));
        // the lemma, on the chunker; "a" then an 8-byte cluster cut at 7 attains maxtoken - 2
        let chunks = |v: &str, max: usize| {
            let mut out = Vec::new();
            crate::analysis::long::split(v, max, |c| out.push(c.len()));
            out
        };
        assert_eq!(chunks("a👋🏽", 7), [1, 4, 4]);
        for v in &values {
            for max in 4..=48 {
                let c = chunks(v, max);
                assert!(c.iter().all(|&n| (1..=max).contains(&n)) && c.iter().sum::<usize>() == v.len(), "{v:?} at {max}: {c:?}");
                assert!(c.windows(2).all(|p| p[0] + p[1] + 2 >= max), "{v:?} at {max}: {c:?}");
            }
        }
        let positions = |a: &Analyzer, v: &str| {
            let mut p = 0u64;
            a.for_each_token(v, |_, _, inc| p += u64::from(inc));
            p
        };
        // unstemmed, every chunk is at least a byte of a word folding at most doubles: 2
        for accents in ["preserve", "fold"] {
            for m in 4..=12 {
                let a: Analyzer = format!("standard accents={accents} maxtoken={m}").parse().unwrap();
                assert_eq!(a.positions_per_byte(), Some(2));
                assert!(values.iter().all(|v| positions(&a, v) <= 2 * v.len() as u64), "accents={accents} maxtoken={m}");
            }
        }
        for l in LANGUAGES.iter().filter(|l| l.stem.is_some()) {
            let (t, d) = l.stem.unwrap().growth();
            // the smallest maxtoken with a bound: 2 (c + d) + 2, c = 4 + t
            let threshold = 10 + 2 * (t + d);
            let old = 7 + t + d;
            for accents in ["preserve", "fold"] {
                let at = |m: String| format!("standard stem={} accents={accents} maxtoken={m}", l.name).parse::<Analyzer>().unwrap();
                let whole = at("none".into());
                let unsplit: Vec<u64> = values.iter().map(|v| positions(&whole, v)).collect();
                let mut ms: Vec<u64> = (4..=12).chain(threshold - 2..=threshold + 2).chain([old - 1, old, old + 1]).collect();
                ms.sort_unstable();
                ms.dedup();
                for m in ms {
                    let a = at(m.to_string());
                    let Some(ppb) = a.positions_per_byte() else { continue };
                    let mut split = 0;
                    for (v, &u) in values.iter().zip(&unsplit) {
                        let p = positions(&a, v);
                        split += usize::from(p > u);
                        assert!(p <= v.len() as u64 * ppb, "{} accents={accents} maxtoken={m}: {v:?}, {} bytes, {p} positions", l.name, v.len());
                    }
                    assert!(split > 0, "{} accents={accents} maxtoken={m}: nothing split", l.name);
                }
                let ppb = |m: u64| at(m.to_string()).positions_per_byte();
                assert_eq!((ppb(threshold - 1), ppb(threshold)), (None, Some(1)), "{} accents={accents}: threshold {threshold}", l.name);
                assert_eq!(ppb(256), Some(1), "{} at the default maxtoken", l.name);
            }
        }
    }

    /// `tokenized_len` is the length of the text `convert` makes, which it counts without keeping:
    /// over several 4,000-byte chunks, mixed scripts and every conversion's form.
    #[cfg(feature = "chinese-convert")]
    /// fixes-fr6 M2: `tokenized_bound` is at least what each mode converts, over text of
    /// phrases each map rewrites and over text none does.
    #[cfg(feature = "chinese-convert")]
    #[test]
    fn converts_within_their_bound() {
        let texts = ["這是一個測試，漢字簡體與繁體。软件和軟體。U盘和隨身碟。", "abc 123 ...", "鼠标 内存 软件 硬盘 打印机 程序 网络 信息 数据库 服务器", "滑鼠 記憶體 軟體 硬碟 印表機 程式 網路 資訊 資料庫 伺服器"];
        for form in ["chinese_compatible convert=t2s", "chinese_compatible convert=s2t", "chinese_compatible convert=s2twp", "chinese_compatible convert=tw2sp", "chinese_compatible convert=tw2s", "chinese_compatible convert=s2tw"] {
            let a = form.parse::<Analyzer>().unwrap();
            for t in texts {
                let t = t.repeat(50);
                assert!(a.tokenized_len(&t) <= a.tokenized_bound(&t), "{form}: {} bytes convert to {}, past {}", t.len(), a.tokenized_len(&t), a.tokenized_bound(&t));
            }
        }
    }

    #[test]
    fn tokenized_len_is_the_converted_length() {
        let long = "這是一個測試，漢字簡體與繁體。".repeat(800);
        let texts = ["", "abc", "漢字簡體 繁體字", long.as_str(), "混合 mixed 文字 123 軟體 软件"];
        for form in ["chinese_compatible convert=t2s", "chinese_compatible convert=s2t", "chinese_compatible convert=s2twp", "chinese_compatible convert=tw2sp", "chinese_compatible convert=tw2s"] {
            let a = form.parse::<Analyzer>().unwrap();
            let mode = a.conversion().expect("a convert= form");
            for t in texts {
                assert_eq!(a.tokenized_len(t), analysis::cjk::convert(t, mode).text.len() as u64, "{form}: {} bytes", t.len());
            }
        }
        assert_eq!("chinese_compatible".parse::<Analyzer>().unwrap().tokenized_len("漢字"), 6);
    }

    #[test]
    fn positions_per_byte_follows_the_emission_path() {
        let ppb = |form: &str| form.parse::<Analyzer>().unwrap().positions_per_byte();
        assert_eq!(ppb("whitespace"), Some(1), "no maxtoken: a token per word");
        assert_eq!(ppb("standard long=truncate"), Some(1));
        assert_eq!(ppb("standard"), Some(2), "maxtoken splits");
        // a stemmed word of n bytes is at most (4 + t) n + d bytes, and two consecutive chunks
        // hold at least maxtoken - 2: one per byte where 2 (4 + t + d) + 2 <= maxtoken
        assert_eq!(ppb("standard stem=english"), Some(1), "stemmed, split at 256");
        assert_eq!(ppb("standard stem=greek"), Some(1), "Greek grows by at most 114 bytes");
        assert_eq!(ppb("standard stem=greek maxtoken=238"), Some(1));
        assert_eq!(ppb("standard stem=greek maxtoken=237"), None);
        assert_eq!(ppb("standard stem=french maxtoken=52"), Some(1), "French: at most 21 bytes");
        assert_eq!(ppb("standard stem=french maxtoken=51"), None);
        assert_eq!(ppb("standard stem=english maxtoken=20"), Some(1), "English: at most 5 bytes");
        assert_eq!(ppb("standard stem=english maxtoken=19"), None);
        assert_eq!(ppb("standard stem=arabic maxtoken=12"), Some(1), "Arabic: 1 byte per 3");
        assert_eq!(ppb("standard stem=arabic maxtoken=11"), None);
        assert_eq!(ppb("standard stem=german maxtoken=10"), Some(1), "German: no growth");
        assert_eq!(ppb("standard stem=german maxtoken=9"), None);
        assert_eq!(ppb("standard stem=english maxtoken=4"), None, "tiny chunks");
        assert_eq!(ppb("standard stem=english long=truncate"), Some(1));
        assert_eq!(ppb("standard stem=english maxtoken=none"), Some(1));
        assert_eq!(ppb("edge_ngram ngram=2,4"), Some(1));
        assert_eq!(ppb("ngram ngram=1,3"), Some(6));
        assert_eq!(ppb("ngram ngram=255,255"), Some(2));
        if cfg!(feature = "jieba") {
            assert_eq!(ppb("jieba"), Some(12), "search mode, split: 6 bytes of tokens per byte, each 2 chunks per byte");
            assert_eq!(ppb("jieba long=truncate"), Some(2), "search mode: 2 tokens per byte");
            assert_eq!(ppb("jieba maxtoken=none"), Some(2));
            assert_eq!(ppb("jieba stem=english"), Some(6), "a stemmed token: a chunk per byte at the default maxtoken");
            assert_eq!(ppb("jieba stem=english maxtoken=19"), None);
            assert_eq!(ppb("jieba search_mode=off"), Some(2));
        }
        // per byte of the converted text, the tokenizer's own bound (position_bound's preflight)
        let tpb = |form: &str| form.parse::<Analyzer>().unwrap().tokens_per_byte();
        if cfg!(feature = "chinese-convert") {
            assert_eq!(ppb("chinese_compatible convert=t2s"), None, "OpenCC's longest expansion is unknown");
            assert_eq!(tpb("chinese_compatible convert=t2s"), tpb("chinese_compatible"));
            assert_eq!(tpb("chinese_compatible convert=t2s long=truncate"), Some(1));
        }
        if cfg!(all(feature = "jieba", feature = "chinese-convert")) {
            assert_eq!((ppb("jieba convert=t2s"), ppb("jieba search_mode=off convert=s2twp")), (None, None));
            assert_eq!((tpb("jieba convert=t2s"), tpb("jieba search_mode=off convert=s2twp")), (Some(12), Some(2)));
        }
        for lang in [cfg!(feature = "lindera-ja").then_some("ja"), cfg!(feature = "lindera-ko").then_some("ko")].into_iter().flatten() {
            let ppb = |opts: &str| ppb(&format!("lindera_{lang} {opts}"));
            assert_eq!(ppb(""), Some(2), "{lang}: tokens are words of the value");
            assert_eq!(ppb("nfkc=on"), Some(22), "{lang}: NFKC makes at most 11 bytes of one");
            assert_eq!((ppb("long=truncate"), ppb("nfkc=on long=truncate")), (Some(1), Some(11)), "{lang}");
            assert_eq!(ppb("reading_form=on"), None, "{lang}: a reading can be longer than its token");
            assert_eq!(ppb("reading_form=on long=truncate"), Some(1), "{lang}");
            assert_eq!(ppb("stem=english nfkc=on"), Some(11), "{lang}");
        }
    }

    /// `NFKC_BYTES` over every scalar value: its NFKC is no longer than its NFKD, which is at
    /// most 11 times its bytes, and U+FDFA attains that.
    #[test]
    fn nfkc_bound_constants() {
        use unicode_normalization::UnicodeNormalization;
        let bytes = |i: &mut dyn Iterator<Item = char>| i.map(char::len_utf8).sum::<usize>() as u64;
        let mut most = (0u64, 1u64, '\0');
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            let mut buf = [0u8; 4];
            let s: &str = c.encode_utf8(&mut buf);
            let (kc, kd, len) = (bytes(&mut s.nfkc()), bytes(&mut s.nfkd()), s.len() as u64);
            assert!(kc <= kd, "{c:?}: NFKC {kc} bytes, NFKD {kd}");
            if kd * most.1 > most.0 * len {
                most = (kd, len, c);
            }
        }
        assert_eq!(most, (33, 3, '\u{fdfa}'));
        assert!(most.0 <= NFKC_BYTES * most.1 && (most.0 + most.1 - 1) / most.1 == NFKC_BYTES, "{most:?}");
    }

    /// Tokens and positions of `form` over `v`, each within `positions_per_byte` times its bytes.
    #[cfg(any(feature = "jieba", feature = "lindera-ja", feature = "lindera-ko"))]
    fn within_positions_per_byte(form: &str, values: &[String]) -> f64 {
        let a: Analyzer = form.parse().unwrap();
        let ppb = a.positions_per_byte().unwrap_or_else(|| panic!("{form}: no bound"));
        let mut most = 0f64;
        for v in values {
            let (mut tokens, mut positions) = (0u64, 0u64);
            a.for_each_token(v, |_, _, inc| {
                tokens += 1;
                positions += u64::from(inc);
            });
            let n = v.len() as u64;
            assert!(tokens.max(positions) <= ppb * n, "{form}: {n} bytes, {tokens} tokens, {positions} positions, bound {ppb} per byte: {v:?}");
            most = most.max(tokens.max(positions) as f64 / n.max(1) as f64);
        }
        most
    }

    /// Words of `vocab` in random order, about `bytes` long, `sep` after each.
    #[cfg(any(feature = "jieba", feature = "lindera-ja", feature = "lindera-ko"))]
    fn sentence(vocab: &[&str], sep: &str, bytes: usize, seed: u64) -> String {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut s = String::new();
        while s.len() < bytes {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push_str(vocab[(x % vocab.len() as u64) as usize]);
            s.push_str(sep);
        }
        s
    }

    /// Jieba's search mode: each word of the default cut holds its search tokens, at most
    /// `JIEBA_SEARCH_TOKENS` per character and `JIEBA_SEARCH_BYTES` bytes of them per byte; and
    /// through the whole chain, at small maxtoken values too, within `positions_per_byte`.
    #[cfg(feature = "jieba")]
    #[test]
    fn jieba_search_groups_within_their_bound() {
        const ZH: &[&str] = &[
            "中华人民共和国", "中华人民共和国中央人民政府", "全国人民代表大会常务委员会", "北京大学生命科学学院", "清华大学计算机科学与技术系", "搜索引擎", "全文检索",
            "数据库管理系统", "自然语言处理", "中国科学院计算技术研究所", "我们", "的", "了", "，", "。", " ", "a", "ŉŉŉŉ", "T恤", "1号店", "AT&T", "abcdefghijklmnop",
        ];
        let mut values: Vec<String> = ZH.iter().map(|w| w.to_string()).collect();
        values.extend((0..40).map(|i| sentence(ZH, "", 64 + 40 * i, i as u64 + 1)));
        values.extend((0..10).map(|i| sentence(ZH, " ", 300, i as u64 + 100)));
        let (mut tokens_per_char, mut bytes_per_byte) = (0f64, 0f64);
        for v in &values {
            let mut words = Vec::new();
            crate::analysis::cjk::jieba(v, false, |_, span, _| words.push(span));
            let mut search = Vec::new();
            crate::analysis::cjk::jieba(v, true, |_, span, _| search.push(span));
            for w in &words {
                let inside: Vec<_> = search.iter().filter(|t| w.start <= t.start && t.end <= w.end).collect();
                let (n, b) = (v[w.clone()].chars().count() as u64, w.len() as u64);
                let held: u64 = inside.iter().map(|t| t.len() as u64).sum();
                assert!(inside.len() as u64 <= (JIEBA_SEARCH_TOKENS * n).max(1), "{:?}: {} tokens", &v[w.clone()], inside.len());
                assert!(held <= JIEBA_SEARCH_BYTES * b, "{:?}: {held} bytes of tokens", &v[w.clone()]);
                tokens_per_char = tokens_per_char.max(inside.len() as f64 / n as f64);
                bytes_per_byte = bytes_per_byte.max(held as f64 / b as f64);
            }
            assert!(search.iter().all(|t| words.iter().any(|w| w.start <= t.start && t.end <= w.end)), "{v:?}: a search token outside the cut's words");
        }
        eprintln!("most per word: {tokens_per_char:.2} tokens per character, {bytes_per_byte:.2} bytes of tokens per byte");
        let mut forms = vec!["jieba".to_string(), "jieba long=truncate".into(), "jieba maxtoken=none".into(), "jieba stem=english".into()];
        forms.extend((4..=12).map(|m| format!("jieba maxtoken={m}")));
        for f in &forms {
            let most = within_positions_per_byte(f, &values);
            eprintln!("{f}: at most {most:.2} per byte");
        }
    }

    /// Lindera, with and without NFKC, over Japanese and Korean text, characters NFKC multiplies
    /// most (U+FDFA, the squared katakana words), unknown words long enough to split, and words
    /// folding doubles, at small maxtoken values too: within `positions_per_byte`.
    #[cfg(any(feature = "lindera-ja", feature = "lindera-ko"))]
    #[test]
    fn lindera_within_positions_per_byte() {
        const JA: &[&str] = &["東京", "大学", "研究", "日本語", "の", "は", "を", "です", "検索", "エンジン", "データベース", "全文", "索引", "形態素", "解析", "、", "。"];
        const KO: &[&str] = &["검색", "엔진", "데이터베이스", "전문", "색인", "형태소", "분석", "우리는", "한국어", "했다", "."];
        let odd = ["\u{fdfa}", "\u{3356}", "\u{3300}", "\u{1c4}", "\u{ff8a}\u{ff9f}", "ŉ", "e\u{301}\u{302}", "\u{fdfa} ", "ア", "a"];
        let mut values: Vec<String> = Vec::new();
        for o in odd {
            for r in [1, 2, 7, 100] {
                values.push(o.repeat(r));
            }
        }
        values.push(odd.concat().repeat(30));
        values.push("ア".repeat(120)); // 360 bytes: one unknown word, split at 256
        values.push("ŉ".repeat(200)); // 400 bytes, 600 folded
        for (lang, vocab, sep) in [(cfg!(feature = "lindera-ja").then_some("ja"), JA, ""), (cfg!(feature = "lindera-ko").then_some("ko"), KO, " ")] {
            let Some(lang) = lang else { continue };
            let mut values = values.clone();
            values.extend((0..20).map(|i| sentence(vocab, sep, 100 + 50 * i, i as u64 + 1)));
            let mut forms: Vec<String> = ["", "nfkc=on", "long=truncate", "nfkc=on long=truncate", "reading_form=on long=truncate", "nfkc=on reading_form=on maxtoken=none", "stem=english nfkc=on"].iter().map(|o| format!("lindera_{lang} {o}")).collect();
            forms.extend((4..=12).flat_map(|m| [format!("lindera_{lang} maxtoken={m}"), format!("lindera_{lang} nfkc=on maxtoken={m}")]));
            for f in &forms {
                let most = within_positions_per_byte(f, &values);
                eprintln!("{f}: at most {most:.2} per byte");
            }
        }
    }

    #[test]
    fn field_tokens_places() {
        let a: Analyzer = "standard stop=english".parse().unwrap();
        let one = TextValue::One("the cat of hat");
        assert_eq!(placed(&a, PositionGaps::Collapse, one), own(&[("cat", 0), ("hat", 1)]));
        assert_eq!(placed(&a, PositionGaps::Preserve, one), own(&[("cat", 1), ("hat", 3)]));
        let many = TextValue::Many(&["a b", "c"]);
        let w = Analyzer::whitespace();
        assert_eq!(placed(&w, PositionGaps::Collapse, many), own(&[("a", 0), ("b", 1), ("c", 2)]));
        assert_eq!(placed(&w, PositionGaps::Preserve, many), own(&[("a", 0), ("b", 1), ("c", 101)]));
        // Collapse over one string is today's stream: positions 0..len
        let t = "x y z y";
        let got: Vec<u32> = placed(&w, PositionGaps::Collapse, TextValue::One(t)).into_iter().map(|p| p.1).collect();
        assert_eq!(got, [0, 1, 2, 3]);
    }
}
