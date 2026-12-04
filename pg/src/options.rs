//! Index options (`WITH (...)`), with TIN's names, ranges and defaults (spec "Index options"),
//! mapped to the engine's analyzer text form, `Params` and tuning.

use std::ffi::{c_char, CStr};

use bitbm25::{Analyzer, BuildOptions, Builder, Params};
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
const REFUSED: [&str; 5] = ["score_stop_words", "position_gaps", "initial_segment_count", "target_segment_count", "max_merged_segment_size"];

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
    refused: [i32; 5],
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
check!(refuse_0, |_v| unsupported_option("index option score_stop_words"));
check!(refuse_1, |_v| unsupported_option("index option position_gaps"));
check!(refuse_2, |_v| unsupported_option("index option initial_segment_count"));
check!(refuse_3, |_v| unsupported_option("index option target_segment_count"));
check!(refuse_4, |_v| unsupported_option("index option max_merged_segment_size"));
const REFUSED_CHECKS: [pg_sys::validate_string_relopt; 5] = [Some(refuse_0), Some(refuse_1), Some(refuse_2), Some(refuse_3), Some(refuse_4)];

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
    ];
    for (i, name) in [c"score_stop_words", c"position_gaps", c"initial_segment_count", c"target_segment_count", c"max_merged_segment_size"].iter().enumerate() {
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
    let tokenizer = match string(r.tokenizer).unwrap_or("unicode") {
        "whitespace" => "whitespace",
        _ => "standard",
    };
    let fold = |offset: i32| string(offset).unwrap_or("fold");
    let mut text = format!("{tokenizer} case={} accents={}", fold(r.case_folding), fold(r.accent_folding));
    if let Some(code) = string(r.stemmer).filter(|s| !s.is_empty()) {
        let Some(&(_, name)) = STEMMERS.iter().find(|s| s.0 == code) else { invalid_option("stemmer", code, &STEMMERS.map(|s| s.0).join(", ")) };
        if fold(r.case_folding) != "fold" {
            return Err(OptionError::Ours(
                Diag::new("option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, "stemmer needs case_folding = 'fold'")
                    .detail(format!("stemmer = '{code}' was given with case_folding = 'preserve'; stemmers work on folded text."))
                    .hint("Drop case_folding = 'preserve', or drop the stemmer."),
            ));
        }
        text += &format!(" stem={name}");
    }
    text += &format!(" maxtoken={}", r.max_token_bytes);
    let analyzer: Analyzer = text.parse().map_err(OptionError::Engine)?;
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
    })
}
