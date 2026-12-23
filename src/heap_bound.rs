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
//! It counts what grows with the value or the query. State of a fixed size that is built once, for
//! the thread or for a prepared query (a dictionary, `FieldHighlighter`'s remembered bounds), is
//! no call's: nothing here counts it, and no call is refused for it (fixes-fr8).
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
use crate::regexes::{Program, CACHE};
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
    /// - an `ngram` value's folded copy and character map (`map`, at most 2 characters a byte), an
    ///   `edge_ngram` word's ends (`edge_ends`);
    /// - under `convert=`, OpenCC's converted copy, its map and its work (`convert_heap`);
    /// - Jieba's lists for the text it cuts (`jieba_heap`, `jieba_search_heap`);
    /// - Lindera's for one chunk, sentence and lattice (`lindera_heap`);
    /// - ICU4X's for a complex-script run (`ICU_HEAP`, `ICU_FIXED`).
    ///
    /// Each tokenizer's part holds what it allocates for an element of no byte too (fixes-fr7
    /// C2): the elements are tokenized one at a time, so it is charged once.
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
            Tokenizer::EdgeNgram { max, .. } => edge_ends(max),
            Tokenizer::ChineseCompatible { convert: Some(mode) } => convert_heap(mode, bytes, text),
            #[cfg(feature = "jieba")]
            Tokenizer::Jieba { search, convert } => (if search { jieba_search_heap(text) } else { jieba_heap(text) }) + convert.map_or(s(0), |mode| convert_heap(mode, bytes, text)),
            #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
            Tokenizer::Lindera { lang, nfkc, reading, .. } => lindera_heap(lang, nfkc, reading, bytes),
            #[cfg(feature = "icu")]
            Tokenizer::Icu => s(ICU_HEAP) * bytes + s(ICU_FIXED),
            _ => s(0),
        }
    }
}

/// The most bytes a vector of `size`-byte items holds at once, reserved at `c0` items, its length
/// never past `n`: max(c0, 3n + 8) items. The standard library grows a vector to the largest of
/// twice its capacity, the length asked for and its least capacity, 8 at most
/// (`RawVec::grow_amortized`, which `push`, `extend`, `resize`, `reserve` and `collect` grow by),
/// and holds the old and the new buffer while it moves: a growth from c items (it grows only to
/// hold more than c, at most n, so c < n) is to at most max(2c, n, 8), and the two hold under
/// 3n + 8. A `String` alike, in bytes (fixes-fr7 C2: a list reserved at half its most can grow
/// twice, past the 1.5 times its most a charge assumed).
fn vec_peak(c0: S, n: S, size: S) -> S {
    c0.max(s(3) * n + s(8)) * size
}

/// The capacity such a vector keeps once it stops growing: max(c0, 2n + 8) items.
fn vec_kept(c0: S, n: S, size: S) -> S {
    c0.max(s(2) * n + s(8)) * size
}

/// `edge_ngram`'s word ends (`analysis::ngram::edge_ngram`): reserved at the first `max` characters
/// of a word, 64 at most, for every element, one of no byte too (fixes-fr7 C2), and grown to `max`
/// past 64.
fn edge_ends(max: u8) -> S {
    let m = s(u64::from(max));
    if max <= 64 { m * size::<usize>() } else { vec_peak(s(64), m, size::<usize>()) }
}

/// A rewritten text and its character map (`analysis::ngram::SourceMap`, 24 bytes a character),
/// of at most `n` characters:
/// - the map, grown (`vec_peak`);
/// - the text, 3n + 8 bytes. Lindera's NFKC text has at most `n` bytes, grown. `ngram`'s folded
///   value can have more than `n` (its characters' bound): U+0130 folds from two bytes to three.
///   But it is reserved at the value's bytes, at most `n`, and folding at most doubles those
///   (`folding_at_most_doubles`, a cluster's composing never lengthens), so it grows once at most,
///   to twice its reservation: n and 2n at once (fixes-fr8 item 5; `tests/memory.rs`'s
///   `folded_map_within_its_charge`).
fn map(n: S) -> S {
    vec_peak(s(0), n, s(1)) + vec_peak(s(0), n, size::<(usize, Range<usize>)>())
}

/// Under `convert=`, OpenCC's heap over a value of `bytes` bytes that converts to at most `text`:
/// the converted copy, reserved at the element's bytes (`analysis::cjk::convert`) and its
/// character map, and OpenCC's work on one chunk of at most `OPENCC_CHUNK` bytes
/// (`opencc_heap`).
fn convert_heap(mode: crate::analysis::cjk::Convert, bytes: S, text: S) -> S {
    vec_peak(bytes, text, s(1)) + vec_peak(s(0), text, size::<(usize, Range<usize>)>()) + opencc_heap(mode, bytes.min(sz(crate::analysis::cjk::OPENCC_CHUNK)))
}

/// OpenCC's heap over one chunk of c bytes under `mode` (`analysis::cjk::convert_pieces`; the
/// pinned opencc-jieba-rs 9dd99ec, its own Jieba in src/jieba_rs), each list at its `vec_peak`
/// (fixes-fr7 C2: proved from the pinned source, where a full chunk's estimate was divided out):
/// - the chunk's cut (`OpenCC::jieba_cut`, opencc.rs:1775-1778, 1713-1734): its delimited ranges
///   (`Range<usize>`, opencc.rs:1646-1690, at most a byte each), one range's tokens (`Token`, 48
///   bytes, jieba_rs/mod.rs:957-961, at most a character each), the words collected (`String`,
///   opencc.rs:1732, at most c) and their bytes (opencc.rs:1723, c in all), these two kept
///   through the chunk (`pieces`);
/// - a piece of p <= c bytes converted (`OpenCC::convert`, opencc.rs:2927-2934, 2821-2837,
///   1412-1443): in each round, which reads I bytes (p times the growths of the rounds before
///   it, `Round::growth`), its ranges (at most I), its output (`ConversionOutput`,
///   opencc.rs:31-66: reserved at I, at most I times the round's growth), and the round
///   before's output (kept at `vec_kept`); OpenCC runs on a pool of one thread
///   (`analysis::cjk::serial_rayon`), so every round takes this, the serial path;
/// - the Jieba scratch the thread keeps past the call (jieba_rs/mod.rs:71-107), grown to the
///   longest block it cut, L characters, at most the most a round reads: its characters
///   (`(u32, char)`, L), route (24 bytes, L + 1), DAG edges (`u64`, sparse_dag.rs:41-58, a word
///   of the dictionary that is a prefix at a character, at most `OPENCC_PREFIX_WORDS` each) and
///   starts (`usize`, L + 1), and the HMM's back pointers (a byte, 4L) and path (a byte, L;
///   hmm.rs:198-228).
/// The cut and a piece's rounds are apart in time, the pieces and the scratch held through both.
/// Nothing on the path allocates for an empty chunk, and a chunk is never empty; the
/// dictionaries, loaded once a process (`OpenCC::new`), are outside every call.
fn opencc_heap(mode: crate::analysis::cjk::Convert, c: S) -> S {
    let pieces = vec_peak(s(0), c, size::<String>()) + c;
    let cut = vec_peak(s(0), c, size::<Range<usize>>()) + vec_peak(s(0), c, s(OPENCC_TOKEN)) + pieces;
    let (mut g, mut before, mut rounds, mut longest) = ((1u64, 1u64), None, s(0), c);
    for r in mode.rounds() {
        let read = ceil_div(c * s(g.0), g.1);
        let out = ceil_div(read * s(r.growth.0), r.growth.1);
        let last = before.map_or(s(0), |i| vec_kept(i, read, s(1)));
        rounds = rounds.max(vec_peak(s(0), read, size::<Range<usize>>()) + vec_peak(read, out, s(1)) + last);
        (before, longest, g) = (Some(read), longest.max(read), (g.0 * r.growth.0, g.1 * r.growth.1));
    }
    let l = longest;
    let scratch = vec_peak(s(0), l, s(8)) + vec_peak(s(0), l + s(1), s(24)) + vec_peak(s(0), s(OPENCC_PREFIX_WORDS) * l, s(8)) + vec_peak(s(0), l + s(1), s(8)) + vec_peak(s(0), s(4) * l, s(1)) + vec_peak(s(0), l, s(1));
    cut.max(pieces + rounds) + scratch
}

/// opencc-jieba-rs's `Token` (a `&str` and four `usize`), checked where it is built.
const OPENCC_TOKEN: u64 = 48;
#[cfg(feature = "chinese-convert")]
const _: () = assert!(size_of::<opencc_jieba_rs::Token<'static>>() as u64 == OPENCC_TOKEN);

/// K', the most words of OpenCC's own Jieba dictionary that are prefixes of the text at one
/// position, as scanned (fixes-fr6 C2: `fr6-tools/jiebastats.py` over opencc-jieba-rs 9dd99ec's
/// `dict_hans_hant.txt.zst`, logs/fr6-p2d-opencc-jiebastats.log): 7, at 百分之八十五點.
const OPENCC_PREFIX_WORDS: u64 = 7;

/// The most dictionary words that are prefixes of the text at one position, in Jieba's
/// dictionary (jieba-rs 0.10.3 `src/data/dict.txt`): a position's DAG edges. The longest word
/// that starts there is a word and every other is its prefix, so this is the most words that are
/// prefixes of one word: 7 (加利福尼亚州立大学, 百分之十三点三), exact, scanned by
/// `fr6-tools/jiebastats.py` (`tests::dictionary_values_at_least_scanned`).
#[cfg(feature = "jieba")]
const JIEBA_PREFIX_WORDS: u64 = 7;

/// Jieba's heap over one element of `l` bytes (jieba-rs 0.10.3 `Jieba::cut`, HMM on: src/lib.rs
/// 815-876 `cut_internal`, 724-794 `cut_dag_hmm`, 581-635 `calc` and `dag`, sparse_dag.rs,
/// hmm.rs), each list at its `vec_peak`, so their sum bounds the call (fixes-fr7 C2: proved from
/// the pinned source, fixed costs included): the cut's lists (`jieba_cut`) and the HMM's context
/// (`jieba_hmm`).
#[cfg(feature = "jieba")]
fn jieba_heap(l: S) -> S {
    jieba_cut(l) + jieba_hmm(l)
}

/// The lists one cut of `l` bytes allocates and frees, its tokens returned:
/// - one block's words (`&str`, lib.rs:823, 742-791), reserved at l/2, a character each at most;
/// - the tokens (`Token`, lib.rs:824, 851, 870), reserved at l/2, a character each at most;
/// - the route (`(f64, usize)`, lib.rs:827, 584-585), reserved at l/2, resized to a block's
///   bytes and one;
/// - the DAG (`StaticSparseDAG::with_size_hint(l / 2)`, lib.rs:828, sparse_dag.rs:69-81): its
///   edge array (`u64`) reserved at 4 a byte of l/2, at least 32 and at most 4M entries, holding
///   an end mark a character (sparse_dag.rs:99-103) and an edge for each word of the dictionary
///   that is a prefix of the block there (lib.rs:622-635), `JIEBA_PREFIX_WORDS` at most; its
///   start table (`usize`) filled at l/2 + 1 and resized to a block's bytes (sparse_dag.rs:84-93);
///   its touched starts (`usize`), reserved at 32, one a character of a block.
///
/// Every word, token and character holds a byte at least, so each count is at most l. At l = 0
/// the DAG alone reserves 32 + 1 + 32 entries (520 bytes: the re-check's empty element).
#[cfg(feature = "jieba")]
fn jieba_cut(l: S) -> S {
    let half = floor_div(l, 2);
    let lists = vec_peak(half, l, size::<&str>()) + vec_peak(half, l, s(JIEBA_TOKEN)) + vec_peak(half, l + s(1), size::<(f64, usize)>());
    let most = s(4_000_000);
    let dag = vec_peak((s(4) * half).max(s(32)).min(most), s(JIEBA_PREFIX_WORDS + 1) * l, s(8)) + vec_peak(half.min(most) + s(1), l, s(8)) + vec_peak(s(32), l, s(8));
    lists + dag
}

/// The HMM's context, which the thread keeps past the call (lib.rs:108-110, hmm.rs:143-174) and
/// grows to its longest run of C <= l characters: their offsets (`(usize, char)`, C), the Viterbi
/// table (`f64`, 4C), its back pointers (`Option<State>`, a byte, 4C), the path (`State`, a byte,
/// C). Charged whole, as a call can grow it from nothing. The HMM's regular expression
/// (hmm.rs:11-13, `RE_SKIP`) and its search cache are no call's: the thread's first use of Jieba
/// builds both whole (`analysis::cjk::jieba_rs`), as it loads the dictionary.
#[cfg(feature = "jieba")]
fn jieba_hmm(l: S) -> S {
    vec_peak(s(0), l, size::<(usize, char)>()) + vec_peak(s(0), s(4) * l, s(8)) + vec_peak(s(0), s(4) * l, s(1)) + vec_peak(s(0), l, s(1))
}

/// Jieba's search mode (`analysis::cjk::jieba`, jieba-rs 0.10.3 lib.rs:953-1013): the HMM's
/// context, and the default cut it keeps (its tokens, at their kept capacity) while
/// `cut_for_search` cuts again (`jieba_cut`) and then, holding that cut too, builds the search
/// tokens (lib.rs:955, reserved at the cut's count, at most 2 a character: a word of k characters
/// gives at most k - 1 2-grams, k - 2 3-grams and itself) and a word's character offsets
/// (lib.rs:957, `usize`, at most l).
#[cfg(feature = "jieba")]
fn jieba_search_heap(l: S) -> S {
    let kept = vec_kept(floor_div(l, 2), l, s(JIEBA_TOKEN));
    jieba_hmm(l) + kept + jieba_cut(l).max(kept + vec_peak(l, s(2) * l, s(JIEBA_TOKEN)) + vec_peak(s(0), l, s(8)))
}

/// jieba-rs's `Token` (a `&str` and four `usize`), checked where it is built.
#[cfg(feature = "jieba")]
const JIEBA_TOKEN: u64 = 48;
#[cfg(feature = "jieba")]
const _: () = assert!(size_of::<jieba_rs::Token<'static>>() as u64 == JIEBA_TOKEN);

/// The hidden units of each LSTM model ICU4X's auto mode packages (icu_segmenter_data 2.3.0
/// `data/segmenter_lstm_auto_v1.rs.data`: Burmese, Khmer, Lao and Thai, code-point models, each
/// `fw_u` of dimensions [4, 27, 27]), scanned by `fr7-tools/icu_heap_scan.py`.
#[cfg(feature = "icu")]
const ICU_LSTM_HUNITS: u64 = 27;

/// ICU4X's heap per byte of an element (icu_segmenter 2.3.0 `WordSegmenter::new_auto`: an LSTM
/// for Thai, Lao, Khmer and Burmese, the cjdict dictionary for Chinese and Japanese), and once
/// (fixes-fr7 C2: proved from the pinned source and data). Only a run of complex-script
/// characters allocates (rule_segmenter_v1.rs:110-116), each at least 3 bytes (the least is
/// U+0E01), so a run of B bytes holds C <= B/3; runs, and a run's LSTM slices, are segmented one
/// at a time, each freed before the next. Live together at the peak, in a slice of c <= C
/// characters: the run's copy (word.rs:934-938, grown a character at a time: 3B + 8 bytes), its
/// breaks (complex/mod.rs:215-220, `usize`, at most C: 8 (3C + 8)), the slice's embedding ids
/// (lstm/mod.rs:110-117, `u16`, collected: 2 (3c + 8)), its backward hidden states
/// (lstm/mod.rs:263, h `f32` a character, exact), and h `f32` three times and 4h once
/// (lstm/mod.rs:262, 282-283, 348). With h = 27: 3 + 8 + 2 + 36 = 49 a byte, and 844 once.
#[cfg(feature = "icu")]
const ICU_HEAP: u64 = 3 + 3 * 8 / 3 + 3 * 2 / 3 + 4 * ICU_LSTM_HUNITS / 3;
#[cfg(feature = "icu")]
const ICU_FIXED: u64 = 8 + 8 * 8 + 2 * 8 + 3 * 4 * ICU_LSTM_HUNITS + 4 * 4 * ICU_LSTM_HUNITS;
#[cfg(feature = "icu")]
const _: () = assert!(4 * ICU_LSTM_HUNITS % 3 == 0, "ICU_HEAP's hidden states a byte, exact");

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
    /// What the queries' patterns take, by kind, as the matcher and the walk each use one at a
    /// time: the most of a prefix, wildcard or range (`pattern_heap`); each fuzzy leaf's literal
    /// characters and distance, whose state follows the longest term too (`fuzzy_heap`); and each
    /// regular expression's programs, forward and in reverse, whose search state follows the terms
    /// tested (`regex_state`; set by `Highlighter::new`, which has them compiled).
    pattern_heap: S,
    fuzzy: Vec<(S, S)>,
    pub(crate) regexes: Vec<(Program, Program)>,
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

    /// The most one pattern takes as it tests a value's terms, each once: `terms` distinct ones, of
    /// `bytes` bytes in all and at most `longest` each.
    fn pattern(&self, longest: S, terms: S, bytes: S) -> S {
        let fuzzy = self.fuzzy.iter().map(|&(l, m)| fuzzy_heap(l, m, longest));
        let regexes = self.regexes.iter().map(|(forward, reverse)| regex_state(forward, reverse, terms, bytes));
        fuzzy.chain(regexes).fold(self.pattern_heap, S::max)
    }
}

/// The heap one search state of a query's regular expression takes, testing `terms` terms of
/// `bytes` bytes in all, each once (`Pattern::matches` on a clone of the compiled one, whose program
/// the prepared query holds). A clone makes a pool of its own (util/pool.rs: 8 stacks of a cache
/// line each, its creation function, and one cache in place) and, at the first term, a cache
/// (meta/strategy.rs, `Core::create_cache`: an expression anchored at its start runs on `Core`):
/// - the forward lazy DFA's (`lazy_dfa`): each byte of a term and each term's end adds at most one
///   state, and the first term the one start state a term starts at;
/// - the reverse one's, made with it and never searched (`Core::is_match` only runs forward);
/// - the PikeVM's (`pike_vm`), made where the DFA stops and there is no one-pass DFA. That one's
///   cache is its groups' slots, of which there are none, and a dense DFA has no cache: both are
///   the program's. The backtracker is off for a highlight (`regexes::For`).
pub(crate) fn regex_state(forward: &Program, reverse: &Program, terms: S, bytes: S) -> S {
    s(PREFIX) + search_pool() + lazy_dfa(forward, terms + bytes + s(1)) + lazy_dfa(reverse, s(0)) + pike_vm(forward, s(0))
}

/// The most bytes of the literal every match starts with, which a clone copies: regex-syntax's
/// `Extractor` cuts a literal at 100 (`limit_literal_len`).
const PREFIX: u64 = 100;

/// The pool a compiled expression's clone keeps its cache in: `Pool` boxed (the creation function's
/// two words, the stacks' vector, the owner, the owner's cache in place), 8 stacks of 64 bytes, the
/// boxed function's one pointer, and the two slots of the cache's own match.
fn search_pool() -> S {
    size::<regex_automata::meta::Cache>() + s(128) + s(8 * 64) + s(16) + s(16)
}

/// A sparse set of `n` states (util/sparse_set.rs): two vectors of a `u32` a state, each resized
/// once from empty.
fn sparse_set(n: S) -> S {
    s(2 * 4) * n.max(s(4))
}

/// A lazy DFA's cache over `p` once searches have added at most `added` states to it (hybrid/dfa.rs,
/// `Cache` and `Lazy`), each list at its `vec_peak`:
/// - it opens with 3 sentinel states of 9 bytes and 18 start entries (`init_cache`);
/// - a state holds `stride` transitions (`u32`); a pointer to its bytes (`Arc<[u8]>`, 16) in a list,
///   and with its number in a map (24 an entry, grown by doubling); and its bytes, 9, at most 8 for
///   its match and at most 5 for each state of the program (util/determinize/state.rs), behind the
///   `Arc`'s 16 and rounded up to 8;
/// - for each state it accounts for the transitions, 36 bytes of pointers and number, and the state's
///   bytes (`memory_usage`), and a state that would take the sum past `CACHE` clears the cache first
///   (`add_state`). So it holds at most CACHE / (4 stride + 45) states at once, of at most CACHE
///   bytes. That limit is no ceiling on the heap: a cleared list keeps its capacity
///   (`clear_cache`), so each list is counted at its own most;
/// - a state being added has its bytes twice, in the builder that made it and in its `Arc`;
/// - the closures' two pairs of sparse sets, and their stack (`u32`, `Program::pushes` and the first).
fn lazy_dfa(p: &Program, added: S) -> S {
    let Some(stride) = p.stride else { return s(0) };
    let (n, stride, cache) = (s(p.states), s(stride), sz(CACHE));
    let state = s(9 + 8) + s(5) * n;
    let added = added.min(floor_div(cache, (s(4) * stride + s(45)).0));
    let held = s(3) + added;
    let lists = vec_peak(s(0), held * stride, s(4)) + vec_peak(s(0), s(18), s(4)) + vec_peak(s(0), held, s(16)) + floor_div(table(held, s(24)) * s(3), 2);
    let bytes = s(3 * 32) + (added * (state + s(23))).min(cache + s(23) * added);
    let adding = if added.0 == 0 { s(0) } else { state + s(23) + vec_peak(s(0), state, s(1)) + vec_peak(s(0), s(p.pushes) + s(1), s(4)) };
    lists + bytes + adding + s(2) * sparse_set(n)
}

/// The PikeVM's cache over `p` with `slots` slots a state (nfa/thompson/pikevm.rs, `Cache`): two
/// active sets, each a sparse set and a table of 8 bytes a slot, for each state and the search's own
/// (2 at least); and the closures' stack, 16 bytes an entry.
fn pike_vm(p: &Program, slots: S) -> S {
    let n = s(p.states);
    let active = sparse_set(n) + s(8) * (n * slots + slots.max(s(2))).max(s(4));
    s(2) * active + vec_peak(s(0), s(p.pushes) + s(1), s(16))
}

/// The bits of the backtracker's visited set, its default (nfa/thompson/backtrack.rs, 256 KiB): it
/// runs only where the program's states times the searched bytes and one fit them.
const VISITED: u64 = 8 * (256 << 10);

/// The most a `regex` tokenizer's search state takes, whatever its expression: the error page's
/// figure. It is built at the call site's first document, outside every call. An expression whose
/// state would pass it with the backtracker runs without (`backtracks`), and no expression passes it
/// then (`tokenizer_state`).
pub(crate) const TOKENIZER_STATE: u64 = 100 << 20;

/// The backtracker's stack over a window of `MATCH_BYTES` (`Backtracker::step`): it follows each state
/// once at each position, whatever the start (`Visited`), pushing 16 bytes for each of
/// `Program::pushes`.
fn backtrack_stack(p: &Program) -> S {
    let positions = sz(crate::analysis::words::MATCH_BYTES + 1).min(s(VISITED / p.states.max(1)));
    vec_peak(s(0), positions * s(p.pushes) + s(1), s(16))
}

/// Whether a tokenizer's expression may use the backtracker (`regexes::tokenizer`): its state with
/// the backtracker's visited set, grown window by window, and stack is within `TOKENIZER_STATE`.
/// That leaves the stack some 57 MiB, which takes over 1,200 pushes, and in a program of up to
/// 100,000 states more than one for every two states. No list of words of two letters or more has
/// them: only an expression of over a thousand alternatives or optional parts, repetitions counted
/// out, that are mostly a single state or empty.
pub(crate) fn backtracks(p: &Program) -> bool {
    (without_backtracker(p) + vec_peak(s(0), s(VISITED / 64), s(8)) + backtrack_stack(p)).0 <= TOKENIZER_STATE
}

/// What a `regex` tokenizer's search state takes for `p`, but for the backtracker: three lazy DFAs
/// (forward, reverse, and the reverse of an inner literal's prefix, `ReverseInner`), each the most
/// any expression's takes, and the PikeVM's cache, with the match's two slots. A lazy DFA is made
/// only where 27 bytes a state fit `CACHE` (`minimum_cache_capacity`), and is counted at the stride
/// that takes most.
fn without_backtracker(p: &Program) -> S {
    let small = floor_div(sz(CACHE), 27).0;
    let lazy = (1..=9).map(|b| lazy_dfa(&Program { states: small, stride: Some(1 << b), ..largest() }, s(u64::MAX))).fold(s(0), S::max);
    search_pool() + s(3) * lazy + pike_vm(p, s(2))
}

/// More states than any tokenizer's program has, and more than any closure over one pushes. The
/// states it is built from account for 32 bytes each at least (nfa/thompson/builder.rs, `State`),
/// within `TOKENIZER_PROGRAM`, so there are at most B = 8 MiB / 32. A closure starts at one state and
/// follows each state it reaches once, without reading a byte:
/// - an expression's unions, but for a literal trie's ends, push fewer entries than the expression
///   has states of its own. By induction over compiler.rs: a repetition's union pushes one and is a
///   state itself, and an alternation's k alternates push k - 1 where each has at least one state
///   more than its own pushes. So do a reversed class's sequences, each of which ends in a state no
///   other ends in;
/// - a node of a literal trie (literal_trie.rs) pushes its end once for each literal that ends there,
///   and those have no state: `(?:ab|a|a|a)` pushes one for every `a`. Only a byte leads to such a
///   node, since no literal is empty and so none ends at the root. So a closure meets one of them at
///   most, where it starts, with no more ends than the expression has literals, and those are fewer
///   than its bytes;
/// - the match's start and end push an old offset each.
///
/// So a closure pushes at most B + `PATTERN_BYTES` + 2, though all the unions of a program can hold
/// more: `(?:ab|a|a|a){1000}` has every copy's ends (`Program::pushes`, which counts them all).
fn largest() -> Program {
    let states = floor_div(sz(crate::regexes::TOKENIZER_PROGRAM), 32).0;
    Program { states, pushes: states + crate::analysis::words::PATTERN_BYTES as u64 + 2, stride: None }
}

/// The most any `regex` tokenizer's search state takes without the backtracker, and the most one
/// takes with it.
#[cfg(any(test, feature = "oracle"))]
pub(crate) fn tokenizer_state() -> (u64, u64) {
    (without_backtracker(&largest()).0, TOKENIZER_STATE)
}

/// What a prefix, wildcard or range takes as it tests terms: its bytes (`glob` allocates nothing).
fn pattern_heap(q: &Query) -> S {
    match q {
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

/// The heap of a `HashMap` that holds up to `capacity` entries (its `capacity()`) of `entry`
/// bytes each: exact (`table`), for a host that charges a table it keeps between calls.
pub fn table_heap(capacity: usize, entry: usize) -> u64 {
    table(sz(capacity), sz(entry)).0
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
    // one pattern, testing each distinct term once, of at most `max_term_bytes`, and of at most
    // every distinct term's bytes together
    let pattern_heap = shape.pattern(a.max_term_bytes().map_or(e, |m| e.min(sz(m))), d, e);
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
