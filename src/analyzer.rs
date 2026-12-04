//! Text to terms, the same way at index time and at query time. The host stores the analyzer's
//! text form (`Display` / `FromStr`) with its index, and `ANALYSIS_VERSION` next to it.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::ops::Range;
use std::str::FromStr;
use std::sync::Arc;

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::{PositionGaps, TextValue};

/// Languages for `stem=` and `stop=`: the Snowball stemmers, with their NLTK stopword list codes.
const LANGUAGES: [(&str, Algorithm, &str); 18] = [
    ("arabic", Algorithm::Arabic, "ar"),
    ("danish", Algorithm::Danish, "da"),
    ("dutch", Algorithm::Dutch, "nl"),
    ("english", Algorithm::English, "en"),
    ("finnish", Algorithm::Finnish, "fi"),
    ("french", Algorithm::French, "fr"),
    ("german", Algorithm::German, "de"),
    ("greek", Algorithm::Greek, "el"),
    ("hungarian", Algorithm::Hungarian, "hu"),
    ("italian", Algorithm::Italian, "it"),
    ("norwegian", Algorithm::Norwegian, "no"),
    ("portuguese", Algorithm::Portuguese, "pt"),
    ("romanian", Algorithm::Romanian, "ro"),
    ("russian", Algorithm::Russian, "ru"),
    ("spanish", Algorithm::Spanish, "es"),
    ("swedish", Algorithm::Swedish, "sv"),
    ("tamil", Algorithm::Tamil, "ta"),
    ("turkish", Algorithm::Turkish, "tr"),
];

/// Bumped whenever any analyzer's output for any text changes, so a host that stored terms made by
/// another version can tell (and rebuild) instead of searching them with different terms.
pub const ANALYSIS_VERSION: u32 = 1;

/// Longest a term may be under `maxtoken=`, in bytes, and the shortest limit allowed.
const MAX_TOKEN_BYTES: std::ops::RangeInclusive<usize> = 4..=2692;

/// How text becomes terms. Its text form (`FromStr`, `Display`) is what a host stores:
///
/// `<standard|whitespace> [case=fold|preserve] [accents=fold|preserve] [stem=<language>]
/// [stop=<language>] [maxtoken=<4..2692>|none]`
///
/// - `whitespace` splits on Unicode whitespace. Its defaults are `case=preserve
///   accents=preserve maxtoken=none`: text that is already terms stays as it is.
/// - `standard` splits into Unicode words (UAX #29), and keeps each emoji (an emoji form in the
///   Unicode emoji data, alone or as a sequence) as a term of its own. Its defaults are `case=fold
///   accents=fold maxtoken=256`, TIN's default analysis. `stop=` drops stopwords and `stem=`
///   stems (Snowball); both need `standard`, and `stem=` needs `case=fold`.
/// - `case=fold` lowercases; `accents=fold` removes combining marks (canonical decomposition,
///   marks dropped, recomposed), so compatibility forms such as `ﬁ` or fullwidth letters stay.
///   Stemming comes before accent folding, since the stemmers expect accented input.
/// - `maxtoken=N` splits a longer term into pieces of at most N bytes, on character boundaries;
///   each piece is a term.
#[derive(Clone)]
pub struct Analyzer {
    standard: bool,
    case_fold: bool,
    accent_fold: bool,
    max_token: Option<usize>,
    stem: Option<usize>, // index into LANGUAGES
    stop: Option<usize>,
    stops: Arc<HashSet<&'static str>>,
}

impl Analyzer {
    pub fn whitespace() -> Analyzer {
        Analyzer { standard: false, case_fold: false, accent_fold: false, max_token: None, stem: None, stop: None, stops: Arc::default() }
    }

    /// The terms of `text`, in order, repeats included. A row's length is how many there are.
    pub fn terms(&self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.for_each_term(text, |t| out.push(t.to_string()));
        out
    }

    /// Whether this changes characters (case or accents) at all, so a pattern must be normalized.
    pub(crate) fn folds(&self) -> bool {
        self.case_fold || self.accent_fold
    }

    /// `text` lowercased if this folds case.
    pub(crate) fn lower(&self, text: &str) -> String {
        if self.case_fold { text.to_lowercase() } else { text.to_string() }
    }

    /// `text` with its characters as terms have them: lowercased and accents folded as configured.
    /// Nothing is split, dropped or stemmed, so this suits a query pattern, which names part of a term.
    pub(crate) fn normalize(&self, text: &str) -> String {
        let lower = self.lower(text);
        if self.accent_fold { fold(&lower) } else { lower }
    }

    pub(crate) fn for_each_term(&self, text: &str, mut f: impl FnMut(&str)) {
        self.for_each_term_at(text, |term, _| f(term))
    }

    /// Calls `f` with each term of `text`, in order, and the bytes of `text` its word takes up. A
    /// word that yields no term (a stopword) is skipped. A word split by `maxtoken` yields several
    /// terms: the first with the word's bytes, the others with an empty range at its end. So the
    /// ranges ascend without overlapping; `snippet` counts on that.
    pub(crate) fn for_each_term_at(&self, text: &str, mut f: impl FnMut(&str, Range<usize>)) {
        self.for_each_token(text, |term, span, _| f(term, span))
    }

    /// `for_each_term_at` with each term's position increment: 1 normally, 1 + the number of
    /// tokens dropped (stopwords) since the term before, 0 for a term at the previous one's
    /// position. Where terms go is `field_tokens`'s business.
    pub(crate) fn for_each_token(&self, text: &str, mut f: impl FnMut(&str, Range<usize>, u32)) {
        let inc = std::cell::Cell::new(1);
        let mut f = |term: &str, span: Range<usize>| f(term, span, inc.replace(1));
        if !self.standard {
            let mut at = 0;
            for word in text.split(char::is_whitespace) {
                if word.is_empty() {
                } else if self.folds() {
                    self.emit(&self.normalize(word), at..at + word.len(), &mut f);
                } else {
                    self.emit(word, at..at + word.len(), &mut f); // nothing to change: no copy
                }
                at += word.len() + text[at + word.len()..].chars().next().map_or(0, char::len_utf8);
            }
            return;
        }
        let stemmer = self.stem.map(|i| Stemmer::create(LANGUAGES[i].1));
        for (at, seg) in text.split_word_bound_indices() {
            if !seg.chars().any(char::is_alphanumeric) {
                for (off, g) in seg.grapheme_indices(true).filter(|(_, g)| is_emoji(g)) {
                    let span = at + off..at + off + g.len();
                    self.emit(&if self.accent_fold { fold(g) } else { g.to_string() }, span, &mut f);
                }
                continue;
            }
            let lower = self.lower(seg);
            if self.stops.contains(lower.as_str()) {
                inc.set(inc.get() + 1);
                continue;
            }
            let stemmed = match &stemmer {
                Some(s) => s.stem(&lower).into_owned(),
                None => lower,
            };
            let term = if self.accent_fold { fold(&stemmed) } else { stemmed };
            self.emit(&term, at..at + seg.len(), &mut f);
        }
    }

    /// This analyzer without stemming, stopwords or `maxtoken` (same tokenizer and folding): how
    /// query literals that TIN never stems (wildcards, fuzzy, ranges) are tokenized.
    pub(crate) fn literal(&self) -> Analyzer {
        Analyzer { max_token: None, stem: None, stop: None, stops: Arc::default(), ..self.clone() }
    }

    /// This analyzer with its stopwords off and nothing else changed: a query word that yields
    /// terms here but none from `self` was removed by stopwords alone (it drops out of the query,
    /// where a word removed by anything else matches nothing).
    pub(crate) fn without_stop(&self) -> Analyzer {
        Analyzer { stop: None, stops: Arc::default(), ..self.clone() }
    }

    /// The longest term in bytes, if `maxtoken` cuts longer ones.
    #[allow(dead_code)] // the host passes it as `TinqlOptions::index_max_token`
    pub(crate) fn max_token(&self) -> Option<usize> {
        self.max_token
    }

    /// `term` as `maxtoken` cuts it: its pieces, the first with `span`, the rest empty at its end.
    fn emit(&self, term: &str, span: Range<usize>, f: &mut impl FnMut(&str, Range<usize>)) {
        if term.is_empty() {
            return;
        }
        let Some(max) = self.max_token else { return f(term, span) };
        let (mut rest, mut span) = (term, span);
        while !rest.is_empty() {
            let mut cut = rest.len().min(max);
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            f(&rest[..cut], span.clone());
            rest = &rest[cut..];
            span = span.end..span.end;
        }
    }
}

/// Calls `f` with each term of a field's `value` and its position, as an index stores it:
/// `Collapse` places each term one after the last kept one (array elements follow on), the first
/// at 0; `Preserve` counts dropped tokens too (`for_each_token`'s increments) and puts 100
/// positions between array elements. The builder, the oracle and row rechecks all place terms
/// through this, so they can't disagree.
pub(crate) fn field_tokens(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str, u32)) {
    match value {
        TextValue::One(t) => place(a, gaps, &[t], f),
        TextValue::Many(ts) => place(a, gaps, ts, f),
    }
}

fn place(a: &Analyzer, gaps: PositionGaps, elements: &[&str], mut f: impl FnMut(&str, u32)) {
    let mut last = -1i64; // the last term's position
    for (k, text) in elements.iter().enumerate() {
        let mut first = true;
        a.for_each_token(text, |term, _, inc| {
            last += match gaps {
                PositionGaps::Collapse => inc.min(1) as i64,
                PositionGaps::Preserve if first && k > 0 => inc as i64 + 99,
                PositionGaps::Preserve => inc as i64,
            };
            first = false;
            f(term, last as u32);
        });
    }
}

/// `text` without its accents: canonically decomposed (NFD), combining marks dropped, recomposed.
fn fold(text: &str) -> String {
    text.nfd().filter(|c| !is_combining_mark(*c)).nfc().collect()
}

/// Whether the grapheme cluster `g` is an emoji form: a sequence (ZWJ, modifier, flag, keycap,
/// tag) that starts with an emoji character or component, or a single emoji character. A single
/// emoji-presentation character with a redundant U+FE0F selector is not one (`⭐\u{fe0f}`), nor is a
/// lone component such as `#` or a skin tone. These are the forms Unicode's emoji data lists.
fn is_emoji(g: &str) -> bool {
    use unicode_properties::{EmojiStatus as S, UnicodeEmoji};
    let mut chars = g.chars().filter(|&c| c != '\u{fe0e}');
    let Some(first) = chars.next() else { return false };
    let rest: Vec<char> = chars.collect();
    let status = first.emoji_status();
    if rest.iter().any(|&c| c != '\u{fe0f}') {
        return first.is_emoji_char_or_emoji_component();
    }
    let presentation = matches!(status, S::EmojiPresentation | S::EmojiPresentationAndModifierBase);
    first.is_emoji_char() && !first.is_emoji_component() && !(presentation && !rest.is_empty())
}

impl Default for Analyzer {
    fn default() -> Analyzer {
        Analyzer { standard: true, case_fold: true, accent_fold: true, max_token: Some(256), ..Analyzer::whitespace() }
    }
}

impl FromStr for Analyzer {
    type Err = io::Error;

    fn from_str(config: &str) -> io::Result<Analyzer> {
        let bad = || crate::refuse("analyzer-config-invalid", format!("bad analyzer config {config:?}"));
        let mut words = config.split_ascii_whitespace();
        let mut a = match words.next() {
            Some("whitespace") => Analyzer::whitespace(),
            Some("standard") => Analyzer::default(),
            _ => return Err(bad()),
        };
        let mut seen = HashSet::new();
        for w in words {
            let (key, value) = w.split_once('=').ok_or_else(bad)?;
            if !seen.insert(key) {
                return Err(bad());
            }
            let fold = |v: &str| match v {
                "fold" => Ok(true),
                "preserve" => Ok(false),
                _ => Err(bad()),
            };
            match key {
                "case" => a.case_fold = fold(value)?,
                "accents" => a.accent_fold = fold(value)?,
                "maxtoken" if value == "none" => a.max_token = None,
                "maxtoken" => a.max_token = Some(value.parse().ok().filter(|n| MAX_TOKEN_BYTES.contains(n)).ok_or_else(bad)?),
                "stem" | "stop" if a.standard => {
                    let i = LANGUAGES.iter().position(|l| l.0 == value).ok_or_else(bad)?;
                    *if key == "stem" { &mut a.stem } else { &mut a.stop } = Some(i);
                }
                _ => return Err(bad()),
            }
        }
        if a.stem.is_some() && !a.case_fold {
            return Err(crate::refuse("analyzer-config-invalid", format!("bad analyzer config {config:?}: stem= needs case=fold")));
        }
        if let Some(i) = a.stop {
            let list = stop_words::lookup(LANGUAGES[i].2).ok_or_else(bad)?;
            a.stops = Arc::new(list.iter().copied().collect());
        }
        Ok(a)
    }
}

impl fmt::Display for Analyzer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let fold = |on: bool| if on { "fold" } else { "preserve" };
        f.write_str(if self.standard { "standard" } else { "whitespace" })?;
        write!(f, " case={} accents={}", fold(self.case_fold), fold(self.accent_fold))?;
        if let Some(i) = self.stem {
            write!(f, " stem={}", LANGUAGES[i].0)?;
        }
        if let Some(i) = self.stop {
            write!(f, " stop={}", LANGUAGES[i].0)?;
        }
        match self.max_token {
            Some(n) => write!(f, " maxtoken={n}"),
            None => f.write_str(" maxtoken=none"),
        }
    }
}

impl fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Analyzer({self})")
    }
}

impl PartialEq for Analyzer {
    fn eq(&self, o: &Self) -> bool {
        let key = |a: &Analyzer| (a.standard, a.case_fold, a.accent_fold, a.max_token, a.stem, a.stop);
        key(self) == key(o)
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
                                assert!(tok == "whitespace" && !extra.is_empty() || case == " case=preserve" && extra.contains("stem"), "{form}");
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
        field_tokens(a, gaps, v, |t, p| out.push((t.to_string(), p)));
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
