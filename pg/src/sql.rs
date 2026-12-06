//! The SQL surface: the `==>` operator and the default operator class for text.

use pgrx::prelude::*;

#[allow(unused_imports)] // named in `requires` below
use crate::am::bitbm25_handler;

/// The operator's HINT when something calls it: an index answers `==>` only in a WHERE clause
/// (or a join's ON), so a match wanted elsewhere moves into a subquery's WHERE.
const OUTSIDE_QUALS_HINT: &str = "Use ==> in a WHERE clause on a column a bitbm25 index covers: CREATE INDEX ON <table> USING bitbm25 (<column>). For a match outside WHERE (a select-list column, ORDER BY, HAVING, RETURNING), search in a subquery's WHERE instead: EXISTS (SELECT 1 FROM t t2 WHERE t2.id = t.id AND t2.col ==> <query>).";

/// `text ==> text`: whether the text matches the query. It is answered only by a bitbm25 scan,
/// which the planner hook makes the only plan for it; called anywhere else, it is an error.
#[pg_operator(stable, parallel_unsafe)]
#[opname(==>)]
fn bitbm25_match(_document: &str, _query: &str) -> bool {
    crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "==> can only be used with a bitbm25 index scan")
        .hint(OUTSIDE_QUALS_HINT)
        .raise()
}

/// `text[] ==> text`: an array of texts as one field (elements separated as the field's
/// `position_gaps` says). Answered only by a bitbm25 scan, as `text ==> text`.
#[pg_operator(stable, parallel_unsafe)]
#[opname(==>)]
fn bitbm25_match_array(_document: pgrx::Array<&str>, _query: &str) -> bool {
    crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "==> can only be used with a bitbm25 index scan")
        .hint(OUTSIDE_QUALS_HINT)
        .raise()
}

/// The opclass parameters of a text field (opclass support function 1).
#[pg_extern(immutable, parallel_safe)]
fn bitbm25_text_options(relopts: pgrx::Internal) {
    if let Some(d) = relopts.unwrap() {
        // SAFETY: Postgres passes the local_relopts it is building.
        unsafe { crate::options::text_field_options(d.cast_mut_ptr()) }
    }
}

/// Keyword, typed and jsonb columns take no opclass parameters (opclass support function 1).
#[pg_extern(immutable, parallel_safe)]
fn bitbm25_column_options(relopts: pgrx::Internal) {
    if let Some(d) = relopts.unwrap() {
        // SAFETY: as above.
        unsafe { crate::options::column_options(d.cast_mut_ptr()) }
    }
}

// One opclass per kind (spec "The index shape"). Keyword and typed columns are declared for any
// type and checked at build; `varchar` and `citext` resolve to the text opclass, being
// binary-coercible to text.
extension_sql!(
    "CREATE OPERATOR CLASS bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS
         OPERATOR 1 ==> (text, text), FUNCTION 1 bitbm25_text_options(internal);
     CREATE OPERATOR CLASS bitbm25_text_array_ops DEFAULT FOR TYPE text[] USING bitbm25 AS
         OPERATOR 1 ==> (text[], text), FUNCTION 1 bitbm25_text_options(internal);
     CREATE OPERATOR CLASS bitbm25_keyword_ops FOR TYPE anyelement USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);
     CREATE OPERATOR CLASS bitbm25_column_ops DEFAULT FOR TYPE anyelement USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);
     CREATE OPERATOR CLASS bitbm25_json_ops DEFAULT FOR TYPE jsonb USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);",
    name = "bitbm25_text_ops",
    requires = [bitbm25_handler, bitbm25_match, bitbm25_match_array, bitbm25_text_options, bitbm25_column_options]
);

// Everyone may call bitbm25.score (and the planner looks it up as the querying role); verify reads
// every page of an index, so like amcheck's checks it is the superuser's to grant; cache_bytes too.
/// `==>`'s restriction selectivity (the operators' RESTRICT): from the index's document
/// frequencies when the query is known at planning, else `DEFAULT_MATCH_SEL`.
#[pg_extern(stable, parallel_safe)]
fn bitbm25_match_sel(root: pgrx::Internal, _op: pg_sys::Oid, args: pgrx::Internal, var_relid: i32) -> f64 {
    // SAFETY: the planner calls a restriction estimator with its PlannerInfo and the clause's
    // argument list.
    unsafe {
        let (Some(root), Some(args)) = (root.unwrap(), args.unwrap()) else { return crate::scan::cost::DEFAULT_MATCH_SEL };
        crate::scan::cost::match_sel(root.cast_mut_ptr(), args.cast_mut_ptr(), var_relid)
    }
}

extension_sql!(
    "ALTER OPERATOR ==> (text, text) SET (RESTRICT = bitbm25_match_sel);\nALTER OPERATOR ==> (text[], text) SET (RESTRICT = bitbm25_match_sel);\nGRANT USAGE ON SCHEMA bitbm25 TO PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.verify(oid) FROM PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.cache_bytes(oid) FROM PUBLIC;",
    name = "bitbm25_privileges",
    finalize
);

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;

    /// Checks every chain of the index: stamps, the engine's checksums of each segment, the CRC
    /// of each segment's and exclusion's bytes. Raises `data_corrupted` naming the first bad chain.
    #[pg_extern(volatile, parallel_unsafe)]
    fn verify(index: pg_sys::Oid) {
        crate::verify::verify(index)
    }

    /// Bytes of the index's cache files (its segments mapped from the data directory), what the
    /// index takes on disk beside `pg_relation_size`; 0 before any backend has mapped it.
    #[pg_extern(volatile, parallel_safe)]
    fn cache_bytes(index: pg_sys::Oid) -> i64 {
        let rel = crate::am::open_bitbm25_index(index);
        let dir = crate::cache::index_dir(&rel, crate::page::meta::read_meta(&rel).incarnation);
        let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
        entries.filter_map(|e| e.ok()?.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len() as i64).sum()
    }

    /// The row's exact BM25 score for the `==>` on its table; only valid in a bitbm25 scan, and NULL
    /// for a row rechecked after a concurrent update.
    #[pg_extern(stable, parallel_unsafe)]
    fn score(tid: pg_sys::ItemPointerData) -> Option<f32> {
        crate::scan::exec::score(tid)
    }

    /// `bitbm25.score(t.ctid)` bound by the planner to the scan of `t` (key `k`): internal; the
    /// planner writes it in place of `score`, and EXPLAIN VERBOSE shows it.
    #[pg_extern(stable, parallel_unsafe)]
    fn score_bound(tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
        crate::scan::exec::score_bound(tid, k)
    }

    /// A `==>`'s value for the current row of the scan with key `s` (leaf `i`): internal; the
    /// planner writes it in place of a `==>` the scan doesn't imply (ruling R1). NULL is UNKNOWN.
    #[pg_extern(stable, parallel_unsafe)]
    fn leaf(s: i64, i: i32) -> Option<bool> {
        crate::scan::exec::leaf(s, i)
    }

    /// Window aggregate `slot` of a bitbm25 count scan beside a top-k (`typ`: a NULL of its type):
    /// internal; the planner writes it in place of the `WindowFunc` in the scan's output, which the
    /// scan fills, so it is never evaluated.
    #[pg_extern(stable, parallel_unsafe)]
    fn window_value(slot: i32, typ: Option<pgrx::AnyElement>) -> Option<pgrx::AnyElement> {
        let _ = typ;
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25.window_value({slot}) was evaluated"))
            .hint("bitbm25.window_value is written by the planner into a bitbm25 count scan's output; it isn't called directly.")
            .raise()
    }
}
