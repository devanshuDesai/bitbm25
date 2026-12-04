use std::ops::Range;

use rust_stemmers::Stemmer;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use super::unicode::is_emoji;
use super::Tokenizer;
use crate::Analyzer;

/// `for_each_token` as it was at 7b39232, frozen, so the restructure can be checked against it.
fn old(a: &Analyzer, text: &str) -> Vec<(String, Range<usize>, u32)> {
    let f = &a.f;
    let fold = |t: &str| -> String { t.nfd().filter(|c| !is_combining_mark(*c)).nfc().collect() };
    let lower = |t: &str| if f.case_fold { t.to_lowercase() } else { t.to_string() };
    let mut out = Vec::new();
    let inc = std::cell::Cell::new(1);
    let mut emit = |term: &str, span: Range<usize>| {
        if term.is_empty() {
            return;
        }
        let Some(max) = f.max_token else { return out.push((term.to_string(), span, inc.replace(1))) };
        let (mut rest, mut span) = (term, span);
        while !rest.is_empty() {
            let mut cut = rest.len().min(max);
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            out.push((rest[..cut].to_string(), span.clone(), inc.replace(1)));
            rest = &rest[cut..];
            span = span.end..span.end;
        }
    };
    if a.tok == Tokenizer::Whitespace {
        let mut at = 0;
        for word in text.split(char::is_whitespace) {
            if !word.is_empty() {
                let w = lower(word);
                emit(&if f.accent_fold { fold(&w) } else { w }, at..at + word.len());
            }
            at += word.len() + text[at + word.len()..].chars().next().map_or(0, char::len_utf8);
        }
        return out;
    }
    let stemmer = f.stem.map(Stemmer::create);
    for (at, seg) in text.split_word_bound_indices() {
        if !seg.chars().any(char::is_alphanumeric) {
            for (off, g) in seg.grapheme_indices(true).filter(|(_, g)| is_emoji(g)) {
                emit(&if f.accent_fold { fold(g) } else { g.to_string() }, at + off..at + off + g.len());
            }
            continue;
        }
        let low = lower(seg);
        if f.stops.contains(low.as_str()) {
            inc.set(inc.get() + 1);
            continue;
        }
        let stemmed = match &stemmer {
            Some(s) => s.stem(&low).into_owned(),
            None => low,
        };
        emit(&if f.accent_fold { fold(&stemmed) } else { stemmed }, at..at + seg.len());
    }
    out
}

fn tokens(a: &Analyzer, text: &str) -> Vec<(String, Range<usize>, u32)> {
    let mut out = Vec::new();
    a.for_each_token(text, |t, span, inc| out.push((t.to_string(), span, inc)));
    out
}

#[test]
fn pipeline_is_todays_analysis() {
    let fixtures = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/tin-analysis/corpus.txt")).unwrap();
    let corpus = crate::oracle::corpus(500, 3, 40);
    let extra = ["Café, naïve RÉSUMÉ! ΟΔΟΣ İstanbul ﬁn Straße", "The running dogs aren't here; they were RUNNING.", "Les étés français étaient là, où ça ?"];
    let texts: Vec<&str> = fixtures.lines().chain(corpus.iter().map(String::as_str)).chain(extra).collect();
    let configs = [
        "whitespace",
        "whitespace case=fold accents=fold maxtoken=4",
        "standard",
        "standard stem=english stop=english",
        "standard stem=french stop=french",
        "standard case=preserve accents=preserve maxtoken=4",
        "standard accents=preserve maxtoken=none",
    ];
    for config in configs {
        let a: Analyzer = config.parse().unwrap();
        for text in &texts {
            assert_eq!(tokens(&a, text), old(&a, text), "{config}: {text:?}");
        }
    }
}
