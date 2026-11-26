//! Engine errors as Postgres errors, by `io::ErrorKind` (spec "Engine errors").

use std::io;

use pgrx::prelude::*;

pub(crate) enum Context {
    /// The query text the user wrote.
    QueryText,
    Other,
}

pub(crate) fn raise(e: io::Error, context: Context) -> ! {
    let incompatible = e.get_ref().and_then(|e| e.downcast_ref::<bitbm25::Incompatible>()).is_some();
    let (code, msg) = match e.kind() {
        io::ErrorKind::InvalidInput => match context {
            Context::QueryText => (PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, e.to_string()),
            Context::Other => (PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, e.to_string()),
        },
        io::ErrorKind::Unsupported => (PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, e.to_string()),
        io::ErrorKind::InvalidData if incompatible => (
            PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE,
            "the index was built by another version of pg_bitbm25; run REINDEX".to_string(),
        ),
        io::ErrorKind::InvalidData => (PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, e.to_string()),
        io::ErrorKind::Interrupted => {
            // SAFETY: raises the pending cancel or timeout, if any.
            unsafe { pg_sys::ProcessInterrupts() };
            (PgSqlErrorCode::ERRCODE_QUERY_CANCELED, "canceling statement".to_string())
        }
        _ => (PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, e.to_string()),
    };
    ereport!(ERROR, code, msg);
    unreachable!()
}

/// The engine's interrupt check, called on the backend's own thread (the engine promises that for
/// searches and merges): CHECK_FOR_INTERRUPTS, so Postgres decides. A harmless interrupt is
/// processed and the engine goes on; a cancel, timeout, termination or recovery conflict raises
/// Postgres's own error, which unwinds out through the engine as a Rust panic.
pub(crate) fn engine_interrupt() -> bool {
    pgrx::check_for_interrupts();
    false
}
