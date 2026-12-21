//! Lindera morphological analysis (cargo features `lindera-zh`, `lindera-ja`, `lindera-ko`:
//! CC-CEDICT, IPADIC, ko-dic), normal mode, as ParadeDB configures it. `nfkc=on` normalizes
//! through a source map so token ranges stay in the original bytes.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use lindera::dictionary::{load_dictionary, Lattice};
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use lindera_analysis::token_filter::japanese_reading_form::JapaneseReadingFormTokenFilter;
use lindera_analysis::token_filter::korean_reading_form::KoreanReadingFormTokenFilter;
use lindera_analysis::token_filter::BoxTokenFilter;
use lindera_analysis::tokenizer::Tokenizer;
use unicode_segmentation::UnicodeSegmentation;

use super::Lindera as Lang;

/// One tokenizer per (language, keep_whitespace, reading_form), built on first use.
fn tokenizer(lang: Lang, keep_ws: bool, reading: bool) -> Option<Arc<Tokenizer>> {
    static CACHE: OnceLock<[OnceLock<Option<Arc<Tokenizer>>>; 12]> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::array::from_fn(|_| OnceLock::new()));
    let i = lang as usize * 4 + keep_ws as usize * 2 + reading as usize;
    cache[i]
        .get_or_init(|| {
            let uri = match lang {
                #[cfg(feature = "lindera-zh")]
                Lang::Zh => "embedded://cc-cedict",
                Lang::Ja => "embedded://ipadic",
                Lang::Ko => "embedded://ko-dic",
            };
            let dictionary = load_dictionary(uri).ok()?;
            let mut t = Tokenizer::new(Segmenter::new(Mode::Normal, dictionary, None).keep_whitespace(keep_ws));
            match (reading, lang) {
                (true, Lang::Ja) => {
                    t.append_token_filter(BoxTokenFilter::from(JapaneseReadingFormTokenFilter::new()));
                }
                (true, Lang::Ko) => {
                    t.append_token_filter(BoxTokenFilter::from(KoreanReadingFormTokenFilter::new()));
                }
                _ => {}
            }
            Some(Arc::new(t))
        })
        .clone()
}

/// Whether `lang`'s embedded dictionary loads (checked when an analyzer naming it is parsed, so
/// a broken build is refused up front rather than indexing nothing).
pub(crate) fn loads(lang: Lang) -> bool {
    tokenizer(lang, false, false).is_some()
}

/// Lindera's own sentence cut (lindera 6.2, `segmenter::find_sentence_end`): after `\n`, `\t`,
/// `。` or `、`, else at the first character boundary at least this many bytes past the sentence's
/// start. A private constant there; `chunks_tokenize_as_the_whole_text` holds this to it.
const MAX_SENTENCE: usize = 32 * 1024;

/// The most bytes of one Lindera sentence: a forced cut falls at the first character boundary
/// at least `MAX_SENTENCE` bytes in, within a character's 4 bytes of it.
pub(crate) const SENTENCE_BYTES: usize = MAX_SENTENCE + 3;

/// The text Lindera tokenizes in one call is cut, past this many bytes, at the next of its own
/// sentence ends (fixes-fr6 C2), so its token list, and under `nfkc=on` the normalized text and
/// its source map, hold one chunk: at most `CHUNK_BYTES`.
const CHUNK: usize = 32 * 1024;

/// The most bytes of one chunk: a chunk ends with the first sentence to end at or past `CHUNK`
/// bytes, which began before it and is at most `SENTENCE_BYTES` long.
pub(crate) const CHUNK_BYTES: usize = CHUNK - 1 + SENTENCE_BYTES;

/// Whether a Lindera sentence ends after the character `c`, the sentence having `len` bytes
/// with it (`MAX_SENTENCE`). Delimiters end at a character's last byte and a forced cut falls at
/// a character boundary, so following the text a character at a time finds every end.
#[inline]
fn ends_sentence(c: char, len: usize) -> bool {
    matches!(c, '\n' | '\t' | '。' | '、') || len >= MAX_SENTENCE
}

/// Each token Lindera gives `text` (nothing for text that is only whitespace), with its bytes.
/// Lindera tokenizes sentence by sentence, each alone, so cutting its text at its own sentence
/// ends changes no token: past `CHUNK` bytes it is given a chunk at a time, one lattice reused
/// and released past each chunk (`release`), and under `nfkc=on` the value is normalized
/// (cluster by cluster, as `SourceMap::rewrite`) into one chunk at a time.
pub(crate) fn lindera(text: &str, lang: Lang, nfkc: bool, keep_ws: bool, reading: bool, mut emit: impl FnMut(&str, Range<usize>)) {
    if text.trim().is_empty() {
        return;
    }
    // ponytail: a dictionary that fails to load yields no tokens; it is embedded, so only a
    // corrupt build can fail, and the build's own tests load each one
    let Some(t) = tokenizer(lang, keep_ws, reading) else { return };
    let mut lattice = Lattice::default();
    // ponytail: Lindera's tokenize fails only on a dictionary error, which `loads` rules out
    // at parse; were it to fail, the value would have no terms (no error path from here)
    let tokenize = |chunk: &str, lattice: &mut Lattice, emit: &mut dyn FnMut(&str, Range<usize>)| {
        release(lattice);
        let tokens = t.tokenize_with_lattice(chunk, lattice);
        debug_assert!(tokens.is_ok(), "Lindera failed on {chunk:?}");
        for tok in tokens.into_iter().flatten() {
            emit(&tok.surface, tok.byte_start..tok.byte_end);
        }
    };
    if !nfkc {
        if text.len() <= CHUNK {
            tokenize(text, &mut lattice, &mut emit);
            return;
        }
        let (mut from, mut start) = (0, 0); // the chunk's start, the sentence's
        for (i, c) in text.char_indices() {
            let end = i + c.len_utf8();
            if ends_sentence(c, end - start) {
                start = end;
                if end - from >= CHUNK {
                    tokenize(&text[from..end], &mut lattice, &mut |w: &str, r: Range<usize>| emit(w, from + r.start..from + r.end));
                    from = end;
                }
            }
        }
        if from < text.len() {
            tokenize(&text[from..], &mut lattice, &mut |w: &str, r: Range<usize>| emit(w, from + r.start..from + r.end));
        }
        return;
    }
    let mut map = super::ngram::SourceMap { text: String::with_capacity(text.len().min(CHUNK)), chars: Vec::new() };
    let mut start = 0; // the sentence's start in the chunk
    let mut flush = |map: &mut super::ngram::SourceMap, lattice: &mut Lattice| {
        tokenize(map.text.as_str(), lattice, &mut |w: &str, r: Range<usize>| emit(w, map.source_of(r)));
        map.text.clear();
        map.chars.clear();
    };
    for (at, g) in text.grapheme_indices(true) {
        super::nf::normalize(super::nf::Form::Nfkc, g, |c| {
            map.chars.push((map.text.len(), at..at + g.len()));
            map.text.push(c);
            let len = map.text.len();
            if ends_sentence(c, len - start) {
                start = len;
                if len >= CHUNK {
                    flush(&mut map, &mut lattice);
                    start = 0;
                }
            }
        });
    }
    if !map.text.is_empty() {
        flush(&mut map, &mut lattice);
    }
}

/// Gives back what `lattice` grew past each position's 16 edges for the chunks before (Lindera's
/// `Lattice::shrink_to` under its capacity; the positions and buffers it keeps are reused, and a
/// position within its 16 edges is not reallocated), so a chunk's lattice holds no more edges
/// than the chunk's own sentences leave (`heap_bound`'s `lindera_heap`). Nothing before the
/// first chunk. The tokens are Lindera's either way (`chunks_tokenize_as_the_whole_text`).
fn release(lattice: &mut Lattice) {
    if let Some(below) = lattice.capacity().checked_sub(1) {
        lattice.shrink_to(below);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The languages this build's dictionaries load.
    fn langs() -> Vec<Lang> {
        let mut all = vec![Lang::Ja, Lang::Ko];
        #[cfg(feature = "lindera-zh")]
        all.push(Lang::Zh);
        all.into_iter().filter(|&l| loads(l)).collect()
    }

    /// Lindera's tokens of the whole value in one call, as before fixes-fr6 C2.
    fn whole(text: &str, lang: Lang, nfkc: bool, keep_ws: bool, reading: bool) -> Vec<(String, Range<usize>)> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let t = tokenizer(lang, keep_ws, reading).unwrap();
        if nfkc {
            let map = super::super::ngram::SourceMap::rewrite(text, |g, out| super::super::nf::normalize(super::super::nf::Form::Nfkc, g, |c| out.push(c)));
            t.tokenize(&map.text).unwrap().into_iter().map(|tok| (tok.surface.to_string(), map.source_of(tok.byte_start..tok.byte_end))).collect()
        } else {
            t.tokenize(text).unwrap().into_iter().map(|tok| (tok.surface.to_string(), tok.byte_start..tok.byte_end)).collect()
        }
    }

    /// Values around and past `CHUNK` bytes: sentences of every delimiter, delimiters that NFKC
    /// makes (U+FF61, U+FF64), runs with no delimiter that Lindera cuts at 32 KiB (of 1-, 3- and
    /// 4-byte characters, so the cut falls past the boundary by 0 to 3 bytes), text NFKC lengthens
    /// (U+FDFA) or composes across a chunk's end (half-width kana and their sound marks), and
    /// whitespace.
    fn values() -> Vec<String> {
        let pool: Vec<&str> = vec!["日本語の文章です", "東京都に行きました", "私は学生", "안녕하세요", "한국어 문장입니다", "我们是中国人", "北京大学", "abc", "123", " ", "  ", "\n", "\t", "。", "、", "\u{FF61}", "\u{FF64}", "\u{FDFA}", "ｶﾞｷﾞ", "ﾊﾟﾋﾟ", "\u{3099}", "😀", "𠮷野家", "ﬁ", "㍿"];
        let mut r = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: usize| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % n as u64) as usize
        };
        let mut out = vec![String::new(), " \n\t ".into(), "日本".into(), "a".repeat(CHUNK), "a".repeat(CHUNK + 1)];
        for run in ["a", "あ", "𠮷", "\u{FDFA}"] {
            // no delimiter: Lindera's forced cuts, at each offset past a character boundary
            for pad in 0..4 {
                out.push(format!("{}{}", "x".repeat(pad), run.repeat(2 * MAX_SENTENCE / run.len() + 7)));
            }
        }
        for i in 0..12 {
            let target = [CHUNK / 2, CHUNK - 3, CHUNK + 5, 2 * CHUNK + 11][i % 4];
            let mut s = String::new();
            while s.len() < target {
                if next(40) == 0 {
                    // a long run with no delimiter
                    let w = ["あ", "ア", "日", "가", "z", "\u{FDFA}", "ｶﾞ"][next(7)];
                    s.push_str(&w.repeat(1 + next(MAX_SENTENCE / 2)));
                } else {
                    s.push_str(pool[next(pool.len())]);
                }
            }
            out.push(s);
        }
        out
    }

    /// fixes-fr6 C2: tokenizing a chunk at a time, at Lindera's own sentence ends, gives the
    /// tokens of the whole value in one call, byte for byte and range for range, for every built
    /// language, with and without `nfkc`, reading forms and whitespace kept. (Some 30 MB through
    /// Lindera: phase 2 runs it in release.)
    #[test]
    fn chunks_tokenize_as_the_whole_text() {
        let values = values();
        for lang in langs() {
            for (nfkc, reading, keep_ws) in [(false, false, false), (true, false, false), (false, true, true), (true, true, false)] {
                for v in &values {
                    let mut got = Vec::new();
                    lindera(v, lang, nfkc, keep_ws, reading, |w, r| got.push((w.to_string(), r)));
                    let want = whole(v, lang, nfkc, keep_ws, reading);
                    if got != want {
                        let at = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
                        panic!("{lang:?} nfkc {nfkc} reading {reading} keep_ws {keep_ws}, {} bytes: {} tokens, want {}; first difference at {at}: {:?} vs {:?}", v.len(), got.len(), want.len(), got.get(at), want.get(at));
                    }
                }
            }
        }
    }

    /// No chunk passes `CHUNK_BYTES`: the longest text one call is given, normalized or not.
    #[test]
    fn chunks_within_their_bytes() {
        for v in values() {
            for nfkc in [false, true] {
                // the chunks' ends, recomputed as `lindera` cuts them
                let text: String = if nfkc { super::super::ngram::SourceMap::rewrite(&v, |g, out| super::super::nf::normalize(super::super::nf::Form::Nfkc, g, |c| out.push(c))).text } else { v.clone() };
                let (mut from, mut start, mut longest) = (0, 0, 0);
                for (i, c) in text.char_indices() {
                    let end = i + c.len_utf8();
                    if ends_sentence(c, end - start) {
                        assert!(end - start <= SENTENCE_BYTES, "a sentence of {} bytes", end - start);
                        start = end;
                        if end - from >= CHUNK {
                            longest = longest.max(end - from);
                            from = end;
                        }
                    }
                }
                longest = longest.max(text.len() - from);
                assert!(longest <= CHUNK_BYTES, "nfkc {nfkc}: a chunk of {longest} bytes");
            }
        }
    }
}
