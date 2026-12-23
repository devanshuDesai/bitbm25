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
    /// How much longer stemming can make a word z, as (t, d): at most t |z| / 3 + d bytes.
    /// `Analyzer::positions_per_byte` rests on it (`STEMMED_BYTES`). Read off each stemmer's
    /// generated code (rust-stemmers 1.2.0, tantivy-stemmers 0.4.0, as Cargo.lock pins them):
    /// its environment changes the word only by `slice_from` (a literal over the span
    /// [bra, ket)), `insert` (a literal, or Greek's copy of a span it has just replaced:
    /// `-> s <- lit <+ s`, which grows by the literal) and `slice_del`. A site grows by at most
    /// its literal less the shortest span it can replace (the among entries of its arm, an
    /// `eq_s` literal, one character, else nothing). Sites outside loops run at most once per
    /// call of their routine, so d is their growth summed, times each routine's calls; sites in
    /// `repeat`, `goto`, `loop n` and routines called from them must not grow, as each run
    /// replaces a distinct span of the word, and none does but Arabic's: `Normalize_pre` writes
    /// each lam-alef ligature (3 bytes) as two letters (4), so t = 1. Checked by hand where the
    /// span is set across an `or` (the `U`, `I`, `Y` vowel marks, 1 byte for 1) and for the
    /// routines run in loops (Romanian `combo_suffix`, Tamil `fix_ending` and
    /// `remove_tense_suffix`, Arabic `Suffix_Verb_Step1`: each replaces an ending with a
    /// shorter one or deletes it). Polish (yarovoy) only cuts characters off. These are bounds,
    /// not the most found: a search over each stemmer's own suffixes found at most 2 bytes
    /// (Greek, Turkish) but Arabic's byte per ligature.
    pub(crate) fn growth(self) -> (u64, u64) {
        match self {
            Stem::Snowball(a) => match a {
                A::Arabic => (1, 0),
                A::Danish | A::Finnish | A::German | A::Hungarian | A::Italian | A::Norwegian | A::Portuguese | A::Russian | A::Swedish => (0, 0),
                A::Dutch | A::Romanian => (0, 1),
                A::English => (0, 5),
                A::French => (0, 21),
                A::Greek => (0, 114),
                A::Spanish => (0, 15),
                A::Tamil => (0, 12),
                A::Turkish => (0, 7),
            },
            Stem::Czech => (0, 114),
            Stem::Polish => (0, 0),
        }
    }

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

/// Every non-ASCII character a shipped stemmer writes (its literals), which no accent fold
/// lengthens (`stemmed_word_bound_constants`).
#[cfg(test)]
pub(crate) const STEM_LITERALS: &str = "\u{00E0}\u{00E1}\u{00E3}\u{00E7}\u{00E8}\u{00E9}\u{00EC}\u{00ED}\u{00F2}\u{00F5}\u{00F6}\u{00F8}\u{00F9}\u{00FC}\u{011B}\u{0131}\u{0163}\
    \u{03B1}\u{03B2}\u{03B3}\u{03B4}\u{03B5}\u{03B6}\u{03B7}\u{03B8}\u{03B9}\u{03BA}\u{03BB}\u{03BC}\u{03BD}\u{03BE}\u{03BF}\u{03C0}\u{03C1}\u{03C3}\u{03C4}\u{03C5}\u{03C6}\u{03C7}\u{03C8}\u{03C9}\
    \u{0621}\u{0622}\u{0623}\u{0624}\u{0625}\u{0626}\u{0627}\u{0628}\u{0629}\u{062A}\u{062B}\u{062C}\u{062D}\u{062E}\u{062F}\u{0630}\u{0631}\u{0632}\u{0633}\u{0634}\u{0635}\u{0636}\u{0637}\u{0638}\u{0639}\u{063A}\u{0641}\u{0642}\u{0643}\u{0644}\u{0645}\u{0646}\u{0647}\u{0648}\u{0649}\u{064A}\
    \u{0B89}\u{0B8A}\u{0B92}\u{0B93}\u{0B9F}\u{0BAE}\u{0BB2}\u{0BB3}\u{0BBF}\u{0BC1}\u{0BCD}";

/// Per stemmer, the words that grew most in a search over its own suffixes chained on stems
/// (`stemmers_grow_within_their_bound` adds random words over their letters).
#[cfg(test)]
pub(crate) const ADVERSARIAL: &[(&str, &[&str])] = &[
    ("arabic", &["\u{FEF7}\u{FEF5}", "\u{FEFA}\u{FEFA}", "\u{FEF5}\u{FEF7}", "\u{FEFA}\u{FEF7}", "\u{FEF7}\u{FEF7}\u{FEF7}\u{FEF7}\u{FEF7}\u{FEF7}"]),
    ("czech", &["ivtv", "yznlhštéskámot", "yznlhitačkitbovník", "yznlheniccedlionář"]),
    ("danish", &["øigdøeneesgtst", "øigdøenerneseresst", "øigdødthederendest", "øigdøerensenehedenløs"]),
    ("dutch", &["use", "gemi", "gemtt", "IYabar"]),
    ("english", &["newsism", "singlyat", "oowhkatlasieusdd", "oowhknewssinglyancey"]),
    ("finnish", &["immäj", "kääni", "öoksoköe", "öoksoimmiimpäie"]),
    ("french", &["ieziqU", "eraIenteau", "çUqâsateursieiqUt", "çUqâsissionsissaitç"]),
    ("german", &["ylich", "ssest", "emheit", "unglich"]),
    ("greek", &["γεανε", "παανε", "αγαμεεων", "αγαμειζω"]),
    ("hungarian", &["lyék", "gsmdőakadjukcs", "gsmdőéiknnéiggy", "gsmdőjaidamkéntal"]),
    ("italian", &["dóYàuYamoatoriivaos", "dóYàueretevenearonoh", "dóYàuatriciirebberoatih", "dóYàuatriceisconoglielaqu"]),
    ("norwegian", &["giharenetsk", "giharlovhetk", "hetensreakooon", "giharelegsloveigk"]),
    ("polish", &["organizacja", "organizacją", "najlepszymi", "zbiorowościami"]),
    ("portuguese", &["erad", "armosabil", "ónzâéandoesg", "ónzâéavaavelessesad"]),
    ("romanian", &["rtetUaţiuneivaţ", "rtetUabiliicatoriI", "rtetUitateaseşiicaăsc", "rtetUibilaimaserăarăm"]),
    ("russian", &["еныавг", "ухешгнаейующ", "ухешгейтеющет", "ухешгеытныывш"]),
    ("spanish", &["are", "erad", "yeid", "ican"]),
    ("swedish", &["erad", "lködnenss", "lködnarnass", "lködnarneatlös"]),
    ("tamil", &["ினைவொ", "ீழ்ஈெறனிர்ச", "ீழ்ஈெனர்தஅவன்", "ீழ்ஈெட்கள்ெல்லாம்அ"]),
    ("turkish", &["soyadg", "dırad", "çdrlştüknatumad", "çdrlşdımsunuzlaad"]),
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
