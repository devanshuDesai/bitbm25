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
//!
//! Every sum and product saturates (`S`), and a saturated value stays saturated through a
//! division (`ceil_div`): a bound that would pass u64::MAX is u64::MAX, past any budget, whatever
//! the inputs (a fuzzy distance of 4294967295, say).

use std::mem::size_of;
use std::num::Saturating;
use std::ops::Range;

use crate::analysis::{Long, Tokenizer};
use crate::span::Span;
use crate::{Analyzer, Query};

/// What a highlight's caller builds from its result, per unit, on top of the engine's own heap:
/// a merge, a rendering, a JSON tree, scores, fragments. Each a bound the caller derives.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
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
/// placement holds the value to both (a token past them is refused, its term numbered first, which
/// `bound` charges; a term past them is refused before it is stored), so the bound's own premises
/// hold however the analyzer behaves: as a bitbm25 bug where each was proved of the analyzer
/// (`tokens_proven`, `terms_proven`), as past the budget where it was taken from the budget.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Most {
    pub(crate) tokens: usize,
    pub(crate) term_bytes: usize,
    pub(crate) tokens_proven: bool,
    pub(crate) terms_proven: bool,
}

impl Most {
    /// No most (a caller that holds the analyzer to nothing).
    #[cfg(test)]
    pub(crate) const UNBOUNDED: Most = Most { tokens: usize::MAX, term_bytes: usize::MAX, tokens_proven: true, terms_proven: true };

    /// Whether the value is held to its budget as it is read (a most taken from the budget): a
    /// refusal there is the budget's, and what the highlight goes on to need is the bound of what
    /// it placed (`placed`).
    pub(crate) fn held(&self) -> bool {
        !(self.tokens_proven && self.terms_proven)
    }
}

/// Bytes and counts, saturating.
type S = Saturating<u64>;

const fn s(n: u64) -> S {
    Saturating(n)
}

fn size<T>() -> S {
    s(size_of::<T>() as u64)
}

/// `x / d` rounded up, saturated if `x` is.
fn ceil_div(x: S, d: u64) -> S {
    if x.0 == u64::MAX { x } else { s(x.0.div_ceil(d)) }
}

/// `x / d` rounded down, saturated if `x` is.
fn floor_div(x: S, d: u64) -> S {
    if x.0 == u64::MAX { x } else { s(x.0 / d) }
}

impl Analyzer {
    /// The most tokens and distinct-term bytes `text` bytes of tokenized text yield (the value
    /// read, or under `convert=` at least its conversion: `tokenized_bound`); None where that
    /// can't be shown.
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
        let (c, d, text, elements) = (s(c), s(d), s(text), s(elements));
        // W and H, H None for reading forms (their bytes unbounded); stacked grams: neither
        let (w, h): (Option<S>, Option<S>) = match self.tok {
            Tokenizer::Ngram { .. } | Tokenizer::EdgeNgram { .. } => (None, None),
            Tokenizer::Whitespace | Tokenizer::Simple => (Some(floor_div(text + elements, 2)), Some(text)),
            Tokenizer::Literal => (Some(elements), Some(text)),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search: true, .. } => (Some(s(2) * text), Some(s(6) * text)),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { reading: true, nfkc, .. } => (Some(if nfkc { s(11) * text } else { text }), None),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { nfkc: true, .. } => (Some(s(11) * text), Some(s(11) * text)),
            _ => (Some(text), Some(text)),
        };
        let split = match self.f.max_token {
            Some(m) if self.f.long == Long::Split => Some(m as u64),
            _ => None,
        };
        let mut tokens = self.tokens_per_byte().map(|k| s(k) * text);
        if let Tokenizer::Ngram { min, max, .. } = self.tok {
            // `max - min + 1` grams at each character of the folded value, which has at most one
            // character per byte, two under ASCII folding (`folding_keeps_a_character_per_byte`)
            tokens = Some(s(u64::from(max - min) + 1) * ngram_chars(self, text));
        }
        match (split, w, h) {
            // unsplit: W
            (None, Some(w), _) => tokens = Some(tokens.map_or(w, |k| k.min(w))),
            (Some(m), Some(w), Some(h)) => {
                // the filtered bytes of every token, times den
                let f = c * h + d * s(den) * w;
                let mut most = ceil_div(f, den);
                if m > 2 {
                    most = most.min(w + ceil_div(s(2) * f, (m - 2).saturating_mul(den)));
                }
                tokens = Some(tokens.map_or(most, |k| k.min(most)));
            }
            _ => {}
        }
        let tokens = tokens?;
        let words: Option<S> = match self.tok {
            Tokenizer::Ngram { .. } => None,
            Tokenizer::EdgeNgram { .. } => Some(s(self.stack_width() as u64) * text),
            _ => h,
        };
        let filtered = words.map(|w| ceil_div(c * w, den) + d * tokens);
        let cut = self.max_term_bytes().map(|m| s(m as u64) * tokens);
        let term_bytes = match (filtered, cut) {
            (Some(f), Some(m)) => f.min(m),
            (f, m) => f.or(m)?,
        };
        Some(Most { tokens: cap(tokens.0), term_bytes: cap(term_bytes.0), tokens_proven: true, terms_proven: true })
    }

    /// The analyzer's own heap while it runs over one element of at most `bytes` bytes (`text`
    /// tokenized), sized from the element and never from the tokens the placement keeps
    /// (fixes-fr6 C2: a tokenizer holds what it holds before its first token is placed):
    /// - its term buffers, each a word's filtered forms (at most c n + d bytes, `most`), a few at
    ///   once, for the longest word the tokenizer gives, as the filters hold it before the
    ///   long-token policy cuts it (fixes-fr6 C1; normalizing holds no more, `analysis::nf`): the
    ///   element's text, or for Lindera a sentence or a reading (`lindera_word`);
    /// - a copy or two of the text;
    /// - an `ngram` value's folded copy and character map (`map`, at most 2 characters a byte);
    /// - under `convert=`, OpenCC's converted copy, its map and its work (`convert_heap`);
    /// - Jieba's lists for the text it cuts (`JIEBA_CUT_HEAP`, `JIEBA_SEARCH_HEAP`);
    /// - Lindera's for one chunk, sentence and lattice (`lindera_heap`);
    /// - ICU4X's for a complex-script run (`ICU_HEAP`).
    ///
    /// `_most` is unused: nothing here grows with the placement's cap.
    fn transient(&self, bytes: S, text: S, _most: &Most) -> S {
        let (t, d) = self.f.stem.and_then(|i| crate::analysis::lang::LANGUAGES[i].stem).map_or((0, 0), crate::analysis::lang::Stem::growth);
        let (c, den) = crate::analyzer::stemmed_bytes(t);
        #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
        let longest = if let Tokenizer::Lindera { lang, nfkc, reading, .. } = self.tok { lindera_word(lang, nfkc, reading, bytes) } else { text.max(bytes) };
        #[cfg(not(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko")))]
        let longest = text.max(bytes);
        let word = ceil_div(s(c) * longest, den) + s(d);
        s(4) * word + s(3) * text + self.tokenizer_heap(bytes, text)
    }

    /// The tokenizer's own part of `transient`, past the filters' buffers and the text's copies:
    /// what `oracle::tokenizer_heap` gives the tests that hold each constant to a measured peak.
    pub(crate) fn tokenizer_heap(&self, bytes: S, text: S) -> S {
        match self.tok {
            Tokenizer::Ngram { .. } => map(ngram_chars(self, bytes)),
            Tokenizer::ChineseCompatible { convert: Some(_) } => convert_heap(bytes, text),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search, convert } => text * s(if search { JIEBA_SEARCH_HEAP } else { JIEBA_CUT_HEAP }) + if convert.is_some() { convert_heap(bytes, text) } else { s(0) },
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { lang, nfkc, reading, .. } => lindera_heap(lang, nfkc, reading, bytes),
            #[cfg(feature = "icu")]
            Tokenizer::Icu => s(ICU_HEAP) * bytes + s(ICU_FIXED),
            _ => s(0),
        }
    }
}

/// A rewritten text of `bytes` bytes and its character map (`analysis::ngram::SourceMap`: a
/// character a byte at most, 24 bytes each), both grown by doubling, so three times each at a
/// regrowth's peak.
fn map(bytes: S) -> S {
    s(3) * bytes * (s(1) + size::<(usize, Range<usize>)>())
}

/// OpenCC's work per byte of one chunk it converts (`analysis::cjk::convert_pieces`), each list
/// three times its entries at a regrowth's peak: its dictionaries' scratch, about 1 MB a chunk
/// (262 a byte of 4,000); its Jieba cut of the chunk, `JIEBA_CUT_HEAP`'s lists with K' prefix
/// words of its own dictionary (343 + 24 (K' + 1)); the pieces and their concatenation and each
/// piece's conversion (about 200). 2,048 holds K' up to 51; K' is 7 (`OPENCC_PREFIX_WORDS`), and
/// `tokenizer_heap_within_its_charge` holds the measured peak to it.
const OPENCC_CHUNK_HEAP: u64 = 2048;

/// K', the most words of OpenCC's own Jieba dictionary that are prefixes of the text at one
/// position, as scanned (fixes-fr6 C2: `fr6-tools/jiebastats.py` over opencc-jieba-rs 9dd99ec's
/// `dict_hans_hant.txt.zst`, logs/fr6-p2d-opencc-jiebastats.log): 7, at 百分之八十五點.
const OPENCC_PREFIX_WORDS: u64 = 7;
const _: () = assert!(OPENCC_CHUNK_HEAP >= 262 + 343 + 24 * (OPENCC_PREFIX_WORDS + 1) + 200, "OPENCC_CHUNK_HEAP under its derivation at the scanned K'");

/// Under `convert=`, OpenCC's heap over a value of `bytes` bytes that converts to `text`: the
/// converted copy, reserved at `bytes` and grown past it, and its character map
/// (`analysis::cjk::convert`, `map`), and its work on one chunk of at most `OPENCC_CHUNK` bytes.
fn convert_heap(bytes: S, text: S) -> S {
    bytes + map(text) + s(OPENCC_CHUNK_HEAP) * bytes.min(sz(crate::analysis::cjk::OPENCC_CHUNK))
}

/// The most dictionary words that are prefixes of the text at one position, in Jieba's
/// dictionary (jieba-rs 0.10.3 `src/data/dict.txt`): a position's DAG edges. The longest word
/// that starts there is a word and every other is its prefix, so this is the most words that are
/// prefixes of one word: 7 (加利福尼亚州立大学, 百分之十三点三), exact, scanned by
/// `fr6-tools/jiebastats.py` (`tests::dictionary_values_at_least_scanned`).
#[cfg(feature = "jieba")]
const JIEBA_PREFIX_WORDS: u64 = 7;

/// Jieba's own heap per byte of the text it cuts (jieba-rs 0.10.3 `Jieba::cut`, HMM on), its
/// lists reserved from the whole text and grown by doubling, so three times a list at a
/// regrowth's peak (L the text's bytes; a word, a token, a character each hold a byte at least):
/// - a block's words (`&str`, 16 bytes; L/2 reserved, at most L): 24 a byte;
/// - the tokens (`Token`, 48 bytes; L/2 reserved, at most L): 72;
/// - the route (`(f64, usize)`; L/2 reserved, at most L + 1): 24;
/// - the DAG: its edge array (8 bytes; 2L reserved, at most 32 MB, then K + 1 a character for K
///   prefix words, `JIEBA_PREFIX_WORDS`), start table and touched list (8 bytes a byte each):
///   16 + 24 (K + 1) + 48;
/// - the HMM context of a run (`hmm::HmmContext`: 4 `f64`, 5 states and a `(usize, char)` a
///   character, 53 bytes): 159, which the thread keeps past the call.
#[cfg(feature = "jieba")]
const JIEBA_CUT_HEAP: u64 = 24 + 72 + 24 + 16 + 24 * (JIEBA_PREFIX_WORDS + 1) + 48 + 159;

/// Jieba's search mode (`analysis::cjk::jieba`): the default cut it keeps (48 a byte) while
/// `cut_for_search` cuts again (`JIEBA_CUT_HEAP`), keeps that cut (48), and builds the search
/// tokens, at most 2 a character (a word's 2- and 3-grams and itself) reserved at the cut's and
/// grown by doubling (288 a byte at a regrowth's peak), with a word's character offsets (24).
#[cfg(feature = "jieba")]
const JIEBA_SEARCH_HEAP: u64 = 48 + JIEBA_CUT_HEAP + 48 + 288 + 24;

/// ICU4X's word segmenter's heap per byte of the value (icu_segmenter 2.3, auto mode), and once
/// (`ICU_FIXED`, a run's fixed scratch, inferred at about 756 bytes), each list three times its
/// entries at a regrowth's peak: a complex-script run copied whole (1 a byte: 3); its breaks and
/// their cache (`usize` each, at most one a byte: 2 x 24); the LSTM's scratch (108 bytes a
/// character of 3 bytes at least, 36 a byte: 108). 159, rounded up. Read from the crate, not
/// measured (fixes-fr6 C2): `tokenizer_heap_within_its_charge` holds the measured peak to it.
#[cfg(feature = "icu")]
const ICU_HEAP: u64 = 160;
#[cfg(feature = "icu")]
const ICU_FIXED: u64 = 4096;

/// Lindera's lattice (lindera-dictionary 6.2 `viterbi::Lattice`) per character of a sentence,
/// one a byte at most, its lists three times their entries at a regrowth's peak: the position's
/// edge slot (its header, 3 x `Vec<Edge>`, and the 16 edges reserved for it, exact, made once a
/// position and kept sentence to sentence), and its character data (3 x 16, `CharData`, which the
/// crate asserts is 16 bytes), character, dictionary code and categories (a `CategoryId` at most:
/// the BMP's are read from the dictionary's table, a character past it has DEFAULT's one).
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lattice_char() -> S {
    use lindera_dictionary::dictionary::character_definition::CategoryId;
    use lindera_dictionary::viterbi::Edge;
    s(3) * size::<Vec<Edge>>() + s(16) * size::<Edge>() + s(3) * (s(16) + size::<char>() + size::<u32>() + size::<CategoryId>())
}

/// What a Lindera dictionary decides of its heap, each scanned over its source by
/// `fr6-tools/dictstats.py` (`tests::dictionary_values_at_least_scanned`):
/// - `starts`, the most lattice edges that start at one position: P_max, the most dictionary
///   entries that are prefixes of one surface (the longest match there is a surface and every
///   match is its prefix), and U_max, the most unknown-word candidates of one character's
///   categories (each category's unk.def entries, for the grouped word and each length of its
///   char.def `LENGTH` ladder);
/// - `edges`, the most edges that start at a character c per byte of it, as a fraction: the
///   most over characters of (P(c) + U(c)) / len(c), P(c) the most entries that are prefixes of
///   one surface starting with c, U(c) c's categories' candidates;
/// - `details`, a known token's detail fields (its CSV's columns past the four Lindera reads,
///   24 bytes each, loaded by the reading form);
/// - `reading`, its longest reading in bytes, as stored (the field untrimmed).
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
struct LinderaDict {
    starts: u64,
    edges: (u64, u64),
    details: u64,
    reading: u64,
}

/// Each dictionary's `LinderaDict`, as scanned (the surfaces and readings that reach each):
/// - CC-CEDICT: P_max 5 (中國人民解放軍海軍), U_max 5; 4 edges a byte (`P`: 3 entries to PA部,
///   1 candidate); no reading form, so no token's details are loaded;
/// - IPADIC: P_max 35 (上田原: 上 20 entries, 上田 10, 上田原 5), U_max 21 (a hiragana: 7
///   entries, 3 lengths); 53/3 edges a byte (上: 35 and 18 candidates, 3 bytes); 13 columns, a
///   reading of 96 bytes (中央ＳＳ３０住友生命仙台中央ビル);
/// - ko-dic: P_max 61 (한다니까요: 한 30, 한다 12, 한다니 7, 한다니까 6, 한다니까요 6), U_max 4;
///   64/3 edges a byte (한: 61 and 3); 12 columns, a reading of 51 bytes.
///
/// A token's details are reserved at the larger of its own fields and the schema's custom field
/// count (lindera 6.2 `Token::ensure_details`), unknown words' from their unk.def rows: IPADIC's
/// schema has 13 fields and its unk.def rows 11 columns, ko-dic's 12 and 12, so `details` (the
/// lexicon's columns less 4) is the most for every row, known or unknown (fixes-fr6, the
/// controller's check of the review of 36698a0).
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera_dict(lang: crate::analysis::Lindera) -> LinderaDict {
    use crate::analysis::Lindera;
    match lang {
        #[cfg(feature = "lindera-zh")]
        Lindera::Zh => LinderaDict { starts: 5 + 5, edges: (4, 1), details: 0, reading: 0 },
        Lindera::Ja => LinderaDict { starts: 35 + 21, edges: (53, 3), details: 13 - 4, reading: 96 },
        Lindera::Ko => LinderaDict { starts: 61 + 4, edges: (64, 3), details: 12 - 4, reading: 51 },
    }
}

/// The bytes of text Lindera reads of a value of `bytes` bytes: under `nfkc=on` its NFKC form,
/// at most `NFKC_BYTES` a byte; else the value.
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera_read(nfkc: bool, bytes: S) -> S {
    if nfkc { s(crate::analyzer::NFKC_BYTES) * bytes } else { bytes }
}

/// The longest word Lindera gives a value of `bytes` bytes: a token lies within one sentence
/// (`analysis::lindera::SENTENCE_BYTES`), and a reading form is at most the dictionary's
/// longest reading.
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera_word(lang: crate::analysis::Lindera, nfkc: bool, reading: bool, bytes: S) -> S {
    let surface = lindera_read(nfkc, bytes).min(sz(crate::analysis::lindera::SENTENCE_BYTES));
    if reading { surface.max(s(lindera_dict(lang).reading)) } else { surface }
}

/// Lindera's own heap over a value of `bytes` bytes (`analysis::lindera`). All of it is within
/// one chunk of the text it reads (`lindera_read`), at most `CHUNK_BYTES`, its lattice released
/// past each chunk, and one sentence of it, at most `SENTENCE_BYTES`: n and m bytes, the least
/// of those and the text.
/// - under `nfkc=on`, the chunk's text and character map (`map`);
/// - the chunk's tokens, a character each at least, so n (`lindera::token::Token` each), grown
///   by doubling;
/// - a sentence's backtrace, its characters' and its end's (`(usize, WordId)` each), grown by
///   doubling;
/// - the lattice's positions, a sentence's characters and its end (`lattice_char`);
/// - its edges, past each position's 16: each sentence's are the edges its characters start
///   (`LinderaDict::edges` a byte), its start's and its end's, and a position keeps the most
///   any sentence of the chunk left at it, so the chunk's edges bound them all: n edges a byte,
///   and one more a sentence (at most a character each) and once (the start's, always at
///   position 0). A position holds at most twice its edges, and three times while it grows;
/// - a position's dictionary matches (`(u32, WordEntry)` each, `LinderaDict::starts` at most),
///   grown by doubling;
/// - under `reading_form=on`, a known token's details and its reading (`LinderaDict`), each
///   allocated at its length.
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera_heap(lang: crate::analysis::Lindera, nfkc: bool, reading: bool, bytes: S) -> S {
    use crate::analysis::lindera::{CHUNK_BYTES, SENTENCE_BYTES};
    use lindera_dictionary::viterbi::{Edge, WordEntry};
    let dict = lindera_dict(lang);
    let n = lindera_read(nfkc, bytes).min(sz(CHUNK_BYTES));
    let m = n.min(sz(SENTENCE_BYTES));
    let text = if nfkc { map(n) } else { s(0) };
    let tokens = s(3) * n * size::<lindera::token::Token<'static>>();
    let backtrace = s(3) * (m + s(1)) * size::<(usize, lindera::dictionary::WordId)>();
    let positions = (m + s(1)) * lattice_char();
    let edges = s(3) * size::<Edge>() * (ceil_div(n * s(dict.edges.0), dict.edges.1) + n + s(1));
    let matches = s(3) * s(dict.starts) * size::<(u32, WordEntry)>();
    let readings = if reading { n * (s(dict.details) * size::<std::borrow::Cow<'static, str>>() + s(dict.reading)) } else { s(0) };
    text + tokens + backtrace + positions + edges + matches + readings
}

/// The most characters an `ngram` analyzer's folded value has for `bytes` bytes: one a byte,
/// two under ASCII folding (`folding_keeps_a_character_per_byte`, `folding_at_most_doubles`).
fn ngram_chars(a: &Analyzer, bytes: S) -> S {
    if a.f.accents == crate::analysis::Accents::Ascii { s(2) * bytes } else { bytes }
}

fn cap(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// A query set's shape, as the marking walk sees it: what the bound needs of the queries.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shape {
    /// Distinct parts, and the bytes of their texts.
    parts: S,
    part_bytes: S,
    longest: S,
    /// The most times one term is a term part's leaf: a term's tokens are marked once each time.
    term_times: S,
    /// Pattern and fuzzy parts, each counted by its leaves: each leaf marks each token once at most.
    pattern_leaves: S,
    /// The most leaves one pattern or fuzzy part's walk appends (its temporary token list).
    pattern_temp: S,
    /// The most one compiled pattern other than a fuzzy term and its state take, of every such
    /// leaf the queries hold, and each fuzzy leaf's literal characters and distance, whose state
    /// depends on the longest term the value can hold (`pattern_heap`, `fuzzy_heap`); the
    /// matcher and the walk each use one pattern at a time.
    pattern_heap: S,
    fuzzy: Vec<(S, S)>,
    /// Over every interval walk of every phrase and span part: the most slot leaves and slots one
    /// has, its program's heap per position (`Prog::heap`), and its fixed bytes (the program's,
    /// the witness span's).
    span_leaves: S,
    span_slots: S,
    span_lists: S,
    span_bytes: S,
    /// For the matcher: over every span the queries hold, the most slot leaves, and its program's
    /// heap per position and fixed; a phrase copies one position list.
    match_leaves: S,
    match_lists: S,
    match_bytes: S,
    /// The parts, numbered as the walk first visits them (fixes-fr6 M3).
    pub(crate) numbered: Parts,
}

/// The queries' parts, numbered in the order the marking walk first visits them (fixes-fr6 M3):
/// their texts in that order, and the number of each part node in the order the walk visits the
/// nodes, every row the same, so `highlight::Walk` reads a node's number by its place, with no
/// rendering and no search a row.
#[derive(Clone, Debug, Default)]
pub(crate) struct Parts {
    pub(crate) texts: Vec<String>,
    pub(crate) ids: Vec<u32>,
}

/// The parts up to which a visited part's text is compared with each before it; past them, it is
/// looked up in a table of their texts, so numbering P parts costs O(P) lookups, not P^2 / 2
/// comparisons, while a query of a few parts builds no table.
const SCANNED_PARTS: usize = 16;

/// `Parts` as `Shape::of` numbers them, and past `SCANNED_PARTS` the table of their texts.
#[derive(Default)]
struct Numbering {
    parts: Parts,
    index: std::collections::HashMap<String, usize>,
}

impl Numbering {
    /// A part node of text `text` visited: its part's number, a new one for a new text.
    fn visit(&mut self, text: String) {
        let Parts { texts, ids } = &mut self.parts;
        let found = if texts.len() <= SCANNED_PARTS {
            texts.iter().position(|p| *p == text)
        } else {
            if self.index.is_empty() {
                self.index.extend(texts.iter().enumerate().map(|(i, t)| (t.clone(), i)));
            }
            self.index.get(text.as_str()).copied()
        };
        let id = match found {
            Some(i) => i,
            None => {
                if !self.index.is_empty() {
                    self.index.insert(text.clone(), texts.len());
                }
                texts.push(text);
                texts.len() - 1
            }
        };
        ids.push(id as u32);
    }
}

impl Shape {
    /// The shape of `qs`, walked as `highlight::Walk` walks them.
    pub(crate) fn of(qs: &[Query]) -> Shape {
        let mut s = Shape::default();
        let mut parts = Numbering::default();
        let mut terms: std::collections::HashMap<&str, S> = std::collections::HashMap::new();
        for q in qs {
            s.walk(q, &mut parts, &mut terms);
            s.matcher(q);
            s.patterns(q);
        }
        let texts = &parts.parts.texts;
        s.parts = sz(texts.len());
        s.part_bytes = texts.iter().map(|p| sz(p.len())).fold(S::default(), |a, b| a + b);
        s.longest = texts.iter().map(|p| sz(p.len())).max().unwrap_or_default();
        s.term_times = terms.values().copied().max().unwrap_or_default();
        s.numbered = parts.parts;
        s
    }

    pub(crate) fn parts_size(&self) -> (usize, usize, usize) {
        (cap(self.parts.0), cap(self.part_bytes.0), cap(self.longest.0))
    }

    fn walk<'q>(&mut self, q: &'q Query, parts: &mut Numbering, terms: &mut std::collections::HashMap<&'q str, S>) {
        match q {
            Query::Term(t) => {
                parts.visit(t.clone());
                *terms.entry(t.as_str()).or_default() += 1;
            }
            Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => {
                parts.visit(crate::explain::render(q));
                self.pattern_leaves += 1;
                self.pattern_temp = self.pattern_temp.max(s(1));
            }
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => self.walk(inner, parts, terms),
            Query::Or(qs) if crate::explain::fuzzy_literal(qs).is_some() => {
                parts.visit(crate::explain::render(q));
                let n = leaves(q);
                self.pattern_leaves += n;
                self.pattern_temp = self.pattern_temp.max(n);
            }
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| self.walk(q, parts, terms)),
            Query::Not(_) | Query::All | Query::AnyTerm => {}
            Query::Phrase(ws) => {
                parts.visit(crate::explain::render(q));
                if !ws.is_empty() {
                    let s = crate::highlight::phrase_span(ws);
                    let _ = crate::highlight::for_each_witness(&s, &s, &mut |p| self.interval_walk(p));
                }
            }
            Query::Span(sp) => {
                parts.visit(crate::explain::render(q));
                let _ = crate::highlight::for_each_witness(sp, sp, &mut |p| self.interval_walk(p));
            }
        }
    }

    /// One interval walk, over the witness span `part`.
    fn interval_walk(&mut self, part: &Span) -> std::io::Result<()> {
        let slots = part.slot_queries();
        let (lists, fixed) = program(part);
        self.span_slots = self.span_slots.max(sz(slots.len()));
        self.span_leaves = self.span_leaves.max(slots.iter().map(|q| leaves(q)).fold(S::default(), |a, b| a + b));
        self.span_lists = self.span_lists.max(lists);
        // the program, the witness span (a clone of the part under it), the slot queries' list
        self.span_bytes = self.span_bytes.max(fixed + sz(part.nodes()) * s(2) * size::<Span>() + sz(slots.len()) * s(8));
        Ok(())
    }

    /// The matcher's spans and phrases, wherever they stand.
    fn matcher(&mut self, q: &Query) {
        match q {
            Query::Span(sp) => {
                let (lists, fixed) = program(sp);
                self.match_leaves = self.match_leaves.max(sp.slot_queries().iter().map(|q| leaves(q)).fold(S::default(), |a, b| a + b));
                self.match_lists = self.match_lists.max(lists);
                self.match_bytes = self.match_bytes.max(fixed);
            }
            Query::Phrase(_) => self.match_leaves = self.match_leaves.max(s(1)),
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
            Query::Fuzzy { term, distance, .. } => self.fuzzy.push((sz(term.chars().count()), s(u64::from(*distance)))),
            q => self.pattern_heap = self.pattern_heap.max(pattern_heap(q)),
        }
    }

    /// The most one pattern and its state take, for a value whose terms are at most `longest`
    /// bytes.
    fn pattern(&self, longest: S) -> S {
        self.fuzzy.iter().map(|&(l, m)| fuzzy_heap(l, m, longest)).fold(self.pattern_heap, S::max)
    }
}

/// One compiled pattern and the state it builds as it tests terms (`Query::pattern`,
/// `Pattern::matches`), a fuzzy term's aside (`fuzzy_heap`): a regex's program and caches, under
/// the `regex` crate's default limits (`size_limit` 10 MiB, `dfa_size_limit` 2 MiB; counted twice
/// over for its meta engine's other caches); a prefix, wildcard or range's bytes (`glob`
/// allocates nothing).
fn pattern_heap(q: &Query) -> S {
    match q {
        Query::Regex(p) => s(24 << 20) + s(4) * sz(p.len()),
        Query::Prefix(t) | Query::Wildcard(t) => s(3) * sz(t.len()) + s(256),
        Query::Range { lower, upper } => s(2) * (sz(lower.as_ref().map_or(0, String::len)) + sz(upper.as_ref().map_or(0, String::len))) + s(256),
        _ => s(0),
    }
}

/// A fuzzy term's state (`Edits`) for a literal of `l` characters at distance `m`, testing terms
/// of at most `longest` bytes: a row holds the cells within m of its diagonal that the literal's
/// l + 1 columns have, at most min(2m + 1, l + 1); a term is read to at most min(l + m, its
/// characters) characters (one longer by more than m is refused by its length alone), and its
/// rows are kept only while a row's most cells times its rows fit `MAX_EDIT_CELLS`, past which it
/// is tested alone in three rows of l + 1; each kept row with its character (4 bytes), its bytes
/// (at most 4) and its start (8); grown; and the literal's characters.
fn fuzzy_heap(l: S, m: S, longest: S) -> S {
    let cells = s(crate::query::MAX_EDIT_CELLS);
    let width = (s(2) * m + s(1)).min(l + s(1));
    let read = (l + m).min(longest) + s(1);
    let kept = (width * read).min(cells);
    let rows = read.min(s(cells.0 / width.0));
    s(3) * (s(4) * kept + s(16) * rows) + s(12) * (l + s(1)) + s(8) * l + s(256)
}

/// A span's program's heap (`Prog::heap`): per position, and fixed. One that doesn't compile is
/// never evaluated (the matcher refuses it when built; the walk marks nothing for it).
fn program(span: &Span) -> (S, S) {
    let mut n = 0;
    span.compile(&mut |_| {
        n += 1;
        n - 1
    })
    .map_or((s(0), s(0)), |p| {
        let (per, fixed) = p.heap();
        (s(per), s(fixed))
    })
}

/// A slot query's leaves: each appends a term's or a pattern's tokens.
fn leaves(q: &Query) -> S {
    match q {
        Query::Or(qs) | Query::And(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().map(leaves).fold(S::default(), |a, b| a + b),
        Query::Unscored { inner, .. } | Query::Boost(inner, _) | Query::Not(inner) => leaves(inner),
        _ => s(1),
    }
}

fn sz(n: usize) -> S {
    s(n as u64)
}

/// A hash table of `n` entries of `entry` bytes, as hashbrown sizes it: buckets a power of two
/// at most 7/8 full (4 or 8 for few), a control byte each plus a group's width. While it grows to
/// that, the table half its size is live too: 3/2 of this.
fn table(n: S, entry: S) -> S {
    if n.0 == 0 {
        return s(0);
    }
    let buckets = if n.0 < 4 {
        s(4)
    } else if n.0 < 8 {
        s(8)
    } else {
        s(floor_div(n * s(8), 7).0.checked_next_power_of_two().unwrap_or(u64::MAX))
    };
    buckets * (entry + s(1)) + s(16)
}

/// A vector of `n` items of `size` bytes grown by doubling: twice its items, three times as it
/// moves.
fn grown(n: S, size: S) -> S {
    s(3) * (n + s(4)) * size
}

/// The bound of one highlight that reads `bytes` bytes (`text` at least once tokenized:
/// `tokenized_bound`)
/// in `elements` elements with `a` over the queries of `shape`, with marks' tokens and terms kept
/// or not (`with_tokens`), and the caller's `then`; and the most the analyzer may yield, which
/// the placement holds it to.
/// Where `Analyzer::most`'s worst case fits the budget (`budget` bytes), its bound. Where it
/// passes it, or no worst case is shown, the value is held to the budget as it is read (fixes-fr3
/// I1): the most is the most tokens whose bound fits the budget, over the proven distinct terms'
/// bytes (or, with none proven, a term of at most `max_term_bytes` a token, 1 KiB without one), and
/// the analyzer's buffers as its worst case has them; a value whose tokens pass it is refused as
/// the budget is, as they come. A worst case counts a token a byte or so, where English text has
/// one in six, so this serves the documents of a few megabytes that the worst case refuses.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bound(a: &Analyzer, shape: &Shape, bytes: usize, text: u64, elements: usize, with_tokens: bool, then: &Downstream, budget: u64) -> (u64, Most) {
    let worst = a.most(text, elements as u64);
    let cost = |m: &Most| cost(a, shape, sz(bytes), s(text), sz(elements), with_tokens, then, m, &worst.unwrap_or(*m)).0;
    if let Some(w) = worst {
        let need = cost(&w);
        if need <= budget {
            return (need, w);
        }
    }
    // the bound grows with the tokens: the most it allows within the budget, at least none
    let at = |k: u64| match worst {
        Some(w) => Most { tokens: cap(k), term_bytes: w.term_bytes, tokens_proven: false, terms_proven: true },
        None => Most { tokens: cap(k), term_bytes: cap(k.saturating_mul(a.max_term_bytes().unwrap_or(1 << 10) as u64)), tokens_proven: false, terms_proven: false },
    };
    let (mut lo, mut hi) = (0u64, worst.map_or(text.max(1).saturating_mul(1 << 10), |w| w.tokens as u64));
    // The token past the most is refused after its term is numbered, so a most is charged as a
    // token more: its term table can hold one term more, and grow to twice its buckets while it
    // moves (fixes-fr4). Its bytes are within `term_bytes`, tested before the term is copied.
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if cost(&at(mid + 1)) <= budget { lo = mid } else { hi = mid - 1 }
    }
    (cost(&at(lo + 1)), at(lo))
}

/// The bound of a value held to its budget as it was read (`Most::held`), once placed: `tokens`
/// tokens holding `term_bytes` bytes of distinct terms, the analyzer's buffers as `held` counted
/// them. The rest of the highlight is a function of what was placed, so it is held to this, which
/// is at most `held`'s bound (the bound grows with both), and what the budget leaves past it is
/// the marks' (fixes-fr3 I1).
#[allow(clippy::too_many_arguments)]
pub(crate) fn placed(a: &Analyzer, shape: &Shape, bytes: usize, text: u64, elements: usize, with_tokens: bool, then: &Downstream, held: &Most, tokens: usize, term_bytes: usize) -> u64 {
    let buffers = a.most(text, elements as u64).unwrap_or(*held);
    cost(a, shape, sz(bytes), s(text), sz(elements), with_tokens, then, &Most { tokens, term_bytes, ..*held }, &buffers).0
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
///
/// The analyzer's own buffers are counted for the most `buffers` (its worst case, where it has
/// one: they hold words the placement never sees, dropped or split).
#[allow(clippy::too_many_arguments)]
fn cost(a: &Analyzer, shape: &Shape, bytes: S, text: S, n: S, with_tokens: bool, then: &Downstream, most: &Most, buffers: &Most) -> S {
    let (t, e) = (s(most.tokens as u64), s(most.term_bytes as u64));
    let d = t.min(e);
    let placed = s(2) * t * size::<Placed>();
    let terms = floor_div(table(d, size::<(Box<str>, u32)>()) * s(3), 2) + e;
    let held = placed + terms;
    let place = held + n * size::<&str>() + a.transient(bytes, text, buffers);
    let names = d * size::<&str>();
    // one pattern, testing terms of at most `max_term_bytes`, and of at most every distinct
    // term's bytes together
    let pattern_heap = shape.pattern(a.max_term_bytes().map_or(e, |m| e.min(sz(m))));
    // Row::of_numbered: counts, each term's list (exact), the sequence (exact), the table (one
    // reservation of D entries)
    let row = s(4) * d + d * size::<Vec<u32>>() + s(4) * t + s(2) * t * size::<&str>() + table(d, size::<&str>() + size::<Vec<u32>>());
    // Query::eval: a span's slot lists (each leaf's positions, grown, all kept) and its program's
    // lists; a phrase's copied first list; one pattern
    let eval = s(3 * 4) * shape.match_leaves * t + shape.match_lists * t + shape.match_bytes + s(4) * t + pattern_heap;
    let matching = held + names + row + eval;
    // Row::of: counts, each term's tokens (exact)
    let marker = s(4) * d + d * size::<Vec<u32>>() + s(4) * t;
    let parts = grown(shape.parts, size::<String>()) + s(2) * shape.part_bytes;
    let r = t * (shape.term_times + shape.pattern_leaves);
    let h = if with_tokens { r } else { s(0) };
    let raw = grown(r, size::<RawMark>()) + grown(h, s(4));
    let pattern = grown(shape.pattern_temp * t, s(4)) + pattern_heap;
    // slot_lists: one slot's leaf tokens (grown), each slot's positions (exact, a leaf's tokens
    // each), every matched token (grown), the lists (grown); the program's node lists (an OR's
    // kids' intervals, grown); the intervals (grown); a pattern; the witness span and program
    let st = shape.span_leaves * t;
    let span = if shape.span_slots.0 == 0 { s(0) } else { grown(st, s(4)) + s(4) * st + grown(st, s(4)) + grown(shape.span_slots, size::<Vec<u32>>()) + shape.span_lists * t + grown(t, s(8)) + pattern_heap + shape.span_bytes };
    let marking = held + names + marker + parts + raw + pattern.max(span);
    let marks = r * (size::<Mark>() + s(4));
    let finish = held + names + marker + parts + raw + marks + grown(h, s(4));
    let tokens = if with_tokens { t * size::<(u32, Range<usize>)>() + placed } else { s(0) };
    let after = marks + parts + tokens + s(then.fixed) + s(then.per_token) * t + s(then.per_mark) * r;
    place.max(matching).max(marking).max(finish).max(after)
}

/// The cost of one mark the walk adds past the bound (a phrase or span part's), charged before
/// it is added: its raw mark (grown), the mark built from it and its part, and the caller's.
pub(crate) fn mark_charge(then: &Downstream) -> u64 {
    (s(3) * size::<RawMark>() + size::<Mark>() + s(4) + s(then.per_mark)).0
}

/// The cost of one token a phrase or span mark holds, for a snippet's marks: its entry in the
/// walk's token list (grown) and in the finish's scratch (grown).
pub(crate) const HELD_CHARGE: u64 = 3 * 4 + 3 * 4;

/// The cost of `n` terms of `bytes` in all copied into marks (a snippet's): each string and its
/// bytes, and the caller's. The sum of each term's cost (`terms_charge(1, len, then)`): every
/// operation saturates, so either is the exact cost, or `u64::MAX` past it.
pub(crate) fn terms_charge(n: usize, bytes: usize, then: &Downstream) -> u64 {
    (sz(n) * (size::<String>() + s(then.per_term)) + sz(bytes) * (s(1) + s(then.per_term_byte))).0
}

use crate::highlight::{Mark, Placed, RawMark};

#[cfg(test)]
mod tests {
    use super::*;

    /// fixes-fr4 (the round 3 review's Minor 3): a value held to its budget is refused at the
    /// token past its most after that token's term is numbered, so the bound of a held most covers
    /// placing one token more. That matters where the most fills the term table: 7,168 terms fill
    /// hashbrown's 8,192 buckets, and the 7,169th moves them to 16,384.
    #[test]
    fn held_bound_covers_the_token_past_its_most() {
        let mut m = std::collections::HashMap::<Box<str>, u32>::new();
        m.try_reserve(7168).unwrap();
        (0..7168u32).for_each(|i| assert!(m.insert(i.to_string().into_boxed_str(), i).is_none()));
        assert_eq!(m.capacity(), 7168, "7,168 terms fill the table");
        m.try_reserve(1).unwrap();
        assert_eq!(m.capacity(), 14336, "one more moves it to twice the buckets");

        let a: Analyzer = "whitespace".parse().unwrap();
        let (shape, then, len) = (Shape::default(), Downstream::default(), 1usize << 24);
        let at = |budget: u64| bound(&a, &shape, len, len as u64, 1, false, &then, budget);
        let (mut lo, mut hi) = (0u64, at(u64::MAX).0);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if at(mid).1.tokens >= 7168 { hi = mid } else { lo = mid + 1 }
        }
        let (need, most) = at(lo);
        assert!(most.tokens == 7168 && most.held(), "the least budget held to 7,168 tokens: {most:?}");
        let past = Most { tokens: 7169, ..most };
        let placing_past = cost(&a, &shape, sz(len), s(len as u64), sz(1), false, &then, &past, &a.most(len as u64, 1).unwrap_or(past)).0;
        assert!(need >= placing_past, "a most of 7,168 tokens bounded at {need} bytes; placing 7,169 takes up to {placing_past}");
    }

    /// fixes-fr6 C2: each dictionary value a packaged tokenizer's charge rests on is at least what
    /// its scan found, so a value set under its scan fails here (`tests/memory.rs`'s
    /// `tokenizer_heap_within_its_charge` and `packaged_heap_within_their_charge` hold each
    /// tokenizer's measured peak to its whole charge). The scans: `sh
    /// .superpowers/sdd/fixes/fr6-tools/c2-scans.sh fr6-p2d` under the build lock (`dictstats.py`
    /// over each Lindera dictionary's source, `jiebastats.py` over jieba-rs 0.10.3's
    /// `src/data/dict.txt`), logs `.superpowers/sdd/fixes/logs/fr6-p2d-dictstats-cedict.log`,
    /// `-ipadic.log`, `-kodic.log` and `fr6-p2d-jiebastats.log`.
    #[test]
    #[cfg(any(feature = "jieba", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
    fn dictionary_values_at_least_scanned() {
        // (what, in the code, as the logs give it)
        let mut values: Vec<(String, u64, u64)> = Vec::new();
        #[cfg(feature = "jieba")]
        values.push(("JIEBA_PREFIX_WORDS".into(), JIEBA_PREFIX_WORDS, 7));
        #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
        {
            use crate::analysis::Lindera;
            // (dictionary, P_max + U_max, edges a byte, columns - 4, reading bytes)
            #[allow(unused_mut)]
            let mut scanned = vec![(Lindera::Ja, 35 + 21, (53, 3), 13 - 4, 96), (Lindera::Ko, 61 + 4, (64, 3), 12 - 4, 51)];
            #[cfg(feature = "lindera-zh")]
            scanned.push((Lindera::Zh, 5 + 5, (4, 1), 0, 0));
            for (lang, starts, edges, details, reading) in scanned {
                let d = lindera_dict(lang);
                values.extend([(format!("{lang:?} starts"), d.starts, starts), (format!("{lang:?} details"), d.details, details), (format!("{lang:?} reading"), d.reading, reading)]);
                // a/b at least c/d: a d at least c b
                values.push((format!("{lang:?} edges a byte {}/{} (as cross products)", d.edges.0, d.edges.1), d.edges.0 * edges.1, edges.0 * d.edges.1));
            }
        }
        let under: Vec<String> = values.iter().filter(|v| v.1 < v.2).map(|(what, code, scan)| format!("{what}: {code}, under the scanned {scan}")).collect();
        assert!(under.is_empty(), "{}", under.join("\n"));
    }

    /// The parts as the marking walk numbered them before fixes-fr6 M3, every row: each part node
    /// in walk order, its text rendered, numbered by a search of the texts before it.
    fn numbered_as_before(qs: &[Query]) -> Parts {
        fn part(text: String, out: &mut Parts) {
            let i = match out.texts.iter().position(|p| *p == text) {
                Some(i) => i,
                None => {
                    out.texts.push(text);
                    out.texts.len() - 1
                }
            };
            out.ids.push(i as u32);
        }
        fn walk(q: &Query, out: &mut Parts) {
            match q {
                Query::Term(t) => part(t.clone(), out),
                Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => part(crate::explain::render(q), out),
                Query::Unscored { inner, .. } | Query::Boost(inner, _) => walk(inner, out),
                Query::Or(qs) if crate::explain::fuzzy_literal(qs).is_some() => part(crate::explain::render(q), out),
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| walk(q, out)),
                Query::Not(_) | Query::All | Query::AnyTerm => {}
                Query::Phrase(_) | Query::Span(_) => part(crate::explain::render(q), out),
            }
        }
        let mut out = Parts::default();
        qs.iter().for_each(|q| walk(q, &mut out));
        out
    }

    /// fixes-fr6 M3: the parts numbered once, as `Shape::of` numbers them, are the texts and
    /// numbers the walk gave every row before, for terms, phrases, patterns, fuzzy terms, repeated
    /// parts, nested AND, OR and NEAR, several queries sharing parts, and queries past
    /// `SCANNED_PARTS` (numbered by their table); and a highlight's parts are those texts.
    #[test]
    fn parts_numbered_once_as_the_walk_numbered_them() {
        let a: Analyzer = "standard".parse().unwrap();
        let parse = |t: &str| Query::parse_tin_leaf(&a, crate::PositionGaps::Collapse, t, &Default::default()).unwrap().0;
        let many: String = (0..3 * SCANNED_PARTS).map(|i| format!("w{} OR \"w{} w{}\" OR w{}* OR ", i % (2 * SCANNED_PARTS), i, i + 1, i % 5)).collect::<String>() + "w0";
        let sets: Vec<Vec<&str>> = vec![
            vec!["a"],
            vec!["a OR b OR a"],
            vec!["\"a b\" OR a* OR b~1 OR c?d OR (MATCHES e.f) OR (b TO d) OR a"],
            vec!["(a AND (b OR \"c d\")) OR a NEAR/3 b OR (a NEAR/2 (b OR c))"],
            vec!["a b c", "c OR \"a b\"", "a"],
            vec![&many],
            vec![&many, "w3 OR \"w1 w2\" OR zz"],
        ];
        for set in sets {
            let qs: Vec<Query> = set.iter().map(|t| parse(t)).collect();
            let (got, want) = (Shape::of(&qs).numbered, numbered_as_before(&qs));
            assert_eq!(got.texts, want.texts, "{set:?}: texts");
            assert_eq!(got.ids, want.ids, "{set:?}: numbers");
            let h = crate::Highlighter::new(&qs).unwrap().highlights(&a, crate::PositionGaps::Collapse, crate::TextValue::One("a b c d e f w0 w1 w2 w3 zz")).unwrap();
            assert_eq!(h.parts, want.texts, "{set:?}: a highlight's parts");
            assert!(h.marks.iter().all(|m| m.parts.iter().all(|&p| (p as usize) < want.texts.len())), "{set:?}: marks name parts");
        }
    }
}
