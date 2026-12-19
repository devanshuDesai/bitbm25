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

    /// The same report at NOTICE (piece 4's ruling R30): the id, the HINT's suffix and the object
    /// fields as `raise` gives them. A NOTICE returns, so the context callback `raise` leaves for
    /// the catching frame to unlink is unlinked here, after the report.
    pub(crate) fn notice(self) {
        self.emit(PgLogLevel::NOTICE)
    }

    /// Reported at LOG, to the server log only: an event worth a line there, not an error.
    pub(crate) fn log(self) {
        self.emit(PgLogLevel::LOG)
    }

    fn emit(self, level: PgLogLevel) {
        let hint = match &self.hint {
            Some(h) => format!("{}  See bitbm25 error {}.", h.trim_end_matches('.').to_string() + ".", self.id),
            None => format!("See bitbm25 error {}.", self.id),
        };
        let mut report = ErrorReport::new(self.code, self.message, "bitbm25").set_hint(hint);
        if let Some(d) = self.detail {
            report = report.set_detail(d);
        }
        // SAFETY: the backend thread; restored below, after errfinish has called the callback.
        let saved = unsafe { pg_sys::error_context_stack };
        if self.detail_log.is_some() || self.relation.is_some() || self.query.is_some() {
            // SAFETY: as in `raise`.
            unsafe { push_extra(self.detail_log, self.relation, self.query) };
        }
        report.report(level);
        // SAFETY: as above.
        unsafe { pg_sys::error_context_stack = saved };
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
#[derive(Clone, Copy)]
pub(crate) enum EngineAt<'a> {
    /// `column`: the index column the query's field is, for the positions HINT.
    Query { text: &'a str, cursor: i32, relation: Option<(pg_sys::Oid, pg_sys::Oid)>, column: Option<LeafColumn> },
    Other,
}

/// The index column a leaf's field comes from: a text column (1-based), or a jsonb column's path,
/// whose settings are the index-level options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeafColumn {
    Text(i16),
    Json,
}

/// Engine `Refused` ids: (engine id, our id, SQLSTATE, hint). Ids a user can act on are ours
/// verbatim; the ones only a bug in this extension can cause map to `internal`.
pub(crate) const ENGINE_IDS: &[(&str, &str, PgSqlErrorCode, &str)] = {
    use PgSqlErrorCode::*;
    &[
        ("tinql-unsupported-construct", "tinql-unsupported-construct", ERRCODE_FEATURE_NOT_SUPPORTED, "Rewrite the query without this construct; the error's detail names it and the docs page lists TINQL alternatives."),
        // query shape (piece 3)
        ("tinql-boost-out-of-range", "tinql-boost-out-of-range", ERRCODE_SYNTAX_ERROR, "TIN's range is 0 to 10000 (negative down to -10000 here); write a smaller factor."),
        ("tinql-constant-not-whole-query", "tinql-constant-not-whole-query", ERRCODE_SYNTAX_ERROR, "Wrap the whole query: '(..)^=c'; for a constant part, split it into its own ==>."),
        ("tinql-at-least-too-wide", "tinql-at-least-too-wide", ERRCODE_SYNTAX_ERROR, "Move the AT LEAST outside the span, or shorten the list."),
        ("tinql-empty", "tinql-empty", ERRCODE_SYNTAX_ERROR, "Remove the empty phrase or list, or put a word inside it."),
        ("tinql-number-out-of-range", "tinql-number-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "Use a number at most 4294967295."),
        ("tinql-wildcard-in-range", "tinql-wildcard-in-range", ERRCODE_SYNTAX_ERROR, "Range bounds are plain terms: remove the wildcard, or use MATCHES with a regex over whole terms."),
        ("tinql-bad-range-bound", "tinql-bad-range-bound", ERRCODE_SYNTAX_ERROR, "A range bound must be one term after analysis (the message lists what it became): pick one of those terms as the bound, or use MATCHES with a regex over whole terms."),
        ("tinql-bad-regex", "tinql-bad-regex", ERRCODE_INVALID_REGULAR_EXPRESSION, "Fix the regex where the message says; MATCHES takes the regex crate's syntax and matches whole terms."),
        ("tinql-literal-split", "tinql-literal-split", ERRCODE_SYNTAX_ERROR, "Shorten the pattern's literal below the index's max_token_bytes."),
        ("tinql-match-all-in-span", "tinql-match-all-in-span", ERRCODE_SYNTAX_ERROR, "Put a term, phrase or list where the * stands, or write * AND NOT x to exclude documents."),
        ("query-too-many-patterns", "query-too-many-patterns", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Use fewer wildcard or fuzzy patterns, or make them more specific."),
        ("query-too-many-terms", "query-too-many-terms", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Split the query, or narrow its patterns."),
        ("query-too-deep", "query-too-deep", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "Flatten the query's nesting of parentheses."),
        ("phrase-needs-positions", "phrase-needs-positions", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Rebuild the index with positions: ALTER INDEX <index> SET (positions = true); REINDEX INDEX <index> (rebuilds every row)."),
        ("params-mismatch", "reindex-required", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs)."),
        ("schema-mismatch", "reindex-required", ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs)."),
        ("value-out-of-range", "value-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "Use a value within the range the detail gives."),
        ("weight-out-of-range", "weight-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "Use a finite weight within the range the detail gives."),
        // piece 4 part B: `rescore` refuses term edits beside a DisMax, and the two edits together
        ("score-option-conflict", "score-option-conflict", ERRCODE_INVALID_PARAMETER_VALUE, "Keep one of term_add and term_replace; term edits can't be combined with bitbm25.disjunction_max."),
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
        // the extension keeps no engine Collection, so a collection's lock or commit error is a bug
        ("collection-locked", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("commit-durability-unknown", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        // a span whose expanded children regroup differently: an engine bug
        ("internal-span-groups", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        // the descriptor never builds a range of ranges, nor recognition a key the engine can't
        // group by
        ("column-kind-unsupported", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        ("group-key-unsupported", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        // the scan opens every search whose covered values it reads with rows (`with_rows`)
        ("values-without-locations", "internal", ERRCODE_INTERNAL_ERROR, "This is a bug in pg_bitbm25; please report it with the statement."),
        // fallbacks: the aggregate scan raises both with their own SQLSTATEs and HINTs
        ("agg-memory-exceeded", "agg-memory-exceeded", ERRCODE_PROGRAM_LIMIT_EXCEEDED, "SET bitbm25.enable_aggregate_scan = off, or raise work_mem."),
        ("pushed-expression-error", "pushed-expression-error", ERRCODE_DATA_EXCEPTION, "The pushed GROUP BY expression raised this on a stored value, as Postgres would on that row; check the data or the expression."),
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
            // the engine's leaf number is its own numbering (EXPLAIN's `Leaf i` is ours): the log's
            if let Some((_, n)) = values.iter().find(|(k, _)| *k == "leaf") {
                d = d.detail_log(format!("engine leaf {n}"));
            }
            let facts: Vec<String> = values.iter().filter(|(k, _)| *k != "leaf").map(|(k, v)| format!("{k} = {v}")).collect();
            let mut detail = facts.join(", ");
            if ours == "internal" {
                detail = format!("engine error {id}{}{detail}", if detail.is_empty() { "" } else { ": " });
            }
            if !detail.is_empty() {
                d = d.detail(detail);
            }
            if let EngineAt::Query { text, cursor, relation, column } = at {
                d = d.query_span(text, span.clone().unwrap_or(0..text.len()), cursor);
                if let Some((heap, index)) = relation {
                    d = d.relation(heap, index);
                    if let (Some(c), "phrase-needs-positions") = (column, ours) {
                        d = d.hint(positions_hint(index, c));
                    }
                }
            }
            d.raise()
        }
        _ => raise_kind(e, at),
    }
}

/// The engine's leaf number an error found while a search was built names (`("leaf", n)`), when
/// the error is about that leaf's query: not for `invalid-input`, a host inconsistency.
pub(crate) fn query_leaf(e: &io::Error) -> Option<usize> {
    match bitbm25::diagnostic(e)? {
        bitbm25::Diagnostic::Refused { id, values, .. } if *id != "invalid-input" => values.iter().find(|(k, _)| *k == "leaf")?.1.parse().ok(),
        _ => None,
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
        EngineAt::Query { text, cursor, relation: Some((heap, index)), .. } => d.query_span(text, 0..text.len(), cursor).relation(heap, index).raise(),
        EngineAt::Query { text, cursor, relation: None, .. } => d.query_span(text, 0..text.len(), cursor).raise(),
        EngineAt::Other => d.raise(),
    }
}

/// An index's definition as the positions switchover rebuilds it, every name quoted and every
/// option value quoted by Postgres.
pub(crate) struct IndexDef {
    /// The index's OID: the switchover finds the old index by it, never by name.
    pub(crate) oid: u32,
    /// The database and the cluster (its system identifier, as `pg_control_system()` shows it)
    /// the definition was read in: the switchover does nothing in any other.
    pub(crate) database: String,
    pub(crate) system: i64,
    pub(crate) schema: String,
    /// The new index's and the retired old one's names (unqualified, each derived from the OID).
    pub(crate) new: String,
    pub(crate) retired: String,
    /// The table, schema-qualified.
    pub(crate) table: String,
    pub(crate) columns: Vec<IndexColumn>,
    /// The index's `WITH` options: name, quoted value.
    pub(crate) options: Vec<(String, String)>,
    pub(crate) tablespace: Option<String>,
    pub(crate) predicate: Option<String>,
    /// For an index on a partition: the partitioned index it belongs to.
    pub(crate) partition_of: Option<String>,
}

/// One key column: its key with COLLATE and opclass, its opclass options, and whether that
/// opclass takes `positions` (a text field's).
pub(crate) struct IndexColumn {
    pub(crate) def: String,
    pub(crate) options: Vec<(String, String)>,
    pub(crate) text: bool,
}

/// The switchover that gives `column`'s field positions (query-language spec, "Storage and
/// format"; plan ruling 23): a `DO` block that checks it runs in the database and cluster the
/// definition was read in and that the old index, found by its OID, is still valid and not retired;
/// a copy of the index with positions on that field, built concurrently and retired; one `DO` block
/// that checks the old index again, checks the copy is there, valid, retired, with positions on
/// that field, and otherwise the old index as it is then in every part of its definition (table,
/// access method, key columns, predicate, operator classes, collations, orderings, column and index
/// options, tablespace), naming each part that isn't, then swaps `retired` and renames the old
/// index, by OID, to the retired name; then `DROP INDEX CONCURRENTLY IF EXISTS` of that name, which
/// the old index holds only once the swap committed. Run as one file with `ON_ERROR_STOP`, a failed
/// step stops the script with the old index serving, and each refusal says to run the query again
/// for a fresh HINT. For an index on a partition, which can't be swapped alone, what to do instead.
pub(crate) fn switchover(d: &IndexDef, column: LeafColumn) -> String {
    if let Some(parent) = &d.partition_of {
        return format!("This index is on a partition, so it can't be swapped alone: build the partitioned index {parent} again with positions = true on this field.");
    }
    let list = |o: &[(String, String)]| o.iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>().join(", ");
    let set = |o: &mut Vec<(String, String)>, v: &str| {
        o.retain(|(k, _)| k != "positions");
        o.push(("positions".into(), v.into()));
    };
    let columns: Vec<String> = d
        .columns
        .iter()
        .enumerate()
        .map(|(k, c)| {
            let mut o = c.options.clone();
            match column {
                LeafColumn::Text(n) if n as usize == k + 1 => set(&mut o, "'true'"),
                LeafColumn::Json if c.text && !o.iter().any(|(k, _)| k == "positions") => set(&mut o, "'false'"),
                _ => {}
            }
            if o.is_empty() { c.def.clone() } else { format!("{} ({})", c.def, list(&o)) }
        })
        .collect();
    let mut with: Vec<(String, String)> = d.options.iter().filter(|(k, _)| k != "retired").cloned().collect();
    if column == LeafColumn::Json {
        set(&mut with, "'true'");
    }
    with.push(("retired".into(), "'true'".into()));
    // as quote_literal: E'' when a backslash is there, so it holds under either
    // standard_conforming_strings
    let lit = |s: &str| match s.contains('\\') {
        true => format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        false => format!("'{}'", s.replace('\'', "''")),
    };
    let create = format!(
        "CREATE INDEX CONCURRENTLY {} ON {} USING bitbm25 ({}) WITH ({}){}{};",
        d.new,
        d.table,
        columns.join(", "),
        list(&with),
        d.tablespace.as_ref().map_or(String::new(), |t| format!(" TABLESPACE {t}")),
        d.predicate.as_ref().map_or(String::new(), |p| format!(" WHERE {p}")),
    );
    // the field's positions as the CREATE sets them: the text column's opclass option, or the
    // index's for a jsonb path
    let positions = match column {
        LeafColumn::Text(n) => format!("EXISTS (SELECT FROM pg_catalog.pg_attribute a WHERE a.attrelid = new_idx AND a.attnum = {n} AND 'positions=true' = ANY (a.attoptions))"),
        LeafColumn::Json => "'positions=true' = ANY (c.reloptions)".into(),
    };
    // options, sorted, without the two settings the copy changes
    let rest = |o: &str| format!("ARRAY(SELECT x FROM pg_catalog.unnest({o}) x WHERE x !~ '^(positions|retired)=' ORDER BY x)");
    // whether options `o` retire the index, as Postgres reads them: reloptions keep the spelling
    // given ('on', 1, ...), and the cast parses it as the option's own parser does (parse_bool)
    // (the cast is in the target list, so only the row the filter kept is cast: AND's evaluation
    // order is not promised, and another option's value, `k1 = 1.2`, isn't a boolean)
    let retired = |o: &str| format!("coalesce((SELECT option_value::boolean FROM pg_catalog.pg_options_to_table({o}) WHERE option_name = 'retired'), false)");
    // each way the copy (i, c) can differ from the old index as it is now (o, oc), and its name
    let parts: [(String, &str); 13] = [
        ("i.indrelid <> o.indrelid".into(), "another table"),
        ("c.relam <> oc.relam".into(), "another access method"),
        ("i.indkey IS DISTINCT FROM o.indkey OR pg_catalog.pg_get_expr(i.indexprs, i.indrelid) IS DISTINCT FROM pg_catalog.pg_get_expr(o.indexprs, o.indrelid)".into(), "other key columns"),
        ("pg_catalog.pg_get_expr(i.indpred, i.indrelid) IS DISTINCT FROM pg_catalog.pg_get_expr(o.indpred, o.indrelid)".into(), "another predicate"),
        ("i.indclass IS DISTINCT FROM o.indclass".into(), "other operator classes"),
        ("i.indcollation IS DISTINCT FROM o.indcollation".into(), "other collations"),
        ("i.indoption IS DISTINCT FROM o.indoption".into(), "other column orderings"),
        (
            format!(
                "EXISTS (SELECT FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_attribute b ON b.attrelid = old_idx AND b.attnum = a.attnum WHERE a.attrelid = new_idx AND {} IS DISTINCT FROM {})",
                rest("a.attoptions"),
                rest("b.attoptions")
            ),
            "other column options",
        ),
        (format!("{} IS DISTINCT FROM {}", rest("c.reloptions"), rest("oc.reloptions")), "other options"),
        ("c.reltablespace <> oc.reltablespace".into(), "another tablespace"),
        ("NOT i.indisvalid".into(), "not valid"),
        (format!("NOT {}", retired("c.reloptions")), "not retired"),
        (format!("({positions}) IS NOT TRUE"), "no positions on the field"),
    ];
    let differs = parts.iter().map(|(when, name)| format!("CASE WHEN {when} THEN '{name}' END")).collect::<Vec<_>>().join(", ");
    const FRESH: &str = "run the query again for a fresh HINT from the current index";
    // the old index as it is when a block runs: there, valid and not retired, or a refusal that
    // ends with `done`
    let old_live = |done: &str| {
        format!(
            "SELECT pg_catalog.concat_ws(', ', CASE WHEN NOT o.indisvalid THEN 'not valid' END, CASE WHEN {retired} THEN 'retired' END) INTO differs \
             FROM pg_catalog.pg_index o JOIN pg_catalog.pg_class oc ON oc.oid = o.indexrelid WHERE o.indexrelid = old_idx; \
             IF differs IS NULL THEN RAISE EXCEPTION 'the old index (OID {oid}) is gone: {done}'; END IF; \
             IF differs <> '' THEN RAISE EXCEPTION 'the old index (OID {oid}) is %: {done}', differs; END IF; ",
            oid = d.oid,
            retired = retired("oc.reloptions"),
        )
    };
    // before anything is built: the session's database and cluster (fixed for the file's one
    // connection, so checked once), and the old index
    let here = "(SELECT system_identifier FROM pg_catalog.pg_control_system())";
    let check = format!(
        " DECLARE old_idx oid := {oid}; differs text; BEGIN \
         IF pg_catalog.current_database() <> {db} OR {here} <> {system} THEN RAISE EXCEPTION 'this HINT is for database % of cluster %, and this is database % of cluster %: nothing was done; run it there, or run the query again here for a fresh HINT from the current index', {db}, {system}, pg_catalog.current_database(), {here}; END IF; \
         {old}END ",
        oid = d.oid,
        db = lit(&d.database),
        system = d.system,
        old = old_live(&format!("nothing was done; {FRESH}")),
    );
    let body = format!(
        " DECLARE old_idx oid := {oid}; new_idx regclass := pg_catalog.to_regclass({new}); differs text; BEGIN \
         {old}\
         SELECT pg_catalog.concat_ws(', ', {differs}) INTO differs \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid, pg_catalog.pg_index o JOIN pg_catalog.pg_class oc ON oc.oid = o.indexrelid \
         WHERE i.indexrelid = new_idx AND o.indexrelid = old_idx; \
         IF differs IS NULL THEN RAISE EXCEPTION 'the new index is missing: nothing was swapped; {FRESH}'; END IF; \
         IF differs <> '' THEN RAISE EXCEPTION 'the new index is not the copy the HINT builds (%): nothing was swapped; drop it, then {FRESH}', differs; END IF; \
         EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = false)', new_idx); EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = true)', old_idx::regclass); \
         EXECUTE pg_catalog.format('ALTER INDEX %s RENAME TO %s', old_idx::regclass, {retired}); END ",
        oid = d.oid,
        new = lit(&format!("{}.{}", d.schema, d.new)),
        old = old_live(&format!("nothing was swapped; drop the new index, then {FRESH}")),
        retired = lit(&d.retired),
    );
    let all = format!("{check}{create}{body}");
    let tag = (0..).map(|n| if n == 0 { "$swap$".to_string() } else { format!("$swap{n}$") }).find(|t| !all.contains(t.as_str())).expect("a free tag");
    format!(
        "DO {tag}{check}{tag}; {create} DO {tag}{body}{tag}; DROP INDEX CONCURRENTLY IF EXISTS {}.{}; -- a copy of the index with positions on this field, built beside it and swapped in; run it as one file: env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of the writable primary>' -f <file>",
        d.schema, d.retired
    )
}

/// The positions HINT for `index`'s `column`, from the catalog.
pub(crate) fn positions_hint(index: pg_sys::Oid, column: LeafColumn) -> String {
    switchover(&index_def(index), column)
}

/// `index`'s definition from the catalog, through SPI (read-only).
fn index_def(index: pg_sys::Oid) -> IndexDef {
    let oid = index.to_u32();
    // name=value, the value quoted
    let opts = |v: Option<Vec<String>>| v.unwrap_or_default().into_iter().map(|o| { let (k, v) = o.split_once('=').unwrap_or((&o, "")); (k.to_string(), pgrx::spi::quote_literal(v)) }).collect::<Vec<_>>();
    Spi::connect(|c| {
        let head = c
            .select(&format!(
                "SELECT pg_catalog.quote_ident(n.nspname), x.relname::text, pg_catalog.quote_ident(tn.nspname) || '.' || pg_catalog.quote_ident(t.relname),
                        x.reloptions, (SELECT pg_catalog.quote_ident(spcname) FROM pg_catalog.pg_tablespace WHERE oid = x.reltablespace),
                        pg_catalog.pg_get_expr(i.indpred, i.indrelid),
                        (SELECT pg_catalog.quote_ident(pn.nspname) || '.' || pg_catalog.quote_ident(p.relname) FROM pg_catalog.pg_inherits h
                           JOIN pg_catalog.pg_class p ON p.oid = h.inhparent JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace WHERE h.inhrelid = x.oid),
                        pg_catalog.current_database()::text
                 FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_namespace n ON n.oid = x.relnamespace
                   JOIN pg_catalog.pg_class t ON t.oid = i.indrelid JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace
                 WHERE i.indexrelid = {oid}"
            ), None, &[])
            .expect("the index's catalog row")
            .first();
        let get = |k: usize| head.get::<String>(k).expect("a text column");
        let (schema, name) = (get(1).expect("a schema"), get(2).expect("a name"));
        // the old name clipped to 40 bytes on a character boundary, so the suffixes fit in NAMEDATALEN
        let mut cut = name.len().min(40);
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        let named = |suffix: &str| pgrx::spi::quote_identifier(format!("{}_{suffix}_{oid}", &name[..cut]));
        let columns = c
            .select(&format!(
                "SELECT pg_catalog.pg_get_indexdef(i.indexrelid, k, false)
                        || coalesce(' COLLATE ' || (SELECT pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname) FROM pg_catalog.pg_collation co
                              JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = i.indcollation[k - 1] AND co.oid <> 100), '')
                        || ' ' || (SELECT pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(oc.opcname) FROM pg_catalog.pg_opclass oc
                              JOIN pg_catalog.pg_namespace cn ON cn.oid = oc.opcnamespace WHERE oc.oid = i.indclass[k - 1]),
                        (SELECT a.attoptions FROM pg_catalog.pg_attribute a WHERE a.attrelid = i.indexrelid AND a.attnum = k),
                        EXISTS (SELECT FROM pg_catalog.pg_opclass oc JOIN pg_catalog.pg_amproc ap ON ap.amprocfamily = oc.opcfamily
                              JOIN pg_catalog.pg_proc pr ON pr.oid = ap.amproc WHERE oc.oid = i.indclass[k - 1] AND pr.proname = 'bitbm25_text_options')
                 FROM pg_catalog.pg_index i, pg_catalog.generate_series(1, i.indnkeyatts) k WHERE i.indexrelid = {oid} ORDER BY k"
            ), None, &[])
            .expect("the index's columns")
            .map(|r| IndexColumn { def: r.get::<String>(1).unwrap().unwrap_or_default(), options: opts(r.get::<Vec<String>>(2).unwrap()), text: r.get::<bool>(3).unwrap().unwrap_or(false) })
            .collect();
        IndexDef {
            oid,
            database: get(8).expect("a database"),
            // SAFETY: reads the control file's identifier, set at startup. As i64, the int8
            // pg_control_system() shows.
            system: unsafe { pg_sys::GetSystemIdentifier() } as i64,
            new: named("positions"),
            retired: named("retired"),
            table: get(3).expect("a table"),
            columns,
            options: opts(head.get::<Vec<String>>(4).expect("reloptions")),
            tablespace: get(5),
            predicate: get(6),
            partition_of: get(7),
            schema,
        }
    })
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
