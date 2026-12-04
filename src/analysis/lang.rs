//! Languages for `stem=` and `stop=`: one table, giving each its ISO 639-1 code (what SQL takes),
//! its name (what the text form writes), its stemmer and whether it has a stopword list.

use std::borrow::Cow;

use rust_stemmers::{Algorithm, Stemmer};

/// A stemmer: Snowball's (as `rust-stemmers` has it, as Lead) or one of `tantivy-stemmers`'s two.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Stem {
    Snowball(Algorithm),
    Czech,
    Polish,
}

/// A stemmer ready to run.
pub(crate) enum Stemming {
    Snowball(Stemmer),
    Fn(fn(&str) -> Cow<'_, str>),
}

impl Stem {
    pub(crate) fn create(self) -> Stemming {
        match self {
            Stem::Snowball(a) => Stemming::Snowball(Stemmer::create(a)),
            Stem::Czech => Stemming::Fn(tantivy_stemmers::algorithms::czech_dolamic_aggressive),
            Stem::Polish => Stemming::Fn(tantivy_stemmers::algorithms::polish_yarovoy),
        }
    }
}

impl Stemming {
    pub(crate) fn stem<'a>(&self, word: &'a str) -> Cow<'a, str> {
        match self {
            Stemming::Snowball(s) => s.stem(word),
            Stemming::Fn(f) => f(word),
        }
    }
}

pub(crate) struct Lang {
    pub(crate) iso: &'static str,
    pub(crate) name: &'static str,
    pub(crate) stem: Option<Stem>,
    /// Whether the `stop-words` crate has a list for `iso` (NLTK's, or stopwords-iso's for
    /// Czech and Polish).
    pub(crate) stop: bool,
}

const fn l(iso: &'static str, name: &'static str, stem: Option<Stem>, stop: bool) -> Lang {
    Lang { iso, name, stem, stop }
}

use Algorithm as A;
use Stem::Snowball as S;

/// Sorted by name, so `stop=` lists sort by index and by name alike.
pub(crate) const LANGUAGES: [Lang; 35] = [
    l("sq", "albanian", None, true),
    l("ar", "arabic", Some(S(A::Arabic)), true),
    l("az", "azerbaijani", None, true),
    l("eu", "basque", None, true),
    l("be", "belarusian", None, true),
    l("bn", "bengali", None, true),
    l("ca", "catalan", None, true),
    l("zh", "chinese", None, true),
    l("cs", "czech", Some(Stem::Czech), true),
    l("da", "danish", Some(S(A::Danish)), true),
    l("nl", "dutch", Some(S(A::Dutch)), true),
    l("en", "english", Some(S(A::English)), true),
    l("fi", "finnish", Some(S(A::Finnish)), true),
    l("fr", "french", Some(S(A::French)), true),
    l("de", "german", Some(S(A::German)), true),
    l("el", "greek", Some(S(A::Greek)), true),
    l("he", "hebrew", None, true),
    l("hinglish", "hinglish", None, true),
    l("hu", "hungarian", Some(S(A::Hungarian)), true),
    l("id", "indonesian", None, true),
    l("it", "italian", Some(S(A::Italian)), true),
    l("kk", "kazakh", None, true),
    l("ne", "nepali", None, true),
    l("no", "norwegian", Some(S(A::Norwegian)), true),
    l("pl", "polish", Some(Stem::Polish), true),
    l("pt", "portuguese", Some(S(A::Portuguese)), true),
    l("ro", "romanian", Some(S(A::Romanian)), true),
    l("ru", "russian", Some(S(A::Russian)), true),
    l("sl", "slovenian", None, true),
    l("es", "spanish", Some(S(A::Spanish)), true),
    l("sv", "swedish", Some(S(A::Swedish)), true),
    l("tg", "tajik", None, true),
    l("ta", "tamil", Some(S(A::Tamil)), true),
    l("tr", "turkish", Some(S(A::Turkish)), true),
    l("uz", "uzbek", None, true),
];

/// The index of the language named `name` (text form).
pub(crate) fn by_name(name: &str) -> Option<usize> {
    LANGUAGES.iter().position(|l| l.name == name)
}

/// The text form's name of the language with ISO 639-1 code `iso` (or `hinglish`), for hosts
/// that take codes, as SQL does.
pub fn analysis_language(iso: &str) -> Option<&'static str> {
    LANGUAGES.iter().find(|l| l.iso == iso).map(|l| l.name)
}

/// The stopword list of language `i`, as the crate ships it.
pub(crate) fn stopwords(i: usize) -> &'static [&'static str] {
    stop_words::lookup(LANGUAGES[i].iso).unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        assert!(LANGUAGES.windows(2).all(|w| w[0].name < w[1].name), "sorted by name");
        for (i, l) in LANGUAGES.iter().enumerate() {
            assert_eq!(!stopwords(i).is_empty(), l.stop, "{}", l.name);
        }
        assert_eq!(LANGUAGES.iter().filter(|l| l.stem.is_some()).count(), 20);
        // NLTK's list wins where stopwords-iso also has one: today's English list
        assert!(stopwords(by_name("english").unwrap()).contains(&"the"));
        assert!(stopwords(by_name("czech").unwrap()).contains(&"a"));
        assert_eq!(analysis_language("pl"), Some("polish"));
    }
}
