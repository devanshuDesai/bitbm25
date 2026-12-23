//! Dictionary tokenizers behind cargo features: ICU4X word segmentation (`icu`), Jieba
//! (`jieba`), and OpenCC's Chinese conversion before tokenizing (`chinese-convert`).

#[cfg(any(feature = "icu", feature = "jieba"))]
use std::ops::Range;

/// `convert=`: OpenCC's conversion modes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Convert {
    T2s,
    S2t,
    Tw2s,
    Tw2sp,
    S2tw,
    S2twp,
}

pub(crate) const CONVERTS: [(&str, Convert); 6] =
    [("t2s", Convert::T2s), ("s2t", Convert::S2t), ("tw2s", Convert::Tw2s), ("tw2sp", Convert::Tw2sp), ("s2tw", Convert::S2tw), ("s2twp", Convert::S2twp)];

impl Convert {
    pub(crate) fn name(self) -> &'static str {
        CONVERTS.iter().find(|c| c.1 == self).unwrap().0
    }

    /// The rounds OpenCC applies, in order, each over the text the round before made
    /// (opencc-jieba-rs 9dd99ec `OpenCC::s2t` .. `OpenCC::tw2sp`, punctuation off).
    pub(crate) const fn rounds(self) -> &'static [Round] {
        match self {
            Convert::T2s => &[TS],
            Convert::S2t => &[ST],
            Convert::Tw2s => &[TW_VARIANTS_REV, TS],
            Convert::Tw2sp => &[TW_VARIANTS_REV, TW_PHRASES_REV, TS],
            Convert::S2tw => &[ST, TW_VARIANTS],
            Convert::S2twp => &[ST, TW_PHRASES_VARIANTS],
        }
    }

    /// The most the conversion lengthens a text, exact (numerator, denominator): the product of
    /// its rounds' growths (t2s, s2t, tw2s and s2tw 4/3, tw2sp 28/9, s2twp 10/3).
    pub(crate) const fn growth(self) -> (u64, u64) {
        let (rounds, mut g, mut i) = (self.rounds(), (1, 1), 0);
        while i < rounds.len() {
            g = (g.0 * rounds[i].growth.0, g.1 * rounds[i].growth.1);
            i += 1;
        }
        g
    }

    /// The most bytes `bytes` bytes convert to: `bytes` times `growth`, rounded up; u64::MAX
    /// where the product saturates.
    pub(crate) fn most_bytes(self, bytes: u64) -> u64 {
        let (n, d) = self.growth();
        let p = bytes.saturating_mul(n);
        if p == u64::MAX { p } else { p.div_ceil(d) }
    }
}

// every mode's growth evaluated when compiling: a product past u64 fails the build instead of
// wrapping to a smaller bound at run time
const _: () = {
    let mut i = 0;
    while i < CONVERTS.len() {
        CONVERTS[i].1.growth();
        i += 1;
    }
};

/// One round of OpenCC's maps (`OpenCC::phrases_cut_convert`) and the most it lengthens a text.
/// A round cuts its input at delimiters, cuts each piece with Jieba (a partition), and writes
/// each word as itself (a delimiter), as the value of the entry whose key is the whole word, or,
/// left to right, as the value of the longest entry whose key starts the rest (a character's own
/// entry included), else as the character copied. Every byte it writes is a copied character or
/// part of the value of an entry whose key is exactly the bytes it replaces, so a round lengthens
/// a text at most by its worst entry's value bytes over key bytes, or by 1 where no entry
/// lengthens its key. Nothing else in `OpenCC::convert` writes text: punctuation conversion is
/// off, and the compat-ideograph, Unicode-compat and detofu tables run only from their own
/// methods.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Round {
    /// Its maps, in the order OpenCC looks them up, by their names in opencc-jieba-rs's
    /// `Dictionary` (and its `dictionary.json`): what the test scans against `growth`.
    #[cfg_attr(not(all(test, feature = "chinese-convert")), allow(dead_code))]
    pub(crate) maps: &'static [&'static str],
    /// The most it lengthens a text, exact (numerator, denominator): the largest value bytes
    /// over key bytes of any entry of its maps, at least 1. Scanned over every entry of the
    /// embedded dictionary by `fr6-tools/opencc_ratio.py`; `tests::each_conversions_growth_holds_every_entry`
    /// fails if any entry passes it.
    pub(crate) growth: (u64, u64),
}

/// Simplified to traditional: worst 4/3, st_characters 㓆 (3 bytes) to 𠗣 (4).
const ST: Round = Round { maps: &["st_phrases", "st_characters"], growth: (4, 3) };
/// Traditional to simplified: worst 4/3, ts_characters 㑮 (3 bytes) to 𫝈 (4).
const TS: Round = Round { maps: &["ts_phrases", "ts_characters"], growth: (4, 3) };
/// Taiwan's variants: no entry lengthens its key.
const TW_VARIANTS: Round = Round { maps: &["tw_variants_phrases", "tw_variants"], growth: (1, 1) };
/// Taiwan's phrases and variants: worst 5/2, tw_phrases 外鍵 (6 bytes) to 外部索引鍵 (15).
const TW_PHRASES_VARIANTS: Round = Round { maps: &["tw_phrases", "tw_variants_phrases", "tw_variants"], growth: (5, 2) };
/// Taiwan's variants reversed: no entry lengthens its key.
const TW_VARIANTS_REV: Round = Round { maps: &["tw_variants_rev", "tw_variants_rev_phrases"], growth: (1, 1) };
/// Taiwan's phrases reversed: worst 7/3, tw_phrases_rev 妥瑞症 (9 bytes) to 抽動穢語綜合徵 (21).
const TW_PHRASES_REV: Round = Round { maps: &["tw_phrases_rev"], growth: (7, 3) };

/// ICU4X's word segments (auto mode: the cjdict dictionary for Chinese and Japanese, LSTM models
/// for Thai, Lao, Khmer and Burmese) that hold an alphanumeric character.
#[cfg(feature = "icu")]
pub(crate) fn icu(text: &str, mut emit: impl FnMut(&str, Range<usize>)) {
    use icu_segmenter::options::WordBreakInvariantOptions;
    use icu_segmenter::WordSegmenter;
    let mut last = None;
    for at in WordSegmenter::new_auto(WordBreakInvariantOptions::default()).segment_str(text) {
        if let Some(from) = last {
            let seg = &text[from..at];
            if seg.chars().any(char::is_alphanumeric) {
                emit(seg, from..at);
            }
        }
        last = Some(at);
    }
}

/// A text whose cut takes Jieba's one regular expression (jieba-rs 0.10.3 src/hmm.rs:11-13,
/// `RE_SKIP`) through every state its lazy DFAs have over the characters Jieba gives it, so no
/// later text adds one: `fr8-tools/reskip` tried every text of up to 5 of their kinds, and those
/// of 5 added none that shorter ones had not (logs/fr7-r8-reskip.log).
#[cfg(feature = "jieba")]
const JIEBA_FIRST: &str = "a.+a%+a\u{3400}+a\u{20000}+a.0+a.\u{F900}+a.\u{20000}+a%0+a%\u{F900}+a%\u{20000}+a.0%";

/// Jieba and its dictionary, loaded on the process's first use. On each thread's first use, one
/// cut also builds what Jieba keeps for the thread: the regular expression, which its HMM would
/// otherwise compile in the first later call to reach it (320,000 bytes for a moment: fixes-fr8
/// item 1), and that expression's search cache. So everything Jieba builds once is built here,
/// outside every call's bound.
#[cfg(feature = "jieba")]
fn jieba_rs() -> &'static jieba_rs::Jieba {
    static JIEBA: std::sync::OnceLock<jieba_rs::Jieba> = std::sync::OnceLock::new();
    thread_local! {
        static USED: &'static jieba_rs::Jieba = {
            let j = JIEBA.get_or_init(jieba_rs::Jieba::new);
            j.cut(JIEBA_FIRST, true);
            j
        };
    }
    USED.with(|j| *j)
}

/// Jieba's words (HMM on), everything it yields, spaces and punctuation included, as ParadeDB
/// has them. In search mode the sub-words of a long word come first, then the word, as one group
/// (`first` marks the group's first token): the tokens inside one word of the default cut.
#[cfg(feature = "jieba")]
pub(crate) fn jieba(text: &str, search: bool, mut emit: impl FnMut(&str, Range<usize>, bool)) {
    let j = jieba_rs();
    if !search {
        for t in j.cut(text, true) {
            emit(t.word, t.byte_start..t.byte_end, true);
        }
        return;
    }
    let words = j.cut(text, true);
    let (mut word, mut end) = (0, 0); // the word holding the current group, and its end
    for t in j.cut_for_search(text, true) {
        let first = t.byte_end > end;
        if first {
            while word < words.len() && words[word].byte_end < t.byte_end {
                word += 1;
            }
            end = words.get(word).map_or(t.byte_end, |w| w.byte_end);
        }
        emit(t.word, t.byte_start..t.byte_end, first);
    }
}

/// The most source bytes OpenCC cuts at once (`convert_pieces`), and the most its work on a value
/// grows with (`heap_bound`'s `convert_heap`).
pub(crate) const OPENCC_CHUNK: usize = 4000;

/// Puts the current thread in a pool of its own, of one thread, once a thread: rayon builds it on
/// this thread and starts none (rayon-core 1.13.0 registry.rs:295-310, `use_current_thread`), and
/// on it `rayon::current_num_threads()` is 1, so OpenCC converts every round serially
/// (opencc-jieba-rs 9dd99ec src/opencc.rs:198-199, `use_parallel`), its output the parallel path's
/// (opencc.rs:1412-1444: both convert each range of the round's input and join them in order)
/// and no thread is ever started (a host such as Postgres must not see one). The registry is kept
/// for the thread's life, as rayon keeps its global one: rayon has no way out of it.
///
/// For a library's caller (`Analyzer`'s doc says both):
/// - this thread runs no work-stealing loop (rayon-core lib.rs:534-548), so a job it later passes
///   to `rayon::spawn` waits in this pool until the thread enters rayon again: a thread that
///   spawns a job and blocks until it is done can wait forever;
/// - a thread already in a rayon pool keeps it (`CurrentThreadAlreadyInPool`), and in a pool of
///   several threads OpenCC converts a round of 5,000 bytes or more in parallel, its collected
///   chunks and its workers' scratch outside the bound (`heap_bound`'s `opencc_heap` is the
///   serial path's).
#[cfg(feature = "chinese-convert")]
fn serial_rayon() {
    thread_local! {
        static POOL: Option<rayon_core::ThreadPool> = rayon_core::ThreadPoolBuilder::new().num_threads(1).use_current_thread().build().ok();
    }
    POOL.with(|_| ());
}

/// `text` converted by OpenCC, with each converted piece's source bytes. Converted piece by
/// piece along OpenCC's own segmentation, in chunks of at most `OPENCC_CHUNK` bytes, on a pool of
/// the current thread alone, so no thread is ever started; what that means for a caller that uses
/// rayon itself is `serial_rayon`'s doc.
#[cfg(feature = "chinese-convert")]
pub(crate) fn convert(text: &str, mode: Convert) -> super::ngram::SourceMap {
    let mut map = super::ngram::SourceMap { text: String::with_capacity(text.len()), chars: Vec::new() };
    convert_pieces(text, mode, |converted, from| {
        for (i, _) in converted.char_indices() {
            map.chars.push((map.text.len() + i, from.clone()));
        }
        map.text.push_str(converted);
    });
    map
}

/// The length of `convert`'s text for `text`, keeping none of it: the same pieces, converted
/// alike, only counted.
#[cfg(feature = "chinese-convert")]
pub(crate) fn converted_len(text: &str, mode: Convert) -> u64 {
    let mut n = 0u64;
    convert_pieces(text, mode, |converted, _| n += converted.len() as u64);
    n
}

/// `convert`'s pieces of `text`, in order: each converted piece with the source bytes it was
/// converted from.
#[cfg(feature = "chinese-convert")]
fn convert_pieces(text: &str, mode: Convert, mut each: impl FnMut(&str, std::ops::Range<usize>)) {
    use std::sync::{Mutex, OnceLock};
    #[cfg(any(test, feature = "oracle"))]
    crate::oracle::count_conversion();
    static OPENCC: OnceLock<Mutex<opencc_jieba_rs::OpenCC>> = OnceLock::new();
    let cc = OPENCC.get_or_init(|| Mutex::new(opencc_jieba_rs::OpenCC::new())).lock().unwrap_or_else(|e| e.into_inner());
    serial_rayon();
    let mut at = 0;
    while at < text.len() {
        // ponytail: chunks of at most `OPENCC_CHUNK` bytes, cut after whitespace or punctuation
        // when there is some; a longer run of ideographs is cut mid-run, which can split a phrase
        let mut end = (at + OPENCC_CHUNK).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end < text.len() {
            if let Some(cut) = text[at..end].rfind(|c: char| c.is_whitespace() || c.is_ascii_punctuation() || matches!(c, '。' | '，' | '！' | '？' | '；' | '：')) {
                end = at + cut + text[at + cut..].chars().next().map_or(1, char::len_utf8);
            }
        }
        let chunk = &text[at..end];
        let mut pieces = cc.jieba_cut(chunk, true);
        if pieces.concat() != chunk {
            pieces = vec![chunk.to_string()]; // pieces that don't rebuild the chunk: convert it whole
        }
        let mut from = at;
        for piece in &pieces {
            each(&cc.convert(piece, mode.name(), false), from..from + piece.len());
            from += piece.len();
        }
        at = end;
    }
}

#[cfg(all(test, feature = "chinese-convert"))]
mod tests {
    use super::*;
    use crate::Analyzer;

    /// The conversion dictionary opencc-jieba-rs embeds (`Dictionary::new`: its
    /// `dictionary.json.zst`), read from the uncompressed `dictionary.json` beside it in the
    /// checkout Cargo resolved for this build: entry for entry the same maps, as
    /// `fr6-tools/opencc_ratio.py` shows by decoding the embedded file (the crate exposes neither
    /// its maps nor its decoder).
    fn opencc_dictionary() -> serde_json::Value {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let out = std::process::Command::new(env!("CARGO")).args(["metadata", "--format-version=1", "--offline", "--locked", "--features=chinese-convert", "--manifest-path", manifest]).output().expect("cargo metadata runs");
        assert!(out.status.success(), "cargo metadata: {}", String::from_utf8_lossy(&out.stderr));
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let crate_toml = meta["packages"].as_array().unwrap().iter().find(|p| p["name"] == "opencc-jieba-rs").expect("opencc-jieba-rs resolved")["manifest_path"].as_str().unwrap().to_owned();
        let json = std::path::Path::new(&crate_toml).parent().unwrap().join("src/dictionary_lib/dicts/dictionary.json");
        serde_json::from_slice(&std::fs::read(&json).unwrap_or_else(|e| panic!("{}: {e}", json.display()))).unwrap()
    }

    /// fixes-fr6 M2: the bound a highlight charges for a converted value, its bytes times the
    /// mode's growth (`Convert::growth`), holds over every entry OpenCC can apply. One round
    /// writes each span of its input as a copied character or as the value of the entry whose key
    /// is that span (`OpenCC::phrases_cut_convert`: a word's own entry, the longest entry at a
    /// position of it, or a character's), so a round lengthens a text at most by its worst entry's
    /// value bytes over key bytes, or 1, and a mode by the product over its rounds. Here:
    /// - every entry of every map of each round is within the round's growth in the code, and
    ///   each mode's growth is at least the product of its rounds' worst entries;
    /// - every key and every value of every map, converted alone by each mode as a highlight
    ///   converts it, is within `tokenized_bound`;
    /// - each character entry of `s2t` and `t2s` (one round each) is what the runtime converts
    ///   that character to, unless it is a delimiter OpenCC copies: the file is the runtime's.
    #[test]
    fn each_conversions_growth_holds_every_entry() {
        let dict = opencc_dictionary();
        let map = |name: &str| dict[name]["map"].as_object().unwrap_or_else(|| panic!("no map {name} in the dictionary"));
        let mut wrong = Vec::new();
        for (name, mode) in CONVERTS {
            let mut worst_product = (1u128, 1u128);
            for round in mode.rounds() {
                let (num, den) = round.growth;
                let mut worst = (1u64, 1u64, "", ""); // an unmatched character is copied: 1
                for m in round.maps {
                    let entries = map(m);
                    assert!(!entries.is_empty(), "{m}: no entries");
                    for (k, v) in entries {
                        let v = v.as_str().unwrap();
                        let (vb, kb) = (v.len() as u64, k.len() as u64);
                        assert!(kb > 0, "{m}: an empty key");
                        if u128::from(vb) * u128::from(worst.1) > u128::from(worst.0) * u128::from(kb) {
                            worst = (vb, kb, k, v);
                        }
                        if u128::from(vb) * u128::from(den) > u128::from(num) * u128::from(kb) {
                            wrong.push(format!("{name}: {m} {k:?} -> {v:?} grows {vb}/{kb}, past its round's {num}/{den}"));
                        }
                    }
                }
                let at = if worst.2.is_empty() { "no entry above 1".to_string() } else { format!("{:?} -> {:?}", worst.2, worst.3) };
                eprintln!("{name}: round {:?} worst {}/{} at {at}, in the code {num}/{den}", round.maps, worst.0, worst.1);
                worst_product = (worst_product.0 * u128::from(worst.0), worst_product.1 * u128::from(worst.1));
            }
            let (num, den) = mode.growth();
            if u128::from(num) * worst_product.1 < worst_product.0 * u128::from(den) {
                wrong.push(format!("{name}: growth {num}/{den} under its rounds' worst entries' product {}/{}", worst_product.0, worst_product.1));
            }
            let a: Analyzer = format!("chinese_compatible convert={name}").parse().unwrap();
            for entries in dict.as_object().unwrap().values().filter_map(|m| m["map"].as_object()) {
                for (k, v) in entries {
                    for text in [k.as_str(), v.as_str().unwrap()] {
                        let (exact, bound) = (a.tokenized_len(text), a.tokenized_bound(text));
                        if exact > bound {
                            wrong.push(format!("{name}: {text:?} converts to {exact} bytes, past its bound {bound}"));
                        }
                    }
                }
            }
        }
        // a character is looked up in the round's maps in order, the first holding it wins
        for mode in [Convert::S2t, Convert::T2s] {
            let maps = mode.rounds()[0].maps;
            let chars: std::collections::BTreeSet<&String> = maps.iter().flat_map(|m| map(m).keys()).filter(|k| k.chars().count() == 1).collect();
            for k in chars {
                let entry = maps.iter().find_map(|m| map(m).get(k.as_str())).unwrap().as_str().unwrap();
                let got = convert(k, mode).text;
                if got != entry && !opencc_jieba_rs::is_delimiter(k.chars().next().unwrap()) {
                    wrong.push(format!("{}: {k:?} converts to {got:?}, not the dictionary's {entry:?}", mode.name()));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// fixes-fr7 M2: a piece of OpenCC's segmentation converts whole, as 98eb1cb converted it,
    /// so each of its tokens has the whole piece's source bytes; fixes-fr6 cut a piece over 2,142
    /// bytes into parts, each with its own. 714 U+3400 then U+3401, one piece of 2,145 bytes that
    /// no entry converts: under t2s each token spans 0..2145. 1,333 U+34C6 (3,999 bytes), which
    /// ST lengthens to 5,332, past OpenCC's parallel threshold in s2tw's second round: under s2tw
    /// each token spans 0..3999 and is that character's own conversion.
    #[test]
    fn a_piece_converts_whole() {
        let tokens = |form: &str, text: &str| {
            let a: Analyzer = form.parse().unwrap();
            let mut got = Vec::new();
            a.for_each_token(text, |term, span, _| got.push((term.to_string(), span)));
            got
        };
        let ext_a = format!("{}\u{3401}", "\u{3400}".repeat(714));
        let whole = |got: &[(String, Range<usize>)], len: usize| !got.is_empty() && got.iter().all(|(_, span)| *span == (0..len));
        let got = tokens("chinese_compatible convert=t2s", &ext_a);
        assert!(whole(&got, ext_a.len()), "t2s: spans {:?} .. {:?}", got.first().map(|t| &t.1), got.last().map(|t| &t.1));
        let one = tokens("chinese_compatible convert=s2tw", "\u{34C6}");
        let long = "\u{34C6}".repeat(1333);
        let got = tokens("chinese_compatible convert=s2tw", &long);
        assert!(whole(&got, long.len()), "s2tw: spans {:?} .. {:?}", got.first().map(|t| &t.1), got.last().map(|t| &t.1));
        assert!(one.len() == 1 && got.len() == 1333 && got.iter().all(|(term, _)| *term == one[0].0), "s2tw: {:?} for one, {} tokens", one, got.len());
    }
}
