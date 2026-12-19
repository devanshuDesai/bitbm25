//! Lindera morphological analysis (cargo features `lindera-zh`, `lindera-ja`, `lindera-ko`:
//! CC-CEDICT, IPADIC, ko-dic), normal mode, as ParadeDB configures it. `nfkc=on` normalizes
//! through a source map so token ranges stay in the original bytes.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use lindera::dictionary::load_dictionary;
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use lindera_analysis::token_filter::japanese_reading_form::JapaneseReadingFormTokenFilter;
use lindera_analysis::token_filter::korean_reading_form::KoreanReadingFormTokenFilter;
use lindera_analysis::token_filter::BoxTokenFilter;
use lindera_analysis::tokenizer::Tokenizer;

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

/// Each token Lindera gives `text` (nothing for text that is only whitespace), with its bytes.
pub(crate) fn lindera(text: &str, lang: Lang, nfkc: bool, keep_ws: bool, reading: bool, mut emit: impl FnMut(&str, Range<usize>) -> std::ops::ControlFlow<()>) -> std::ops::ControlFlow<()> {
    if text.trim().is_empty() {
        return std::ops::ControlFlow::Continue(());
    }
    // ponytail: a dictionary that fails to load yields no tokens; it is embedded, so only a
    // corrupt build can fail, and the build's own tests load each one
    let Some(t) = tokenizer(lang, keep_ws, reading) else { return std::ops::ControlFlow::Continue(()) };
    if nfkc {
        let map = super::ngram::SourceMap::rewrite(text, |g, out| out.extend(unicode_normalization::UnicodeNormalization::nfkc(g)));
        let tokens = t.tokenize(&map.text);
        debug_assert!(tokens.is_ok(), "Lindera failed on {:?}", map.text);
        for tok in tokens.into_iter().flatten() {
            emit(&tok.surface, map.source_of(tok.byte_start..tok.byte_end))?;
        }
    } else {
        // ponytail: Lindera's tokenize fails only on a dictionary error, which `loads` rules out
        // at parse; were it to fail, the value would have no terms (no error path from here)
        let tokens = t.tokenize(text);
        debug_assert!(tokens.is_ok(), "Lindera failed on {text:?}");
        for tok in tokens.into_iter().flatten() {
            emit(&tok.surface, tok.byte_start..tok.byte_end)?;
        }
    }
    std::ops::ControlFlow::Continue(())
}
