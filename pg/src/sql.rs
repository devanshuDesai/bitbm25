//! The SQL surface: the `==>` operator and the default operator class for text.

use pgrx::prelude::*;

#[allow(unused_imports)] // named in `requires` below
use crate::am::bitbm25_handler;

/// `text ==> text`: whether the text matches the query. It is answered only by a bitbm25 scan,
/// which the planner hook makes the only plan for it; called anywhere else, it is an error.
#[pg_operator(stable, parallel_unsafe)]
#[opname(==>)]
fn bitbm25_match(_document: &str, _query: &str) -> bool {
    crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "==> can only be used with a bitbm25 index scan")
        .hint("Use ==> in a WHERE clause on a column a bitbm25 index covers: CREATE INDEX ON <table> USING bitbm25 (<column>).")
        .raise()
}

extension_sql!(
    "CREATE OPERATOR CLASS bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS OPERATOR 1 ==> (text, text);",
    name = "bitbm25_text_ops",
    requires = [bitbm25_handler, bitbm25_match]
);

// Everyone may call bitbm25.score (and the planner looks it up as the querying role); verify reads
// every page of an index, so like amcheck's checks it is the superuser's to grant; cache_bytes too.
extension_sql!(
    "GRANT USAGE ON SCHEMA bitbm25 TO PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.verify(oid) FROM PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.cache_bytes(oid) FROM PUBLIC;",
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
}
