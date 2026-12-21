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
}

/// ICU4X's word segments (auto mode: dictionaries for Chinese, Japanese, Thai, Lao, Khmer,
/// Burmese) that hold an alphanumeric character.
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

#[cfg(feature = "jieba")]
fn jieba_rs() -> &'static jieba_rs::Jieba {
    static JIEBA: std::sync::OnceLock<jieba_rs::Jieba> = std::sync::OnceLock::new();
    JIEBA.get_or_init(jieba_rs::Jieba::new)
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

/// The most source bytes OpenCC converts at once (`convert_pieces`): under its parallel
/// threshold, so it starts no thread, and the most its work on a value grows with
/// (`heap_bound`'s `convert_heap`).
pub(crate) const OPENCC_CHUNK: usize = 4000;

/// `text` converted by OpenCC, with each converted piece's source bytes. Converted piece by
/// piece along OpenCC's own segmentation, in chunks under its parallel threshold, so no thread
/// is ever started (a host such as Postgres must not see one).
#[cfg(feature = "chinese-convert")]
pub(crate) fn convert(text: &str, mode: Convert) -> super::ngram::SourceMap {
    let mut map = super::ngram::SourceMap { text: String::with_capacity(text.len()), chars: Vec::new() };
    convert_pieces(text, mode, &|| false, |converted, from| {
        for (i, _) in converted.char_indices() {
            map.chars.push((map.text.len() + i, from.clone()));
        }
        map.text.push_str(converted);
    });
    map
}

/// The length of `convert`'s text for `text`, keeping none of it: the same pieces, converted
/// alike, only counted, one chunk at a time; None where `stop`, polled before each chunk, says
/// so.
#[cfg(feature = "chinese-convert")]
pub(crate) fn converted_len(text: &str, mode: Convert, stop: &dyn Fn() -> bool) -> Option<u64> {
    let mut n = 0u64;
    convert_pieces(text, mode, stop, |converted, _| n += converted.len() as u64).then_some(n)
}

/// `convert`'s pieces of `text`, in order: each converted piece with the source bytes it was
/// converted from. `stop` is polled before each chunk; false where it said so, the rest left
/// unconverted.
#[cfg(feature = "chinese-convert")]
fn convert_pieces(text: &str, mode: Convert, stop: &dyn Fn() -> bool, mut each: impl FnMut(&str, std::ops::Range<usize>)) -> bool {
    use std::sync::{Mutex, OnceLock};
    #[cfg(any(test, feature = "oracle"))]
    crate::oracle::count_conversion();
    static OPENCC: OnceLock<Mutex<opencc_jieba_rs::OpenCC>> = OnceLock::new();
    let cc = OPENCC.get_or_init(|| Mutex::new(opencc_jieba_rs::OpenCC::new())).lock().unwrap_or_else(|e| e.into_inner());
    let mut at = 0;
    while at < text.len() {
        if stop() {
            return false;
        }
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
        for piece in pieces {
            let len = piece.len();
            each(&cc.convert(&piece, mode.name(), false), from..from + len);
            from += len;
        }
        at = end;
    }
    true
}
