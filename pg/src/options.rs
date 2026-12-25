//! Index options (`WITH (...)`) and a text field's opclass parameters, with TIN's names, ranges
//! and defaults (spec "Index options") and every analysis option of the analysis piece (its spec's
//! "Options"), mapped to the engine's analyzer text form, `Params` and tuning.

use std::ffi::{c_char, CStr};

use bitbm25::{Analyzer, BuildOptions, Builder, Params, PositionGaps};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::{raise_engine, Diag, EngineAt};

/// What an index's options say, as the engine takes them (analysis aside: `field_options`).
#[derive(Clone, Debug)]
pub(crate) struct IndexOptions {
    pub(crate) params: Params,
    pub(crate) tuning: String,
    pub(crate) max_mutable_segment_size: u64,
    pub(crate) dead_percent_threshold: f64,
    /// The `order_field` option: a column name, resolved at build.
    pub(crate) order_field: Option<String>,
    /// Index-level defaults for text fields.
    pub(crate) positions: bool,
    pub(crate) gaps: PositionGaps,
    /// `target_segment_count`: the segments a build makes and the fewest merges leave (unset: a build
    /// makes one, merges leave what `merge_plan` says). Never in the descriptor: ALTER INDEX sets it.
    pub(crate) target_segment_count: Option<u32>,
    /// `max_merged_segment_size`, in kB: the most bytes a merge's inputs may hold (ruling R27).
    pub(crate) max_merged_segment_kb: Option<u64>,
    /// The `partition_by` option: column names, comma-separated, resolved at build (spec §5).
    pub(crate) partition_by: Option<String>,
}

/// One text field's resolved settings: its opclass parameters over the index-level `WITH`
/// options, over the built-in defaults.
#[derive(Clone, Debug)]
pub(crate) struct FieldOptions {
    pub(crate) analyzer: Analyzer,
    pub(crate) search_analyzer: Option<Analyzer>,
    pub(crate) params: Params,
    pub(crate) positions: bool,
    pub(crate) gaps: PositionGaps,
}

// ---- the analysis options ----

/// What an analysis option's value may be. Words compare case-insensitively, as Postgres's enum
/// reloptions do.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// One of these words.
    Set(&'static [&'static str]),
    /// A comma list of these words.
    List(&'static [&'static str]),
    Int(i32, i32),
    Bool,
    /// Any text, written percent-encoded.
    Encoded,
}

/// One analysis option (the analysis spec's "Options"): its SQL name, its `search_` twin, the
/// text form's key and the kind of its value.
pub(crate) struct Opt {
    pub(crate) name: &'static CStr,
    pub(crate) search: &'static CStr,
    pub(crate) key: &'static str,
    kind: Kind,
}

const fn cstr(s: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(s.as_bytes()) {
        Ok(c) => c,
        Err(_) => panic!("a NUL-terminated option name"),
    }
}

macro_rules! opt {
    ($name:literal, $key:literal, $kind:expr) => {
        Opt { name: cstr(concat!($name, "\0")), search: cstr(concat!("search_", $name, "\0")), key: $key, kind: $kind }
    };
}

pub(crate) const TOKENIZERS: &[&str] = &[
    "unicode", "whitespace", "simple", "literal", "regex", "ngram", "edge_ngram", "source_code", "icu", "chinese_compatible", "jieba", "lindera_zh", "lindera_ja", "lindera_ko",
];
/// The ISO 639-1 codes (and `hinglish`) of the engine's languages: every one has a stopword list.
pub(crate) const LANGUAGES: &[&str] = &[
    "sq", "ar", "az", "eu", "be", "bn", "ca", "zh", "cs", "da", "nl", "en", "fi", "fr", "de", "el", "he", "hinglish", "hu", "id", "it", "kk", "ne", "no", "pl", "pt", "ro", "ru", "sl", "es", "sv",
    "tg", "ta", "tr", "uz",
];
/// The languages with a stemmer.
pub(crate) const STEMMERS: &[&str] = &["ar", "cs", "da", "nl", "en", "fi", "fr", "de", "el", "hu", "it", "no", "pl", "pt", "ro", "ru", "es", "sv", "ta", "tr"];

const N: usize = 22;
pub(crate) const ANALYSIS: [Opt; N] = [
    opt!("tokenizer", "", Kind::Set(TOKENIZERS)),
    opt!("regex_pattern", "regex", Kind::Encoded),
    opt!("ngram_min", "ngram", Kind::Int(1, 255)),
    opt!("ngram_max", "ngram", Kind::Int(1, 255)),
    opt!("ngram_prefix_only", "prefix_only", Kind::Bool),
    opt!("token_chars", "token_chars", Kind::List(&["letter", "digit", "whitespace", "punctuation", "symbol"])),
    opt!("jieba_search_mode", "search_mode", Kind::Bool),
    opt!("chinese_convert", "convert", Kind::Set(&["t2s", "s2t", "tw2s", "tw2sp", "s2tw", "s2twp"])),
    opt!("lindera_nfkc", "nfkc", Kind::Bool),
    opt!("lindera_reading_form", "reading_form", Kind::Bool),
    opt!("lindera_keep_whitespace", "keep_whitespace", Kind::Bool),
    opt!("case_folding", "case", Kind::Set(&["fold", "preserve"])),
    opt!("accent_folding", "accents", Kind::Set(&["fold", "preserve", "ascii"])),
    opt!("stemmer", "stem", Kind::Set(STEMMERS)),
    opt!("stopwords", "stop", Kind::List(LANGUAGES)),
    opt!("stopword_list", "stoplist", Kind::Encoded),
    opt!("min_token_bytes", "mintoken", Kind::Int(0, 2692)),
    opt!("max_token_bytes", "maxtoken", Kind::Int(4, 2692)),
    opt!("long_tokens", "long", Kind::Set(&["split", "truncate", "discard"])),
    opt!("graphemes", "graphemes", Kind::Set(&["emoji", "retain", "discard"])),
    opt!("alpha_num_only", "alnum_only", Kind::Bool),
    opt!("trim", "trim", Kind::Bool),
];
const TOKENIZER: usize = 0;
const REGEX: usize = 1;
const NGRAM_MIN: usize = 2;
const NGRAM_MAX: usize = 3;
const CASE: usize = 11;
const STEMMER: usize = 13;
const STOPWORDS: usize = 14;
/// Options whose default is "none", so `''` sets "none" explicitly (clearing a `WITH` default).
const CLEARABLE: [usize; 4] = [7, 13, 14, 15];
/// The most bytes one clause's analysis options may take as Postgres stores them (`name=value`
/// each). Opclass parameters live in `pg_attribute.attoptions`, which has no TOAST table: once
/// the row passes TOAST_TUPLE_THRESHOLD (about 2 KB) Postgres compresses it in place, and an
/// index whose attoptions are compressed fails its own catalog lookups (an assertion failure in
/// `index_fetch_heap`, found with a 2,000-byte stopword_list; 1,800 bytes were fine). `WITH`
/// options (`pg_class.reloptions`) take the same cap, so one rule covers both.
const CLAUSE_BYTES: usize = 1536;

fn name(i: usize) -> &'static str {
    ANALYSIS[i].name.to_str().unwrap()
}

/// Whether `tokenizer` takes option `option` (the spec's "Applies to"; n-gram tokenizers take no
/// token-dropping filter or long-token limit, and `ngram` no stemmer). `takes_matches_the_engine`
/// pins it to the engine's parser.
pub(crate) fn takes(tokenizer: &str, option: &str) -> bool {
    let ngram = matches!(tokenizer, "ngram" | "edge_ngram");
    match option {
        "regex_pattern" => tokenizer == "regex",
        "ngram_min" | "ngram_max" => ngram,
        "ngram_prefix_only" => tokenizer == "ngram",
        "token_chars" => tokenizer == "edge_ngram",
        "jieba_search_mode" => tokenizer == "jieba",
        "chinese_convert" => matches!(tokenizer, "jieba" | "chinese_compatible"),
        "lindera_nfkc" | "lindera_keep_whitespace" => tokenizer.starts_with("lindera_"),
        "lindera_reading_form" => matches!(tokenizer, "lindera_ja" | "lindera_ko"),
        "graphemes" => tokenizer == "unicode",
        "stopwords" | "stopword_list" | "min_token_bytes" | "max_token_bytes" | "long_tokens" | "alpha_num_only" | "trim" => !ngram,
        "stemmer" => tokenizer != "ngram",
        _ => true,
    }
}

/// Postgres's `parse_bool`: `true`, `false`, `yes`, `no` and their prefixes, `on`, `of[f]`, `1`,
/// `0`, any case.
fn parse_bool(v: &str) -> Option<bool> {
    let prefix = |word: &str| !v.is_empty() && v.len() <= word.len() && word[..v.len()].eq_ignore_ascii_case(v);
    match v.as_bytes().first()?.to_ascii_lowercase() {
        b't' if prefix("true") => Some(true),
        b'y' if prefix("yes") => Some(true),
        b'f' if prefix("false") => Some(false),
        b'n' if prefix("no") => Some(false),
        b'o' if v.len() >= 2 && prefix("on") => Some(true),
        b'o' if v.len() >= 2 && prefix("off") => Some(false),
        b'1' if v.len() == 1 => Some(true),
        b'0' if v.len() == 1 => Some(false),
        _ => None,
    }
}

/// Option `i`'s value `v` as the text form writes it (`None`: "none", for `''` where allowed), or
/// the DETAIL saying what is valid. Only closed sets and parsed integers are written unencoded,
/// so no value can add a key.
pub(crate) fn value_text(i: usize, v: &str) -> Result<Option<String>, String> {
    if v.contains('\0') {
        return Err("The value is not valid UTF-8.".into());
    }
    if v.is_empty() && CLEARABLE.contains(&i) {
        return Ok(None);
    }
    let word = |set: &'static [&'static str], w: &str| set.iter().find(|s| s.eq_ignore_ascii_case(w.trim())).copied();
    let lang = |code: &str| bitbm25::analysis_language(code).expect("LANGUAGES are the engine's");
    let none = if CLEARABLE.contains(&i) { ", or '' for none" } else { "" };
    match ANALYSIS[i].kind {
        Kind::Set(set) => match word(set, v) {
            Some(w) if i == TOKENIZER => Ok(Some(if w == "unicode" { "standard" } else { w }.to_string())),
            Some(w) if i == STEMMER => Ok(Some(lang(w).to_string())),
            Some(w) => Ok(Some(w.to_string())),
            None => Err(format!("The valid values are {}{none}.", set.join(", "))),
        },
        Kind::List(set) => {
            let items: Option<Vec<&str>> = v.split(',').map(|w| word(set, w)).collect();
            match items {
                Some(items) if i == STOPWORDS => Ok(Some(items.iter().map(|c| lang(c)).collect::<Vec<_>>().join(","))),
                Some(items) => Ok(Some(items.join(","))),
                None => Err(format!("The valid values are comma lists of {}{none}.", set.join(", "))),
            }
        }
        Kind::Int(lo, hi) => match v.trim().parse::<i32>() {
            Ok(n) if (lo..=hi).contains(&n) => Ok(Some(n.to_string())),
            _ => Err(format!("The valid values are integers from {lo} to {hi}.")),
        },
        Kind::Bool => parse_bool(v).map(|b| Some(if b { "on" } else { "off" }.to_string())).ok_or_else(|| "The valid values are true and false.".to_string()),
        Kind::Encoded if v.is_empty() => Err("An empty pattern matches nothing: give a pattern.".into()),
        Kind::Encoded => Ok(Some(bitbm25::encode_analyzer_value(v))),
    }
}

/// One level's analysis options, as given (`None`: unset).
type Values<'a> = [Option<&'a str>; N];

/// The options in effect for one analyzer: each value and the level that set it, 1 `WITH`, 2
/// `WITH`'s `search_` option, 3 the field's parameter, 4 its `search_` parameter (ruling 2 of the
/// Task 12 plan: a level is a (scope, side) pair, and the highest set one wins).
#[derive(Clone, Copy, Default)]
pub(crate) struct Picked<'a>(pub(crate) [Option<(&'a str, u8)>; N]);

impl<'a> Picked<'a> {
    fn over(mut self, level: u8, values: &Values<'a>) -> Picked<'a> {
        for (p, v) in self.0.iter_mut().zip(values) {
            if let Some(v) = v {
                *p = Some((v, level));
            }
        }
        self
    }
}

/// A level's scope (0 built-in, 1 `WITH`, 2 the field) and side (0 index, 1 search).
fn scope(level: u8) -> u8 {
    level.div_ceil(2)
}
fn side(level: u8) -> u8 {
    u8::from(level % 2 == 0 && level > 0)
}

/// Where options are written, for HINTs: an index column's opclass parameters (its name and
/// opclass, or `None` where the column isn't known) or `WITH`.
pub(crate) struct Clause {
    pub(crate) column: Option<(String, &'static str)>,
}

impl Clause {
    /// The option's name as written at `level`.
    fn shown(i: usize, level: u8) -> String {
        if side(level) == 1 { format!("search_{}", name(i)) } else { name(i).to_string() }
    }

    /// `pairs` written where `level`'s options go, values quoted.
    fn with(&self, level: u8, pairs: &[(String, &str)]) -> String {
        let pairs: Vec<String> = pairs.iter().map(|(k, v)| format!("{k} = '{}'", v.replace('\'', "''"))).collect();
        match (scope(level), &self.column) {
            (2, Some((col, opclass))) => format!("{col} {opclass} ({})", pairs.join(", ")),
            (2, None) => format!("<column> bitbm25_text_ops ({})", pairs.join(", ")),
            _ => format!("CREATE INDEX ... WITH ({})", pairs.join(", ")),
        }
    }
}

/// `v` cut to 100 characters, for messages.
fn short(v: &str) -> String {
    if v.contains('\0') {
        return "<not UTF-8>".into();
    }
    match v.char_indices().nth(100) {
        Some((at, _)) => format!("{}...", &v[..at]),
        None => v.to_string(),
    }
}

fn invalid(i: usize, level: u8, v: &str, detail: String, hint: String) -> OptionError {
    let shown = Clause::shown(i, level);
    OptionError::Ours(Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("invalid value for index option \"{shown}\": \"{}\"", short(v))).detail(detail).hint(hint))
}

fn bad_value(i: usize, level: u8, v: &str, detail: String, at: &Clause) -> OptionError {
    invalid(i, level, v, detail, format!("Use a valid value: {}.", at.with(level, &[(Clause::shown(i, level), "<value>")])))
}

/// Each set value of `values` (at `level`) checked by its kind, and the bytes the clause takes as
/// Postgres stores it: a text[] of `name=value` elements (24 bytes of header, each element 4 bytes
/// of length and padded to 4: an upper bound), `others` being the clause's other string options.
fn check_values(values: &Values, search: &Values, others: &[(&str, Option<&str>)], level: u8, at: &Clause) -> Result<(), OptionError> {
    for (l, vals) in [(level, values), (level + 1, search)] {
        for (i, v) in vals.iter().enumerate() {
            if let Some(v) = v {
                value_text(i, v).map_err(|d| bad_value(i, l, v, d, at))?;
            }
        }
    }
    let stored = |name: &[u8], v: &Option<&str>| v.map_or(0, |v| (4 + name.len() + 1 + v.len()).next_multiple_of(4));
    let bytes: usize = 24
        + ANALYSIS.iter().zip(values).map(|(o, v)| stored(o.name.to_bytes(), v)).sum::<usize>()
        + ANALYSIS.iter().zip(search).map(|(o, v)| stored(o.search.to_bytes(), v)).sum::<usize>()
        + others.iter().map(|(n, v)| stored(n.as_bytes(), v)).sum::<usize>();
    if bytes > CLAUSE_BYTES {
        return Err(too_long(bytes));
    }
    Ok(())
}

/// The analyzer `p` describes (ruling 2's skips and refusals, then the engine's own checks of
/// the text form), or why it can't be built.
pub(crate) fn resolve(p: &Picked, at: &Clause) -> Result<Analyzer, OptionError> {
    let mut text: [Option<String>; N] = Default::default();
    for (i, pick) in p.0.iter().enumerate() {
        if let Some((v, l)) = *pick {
            text[i] = value_text(i, v).map_err(|d| bad_value(i, l, v, d, at))?;
        }
    }
    let (tok, lt) = p.0[TOKENIZER].map_or(("unicode".to_string(), 0), |(v, l)| (v.trim().to_ascii_lowercase(), l));
    for i in 1..N {
        let Some((v, l)) = p.0[i] else { continue };
        if text[i].is_none() || takes(&tok, name(i)) {
            continue;
        }
        if scope(l) < scope(lt) || side(l) < side(lt) {
            text[i] = None; // a default from a wider scope, or the index side's under a search tokenizer
            continue;
        }
        let shown = Clause::shown(i, l);
        let takers: Vec<&str> = TOKENIZERS.iter().copied().filter(|t| takes(t, name(i))).collect();
        return Err(OptionError::Ours(
            Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("index option \"{shown}\" doesn't apply to tokenizer \"{tok}\""))
                .detail(format!("{shown} applies to tokenizer {}.", takers.join(", ")))
                .hint(format!("Drop {shown}, or name a tokenizer that takes it: {}.", at.with(l, &[(Clause::shown(TOKENIZER, l), takers[0]), (shown.clone(), v)]))),
        ));
    }
    let needs = |missing: &[usize]| {
        let names: Vec<String> = missing.iter().map(|&i| format!("\"{}\"", Clause::shown(i, lt))).collect();
        let what = if missing.len() == 1 { format!("index option {}", names[0]) } else { format!("index options {}", names.join(" and ")) };
        let mut pairs = vec![(Clause::shown(TOKENIZER, lt), tok.as_str())];
        pairs.extend(missing.iter().map(|&i| (Clause::shown(i, lt), "<value>")));
        OptionError::Ours(Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("tokenizer \"{tok}\" needs {what}")).hint(format!("Give it: {}.", at.with(lt, &pairs))))
    };
    if tok == "regex" && text[REGEX].is_none() {
        return Err(needs(&[REGEX]));
    }
    if matches!(tok.as_str(), "ngram" | "edge_ngram") {
        let (Some(min), Some(max)) = (&text[NGRAM_MIN], &text[NGRAM_MAX]) else { return Err(needs(&[NGRAM_MIN, NGRAM_MAX])) };
        if min.parse::<i32>().unwrap() > max.parse::<i32>().unwrap() {
            let (v, l) = p.0[NGRAM_MAX].unwrap();
            let detail = format!("The valid values are integers from {min} ({}) to 255.", Clause::shown(NGRAM_MIN, p.0[NGRAM_MIN].unwrap().1));
            return Err(bad_value(NGRAM_MAX, l, v, detail, at));
        }
    }
    if let (Some((code, ls)), Some("preserve")) = (p.0[STEMMER].filter(|_| text[STEMMER].is_some()), text[CASE].as_deref()) {
        let (stemmer, case) = (Clause::shown(STEMMER, ls), Clause::shown(CASE, p.0[CASE].unwrap().1));
        return Err(OptionError::Ours(
            Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("{stemmer} needs {case} = 'fold'"))
                .detail(format!("{stemmer} = '{code}' was given with {case} = 'preserve'; stemmers work on folded text."))
                .hint(format!("Drop {case} = 'preserve', or drop the stemmer.")),
        ));
    }
    // the text form: case, accents and maxtoken always (TIN's defaults for every tokenizer)
    let mut form = text[TOKENIZER].take().unwrap_or_else(|| "standard".into());
    let ngram = text[NGRAM_MIN].take().zip(text[NGRAM_MAX].take());
    if let Some((min, max)) = ngram {
        form += &format!(" ngram={min},{max}");
    }
    for (i, t) in text.iter().enumerate() {
        let default = match ANALYSIS[i].key {
            "case" | "accents" => Some("fold"),
            "maxtoken" => Some("256"),
            _ => None,
        };
        if let Some(t) = t.as_deref().or(default) {
            form += &format!(" {}={t}", ANALYSIS[i].key);
        }
    }
    form.parse::<Analyzer>().map_err(|e| {
        // a refusal naming a key goes back to the option that wrote it
        let (key, why) = match bitbm25::diagnostic(&e) {
            Some(bitbm25::Diagnostic::Refused { id: "analyzer-config-invalid", values, construct, .. }) => (values.iter().find(|v| v.0 == "option").map(|v| v.1.clone()), construct.clone()),
            _ => (None, String::new()),
        };
        match key.and_then(|k| (1..N).find(|&i| ANALYSIS[i].key == k)).and_then(|i| p.0[i].map(|(v, l)| (i, v, l))) {
            Some((i, v, l)) => invalid(i, l, v, why, format!("Use a value the detail allows: {}.", at.with(l, &[(Clause::shown(i, l), "<value>")]))),
            None => OptionError::Engine(e),
        }
    })
}

// ---- registration and layout ----

/// TIN's index options this round refuses, whatever their value: `initial_segment_count` stays
/// refused (ruling R21), its HINT naming `target_segment_count`, which sets a build's segments too.
const REFUSED: [&str; 1] = ["initial_segment_count"];

/// `max_mutable_segment_size`'s default: the pending bytes that trigger a flush.
pub(crate) const FLUSH_BYTES_DEFAULT: i32 = 4 << 20;
/// `pending_analyzed`'s default: inserts append raw records, except a row whose length doesn't
/// bound its positions (pg/README.md, "How it stores and maintains the index").
pub(crate) const PENDING_ANALYZED_DEFAULT: bool = false;
/// `merge_on_insert`'s default: inserters leave merging to VACUUM.
pub(crate) const MERGE_ON_INSERT_DEFAULT: bool = false;

/// The index's `max_mutable_segment_size` alone (every insert asks; the rest needn't be decoded).
pub(crate) fn flush_bytes(index: &PgRelation) -> u64 {
    // SAFETY: as in `index_raw`.
    index_raw(index).map_or(FLUSH_BYTES_DEFAULT, |r| unsafe { (*r).max_mutable_segment_size }) as u64
}

/// Whether inserts append pre-analyzed records (`pending_analyzed`, write-path spec §4.1).
pub(crate) fn pending_analyzed(index: &PgRelation) -> bool {
    // SAFETY: as in `index_raw`.
    index_raw(index).map_or(PENDING_ANALYZED_DEFAULT, |r| unsafe { (*r).pending_analyzed })
}

/// Whether a statement that flushed merges once at its end (`merge_on_insert`, write-path §4.3).
pub(crate) fn merge_on_insert(index: &PgRelation) -> bool {
    // SAFETY: as in `index_raw`.
    index_raw(index).map_or(MERGE_ON_INSERT_DEFAULT, |r| unsafe { (*r).merge_on_insert })
}

/// The options as `build_reloptions` lays them out: numbers in place, strings as offsets from the
/// struct's start (0 when unset).
#[repr(C)]
struct Raw {
    vl_len_: i32,
    k1: f64,
    b: f64,
    dead_percent_threshold: f64,
    max_mutable_segment_size: i32,
    engine_tuning: i32,
    position_gaps: i32,
    order_field: i32,
    positions: bool,
    retired: bool,
    pending_analyzed: bool,
    merge_on_insert: bool,
    score_stop_words: i32,
    refused: [i32; 1],
    target_segment_count: i32,
    max_merged_segment_size: i32,
    partition_by: i32,
    analysis: [i32; N],
    search: [i32; N],
}

static mut KIND: pg_sys::relopt_kind::Type = 0;

const DESCRIPTION: &CStr = c"a bitbm25 analysis option (see the README)";

/// Registers the options, once per backend, in `_PG_init`.
pub(crate) fn register() {
    const LOCK: pg_sys::LOCKMODE = pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE;
    // SAFETY: Postgres's reloption registry, from _PG_init; the names and descriptions are static.
    unsafe {
        KIND = pg_sys::add_reloption_kind();
        let kind = KIND as pg_sys::bits32;
        pg_sys::add_real_reloption(kind, c"k1".as_ptr(), c"BM25 k1".as_ptr(), 1.2, 0.0, 1000.0, LOCK);
        pg_sys::add_real_reloption(kind, c"b".as_ptr(), c"BM25 b".as_ptr(), 0.75, 0.0, 1.0, LOCK);
        pg_sys::add_real_reloption(kind, c"dead_percent_threshold".as_ptr(), c"rewrite a segment once this share of it is deleted".as_ptr(), 0.2, 0.0, 1.0, LOCK);
        pg_sys::add_int_reloption(kind, c"max_mutable_segment_size".as_ptr(), c"pending-list size that triggers a flush, in bytes".as_ptr(), FLUSH_BYTES_DEFAULT, 131072, i32::MAX, LOCK);
        let string = |name: &CStr, desc: &CStr, default: Option<&CStr>, check: pg_sys::validate_string_relopt| {
            pg_sys::add_string_reloption(kind, name.as_ptr(), desc.as_ptr(), default.map_or(std::ptr::null(), CStr::as_ptr), check, LOCK)
        };
        for o in &ANALYSIS {
            string(o.name, DESCRIPTION, None, None);
            string(o.search, DESCRIPTION, None, None);
        }
        string(c"engine_tuning", c"engine build knobs, for experiments", Some(c""), None);
        string(c"position_gaps", c"collapse or preserve", Some(c"collapse"), Some(check_gaps));
        string(c"order_field", c"the text column whose lengths order rows", None, None);
        string(c"partition_by", c"the columns whose key ranges split the segments", None, None);
        pg_sys::add_bool_reloption(kind, c"positions".as_ptr(), c"store term positions (phrases need them)".as_ptr(), false, LOCK);
        // Takes the index out of planning with no rebuild (spec "Index choice"); reads may go on.
        pg_sys::add_bool_reloption(kind, c"retired".as_ptr(), c"leave this index out of planning".as_ptr(), false, pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE);
        // How inserts write the pending list (write-path spec §4.1): records of either kind read
        // alike, so it changes with no rebuild.
        pg_sys::add_bool_reloption(kind, c"pending_analyzed".as_ptr(), c"inserts append analyzed pending records".as_ptr(), PENDING_ANALYZED_DEFAULT, pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE);
        // Read by each statement's cleanup, never stored in the index: no rebuild.
        pg_sys::add_bool_reloption(kind, c"merge_on_insert".as_ptr(), c"a statement that flushed merges once at its end".as_ptr(), MERGE_ON_INSERT_DEFAULT, pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE);
        // Read by `score`'s options at each scan, never stored in the index: no rebuild either.
        pg_sys::add_string_reloption(kind, c"score_stop_words".as_ptr(), c"terms score(dense_ratio => ...) leaves out, comma-separated".as_ptr(), std::ptr::null(), None, pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE);
        // Read by builds and merges only, never stored in the index: no rebuild (spec §9). Their
        // default -1 lies outside the range and means unset, as gin_pending_list_limit's does
        // (ruling R22: a count, and kilobytes, since an int option in bytes stops at 2 GB).
        let sue = pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE;
        pg_sys::add_int_reloption(kind, c"target_segment_count".as_ptr(), c"segments a build makes and the fewest merges leave".as_ptr(), -1, 1, 4096, sue);
        pg_sys::add_int_reloption(kind, c"max_merged_segment_size".as_ptr(), c"the most kilobytes a merge's inputs may hold".as_ptr(), -1, 64, i32::MAX, sue);
        for (name, check) in REFUSED.iter().zip(REFUSED_CHECKS) {
            let name = std::ffi::CString::new(*name).unwrap();
            string(&name, c"not supported yet", None, check);
            std::mem::forget(name); // the registry keeps the pointer for the backend's life
        }
        PREV_PROCESS_UTILITY = pg_sys::ProcessUtility_hook;
        pg_sys::ProcessUtility_hook = Some(process_utility);
    }
}

static mut PREV_PROCESS_UTILITY: pg_sys::ProcessUtility_hook_type = None;

/// Checks the size of a bitbm25 `CREATE INDEX`'s opclass parameters before Postgres stores them:
/// `index_create` writes `pg_attribute` rows (and rebuilds the index's relcache entry) before it
/// validates opclass options, so `check_field` comes too late for a row past the TOAST threshold
/// (an upstream bug: `CatalogTuplesMultiInsertWithInfo` indexes the uncompressed tuple, whose
/// `t_self` was never set; an assert build traps in `index_fetch_heap`). This hook is installed
/// when the library loads; the statement that loads it is checked by the `ddl_command_start`
/// event trigger (`bitbm25_check_create_index`). Calls the hook installed before it.
#[pg_guard]
unsafe extern "C-unwind" fn process_utility(
    pstmt: *mut pg_sys::PlannedStmt,
    query: *const c_char,
    read_only: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    // SAFETY: Postgres's arguments, passed on; the statement tree is read only.
    unsafe {
        check_index_stmt((*pstmt).utilityStmt);
        match PREV_PROCESS_UTILITY {
            Some(prev) => prev(pstmt, query, read_only, context, params, env, dest, qc),
            None => pg_sys::standard_ProcessUtility(pstmt, query, read_only, context, params, env, dest, qc),
        }
    }
}

/// Refuses a bitbm25 `IndexStmt` whose column's opclass parameters would take more than
/// `CLAUSE_BYTES` as Postgres stores them, or whose columns' analysis options (over the `WITH`
/// clause's) can't be resolved: before `DefineIndex`, so `CREATE INDEX CONCURRENTLY` leaves no
/// INVALID index behind (the build resolves them alike, `field_options`).
unsafe fn check_index_stmt(node: *mut pg_sys::Node) {
    // SAFETY: a parse tree; an IndexStmt's lists hold IndexElems and DefElems.
    unsafe {
        if node.is_null() || (*node).type_ != pg_sys::NodeTag::T_IndexStmt {
            return;
        }
        let stmt = node.cast::<pg_sys::IndexStmt>();
        if (*stmt).accessMethod.is_null() || CStr::from_ptr((*stmt).accessMethod) != c"bitbm25" {
            return;
        }
        for elem in pgrx::PgList::<pg_sys::IndexElem>::from_pg((*stmt).indexParams).iter_ptr() {
            let mut bytes = 24;
            for def in pgrx::PgList::<pg_sys::DefElem>::from_pg((*elem).opclassopts).iter_ptr() {
                let value = if (*def).arg.is_null() { 4 } else { CStr::from_ptr(pg_sys::defGetString(def)).to_bytes().len() };
                bytes += (4 + CStr::from_ptr((*def).defname).to_bytes().len() + 1 + value).next_multiple_of(4);
            }
            if bytes > CLAUSE_BYTES {
                too_long(bytes).raise()
            }
        }
        let (w, ws) = written((*stmt).options);
        for elem in pgrx::PgList::<pg_sys::IndexElem>::from_pg((*stmt).indexParams).iter_ptr() {
            // options are written only beside a named opclass; the text ones take analysis options
            let Some(opclass) = pgrx::PgList::<pg_sys::String>::from_pg((*elem).opclass).iter_ptr().last() else { continue };
            let opclass = match CStr::from_ptr((*opclass).sval).to_bytes() {
                b"bitbm25_text_ops" => "bitbm25_text_ops",
                b"bitbm25_text_array_ops" => "bitbm25_text_array_ops",
                _ => continue,
            };
            let (f, fs) = written((*elem).opclassopts);
            let column = (!(*elem).name.is_null()).then(|| (CStr::from_ptr((*elem).name).to_string_lossy().into_owned(), opclass));
            let at = Clause { column };
            let index_side = Picked::default().over(1, &w).over(3, &f);
            let search_side = Picked::default().over(1, &w).over(2, &ws).over(3, &f).over(4, &fs);
            let search = ws.iter().chain(&fs).any(Option::is_some).then_some(search_side);
            for p in std::iter::once(index_side).chain(search) {
                if let Err(e) = resolve(&p, &at) {
                    e.raise()
                }
            }
        }
    }
}

/// A clause's analysis options as written (`DefElem`s, as Postgres will store them): its own and
/// its `search_` ones.
unsafe fn written<'a>(defs: *mut pg_sys::List) -> (Values<'a>, Values<'a>) {
    let (mut own, mut search): (Values, Values) = ([None; N], [None; N]);
    // SAFETY: a parse tree's DefElems; values as `transformRelOptions` writes them.
    unsafe {
        for def in pgrx::PgList::<pg_sys::DefElem>::from_pg(defs).iter_ptr() {
            if !(*def).defnamespace.is_null() {
                continue;
            }
            let name = CStr::from_ptr((*def).defname).to_bytes();
            let value = if (*def).arg.is_null() { "true" } else { CStr::from_ptr(pg_sys::defGetString(def)).to_str().unwrap_or("\0") };
            for (i, o) in ANALYSIS.iter().enumerate() {
                if name.eq_ignore_ascii_case(o.name.to_bytes()) {
                    own[i] = Some(value);
                } else if name.eq_ignore_ascii_case(o.search.to_bytes()) {
                    search[i] = Some(value);
                }
            }
        }
    }
    (own, search)
}

/// The statement that loads this library (a backend's first `CREATE INDEX ... USING bitbm25`, in
/// `DefineIndex`) has passed `ProcessUtility` already, so the hook above can't see it: an event
/// trigger on `ddl_command_start` runs the same check before it, loading the library as it is
/// called. `CREATE SCHEMA` fires it too, so the hook is in place for its elements, which run as
/// subcommands (no trigger fires for those). Event triggers don't fire in single-user mode or with
/// `event_triggers = off`.
mod event_trigger {
    use pgrx::prelude::*;

    #[no_mangle]
    #[doc(hidden)]
    pub extern "C" fn pg_finfo_bitbm25_check_create_index() -> &'static pg_sys::Pg_finfo_record {
        const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
        &V1
    }

    #[no_mangle]
    #[pg_guard]
    pub unsafe extern "C-unwind" fn bitbm25_check_create_index(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
        // SAFETY: an event trigger's call: its context is the EventTriggerData with the statement.
        unsafe {
            let cx = (*fcinfo).context;
            if !cx.is_null() && (*cx).type_ == pg_sys::NodeTag::T_EventTriggerData {
                super::check_index_stmt((*cx.cast::<pg_sys::EventTriggerData>()).parsetree);
            }
        }
        pg_sys::Datum::from(0)
    }

    extension_sql!(
        "CREATE FUNCTION bitbm25.check_create_index() RETURNS event_trigger LANGUAGE c AS 'MODULE_PATHNAME', 'bitbm25_check_create_index';
         CREATE EVENT TRIGGER bitbm25_check_create_index ON ddl_command_start WHEN TAG IN ('CREATE INDEX', 'CREATE SCHEMA') EXECUTE FUNCTION bitbm25.check_create_index();",
        name = "bitbm25_check_create_index"
    );
}

fn too_long(bytes: usize) -> OptionError {
    OptionError::Ours(
        Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("index options of one clause hold {bytes} bytes, more than {CLAUSE_BYTES}"))
            .detail(format!("The options of one WITH clause or one column's parameters may take {CLAUSE_BYTES} bytes as Postgres stores them (a text[] of name=value): it keeps them in a catalog row that can't grow past that safely."))
            .hint("Shorten them; a long stopword list is better given as a language (stopwords = 'en')."),
    )
}

/// A string option's value, if set.
unsafe fn text(v: *const c_char) -> Option<&'static str> {
    // SAFETY: Postgres passes a NUL-terminated value, or null.
    (!v.is_null()).then(|| unsafe { CStr::from_ptr(v) }.to_str().unwrap_or(""))
}

macro_rules! check {
    ($name:ident, |$v:ident| $body:expr) => {
        #[pg_guard]
        unsafe extern "C-unwind" fn $name(value: *const c_char) {
            // SAFETY: see `text`.
            if let Some($v) = unsafe { text(value) } {
                $body
            }
        }
    };
}
/// An option value outside its set: the valid values in DETAIL.
pub(crate) fn invalid_option(name: &str, value: &str, valid: &str) -> ! {
    Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("invalid value for index option \"{name}\": \"{value}\""))
        .detail(format!("The valid values are {valid}."))
        .hint(format!("Use one of the valid values: CREATE INDEX ... WITH ({name} = '<value>')."))
        .raise()
}

/// A TIN option or value this round doesn't support, with what to do instead.
fn unsupported_option(what: &str, hint: &str) -> ! {
    Diag::new("option-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} is not supported yet")).hint(hint).raise()
}

check!(check_gaps, |v| if !matches!(v, "collapse" | "preserve") {
    invalid_option("position_gaps", v, "'collapse' and 'preserve'")
});
check!(check_bool_text, |v| if parse_bool(v).is_none() {
    invalid_option("positions", v, "true and false")
});
check!(refuse_2, |_v| unsupported_option(
    "index option initial_segment_count",
    "Use target_segment_count instead: it sets the segments a build makes, and merges never leave fewer."
));
const REFUSED_CHECKS: [pg_sys::validate_string_relopt; 1] = [Some(refuse_2)];

/// The analysis values of a reloptions struct at `base`, whose string fields are offsets into it
/// (0: unset). Text that isn't UTF-8 reads as `"\0"`, which every kind refuses.
unsafe fn values<'a>(base: *const c_char, offsets: &[i32; N]) -> Values<'a> {
    // SAFETY: the caller's struct holds NUL-terminated strings at its offsets.
    offsets.map(|off| (off != 0).then(|| unsafe { CStr::from_ptr(base.add(off as usize)) }.to_str().unwrap_or("\0")))
}

/// Calls of `amoptions` (for tests: the default options are parsed once per backend).
pub(crate) static AMOPTIONS_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `amoptions`: parses (and with `validate`, checks) an index's reloptions.
pub(crate) unsafe fn amoptions(reloptions: pg_sys::Datum, validate: bool) -> *mut pg_sys::bytea {
    AMOPTIONS_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let elt = |name: &'static CStr, opttype, offset: usize| pg_sys::relopt_parse_elt {
        optname: name.as_ptr(),
        opttype,
        offset: offset as i32,
        #[cfg(not(feature = "pg17"))]
        isset_offset: 0, // Postgres 18 added it
    };
    use pg_sys::relopt_type::*;
    use std::mem::offset_of;
    let mut elts = vec![
        elt(c"k1", RELOPT_TYPE_REAL, offset_of!(Raw, k1)),
        elt(c"b", RELOPT_TYPE_REAL, offset_of!(Raw, b)),
        elt(c"dead_percent_threshold", RELOPT_TYPE_REAL, offset_of!(Raw, dead_percent_threshold)),
        elt(c"max_mutable_segment_size", RELOPT_TYPE_INT, offset_of!(Raw, max_mutable_segment_size)),
        elt(c"engine_tuning", RELOPT_TYPE_STRING, offset_of!(Raw, engine_tuning)),
        elt(c"position_gaps", RELOPT_TYPE_STRING, offset_of!(Raw, position_gaps)),
        elt(c"order_field", RELOPT_TYPE_STRING, offset_of!(Raw, order_field)),
        elt(c"positions", RELOPT_TYPE_BOOL, offset_of!(Raw, positions)),
        elt(c"retired", RELOPT_TYPE_BOOL, offset_of!(Raw, retired)),
        elt(c"pending_analyzed", RELOPT_TYPE_BOOL, offset_of!(Raw, pending_analyzed)),
        elt(c"merge_on_insert", RELOPT_TYPE_BOOL, offset_of!(Raw, merge_on_insert)),
        elt(c"score_stop_words", RELOPT_TYPE_STRING, offset_of!(Raw, score_stop_words)),
    ];
    for (i, name) in [c"initial_segment_count"].into_iter().enumerate() {
        elts.push(elt(name, RELOPT_TYPE_STRING, offset_of!(Raw, refused) + 4 * i));
    }
    elts.push(elt(c"target_segment_count", RELOPT_TYPE_INT, offset_of!(Raw, target_segment_count)));
    elts.push(elt(c"max_merged_segment_size", RELOPT_TYPE_INT, offset_of!(Raw, max_merged_segment_size)));
    elts.push(elt(c"partition_by", RELOPT_TYPE_STRING, offset_of!(Raw, partition_by)));
    for (i, o) in ANALYSIS.iter().enumerate() {
        elts.push(elt(o.name, RELOPT_TYPE_STRING, offset_of!(Raw, analysis) + 4 * i));
        elts.push(elt(o.search, RELOPT_TYPE_STRING, offset_of!(Raw, search) + 4 * i));
    }
    // SAFETY: the layout above matches `Raw`, and KIND was registered in _PG_init.
    let raw = unsafe { pg_sys::build_reloptions(reloptions, validate, KIND, std::mem::size_of::<Raw>(), elts.as_ptr(), elts.len() as i32) };
    if validate && !raw.is_null() {
        // SAFETY: build_reloptions returned a palloc'd Raw.
        let checked = unsafe { decode(raw.cast()) }.and_then(|_| {
            let r = unsafe { &*raw.cast::<Raw>() };
            let (w, s) = unsafe { (values(raw.cast(), &r.analysis), values(raw.cast(), &r.search)) };
            let at = Clause { column: None };
            let string = |off: i32| (off != 0).then(|| unsafe { CStr::from_ptr(raw.cast::<c_char>().add(off as usize)) }.to_str().unwrap_or("\0"));
            // (engine_tuning and position_gaps have defaults, which aren't stored: not counted)
            let others = [("order_field", string(r.order_field)), ("score_stop_words", string(r.score_stop_words)), ("partition_by", string(r.partition_by))];
            check_values(&w, &s, &others, 1, &at)?;
            resolve(&Picked::default().over(1, &w), &at)?;
            resolve(&Picked::default().over(1, &w).over(2, &s), &at).map(drop)
        });
        if let Err(e) = checked {
            e.raise()
        }
    }
    raw.cast()
}

/// The options of an open bitbm25 index (the defaults where none were given). No analyzer is
/// built here (every scan and estimate calls this): `field_options` resolves analysis.
pub(crate) fn from_relation(index: &PgRelation) -> IndexOptions {
    thread_local! {
        /// The options of an index with no `WITH` clause, decoded once per backend.
        static DEFAULT: std::cell::OnceCell<IndexOptions> = const { std::cell::OnceCell::new() };
    }
    match index_raw(index) {
        // SAFETY: as in `index_raw`.
        Some(raw) => unsafe { decode(raw) }.unwrap_or_else(|e| e.raise()),
        None => DEFAULT.with(|d| {
            d.get_or_init(|| {
                // SAFETY: an empty reloptions Datum gives every default, in a palloc'd Raw.
                unsafe { decode(amoptions(pg_sys::Datum::from(0), false).cast()) }.unwrap_or_else(|e| e.raise())
            })
            .clone()
        }),
    }
}

/// Why an index's options can't be used.
pub(crate) enum OptionError {
    Ours(Diag),
    Engine(std::io::Error),
}

impl OptionError {
    pub(crate) fn raise(self) -> ! {
        match self {
            OptionError::Ours(d) => d.raise(),
            OptionError::Engine(e) => raise_engine(e, EngineAt::Other),
        }
    }
}

/// The engine's settings from `raw` (analysis aside), or what is wrong with them.
unsafe fn decode(raw: *const Raw) -> Result<IndexOptions, OptionError> {
    // SAFETY: a Raw built by build_reloptions; string fields are offsets into it.
    let r = unsafe { &*raw };
    let string = |offset: i32| (offset != 0).then(|| unsafe { CStr::from_ptr(raw.cast::<c_char>().add(offset as usize)) }.to_str().unwrap_or(""));
    let tuning = string(r.engine_tuning).unwrap_or("").to_string();
    let params = Params { k1: r.k1, b: r.b };
    let mut o = BuildOptions::default();
    (o.params, o.tuning) = (params, tuning.clone());
    Builder::new(o).map_err(OptionError::Engine)?; // the engine checks the tuning and params
    Ok(IndexOptions {
        params,
        tuning,
        max_mutable_segment_size: r.max_mutable_segment_size as u64,
        dead_percent_threshold: r.dead_percent_threshold,
        order_field: string(r.order_field).filter(|s| !s.is_empty()).map(str::to_string),
        positions: r.positions,
        gaps: gaps_of(string(r.position_gaps).unwrap_or("collapse")),
        // (-1, unset, is the only value outside the ranges Postgres checked)
        target_segment_count: u32::try_from(r.target_segment_count).ok(),
        max_merged_segment_kb: u64::try_from(r.max_merged_segment_size).ok(),
        partition_by: string(r.partition_by).filter(|s| !s.trim().is_empty()).map(str::to_string),
    })
}

fn gaps_of(v: &str) -> PositionGaps {
    if v == "preserve" { PositionGaps::Preserve } else { PositionGaps::Collapse }
}

/// An opclass's parameters for a text field, as `build_local_reloptions` lays them out: every one
/// a string (offset, 0 when unset), so unset is exact and every byte Postgres stores is counted.
#[repr(C)]
struct FieldRaw {
    vl_len_: i32,
    k1: i32,
    b: i32,
    positions: i32,
    position_gaps: i32,
    analysis: [i32; N],
    search: [i32; N],
}

/// `bitbm25_text_options(internal)`: declares a text field's opclass parameters (Postgres
/// initializes `relopts` before and builds the options after).
pub(crate) unsafe fn text_field_options(relopts: *mut pg_sys::local_relopts) {
    use std::mem::offset_of;
    // SAFETY: Postgres's local options being declared; names and descriptions are static.
    unsafe {
        pg_sys::init_local_reloptions(relopts, std::mem::size_of::<FieldRaw>());
        let string = |name: &CStr, desc: &CStr, check: pg_sys::validate_string_relopt, offset: usize| {
            pg_sys::add_local_string_reloption(relopts, name.as_ptr(), desc.as_ptr(), std::ptr::null(), check, None, offset as i32)
        };
        string(c"k1", c"BM25 k1 for this field", None, offset_of!(FieldRaw, k1));
        string(c"b", c"BM25 b for this field", None, offset_of!(FieldRaw, b));
        string(c"positions", c"store term positions", Some(check_bool_text), offset_of!(FieldRaw, positions));
        string(c"position_gaps", c"collapse or preserve", Some(check_gaps), offset_of!(FieldRaw, position_gaps));
        for (i, o) in ANALYSIS.iter().enumerate() {
            string(o.name, DESCRIPTION, None, offset_of!(FieldRaw, analysis) + 4 * i);
            string(o.search, DESCRIPTION, None, offset_of!(FieldRaw, search) + 4 * i);
        }
        // checks every value as Postgres parses them, so CREATE INDEX CONCURRENTLY refuses a typo
        // in its first phase, before an INVALID index exists
        pg_sys::register_reloptions_validator(relopts, Some(check_field));
    }
}

/// The validator of a field's parameters: each value by its kind (the column isn't known here).
#[pg_guard]
unsafe extern "C-unwind" fn check_field(parsed: *mut std::ffi::c_void, _vals: *mut pg_sys::relopt_value, _n: std::ffi::c_int) {
    // SAFETY: `parsed` is the FieldRaw build_local_reloptions filled.
    let r = unsafe { &*parsed.cast::<FieldRaw>() };
    let (f, s) = unsafe { (values(parsed.cast(), &r.analysis), values(parsed.cast(), &r.search)) };
    let other = |off: i32| (off != 0).then(|| unsafe { CStr::from_ptr(parsed.cast::<c_char>().add(off as usize)) }.to_str().unwrap_or("\0"));
    let others = [("k1", other(r.k1)), ("b", other(r.b)), ("positions", other(r.positions)), ("position_gaps", other(r.position_gaps))];
    let at = Clause { column: None };
    for (name, hi, v) in [("k1", 1000.0, others[0].1), ("b", 1.0, others[1].1)] {
        if let Some(v) = v.filter(|v| !v.trim().parse::<f64>().is_ok_and(|x| (0.0..=hi).contains(&x))) {
            Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("invalid value for index option \"{name}\": \"{}\"", short(v)))
                .detail(format!("The valid values are numbers from 0 to {hi}."))
                .hint(format!("Use a valid value: {}.", at.with(3, &[(name.to_string(), "<value>")])))
                .raise()
        }
    }
    if let Err(e) = check_values(&f, &s, &others, 3, &at) {
        e.raise()
    }
}

/// `bitbm25_column_options(internal)`: keyword, typed and jsonb columns take no parameters.
pub(crate) unsafe fn column_options(relopts: *mut pg_sys::local_relopts) {
    // SAFETY: as above.
    unsafe { pg_sys::init_local_reloptions(relopts, std::mem::size_of::<i32>()) }
}

/// The text field at index column `attno` (1-based): its opclass parameters over the index's
/// `WITH` options. (attno 0: the index-level options alone, as jsonb sub-fields take them.)
pub(crate) fn field_options(index: &PgRelation, attno: i16) -> FieldOptions {
    // SAFETY: the index's per-column options, built by our options procs (or null); read before
    // rd_options is, since fetching them may process invalidations that rebuild rd_options.
    let field = unsafe {
        let all = pg_sys::RelationGetIndexAttOptions(index.as_ptr(), false);
        if all.is_null() || attno == 0 { std::ptr::null() } else { (*all.add(attno as usize - 1)).cast::<FieldRaw>().cast_const() }
    };
    let o = from_relation(index);
    // SAFETY: the index-level Raw and the field's FieldRaw (when not null); offsets into each.
    let (w, ws) = match index_raw(index) {
        Some(r) => unsafe { (values(r.cast(), &(*r).analysis), values(r.cast(), &(*r).search)) },
        None => ([None; N], [None; N]),
    };
    let (f, fs) = if field.is_null() { ([None; N], [None; N]) } else { unsafe { (values(field.cast(), &(*field).analysis), values(field.cast(), &(*field).search)) } };
    let at = Clause { column: (attno > 0).then(|| column_of(index, attno)) };
    let index_side = Picked::default().over(1, &w).over(3, &f);
    let search_side = Picked::default().over(1, &w).over(2, &ws).over(3, &f).over(4, &fs);
    let fstr = |off: fn(&FieldRaw) -> i32| -> Option<&str> {
        if field.is_null() {
            return None;
        }
        // SAFETY: a FieldRaw; its string fields are offsets into it.
        unsafe {
            let off = off(&*field);
            (off != 0).then(|| CStr::from_ptr(field.cast::<c_char>().add(off as usize)).to_str().unwrap_or(""))
        }
    };
    let result = (|| -> Result<FieldOptions, OptionError> {
        // k1 and b were checked by `check_field`
        let k1 = fstr(|f| f.k1).and_then(|v| v.trim().parse().ok()).unwrap_or(o.params.k1);
        let b = fstr(|f| f.b).and_then(|v| v.trim().parse().ok()).unwrap_or(o.params.b);
        let analyzer = resolve(&index_side, &at)?;
        let search = if ws.iter().chain(&fs).any(Option::is_some) { Some(resolve(&search_side, &at)?).filter(|s| *s != analyzer) } else { None };
        Ok(FieldOptions {
            analyzer,
            search_analyzer: search,
            params: Params { k1, b },
            positions: fstr(|f| f.positions).and_then(parse_bool).unwrap_or(o.positions),
            gaps: fstr(|f| f.position_gaps).map_or(o.gaps, gaps_of),
        })
    })();
    result.unwrap_or_else(|e| e.raise())
}

/// Analysis options given as a function's arguments (`bitbm25.tokenize`, the highlight
/// functions; piece 4's ruling R14), by name, NULL ones `None`: each set at the field level, over
/// TIN's defaults (`field` None) or over field `attno` of `index` as `field_options` resolves it
/// (0: a jsonb sub-field, the index-level options), and resolved as `CREATE INDEX` resolves
/// them (`option-invalid`, `analyzer-not-built`). The position gaps are the `position_gaps`
/// argument, else the field's, else TIN's `preserve`.
pub(crate) fn analysis_from_args(field: Option<(&PgRelation, i16)>, args: &[(&str, Option<String>)]) -> (Analyzer, PositionGaps) {
    let mut given: Values = [None; N];
    let mut gaps = None;
    for (key, v) in args {
        let Some(v) = v.as_deref() else { continue };
        if *key == "position_gaps" {
            if !matches!(v, "collapse" | "preserve") {
                invalid_option("position_gaps", v, "'collapse' and 'preserve'")
            }
            gaps = Some(gaps_of(v));
            continue;
        }
        let i = (0..N).find(|&i| name(i) == *key).unwrap_or_else(|| panic!("{key} is an analysis option"));
        given[i] = Some(v);
    }
    let (picked, at, own) = match field {
        None => (Picked::default().over(3, &given), Clause { column: None }, PositionGaps::Preserve),
        Some((index, attno)) => {
            // SAFETY: as in `field_options`.
            let raw = unsafe {
                let all = pg_sys::RelationGetIndexAttOptions(index.as_ptr(), false);
                if all.is_null() || attno == 0 { std::ptr::null() } else { (*all.add(attno as usize - 1)).cast::<FieldRaw>().cast_const() }
            };
            let w = index_raw(index).map_or([None; N], |r| unsafe { values(r.cast(), &(*r).analysis) });
            let f = if raw.is_null() { [None; N] } else { unsafe { values(raw.cast(), &(*raw).analysis) } };
            let at = Clause { column: (attno > 0).then(|| column_of(index, attno)) };
            (Picked::default().over(1, &w).over(3, &f).over(3, &given), at, field_options(index, attno).gaps)
        }
    };
    let analyzer = resolve(&picked, &at).unwrap_or_else(|e| e.raise());
    (analyzer, gaps.unwrap_or(own))
}

/// Index column `attno`'s name and the opclass its parameters are written with.
fn column_of(index: &PgRelation, attno: i16) -> (String, &'static str) {
    // SAFETY: an open index's tuple descriptor and opclass input types, one per key column.
    unsafe {
        let rel = index.as_ptr();
        let att = pgrx::PgTupleDesc::from_pg_unchecked((*rel).rd_att);
        let name = att.get(attno as usize - 1).map_or_else(String::new, |a| a.name().to_string());
        let array = *(*rel).rd_opcintype.add(attno as usize - 1) == pg_sys::TEXTARRAYOID;
        (name, if array { "bitbm25_text_array_ops" } else { "bitbm25_text_ops" })
    }
}

/// The index's `Raw` options (the defaults when none were given).
/// The index's `Raw` options; None when it was created with none (every default: nothing is
/// parsed again for it, as every scan, plan and estimate asks).
fn index_raw(index: &PgRelation) -> Option<*const Raw> {
    // SAFETY: rd_options of a bitbm25 index is the Raw our amoptions built, or null.
    let raw = unsafe { (*index.as_ptr()).rd_options };
    (!raw.is_null()).then(|| raw.cast_const().cast())
}

/// The index's `score_stop_words`: stored terms, comma-separated, each trimmed (never analyzed).
pub(crate) fn score_stop_words(index: &PgRelation) -> Vec<String> {
    let Some(raw) = index_raw(index) else { return vec![] };
    // SAFETY: as in `index_raw`; a string field is an offset into the struct (0: unset).
    let off = unsafe { (*raw).score_stop_words };
    if off == 0 {
        return vec![];
    }
    let text = unsafe { CStr::from_ptr(raw.cast::<c_char>().add(off as usize)) }.to_string_lossy();
    text.split(',').map(str::trim).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Whether `ALTER INDEX ... SET (retired = true)` took the index out of planning.
pub(crate) fn is_retired(index: &PgRelation) -> bool {
    // SAFETY: as in `index_raw`.
    index_raw(index).is_some_and(|r| unsafe { (*r).retired })
}
