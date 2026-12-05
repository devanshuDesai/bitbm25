//! Index options (`WITH (...)`), with TIN's names, ranges and defaults (spec "Index options"),
//! mapped to the engine's analyzer text form, `Params` and tuning.

use std::ffi::{c_char, CStr};

use bitbm25::{Analyzer, BuildOptions, Builder, Params, PositionGaps};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::{raise_engine, Diag, EngineAt};

/// What an index's options say, as the engine takes them.
#[derive(Clone, Debug)]
pub(crate) struct IndexOptions {
    pub(crate) analyzer: Analyzer,
    pub(crate) params: Params,
    pub(crate) tuning: String,
    pub(crate) max_mutable_segment_size: u64,
    pub(crate) dead_percent_threshold: f64,
    /// The `order_field` option: a column name, resolved at build.
    pub(crate) order_field: Option<String>,
    /// Index-level defaults for text fields.
    pub(crate) positions: bool,
    pub(crate) gaps: PositionGaps,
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

/// TIN's stemmer codes and the engine's names for them.
const STEMMERS: [(&str, &str); 18] = [
    ("ar", "arabic"),
    ("da", "danish"),
    ("nl", "dutch"),
    ("en", "english"),
    ("fi", "finnish"),
    ("fr", "french"),
    ("de", "german"),
    ("el", "greek"),
    ("hu", "hungarian"),
    ("it", "italian"),
    ("no", "norwegian"),
    ("pt", "portuguese"),
    ("ro", "romanian"),
    ("ru", "russian"),
    ("es", "spanish"),
    ("sv", "swedish"),
    ("ta", "tamil"),
    ("tr", "turkish"),
];

/// TIN options this round refuses, whatever their value.
const REFUSED: [&str; 4] = ["score_stop_words", "initial_segment_count", "target_segment_count", "max_merged_segment_size"];

/// The index's `max_mutable_segment_size` alone (every insert asks; the rest needn't be decoded).
pub(crate) fn flush_bytes(index: &PgRelation) -> u64 {
    // SAFETY: as in `from_relation`.
    let raw = unsafe { (*index.as_ptr()).rd_options }.cast::<Raw>();
    if raw.is_null() { 4 << 20 } else { unsafe { (*raw).max_mutable_segment_size as u64 } }
}

/// The options as `build_reloptions` lays them out: numbers in place, strings as offsets from the
/// struct's start (0 when unset).
#[repr(C)]
struct Raw {
    vl_len_: i32,
    k1: f64,
    b: f64,
    dead_percent_threshold: f64,
    max_token_bytes: i32,
    max_mutable_segment_size: i32,
    tokenizer: i32,
    case_folding: i32,
    accent_folding: i32,
    stemmer: i32,
    graphemes: i32,
    long_tokens: i32,
    engine_tuning: i32,
    position_gaps: i32,
    order_field: i32,
    positions: bool,
    retired: bool,
    refused: [i32; 4],
}

static mut KIND: pg_sys::relopt_kind::Type = 0;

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
        pg_sys::add_int_reloption(kind, c"max_token_bytes".as_ptr(), c"longer terms are split".as_ptr(), 256, 4, 2692, LOCK);
        pg_sys::add_int_reloption(kind, c"max_mutable_segment_size".as_ptr(), c"pending-list size that triggers a flush, in bytes".as_ptr(), 4194304, 131072, i32::MAX, LOCK);
        let string = |name: &CStr, desc: &CStr, default: Option<&CStr>, check: pg_sys::validate_string_relopt| {
            pg_sys::add_string_reloption(kind, name.as_ptr(), desc.as_ptr(), default.map_or(std::ptr::null(), CStr::as_ptr), check, LOCK)
        };
        string(c"tokenizer", c"unicode or whitespace", Some(c"unicode"), Some(check_tokenizer));
        string(c"case_folding", c"fold or preserve", Some(c"fold"), Some(check_folding_case));
        string(c"accent_folding", c"fold or preserve", Some(c"fold"), Some(check_folding_accent));
        string(c"stemmer", c"a language code, such as en", None, Some(check_stemmer));
        string(c"graphemes", c"emoji", Some(c"emoji"), Some(check_graphemes));
        string(c"long_tokens", c"split", Some(c"split"), Some(check_long_tokens));
        string(c"engine_tuning", c"engine build knobs, for experiments", Some(c""), None);
        string(c"position_gaps", c"collapse or preserve", Some(c"collapse"), Some(check_gaps));
        string(c"order_field", c"the text column whose lengths order rows", None, None);
        pg_sys::add_bool_reloption(kind, c"positions".as_ptr(), c"store term positions (phrases need them)".as_ptr(), false, LOCK);
        // Takes the index out of planning with no rebuild (spec "Index choice"); reads may go on.
        pg_sys::add_bool_reloption(kind, c"retired".as_ptr(), c"leave this index out of planning".as_ptr(), false, pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE);
        for (name, check) in REFUSED.iter().zip(REFUSED_CHECKS) {
            let name = std::ffi::CString::new(*name).unwrap();
            string(&name, c"not supported yet", None, check);
            std::mem::forget(name); // the registry keeps the pointer for the backend's life
        }
    }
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

/// A TIN option or value this round doesn't support.
pub(crate) fn unsupported_option(what: &str) -> ! {
    Diag::new("option-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} is not supported yet"))
        .hint("Leave the option out; the docs page lists the supported options and values.")
        .raise()
}

check!(check_tokenizer, |v| if !matches!(v, "unicode" | "whitespace") {
    invalid_option("tokenizer", v, "'unicode' and 'whitespace'")
});
check!(check_folding_case, |v| if !matches!(v, "fold" | "preserve") {
    invalid_option("case_folding", v, "'fold' and 'preserve'")
});
check!(check_folding_accent, |v| if !matches!(v, "fold" | "preserve") {
    invalid_option("accent_folding", v, "'fold' and 'preserve'")
});
check!(check_stemmer, |v| if !v.is_empty() && !STEMMERS.iter().any(|s| s.0 == v) {
    invalid_option("stemmer", v, &STEMMERS.map(|s| s.0).join(", "))
});
check!(check_graphemes, |v| if v != "emoji" {
    unsupported_option(&format!("graphemes = '{v}'"))
});
check!(check_long_tokens, |v| if v != "split" {
    unsupported_option(&format!("long_tokens = '{v}'"))
});
check!(check_gaps, |v| if !matches!(v, "collapse" | "preserve") {
    invalid_option("position_gaps", v, "'collapse' and 'preserve'")
});
check!(check_bool_text, |v| if parse_bool(v).is_none() {
    invalid_option("positions", v, "true and false")
});
check!(refuse_stopwords, |v| invalid_option("stopwords", v, "none yet: stopword lists arrive with the analysis piece"));
check!(refuse_0, |_v| unsupported_option("index option score_stop_words"));
check!(refuse_2, |_v| unsupported_option("index option initial_segment_count"));
check!(refuse_3, |_v| unsupported_option("index option target_segment_count"));
check!(refuse_4, |_v| unsupported_option("index option max_merged_segment_size"));
const REFUSED_CHECKS: [pg_sys::validate_string_relopt; 4] = [Some(refuse_0), Some(refuse_2), Some(refuse_3), Some(refuse_4)];

/// Postgres's spellings of a boolean option value.
fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" | "t" => Some(true),
        "false" | "off" | "no" | "0" | "f" => Some(false),
        _ => None,
    }
}

/// `amoptions`: parses (and with `validate`, checks) an index's reloptions.
pub(crate) unsafe fn amoptions(reloptions: pg_sys::Datum, validate: bool) -> *mut pg_sys::bytea {
    macro_rules! elt {
        ($name:literal, $kind:ident, $field:ident) => {
            pg_sys::relopt_parse_elt {
                optname: concat!($name, "\0").as_ptr().cast(),
                opttype: pg_sys::relopt_type::$kind,
                offset: std::mem::offset_of!(Raw, $field) as i32,
                #[cfg(not(feature = "pg17"))]
                isset_offset: 0, // Postgres 18 added it
            }
        };
    }
    let mut elts = vec![
        elt!("k1", RELOPT_TYPE_REAL, k1),
        elt!("b", RELOPT_TYPE_REAL, b),
        elt!("dead_percent_threshold", RELOPT_TYPE_REAL, dead_percent_threshold),
        elt!("max_token_bytes", RELOPT_TYPE_INT, max_token_bytes),
        elt!("max_mutable_segment_size", RELOPT_TYPE_INT, max_mutable_segment_size),
        elt!("tokenizer", RELOPT_TYPE_STRING, tokenizer),
        elt!("case_folding", RELOPT_TYPE_STRING, case_folding),
        elt!("accent_folding", RELOPT_TYPE_STRING, accent_folding),
        elt!("stemmer", RELOPT_TYPE_STRING, stemmer),
        elt!("graphemes", RELOPT_TYPE_STRING, graphemes),
        elt!("long_tokens", RELOPT_TYPE_STRING, long_tokens),
        elt!("engine_tuning", RELOPT_TYPE_STRING, engine_tuning),
        elt!("position_gaps", RELOPT_TYPE_STRING, position_gaps),
        elt!("order_field", RELOPT_TYPE_STRING, order_field),
        elt!("positions", RELOPT_TYPE_BOOL, positions),
        elt!("retired", RELOPT_TYPE_BOOL, retired),
    ];
    for (i, name) in [c"score_stop_words", c"initial_segment_count", c"target_segment_count", c"max_merged_segment_size"].iter().enumerate() {
        elts.push(pg_sys::relopt_parse_elt {
            optname: name.as_ptr(),
            opttype: pg_sys::relopt_type::RELOPT_TYPE_STRING,
            offset: (std::mem::offset_of!(Raw, refused) + 4 * i) as i32,
            #[cfg(not(feature = "pg17"))]
            isset_offset: 0, // Postgres 18 added it
        });
    }
    // SAFETY: the layout above matches `Raw`, and KIND was registered in _PG_init.
    let raw = unsafe { pg_sys::build_reloptions(reloptions, validate, KIND, std::mem::size_of::<Raw>(), elts.as_ptr(), elts.len() as i32) };
    if validate && !raw.is_null() {
        // SAFETY: build_reloptions returned a palloc'd Raw.
        if let Err(e) = unsafe { decode(raw.cast()) } {
            e.raise()
        }
    }
    raw.cast()
}

/// The options of an open bitbm25 index (the defaults where none were given).
pub(crate) fn from_relation(index: &PgRelation) -> IndexOptions {
    // SAFETY: rd_options of a bitbm25 index is the Raw our amoptions built, or null.
    let raw = unsafe { (*index.as_ptr()).rd_options };
    let decoded = if raw.is_null() {
        // SAFETY: an empty reloptions Datum gives every default.
        let raw = unsafe { amoptions(pg_sys::Datum::from(0), false) };
        unsafe { decode(raw.cast()) }
    } else {
        unsafe { decode(raw.cast()) }
    };
    decoded.unwrap_or_else(|e| e.raise())
}

/// The engine's settings from `raw`, or what is wrong with them.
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

unsafe fn decode(raw: *const Raw) -> Result<IndexOptions, OptionError> {
    // SAFETY: a Raw built by build_reloptions; string fields are offsets into it.
    let r = unsafe { &*raw };
    let string = |offset: i32| (offset != 0).then(|| unsafe { CStr::from_ptr(raw.cast::<c_char>().add(offset as usize)) }.to_str().unwrap_or(""));
    let analysis = Analysis {
        tokenizer: string(r.tokenizer).unwrap_or("unicode").to_string(),
        case_folding: string(r.case_folding).unwrap_or("fold").to_string(),
        accent_folding: string(r.accent_folding).unwrap_or("fold").to_string(),
        stemmer: string(r.stemmer).filter(|s| !s.is_empty()).map(str::to_string),
        max_token_bytes: r.max_token_bytes,
    };
    let analyzer = analysis.analyzer()?;
    let tuning = string(r.engine_tuning).unwrap_or("").to_string();
    let params = Params { k1: r.k1, b: r.b };
    let mut o = BuildOptions::default();
    (o.params, o.analyzer, o.tuning) = (params, analyzer.clone(), tuning.clone());
    Builder::new(o).map_err(OptionError::Engine)?; // the engine checks the tuning and params
    Ok(IndexOptions {
        analyzer,
        params,
        tuning,
        max_mutable_segment_size: r.max_mutable_segment_size as u64,
        dead_percent_threshold: r.dead_percent_threshold,
        order_field: string(r.order_field).filter(|s| !s.is_empty()).map(str::to_string),
        positions: r.positions,
        gaps: gaps_of(string(r.position_gaps).unwrap_or("collapse")),
    })
}

fn gaps_of(v: &str) -> PositionGaps {
    if v == "preserve" { PositionGaps::Preserve } else { PositionGaps::Collapse }
}

/// The analysis options of one analyzer, as TIN names them.
#[derive(Clone)]
struct Analysis {
    tokenizer: String,
    case_folding: String,
    accent_folding: String,
    stemmer: Option<String>,
    max_token_bytes: i32,
}

impl Analysis {
    /// The engine's analyzer, through its text form.
    fn analyzer(&self) -> Result<Analyzer, OptionError> {
        let tokenizer = if self.tokenizer == "whitespace" { "whitespace" } else { "standard" };
        let mut text = format!("{tokenizer} case={} accents={}", self.case_folding, self.accent_folding);
        if let Some(code) = &self.stemmer {
            let Some(&(_, name)) = STEMMERS.iter().find(|s| s.0 == code) else { invalid_option("stemmer", code, &STEMMERS.map(|s| s.0).join(", ")) };
            if self.case_folding != "fold" {
                return Err(OptionError::Ours(
                    Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, "stemmer needs case_folding = 'fold'")
                        .detail(format!("stemmer = '{code}' was given with case_folding = 'preserve'; stemmers work on folded text."))
                        .hint("Drop case_folding = 'preserve', or drop the stemmer."),
                ));
            }
            text += &format!(" stem={name}");
        }
        text += &format!(" maxtoken={}", self.max_token_bytes);
        text.parse().map_err(OptionError::Engine)
    }
}

/// An opclass's parameters for a text field, as `build_local_reloptions` lays them out: strings
/// as offsets (0 when unset), numbers with -1 for unset.
#[repr(C)]
struct FieldRaw {
    vl_len_: i32,
    k1: f64,
    b: f64,
    max_token_bytes: i32,
    tokenizer: i32,
    case_folding: i32,
    accent_folding: i32,
    stemmer: i32,
    positions: i32,
    position_gaps: i32,
    search_tokenizer: i32,
    search_case_folding: i32,
    search_accent_folding: i32,
    search_stemmer: i32,
    stopwords: i32,
}

/// `bitbm25_text_options(internal)`: declares a text field's opclass parameters (Postgres
/// initializes `relopts` before and builds the options after).
pub(crate) unsafe fn text_field_options(relopts: *mut pg_sys::local_relopts) {
    macro_rules! off {
        ($f:ident) => {
            std::mem::offset_of!(FieldRaw, $f) as i32
        };
    }
    // SAFETY: Postgres's local options being declared; names and descriptions are static.
    unsafe {
        pg_sys::init_local_reloptions(relopts, std::mem::size_of::<FieldRaw>());
        pg_sys::add_local_real_reloption(relopts, c"k1".as_ptr(), c"BM25 k1 for this field".as_ptr(), -1.0, -1.0, 1000.0, off!(k1));
        pg_sys::add_local_real_reloption(relopts, c"b".as_ptr(), c"BM25 b for this field".as_ptr(), -1.0, -1.0, 1.0, off!(b));
        pg_sys::add_local_int_reloption(relopts, c"max_token_bytes".as_ptr(), c"longer terms are split".as_ptr(), -1, -1, 2692, off!(max_token_bytes));
        let string = |name: &CStr, desc: &CStr, check: pg_sys::validate_string_relopt, offset: i32| {
            pg_sys::add_local_string_reloption(relopts, name.as_ptr(), desc.as_ptr(), std::ptr::null(), check, None, offset)
        };
        string(c"tokenizer", c"unicode or whitespace", Some(check_tokenizer), off!(tokenizer));
        string(c"case_folding", c"fold or preserve", Some(check_folding_case), off!(case_folding));
        string(c"accent_folding", c"fold or preserve", Some(check_folding_accent), off!(accent_folding));
        string(c"stemmer", c"a language code, such as en", Some(check_stemmer), off!(stemmer));
        string(c"positions", c"store term positions", Some(check_bool_text), off!(positions));
        string(c"position_gaps", c"collapse or preserve", Some(check_gaps), off!(position_gaps));
        string(c"search_tokenizer", c"the tokenizer for query text", Some(check_tokenizer), off!(search_tokenizer));
        string(c"search_case_folding", c"case folding for query text", Some(check_folding_case), off!(search_case_folding));
        string(c"search_accent_folding", c"accent folding for query text", Some(check_folding_accent), off!(search_accent_folding));
        string(c"search_stemmer", c"the stemmer for query text", Some(check_stemmer), off!(search_stemmer));
        string(c"stopwords", c"not supported yet", Some(refuse_stopwords), off!(stopwords));
    }
}

/// `bitbm25_column_options(internal)`: keyword, typed and jsonb columns take no parameters.
pub(crate) unsafe fn column_options(relopts: *mut pg_sys::local_relopts) {
    // SAFETY: as above.
    unsafe { pg_sys::init_local_reloptions(relopts, std::mem::size_of::<i32>()) }
}

/// The text field at index column `attno` (1-based): its opclass parameters over the index's
/// `WITH` options.
/// (attno 0: the index-level options alone, as jsonb sub-fields take them)
pub(crate) fn field_options(index: &PgRelation, attno: i16) -> FieldOptions {
    let o = from_relation(index);
    let r = index_raw(index);
    // SAFETY: the index's per-column options, built by our options procs (or null).
    let field = unsafe {
        let all = pg_sys::RelationGetIndexAttOptions(index.as_ptr(), false);
        if all.is_null() || attno == 0 { std::ptr::null() } else { (*all.add(attno as usize - 1)).cast::<FieldRaw>().cast_const() }
    };
    let fstr = |offset: fn(&FieldRaw) -> i32| -> Option<&str> {
        if field.is_null() {
            return None;
        }
        // SAFETY: a FieldRaw; its string fields are offsets into it.
        unsafe {
            let off = offset(&*field);
            (off != 0).then(|| CStr::from_ptr(field.cast::<c_char>().add(off as usize)).to_str().unwrap_or(""))
        }
    };
    // SAFETY: as above, for the index-level options.
    let istr = |off: i32| (off != 0).then(|| unsafe { CStr::from_ptr(r.cast::<c_char>().add(off as usize)) }.to_str().unwrap_or(""));
    let ir = unsafe { &*r };
    let pick = |f: Option<&str>, i: i32, default: &str| f.or(istr(i)).unwrap_or(default).to_string();
    let index_analysis = Analysis {
        tokenizer: pick(fstr(|f| f.tokenizer), ir.tokenizer, "unicode"),
        case_folding: pick(fstr(|f| f.case_folding), ir.case_folding, "fold"),
        accent_folding: pick(fstr(|f| f.accent_folding), ir.accent_folding, "fold"),
        stemmer: fstr(|f| f.stemmer).or(istr(ir.stemmer)).filter(|s| !s.is_empty()).map(str::to_string),
        max_token_bytes: if field.is_null() || unsafe { (*field).max_token_bytes } < 0 { ir.max_token_bytes } else { unsafe { (*field).max_token_bytes } },
    };
    let search = [fstr(|f| f.search_tokenizer), fstr(|f| f.search_case_folding), fstr(|f| f.search_accent_folding), fstr(|f| f.search_stemmer)];
    let search_analysis = search.iter().any(Option::is_some).then(|| Analysis {
        tokenizer: search[0].map_or(index_analysis.tokenizer.clone(), str::to_string),
        case_folding: search[1].map_or(index_analysis.case_folding.clone(), str::to_string),
        accent_folding: search[2].map_or(index_analysis.accent_folding.clone(), str::to_string),
        stemmer: search[3].map_or(index_analysis.stemmer.clone(), |s| (!s.is_empty()).then(|| s.to_string())),
        max_token_bytes: index_analysis.max_token_bytes,
    });
    let real = |v: Option<f64>, default: f64| v.filter(|v| *v >= 0.0).unwrap_or(default);
    let k1 = real((!field.is_null()).then(|| unsafe { (*field).k1 }), o.params.k1);
    let b = real((!field.is_null()).then(|| unsafe { (*field).b }), o.params.b);
    let result = (|| -> Result<FieldOptions, OptionError> {
        Ok(FieldOptions {
            analyzer: index_analysis.analyzer()?,
            search_analyzer: search_analysis.map(|a| a.analyzer()).transpose()?,
            params: Params { k1, b },
            positions: fstr(|f| f.positions).and_then(parse_bool).unwrap_or(o.positions),
            gaps: fstr(|f| f.position_gaps).map_or(o.gaps, gaps_of),
        })
    })();
    result.unwrap_or_else(|e| e.raise())
}

/// The index's `Raw` options (the defaults when none were given).
fn index_raw(index: &PgRelation) -> *const Raw {
    // SAFETY: rd_options of a bitbm25 index is the Raw our amoptions built, or null.
    let raw = unsafe { (*index.as_ptr()).rd_options };
    if raw.is_null() {
        // SAFETY: an empty reloptions Datum gives every default.
        unsafe { amoptions(pg_sys::Datum::from(0), false).cast_const().cast() }
    } else {
        raw.cast_const().cast()
    }
}

/// Whether `ALTER INDEX ... SET (retired = true)` took the index out of planning.
pub(crate) fn is_retired(index: &PgRelation) -> bool {
    // SAFETY: as in `index_raw`.
    unsafe { (*index_raw(index)).retired }
}
