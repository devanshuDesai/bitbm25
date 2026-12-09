//! Execution and scale (wave 4, Part A): the switches of the scan's heap access and planning,
//! each off until the wave gate sets its default (plan ruling R3).

pub(crate) static ENABLE_READ_STREAM: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_INDEX_ONLY: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_JOIN_LIMIT_HINT: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_PENDING_REUSE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

/// Tests: heap pages read all-visible (index-only output in a transaction, where VACUUM can't set a
/// bit): 1 every page, 2 the even-numbered ones; 0 the visibility map's bits.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static TEST_ALL_VISIBLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Registers the settings, in `_PG_init`.
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_read_stream",
        c"Fetches a bitbm25 scan's heap rows through a read stream, its pages read ahead of the rows.",
        c"Off: each row is fetched on its own as it is returned.",
        &ENABLE_READ_STREAM,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_index_only",
        c"Returns covered columns from a bitbm25 index on all-visible heap pages, as an index-only scan does.",
        c"Off: every row is fetched from the heap. Postgres's enable_indexonlyscan must be on too.",
        &ENABLE_INDEX_ONLY,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_join_limit_hint",
        c"Sizes a bitbm25 ordered scan's first search by a LIMIT above inner joins on foreign keys.",
        c"Off: below a join the scan's first search takes its default size.",
        &ENABLE_JOIN_LIMIT_HINT,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_pending_reuse",
        c"Keeps a backend's segment of an index's pending rows across appends, building only the rows appended since.",
        c"Off: the pending rows' segment is built again whenever rows are appended.",
        &ENABLE_PENDING_REUSE,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}
