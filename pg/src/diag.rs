//! Errors for people and agents (spec "Diagnostics"): every error has a real SQLSTATE, a stable
//! id at the end of its HINT with a docs page `docs/errors/<id>.md`, and, when they apply, the
//! index named through the error's object fields, a caret on the query literal and a CONTEXT line
//! quoting the TINQL text up to the error. Bulky or internal detail goes to the server log only.
//!
//! The report is raised the way pgrx raises every Rust error: a panic carrying an `ErrorReport`,
//! which unwinds the Rust frames and is handed to Postgres at the nearest `#[pg_guard]`. The
//! fields `ErrorReport` can't carry are set by an error context callback, pushed just before the
//! panic and called by Postgres inside `errfinish`, as `parser_errposition`'s callback is.

use std::ffi::{c_char, c_int, c_void, CString};
use std::io;
use std::ops::Range;

use pgrx::pg_sys::panic::ErrorReport;
use pgrx::prelude::*;

#[cfg_attr(target_os = "windows", link(name = "postgres"))]
unsafe extern "C-unwind" {
    fn errposition(cursorpos: c_int) -> c_int;
    fn errdetail_log(fmt: *const c_char, ...) -> c_int;
    fn errcontext_msg(fmt: *const c_char, ...) -> c_int;
    fn err_generic_string(field: c_int, str_: *const c_char) -> c_int;
}

/// One error, built up and raised once.
pub(crate) struct Diag {
    id: &'static str,
    code: PgSqlErrorCode,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
    detail_log: Option<String>,
    relation: Option<(pg_sys::Oid, pg_sys::Oid)>,
    /// The CONTEXT line and the caret's 1-based character position (0: none).
    query: Option<(String, i32)>,
}

impl Diag {
    pub(crate) fn new(id: &'static str, code: PgSqlErrorCode, message: impl Into<String>) -> Diag {
        Diag { id, code, message: message.into(), detail: None, hint: None, detail_log: None, relation: None, query: None }
    }

    /// The error's id (for tests).
    #[allow(dead_code)]
    pub(crate) fn id(&self) -> &'static str {
        self.id
    }

    /// The error's message (for tests).
    #[allow(dead_code)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn detail(mut self, d: impl Into<String>) -> Diag {
        self.detail = Some(d.into());
        self
    }

    /// The fix; the sentence naming the error id is appended to it.
    pub(crate) fn hint(mut self, h: impl Into<String>) -> Diag {
        self.hint = Some(h.into());
        self
    }

    /// Detail for the server log only (dumps, paths).
    pub(crate) fn detail_log(mut self, d: impl Into<String>) -> Diag {
        self.detail_log = Some(d.into());
        self
    }

    /// Names the table and the index in the error's schema, table and constraint fields.
    pub(crate) fn relation(mut self, heap: pg_sys::Oid, index: pg_sys::Oid) -> Diag {
        self.relation = Some((heap, index));
        self
    }

    /// The query text and the byte range of the error in it; `cursor` is the caret's position in
    /// the statement (from [`cursor_position`]), or 0 when the text isn't a literal in it.
    pub(crate) fn query_span(mut self, text: &str, span: Range<usize>, cursor: i32) -> Diag {
        let end = floor_char(text, span.end.max(span.start).min(text.len()));
        let start = floor_char(text, span.start.min(end));
        let character = text[..start].chars().count() + 1;
        let upto: Vec<char> = text[..end].chars().collect();
        let shown: String = upto[upto.len().saturating_sub(60)..].iter().collect();
        self.query = Some((format!("bitbm25 query text, character {character}: {shown}"), cursor));
        self
    }

    pub(crate) fn raise(self) -> ! {
        let hint = match &self.hint {
            Some(h) => format!("{}  See bitbm25 error {}.", h.trim_end_matches('.').to_string() + ".", self.id),
            None => format!("See bitbm25 error {}.", self.id),
        };
        let mut report = ErrorReport::new(self.code, self.message, "bitbm25").set_hint(hint);
        if let Some(d) = self.detail {
            report = report.set_detail(d);
        }
        if self.detail_log.is_some() || self.relation.is_some() || self.query.is_some() {
            // SAFETY: the backend thread; the callback and its strings are palloc'd in the current
            // context, which outlives the report, and the frame that catches the error restores
            // error_context_stack.
            unsafe { push_extra(self.detail_log, self.relation, self.query) };
        }
        report.report(PgLogLevel::ERROR);
        unreachable!()
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The caret position (1-based characters into the statement) for the expression at `location`
/// bytes into the source text of `estate`, as `executor_errposition` computes it; 0 for none.
pub(crate) unsafe fn cursor_position(estate: *mut pg_sys::EState, location: i32) -> i32 {
    // SAFETY: an executor state, whose source text is null or NUL-terminated.
    unsafe {
        if location < 0 || estate.is_null() || (*estate).es_sourceText.is_null() {
            return 0;
        }
        pg_sys::pg_mbstrlen_with_len((*estate).es_sourceText, location) + 1
    }
}

#[repr(C)]
struct Extra {
    cb: pg_sys::ErrorContextCallback,
    detail_log: *mut c_char,
    schema: *mut c_char,
    table: *mut c_char,
    constraint: *mut c_char,
    context: *mut c_char,
    cursor: c_int,
}

unsafe fn pstrdup(s: &str) -> *mut c_char {
    let c = CString::new(s.replace('\0', " ")).unwrap();
    // SAFETY: a NUL-terminated string, copied into the current memory context.
    unsafe { pg_sys::pstrdup(c.as_ptr()) }
}

unsafe fn push_extra(detail_log: Option<String>, relation: Option<(pg_sys::Oid, pg_sys::Oid)>, query: Option<(String, i32)>) {
    // SAFETY: catalog reads that return null for what isn't there; palloc'd results.
    unsafe {
        let e = pg_sys::palloc0(std::mem::size_of::<Extra>()).cast::<Extra>();
        if let Some(d) = detail_log {
            (*e).detail_log = pstrdup(&d);
        }
        if let Some((heap, index)) = relation {
            (*e).table = pg_sys::get_rel_name(heap);
            (*e).constraint = pg_sys::get_rel_name(index);
            let ns = pg_sys::get_rel_namespace(heap);
            if ns != pg_sys::InvalidOid {
                (*e).schema = pg_sys::get_namespace_name(ns);
            }
        }
        if let Some((context, cursor)) = query {
            (*e).context = pstrdup(&context);
            (*e).cursor = cursor;
        }
        (*e).cb.callback = Some(extra_fields);
        (*e).cb.arg = e.cast();
        (*e).cb.previous = pg_sys::error_context_stack;
        pg_sys::error_context_stack = &raw mut (*e).cb;
    }
}

/// Called by Postgres inside `errfinish`; sets the fields `ErrorReport` doesn't carry.
unsafe extern "C-unwind" fn extra_fields(arg: *mut c_void) {
    const PERCENT_S: &std::ffi::CStr = c"%s";
    // SAFETY: the Extra pushed above; the err* calls are made during the report, as their callers
    // in Postgres make them.
    unsafe {
        let e = arg.cast::<Extra>();
        if !(*e).detail_log.is_null() {
            errdetail_log(PERCENT_S.as_ptr(), (*e).detail_log);
        }
        if !(*e).schema.is_null() {
            err_generic_string(pg_sys::PG_DIAG_SCHEMA_NAME as c_int, (*e).schema);
        }
        if !(*e).table.is_null() {
            err_generic_string(pg_sys::PG_DIAG_TABLE_NAME as c_int, (*e).table);
        }
        if !(*e).constraint.is_null() {
            err_generic_string(pg_sys::PG_DIAG_CONSTRAINT_NAME as c_int, (*e).constraint);
        }
        if (*e).cursor > 0 {
            errposition((*e).cursor);
        }
        if !(*e).context.is_null() {
            errcontext_msg(PERCENT_S.as_ptr(), (*e).context);
        }
    }
}

/// Where an engine error came from: the query text a user wrote (with the caret's position in
/// the statement, 0 for none), or anything else.
pub(crate) enum EngineAt<'a> {
    Query { text: &'a str, cursor: i32, relation: Option<(pg_sys::Oid, pg_sys::Oid)> },
    Other,
}

/// Engine `Refused` ids: (engine id, our id, SQLSTATE, hint). Ids a user can act on are ours
/// verbatim; the ones only a bug in this extension can cause map to `internal`.
pub(crate) const ENGINE_IDS: &[(&str, &str, PgSqlErrorCode, &str)] = {
    use PgSqlErrorCode::*;
    &[
        ("tinql-unsupported-construct", "tinql-unsupported-construct", ERRCODE_FEATURE_NOT_SUPPORTED, "Rewrite the query without this construct; the error's detail names it and the docs page lists TINQL alternatives."),
        ("query-too-many-patterns", "query-too-many-patterns", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Use fewer wildcard or fuzzy patterns, or make them more specific."),
        ("query-too-many-terms", "query-too-many-terms", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Split the query, or narrow its patterns."),
        ("query-too-deep", "query-too-deep", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Flatten the query's nesting of parentheses."),
        ("phrase-needs-positions", "phrase-needs-positions", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Rebuild the index with positions: ALTER INDEX <index> SET (positions = true); REINDEX INDEX <index> (rebuilds every row)."),
        ("params-mismatch", "reindex-required", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs)."),
        ("schema-mismatch", "reindex-required", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs)."),
        ("value-out-of-range", "value-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "Use a value within the range the detail gives."),
        ("weight-out-of-range", "weight-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "Use a finite weight within the range the detail gives."),
        ("builder-limit", "builder-limit", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "The detail names the limit and what exceeded it."),
        ("exclusion-foreign", "index-corrupted", ERRCODE_INDEX_CORRUPTED, "Run REINDEX INDEX on the index."),
        ("filter-type-mismatch", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("order-too-many-keys", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("order-unsupported-column", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("stats-missing-term", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("invalid-input", "invalid-input", ERRCODE_INVALID_PARAMETER_VALUE, "Check the value the message names."),
        ("tinql-syntax-error", "query-syntax", ERRCODE_SYNTAX_ERROR, "Fix the query text at the position shown; the docs page lists TINQL's syntax."),
        ("not-supported-yet", "not-supported-yet", ERRCODE_FEATURE_NOT_SUPPORTED, "Rewrite the statement without the construct the message names."),
        ("index-corrupt", "index-corrupted", ERRCODE_INDEX_CORRUPTED, "Run REINDEX INDEX on the index."),
        ("interrupted", "query-canceled", ERRCODE_QUERY_CANCELED, "The statement was canceled; run it again."),
        ("merge-memory-budget", "merge-memory-budget", ERRCODE_OUT_OF_MEMORY, "Raise maintenance_work_mem (SET maintenance_work_mem = '1GB') and run the statement again."),
        ("analyzer-config-invalid", "option-invalid", ERRCODE_INVALID_PARAMETER_VALUE, "Check the index's analyzer options; the message names the one refused."),
        // the analysis piece: a tokenizer behind a cargo feature this build lacks (the HINT names
        // the feature: `raise_engine`), and the synonym functions' refusals
        ("analyzer-not-built", "analyzer-not-built", ERRCODE_FEATURE_NOT_SUPPORTED, "Install a pg_bitbm25 built with the cargo feature the detail names, or choose another tokenizer."),
        ("synonym-rule-invalid", "synonym-rule-invalid", ERRCODE_INVALID_PARAMETER_VALUE, "Fix the rule the detail names: write a, b, c or x, y => p, q r, with \\, for a comma in a term."),
        ("synonym-argument-invalid", "synonym-argument-invalid", ERRCODE_INVALID_PARAMETER_VALUE, "Pass the arguments the message asks for."),
        ("synonym-too-many-alternatives", "synonym-too-many-alternatives", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Call it again with max_alternatives set to the needed number the detail gives."),
        // the extension keeps no engine Collection, so a collection lock is a bug
        ("collection-locked", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
    ]
};

/// (SQLSTATE, our id, hint) for an engine id; an id not in the table is `invalid-input`, or a
/// syntax error when it came from query text.
pub(crate) fn engine_mapping(id: &str, query: bool) -> (PgSqlErrorCode, &'static str, &'static str) {
    if let Some(m) = ENGINE_IDS.iter().find(|m| m.0 == id && !(query && m.0 == "invalid-input")) {
        return (m.2, m.1, m.3);
    }
    if query {
        (PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, "query-syntax", "Fix the query text at the position shown; the docs page lists TINQL's syntax.")
    } else {
        (PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, "invalid-input", "Check the value the message names.")
    }
}

/// Raises an engine error as a Postgres error, from its `Diagnostic` payload.
pub(crate) fn raise_engine(e: io::Error, at: EngineAt) -> ! {
    let query = matches!(at, EngineAt::Query { .. });
    match bitbm25::diagnostic(&e) {
        Some(bitbm25::Diagnostic::Incompatible(i)) => Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "the index was built by another version of pg_bitbm25; run REINDEX")
            .detail(format!("{i}"))
            .hint("Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs).")
            .raise(),
        Some(bitbm25::Diagnostic::Refused { id, construct, span, values }) => {
            if *id == "interrupted" {
                // SAFETY: raises the pending cancel or timeout, if any, as Postgres's own error.
                unsafe { pg_sys::ProcessInterrupts() };
            }
            let (code, ours, hint) = engine_mapping(id, query);
            let feature = values.iter().find(|v| v.0 == "feature" && *id == "analyzer-not-built");
            let hint = match feature {
                Some((_, f)) => format!("Install a pg_bitbm25 built with the cargo feature {f} (release packages have every analysis feature but lindera-zh), or choose another tokenizer."),
                None => hint.to_string(),
            };
            let mut d = Diag::new(ours, code, construct.clone()).hint(hint);
            let facts: Vec<String> = values.iter().map(|(k, v)| format!("{k} = {v}")).collect();
            let mut detail = facts.join(", ");
            if ours == "internal" {
                detail = format!("engine error {id}{}{detail}", if detail.is_empty() { "" } else { ": " });
            }
            if !detail.is_empty() {
                d = d.detail(detail);
            }
            if let EngineAt::Query { text, cursor, relation } = at {
                d = d.query_span(text, span.clone().unwrap_or(0..text.len()), cursor);
                if let Some((heap, index)) = relation {
                    d = d.relation(heap, index);
                }
            }
            d.raise()
        }
        _ => raise_kind(e, at),
    }
}

/// An engine error without a payload (never expected): mapped by kind, as before payloads.
fn raise_kind(e: io::Error, at: EngineAt) -> ! {
    let msg = e.to_string();
    let query = matches!(at, EngineAt::Query { .. });
    let d = match e.kind() {
        io::ErrorKind::InvalidInput if query => Diag::new("query-syntax", PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, msg).hint("Fix the query text."),
        io::ErrorKind::InvalidInput => Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, msg).hint("Check the value the message names."),
        io::ErrorKind::Unsupported => Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, msg).hint("Rewrite the statement without the construct named."),
        io::ErrorKind::InvalidData => Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, msg).hint("Run REINDEX INDEX on the index."),
        io::ErrorKind::Interrupted => {
            // SAFETY: raises the pending cancel or timeout, if any.
            unsafe { pg_sys::ProcessInterrupts() };
            Diag::new("query-canceled", PgSqlErrorCode::ERRCODE_QUERY_CANCELED, "canceling statement").hint("The statement was canceled; run it again.")
        }
        _ => raise_io("bitbm25 engine I/O", e),
    };
    match at {
        EngineAt::Query { text, cursor, relation: Some((heap, index)) } => d.query_span(text, 0..text.len(), cursor).relation(heap, index).raise(),
        EngineAt::Query { text, cursor, relation: None } => d.query_span(text, 0..text.len(), cursor).raise(),
        EngineAt::Other => d.raise(),
    }
}

/// A file error (cache files, build scratch files): Postgres's file-access SQLSTATEs.
pub(crate) fn raise_io(what: &str, e: io::Error) -> ! {
    let code = match e.kind() {
        io::ErrorKind::NotFound => PgSqlErrorCode::ERRCODE_UNDEFINED_FILE,
        io::ErrorKind::PermissionDenied => PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE,
        io::ErrorKind::StorageFull => PgSqlErrorCode::ERRCODE_DISK_FULL,
        _ => PgSqlErrorCode::ERRCODE_IO_ERROR,
    };
    Diag::new("io-error", code, format!("could not {what}"))
        .detail(e.to_string())
        .hint("Check free space and permissions in the data directory; the server log names the file.")
        .detail_log(format!("{what}: {e:?}"))
        .raise()
}

/// The engine's interrupt check, called on the backend's own thread (the engine promises that for
/// searches and merges): CHECK_FOR_INTERRUPTS, so Postgres decides. A harmless interrupt is
/// processed and the engine goes on; a cancel, timeout, termination or recovery conflict raises
/// Postgres's own error, which unwinds out through the engine as a Rust panic.
pub(crate) fn engine_interrupt() -> bool {
    pgrx::check_for_interrupts();
    false
}
