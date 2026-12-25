//! The analyzer's text form, which hosts store: `<tokenizer> key=value ...`, whitespace-separated.
//! Parsing takes keys in any order and refuses unknown, duplicate, inapplicable and bad ones;
//! printing writes the canonical form (fixed key order, a key only when it isn't its default,
//! except `case`, `accents` and `maxtoken`, which are always written).

use std::fmt;
use std::io;

use unicode_normalization::UnicodeNormalization;

use super::lang::{self, LANGUAGES};
use super::{Accents, Filters, Graphemes, Long, Tokenizer};
use crate::{Analyzer, Diagnostic};

/// Longest a term may be under `maxtoken=`, in bytes, and the shortest limit allowed.
pub(crate) const MAX_TOKEN_BYTES: std::ops::RangeInclusive<usize> = 4..=2692;
/// `stoplist=`'s caps: encoded bytes and words.
const STOPLIST_BYTES: usize = 64 << 10;
const STOPLIST_WORDS: usize = 10_000;
/// More keys than any analyzer has (a bound on parsing crafted forms).
const MAX_KEYS: usize = 40;

/// A refused text form: `analyzer-config-invalid`, naming the option and value when there is one.
pub(crate) fn invalid(config: &str, key: Option<&str>, value: Option<&str>, why: &str) -> io::Error {
    let mut values = Vec::new();
    values.extend(key.map(|k| ("option", k.to_string())));
    values.extend(value.map(|v| ("value", v.chars().take(200).collect())));
    let construct = format!("bad analyzer config {:?}: {why}", config.chars().take(300).collect::<String>());
    io::Error::new(io::ErrorKind::InvalidInput, Diagnostic::Refused { id: "analyzer-config-invalid", construct, span: None, values })
}

/// The cargo feature that builds tokenizer `name`, if it is one this build lacks.
fn feature_of(name: &str) -> Option<&'static str> {
    match name {
        "icu" if !cfg!(feature = "icu") => Some("icu"),
        "jieba" if !cfg!(feature = "jieba") => Some("jieba"),
        "lindera_zh" if !cfg!(feature = "lindera-zh") => Some("lindera-zh"),
        "lindera_ja" if !cfg!(feature = "lindera-ja") => Some("lindera-ja"),
        "lindera_ko" if !cfg!(feature = "lindera-ko") => Some("lindera-ko"),
        _ => None,
    }
}

/// A tokenizer (or `convert=`) this build lacks: `analyzer-not-built`, naming the feature.
pub(crate) fn not_built(tokenizer: &str, feature: &'static str) -> io::Error {
    let construct = format!("the {tokenizer} tokenizer is not in this build: build with the cargo feature {feature}, or use a package that has it");
    let values = vec![("tokenizer", tokenizer.to_string()), ("feature", feature.to_string())];
    io::Error::new(io::ErrorKind::InvalidInput, Diagnostic::Refused { id: "analyzer-not-built", construct, span: None, values })
}

/// A Lindera tokenizer's keys; `reading_form=on` is refused for Chinese, whose dictionary has no
/// readings.
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera(keys: &mut Keys, lang: super::Lindera) -> io::Result<(Tokenizer, Filters)> {
    let nfkc = keys.flag("nfkc")?.unwrap_or(false);
    let reading = keys.flag("reading_form")?.unwrap_or(false);
    let keep_ws = keys.flag("keep_whitespace")?.unwrap_or(false);
    #[cfg(feature = "lindera-zh")]
    if reading && lang == super::Lindera::Zh {
        return Err(keys.bad("reading_form", "on", "CC-CEDICT has no readings: reading_form applies to lindera_ja and lindera_ko"));
    }
    if !super::lindera::loads(lang) {
        let feature = match lang {
            #[cfg(feature = "lindera-zh")]
            super::Lindera::Zh => "lindera-zh",
            super::Lindera::Ja => "lindera-ja",
            super::Lindera::Ko => "lindera-ko",
        };
        return Err(not_built(&format!("{lang:?} Lindera dictionary (it doesn't load)"), feature));
    }
    Ok((Tokenizer::Lindera { lang, nfkc, reading, keep_ws }, Filters::tin()))
}

/// `convert=`, for the tokenizers that take it.
fn convert(keys: &mut Keys) -> io::Result<Option<super::cjk::Convert>> {
    let Some(v) = keys.take("convert") else { return Ok(None) };
    super::cjk::CONVERTS.iter().find(|c| c.0 == v).map(|c| Some(c.1)).ok_or_else(|| keys.bad("convert", v, "expected t2s, s2t, tw2s, tw2sp, s2tw or s2twp"))
}

/// The keys of a text form, each taken once; what is left at the end is refused.
struct Keys<'c> {
    config: &'c str,
    keys: Vec<(&'c str, &'c str)>,
}

impl<'c> Keys<'c> {
    fn take(&mut self, key: &str) -> Option<&'c str> {
        let i = self.keys.iter().position(|k| k.0 == key)?;
        Some(self.keys.remove(i).1)
    }

    fn bad(&self, key: &str, value: &str, why: &str) -> io::Error {
        invalid(self.config, Some(key), Some(value), why)
    }

    /// A `key=on|off` flag.
    fn flag(&mut self, key: &str) -> io::Result<Option<bool>> {
        match self.take(key) {
            None => Ok(None),
            Some("on") => Ok(Some(true)),
            Some("off") => Ok(Some(false)),
            Some(v) => Err(self.bad(key, v, "expected on or off")),
        }
    }
}

pub(crate) fn parse(config: &str) -> io::Result<Analyzer> {
    let mut words = config.split_ascii_whitespace();
    let name = words.next().ok_or_else(|| invalid(config, None, None, "no tokenizer"))?;
    let mut keys = Keys { config, keys: Vec::new() };
    for w in words {
        if keys.keys.len() == MAX_KEYS {
            return Err(invalid(config, None, None, "more keys than there are options"));
        }
        let (key, value) = w.split_once('=').ok_or_else(|| invalid(config, Some(w), None, "expected key=value"))?;
        if keys.keys.iter().any(|k| k.0 == key) {
            return Err(invalid(config, Some(key), Some(value), "a key given twice"));
        }
        keys.keys.push((key, value));
    }
    if !cfg!(feature = "chinese-convert") && matches!(name, "chinese_compatible" | "jieba") && keys.keys.iter().any(|k| k.0 == "convert") {
        return Err(not_built("chinese_convert", "chinese-convert"));
    }
    let (tok, mut f) = match name {
        "standard" => (Tokenizer::Standard, Filters::tin()),
        "whitespace" => {
            // today's bare form: text that is already terms stays as it is
            let f = Filters { case_fold: false, accents: Accents::Preserve, max_token: None, ..Filters::tin() };
            (Tokenizer::Whitespace, f)
        }
        "simple" => (Tokenizer::Simple, Filters::tin()),
        "literal" => (Tokenizer::Literal, Filters::tin()),
        "source_code" => (Tokenizer::SourceCode, Filters::tin()),
        "chinese_compatible" => (Tokenizer::ChineseCompatible { convert: convert(&mut keys)? }, Filters::tin()),
        #[cfg(feature = "icu")]
        "icu" => (Tokenizer::Icu, Filters::tin()),
        #[cfg(feature = "lindera-zh")]
        "lindera_zh" => lindera(&mut keys, super::Lindera::Zh)?,
        #[cfg(feature = "lindera-ja")]
        "lindera_ja" => lindera(&mut keys, super::Lindera::Ja)?,
        #[cfg(feature = "lindera-ko")]
        "lindera_ko" => lindera(&mut keys, super::Lindera::Ko)?,
        #[cfg(feature = "jieba")]
        "jieba" => {
            let search = keys.flag("search_mode")?.unwrap_or(true);
            (Tokenizer::Jieba { search, convert: convert(&mut keys)? }, Filters::tin())
        }
        "ngram" | "edge_ngram" => {
            let v = keys.take("ngram").ok_or_else(|| invalid(config, Some("ngram"), None, "n-gram tokenizers need ngram=<min>,<max>"))?;
            let (min, max) = v
                .split_once(',')
                .and_then(|(a, b)| Some((a.parse::<u8>().ok()?, b.parse::<u8>().ok()?)))
                .filter(|&(a, b)| a >= 1 && a <= b)
                .ok_or_else(|| keys.bad("ngram", v, "expected <min>,<max> with 1 <= min <= max <= 255"))?;
            if name == "ngram" {
                let prefix_only = keys.flag("prefix_only")?.unwrap_or(false);
                (Tokenizer::Ngram { min, max, prefix_only }, Filters::tin())
            } else {
                let mut chars = super::ngram::TokenChars::DEFAULT;
                if let Some(v) = keys.take("token_chars") {
                    chars.0 = 0;
                    for class in v.split(',') {
                        let i = super::ngram::CLASSES.iter().position(|c| *c == class).ok_or_else(|| keys.bad("token_chars", v, "expected letter, digit, whitespace, punctuation or symbol"))?;
                        chars.0 |= 1 << i;
                    }
                }
                (Tokenizer::EdgeNgram { min, max, chars }, Filters::tin())
            }
        }
        "regex" => {
            let v = keys.take("regex").ok_or_else(|| invalid(config, Some("regex"), None, "the regex tokenizer needs regex=<pattern>"))?;
            let source = pct_decode(v).ok_or_else(|| keys.bad("regex", v, "bad percent-encoding"))?;
            let p = super::words::Pattern::new(&source).map_err(|why| keys.bad("regex", v, &why))?;
            (Tokenizer::Regex(p), Filters::tin())
        }
        _ => {
            if let Some(feature) = feature_of(name) {
                return Err(not_built(name, feature));
            }
            return Err(invalid(config, Some("tokenizer"), Some(name), "unknown tokenizer"));
        }
    };
    let fold = |keys: &Keys, key: &str, v: &str| match v {
        "fold" => Ok(true),
        "preserve" => Ok(false),
        _ => Err(keys.bad(key, v, "expected fold or preserve")),
    };
    if let Some(v) = keys.take("case") {
        f.case_fold = fold(&keys, "case", v)?;
    }
    if let Some(v) = keys.take("accents") {
        f.accents = match v {
            "ascii" => Accents::Ascii,
            v if fold(&keys, "accents", v)? => Accents::Fold,
            _ => Accents::Preserve,
        };
    }
    if let Some(v) = keys.take("stem") {
        let i = lang::by_name(v).filter(|&i| LANGUAGES[i].stem.is_some()).ok_or_else(|| keys.bad("stem", v, "no stemmer for this language"))?;
        if !f.case_fold {
            return Err(keys.bad("stem", v, "stem= needs case=fold"));
        }
        f.stem = Some(i);
    }
    if let Some(v) = keys.take("stop") {
        let mut stop = Vec::new();
        for name in v.split(',') {
            let i = lang::by_name(name).filter(|&i| LANGUAGES[i].stop).ok_or_else(|| keys.bad("stop", v, "no stopword list for this language"))?;
            stop.push(i);
        }
        stop.sort_unstable();
        stop.dedup();
        f.stop = stop.into();
    }
    if let Some(v) = keys.take("stoplist") {
        f.stoplist = stoplist(&keys, v, f.case_fold)?.into();
    }
    if let Some(v) = keys.take("mintoken") {
        f.min_token = v.parse().ok().filter(|n| *n <= *MAX_TOKEN_BYTES.end()).ok_or_else(|| keys.bad("mintoken", v, "expected 0 to 2692"))?;
    }
    if let Some(v) = keys.take("maxtoken") {
        f.max_token = match v {
            "none" => None,
            _ => Some(v.parse().ok().filter(|n| MAX_TOKEN_BYTES.contains(n)).ok_or_else(|| keys.bad("maxtoken", v, "expected 4 to 2692 or none"))?),
        };
    }
    if let Some(v) = keys.take("long") {
        f.long = match v {
            "split" => Long::Split,
            "truncate" => Long::Truncate,
            "discard" => Long::Discard,
            _ => return Err(keys.bad("long", v, "expected split, truncate or discard")),
        };
    }
    if let Some(v) = keys.take("graphemes") {
        if tok != Tokenizer::Standard {
            return Err(keys.bad("graphemes", v, "graphemes= applies to the standard (unicode) tokenizer only"));
        }
        f.graphemes = match v {
            "emoji" => Graphemes::Emoji,
            "retain" => Graphemes::Retain,
            "discard" => Graphemes::Discard,
            _ => return Err(keys.bad("graphemes", v, "expected emoji, retain or discard")),
        };
    }
    f.alnum_only = keys.flag("alnum_only")?.unwrap_or(false);
    f.trim = keys.flag("trim")?.unwrap_or(false);
    if matches!(tok, Tokenizer::Ngram { .. } | Tokenizer::EdgeNgram { .. }) {
        // these act on words; n-gram tokenizers emit grams (some all spaces), never dropped or cut
        let dropping = [("stop", !f.stop.is_empty()), ("stoplist", !f.stoplist.is_empty()), ("mintoken", f.min_token > 0), ("alnum_only", f.alnum_only), ("trim", f.trim), ("long", f.long != Long::Split)];
        let stem = matches!(tok, Tokenizer::Ngram { .. }) && f.stem.is_some();
        if let Some((key, _)) = dropping.iter().find(|d| d.1).or(stem.then_some(&("stem", true))) {
            return Err(invalid(config, Some(key), None, "n-gram tokenizers take no token-dropping filter or long-token policy (and ngram no stemmer)"));
        }
    }
    if let Some(&(key, value)) = keys.keys.first() {
        return Err(keys.bad(key, value, "unknown key, or one this tokenizer doesn't take"));
    }
    f.gather_stops();
    Ok(Analyzer { tok, f })
}

/// `stoplist=`'s words, canonical: NFC, case-folded when `case_fold`, deduplicated, sorted.
fn stoplist(keys: &Keys, v: &str, case_fold: bool) -> io::Result<Vec<String>> {
    if v.len() > 3 * STOPLIST_BYTES {
        return Err(keys.bad("stoplist", v, "longer than 64 KiB"));
    }
    let text = pct_decode(v).ok_or_else(|| keys.bad("stoplist", v, "bad percent-encoding"))?;
    let mut words: Vec<String> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| if case_fold { w.chars().flat_map(char::to_lowercase).nfc().collect() } else { w.nfc().collect() })
        .collect();
    words.sort_unstable();
    words.dedup();
    if words.is_empty() || words.len() > STOPLIST_WORDS {
        return Err(keys.bad("stoplist", v, "expected 1 to 10000 words"));
    }
    // the cap is on the canonical form (what is stored and parsed back), which can be longer
    // than what was given: commas become %20, and folding can grow a word
    if pct_encode(&words.join(" ")).len() > STOPLIST_BYTES {
        return Err(keys.bad("stoplist", v, "longer than 64 KiB once written canonically"));
    }
    Ok(words)
}

pub(crate) fn write(a: &Analyzer, out: &mut fmt::Formatter) -> fmt::Result {
    let f = &a.f;
    match &a.tok {
        Tokenizer::Standard => out.write_str("standard")?,
        Tokenizer::Whitespace => out.write_str("whitespace")?,
        Tokenizer::Simple => out.write_str("simple")?,
        Tokenizer::Literal => out.write_str("literal")?,
        Tokenizer::Regex(p) => write!(out, "regex regex={}", Pct(&p.source))?,
        Tokenizer::SourceCode => out.write_str("source_code")?,
        Tokenizer::ChineseCompatible { convert } => {
            out.write_str("chinese_compatible")?;
            if let Some(c) = convert {
                write!(out, " convert={}", c.name())?;
            }
        }
        #[cfg(feature = "icu")]
        Tokenizer::Icu => out.write_str("icu")?,
        #[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
        Tokenizer::Lindera { lang, nfkc, reading, keep_ws } => {
            out.write_str(match lang {
                #[cfg(feature = "lindera-zh")]
                super::Lindera::Zh => "lindera_zh",
                super::Lindera::Ja => "lindera_ja",
                super::Lindera::Ko => "lindera_ko",
            })?;
            for (on, key) in [(*nfkc, " nfkc=on"), (*reading, " reading_form=on"), (*keep_ws, " keep_whitespace=on")] {
                if on {
                    out.write_str(key)?;
                }
            }
        }
        #[cfg(feature = "jieba")]
        Tokenizer::Jieba { search, convert } => {
            out.write_str("jieba")?;
            if !search {
                out.write_str(" search_mode=off")?;
            }
            if let Some(c) = convert {
                write!(out, " convert={}", c.name())?;
            }
        }
        Tokenizer::Ngram { min, max, prefix_only } => {
            write!(out, "ngram ngram={min},{max}")?;
            if *prefix_only {
                out.write_str(" prefix_only=on")?;
            }
        }
        Tokenizer::EdgeNgram { min, max, chars } => {
            write!(out, "edge_ngram ngram={min},{max}")?;
            if *chars != super::ngram::TokenChars::DEFAULT {
                let names: Vec<&str> = (0..5).filter(|i| chars.0 & (1 << i) != 0).map(|i| super::ngram::CLASSES[i]).collect();
                write!(out, " token_chars={}", names.join(","))?;
            }
        }
    }
    let accents = match f.accents {
        Accents::Fold => "fold",
        Accents::Preserve => "preserve",
        Accents::Ascii => "ascii",
    };
    write!(out, " case={} accents={accents}", if f.case_fold { "fold" } else { "preserve" })?;
    if let Some(i) = f.stem {
        write!(out, " stem={}", LANGUAGES[i].name)?;
    }
    if !f.stop.is_empty() {
        let names: Vec<&str> = f.stop.iter().map(|&i| LANGUAGES[i].name).collect();
        write!(out, " stop={}", names.join(","))?;
    }
    if !f.stoplist.is_empty() {
        for (i, word) in f.stoplist.iter().enumerate() {
            write!(out, "{}{}", if i == 0 { " stoplist=" } else { "%20" }, Pct(word))?;
        }
    }
    if f.min_token > 0 {
        write!(out, " mintoken={}", f.min_token)?;
    }
    match f.max_token {
        Some(n) => write!(out, " maxtoken={n}")?,
        None => out.write_str(" maxtoken=none")?,
    }
    match f.long {
        Long::Split => {}
        Long::Truncate => out.write_str(" long=truncate")?,
        Long::Discard => out.write_str(" long=discard")?,
    }
    match f.graphemes {
        Graphemes::Emoji => {}
        Graphemes::Retain => out.write_str(" graphemes=retain")?,
        Graphemes::Discard => out.write_str(" graphemes=discard")?,
    }
    if f.alnum_only {
        out.write_str(" alnum_only=on")?;
    }
    if f.trim {
        out.write_str(" trim=on")?;
    }
    Ok(())
}

/// RFC 3986 percent-encoding: unreserved characters kept, every other byte `%XX` (upper-case hex).
pub fn pct_encode(s: &str) -> String {
    Pct(s).to_string()
}

/// `pct_encode`'s text, never held whole.
struct Pct<'a>(&'a str);

impl fmt::Display for Pct<'_> {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        for b in self.0.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                write!(out, "{}", b as char)?;
            } else {
                write!(out, "%{b:02X}")?;
            }
        }
        Ok(())
    }
}

/// The text `pct_encode` made: `None` for a malformed escape or bytes that aren't UTF-8.
pub(crate) fn pct_decode(s: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(s.len());
    let mut it = s.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = [it.next()?, it.next()?];
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent() {
        for s in ["", "a b", "x=y%z", "café 東京", "\\w+[a-z]{2,}"] {
            assert_eq!(pct_decode(&pct_encode(s)).as_deref(), Some(s));
            assert!(!pct_encode(s).contains([' ', '=']));
        }
        assert_eq!(pct_encode("é "), "%C3%A9%20");
        for bad in ["%", "%z1", "%4", "%ff", "%C3", "%+f"] {
            assert_eq!(pct_decode(bad), None, "{bad}");
        }
    }
}
