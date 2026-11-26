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

/// The engine's interrupt check: whether a cancel, a timeout or a termination is pending.
pub(crate) fn cancel_pending() -> bool {
    // SAFETY: reads of signal-set flags.
    // Other interrupts (a catalog-invalidation catchup, a memory-context dump) also set
    // InterruptPending; they wait for the scan's next CHECK_FOR_INTERRUPTS instead of aborting it.
    unsafe {
        let flag = |f: *const pg_sys::sig_atomic_t| std::ptr::read_volatile(f) != 0;
        flag(&raw const pg_sys::InterruptPending) && (flag(&raw const pg_sys::QueryCancelPending) || flag(&raw const pg_sys::ProcDiePending))
    }
}
