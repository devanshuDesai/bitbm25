//! The SQL surface: the `==>` operator and the default operator class for text.

use pgrx::prelude::*;

#[allow(unused_imports)] // named in `requires` below
use crate::am::bitbm25_handler;

/// `text ==> text`: whether the text matches the query. It is answered only by a bitbm25 scan,
/// which the planner hook makes the only plan for it; called anywhere else, it is an error.
#[pg_operator(stable, parallel_unsafe)]
#[opname(==>)]
fn bitbm25_match(_document: &str, _query: &str) -> bool {
    error!("==> can only be used with a bitbm25 index scan")
}

extension_sql!(
    "CREATE OPERATOR CLASS bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS OPERATOR 1 ==> (text, text);",
    name = "bitbm25_text_ops",
    requires = [bitbm25_handler, bitbm25_match]
);

// Everyone may call bitbm25.score (and the planner looks it up as the querying role); verify reads
// every page of an index, so like amcheck's checks it is the superuser's to grant.
extension_sql!(
    "GRANT USAGE ON SCHEMA bitbm25 TO PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.verify(oid) FROM PUBLIC;",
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

    /// The row's exact BM25 score for the `==>` on its table; only valid in a bitbm25 scan, and NULL
    /// for a row rechecked after a concurrent update.
    #[pg_extern(stable, parallel_unsafe)]
    fn score(tid: pg_sys::ItemPointerData) -> Option<f32> {
        crate::scan::exec::score(tid)
    }
}
