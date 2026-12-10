//! Execution and scale (wave 4): its settings and `bitbm25.prewarm`. Part A's switches of the scan's
//! heap access and planning are each off until the wave gate sets its default (plan ruling R3);
//! Part B's build and parallel scan settings.

use pgrx::pg_sys;

pub(crate) static ENABLE_READ_STREAM: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_INDEX_ONLY: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_JOIN_LIMIT_HINT: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_PENDING_REUSE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

/// `bitbm25.build_summary_min_duration` (ms): a build that takes at least this long ends with a
/// NOTICE of its rows, segments, bytes, workers and seconds; -1 never.
pub(crate) static BUILD_SUMMARY_MIN_DURATION: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(60_000);

/// `bitbm25.enable_parallel_build`: on, a build uses the workers Postgres plans for it
/// (`max_parallel_maintenance_workers`); off, it builds serially whatever was planned.
pub(crate) static ENABLE_PARALLEL_BUILD: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);

/// `bitbm25.max_parallel_workers`: the most workers a bitbm25 scan plans, under Postgres's
/// `max_parallel_workers_per_gather`; -1 that setting alone. 0 (no parallel scans) until the wave
/// gate decides (R33).
pub(crate) static MAX_PARALLEL_WORKERS: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(0);

/// `bitbm25.parallel_min_matches`: the fewest matches (a matcher scan: rows) a scan is expected to
/// read for a parallel plan to be offered.
pub(crate) static PARALLEL_MIN_MATCHES: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(100_000);

/// `bitbm25.parallel_pending_bytes`: the largest pending-rows segment a parallel scan's leader
/// builds for its workers (R13); a larger one is built from the list by the worker that claims it.
pub(crate) static PARALLEL_PENDING_BYTES: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(64 << 20);

/// The workers a bitbm25 scan may plan: `max_parallel_workers_per_gather`, capped by
/// `bitbm25.max_parallel_workers` unless that is -1.
pub(crate) fn worker_cap() -> i32 {
    // SAFETY: a plain read of Postgres's setting.
    let gather = unsafe { pg_sys::max_parallel_workers_per_gather };
    match MAX_PARALLEL_WORKERS.get() {
        -1 => gather,
        n => n.min(gather),
    }
}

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
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.build_summary_min_duration",
        c"Reports a bitbm25 index build that takes at least this long with a NOTICE.",
        c"The NOTICE gives the rows, segments, bytes, workers and seconds of the build; -1 never reports.",
        &BUILD_SUMMARY_MIN_DURATION,
        -1,
        i32::MAX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::UNIT_MS,
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.max_parallel_workers",
        c"Sets the most parallel workers a bitbm25 scan plans, under max_parallel_workers_per_gather.",
        c"-1: max_parallel_workers_per_gather alone; 0: bitbm25 scans run serially.",
        &MAX_PARALLEL_WORKERS,
        -1,
        1024,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.parallel_min_matches",
        c"Sets the fewest matches a bitbm25 scan is expected to read for a parallel plan to be offered.",
        c"A matcher scan counts the table's rows.",
        &PARALLEL_MIN_MATCHES,
        0,
        i32::MAX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.parallel_pending_bytes",
        c"Sets the largest segment of pending rows a parallel bitbm25 scan's leader builds for its workers.",
        c"A larger one is built from the pending list by the worker that claims it.",
        &PARALLEL_PENDING_BYTES,
        0,
        (1 << 30) - 1,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::UNIT_BYTE,
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_parallel_build",
        c"Lets a bitbm25 index build use the parallel workers Postgres plans for it.",
        c"Off: every build is serial, whatever max_parallel_maintenance_workers allows.",
        &ENABLE_PARALLEL_BUILD,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

/// `bitbm25.prewarm` (A9): every segment's cache file made ready (a missing one built from the
/// pages, `cache::ensure`) and read through; with `mode` `'all'` also every block of the index's
/// pages into shared buffers, as `pg_prewarm` reads them. Returns the bytes read. Needs `SELECT`
/// on the table (or on the index's columns), as reading the index does.
pub(crate) fn prewarm(index: pgrx::PgRelation, mode: &str) -> i64 {
    let all = match mode {
        "cache" => false,
        "all" => true,
        _ => crate::diag::Diag::new("invalid-input", pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.prewarm's mode is 'cache' or 'all', not '{mode}'"))
            .hint("Check the value the message names.")
            .raise(),
    };
    let rel = crate::am::open_bitbm25_index(index.oid());
    // SAFETY: an open index's pg_index row.
    let nkeys = unsafe { (*(*rel.as_ptr()).rd_index).indnkeyatts };
    crate::functions::require_select(&rel, &(1..=nkeys).collect::<Vec<i16>>());
    let meta = crate::page::meta::read_meta(&rel);
    let _ = crate::descriptor::read_descriptor(&rel, &meta); // refuses another analysis version
    let m = crate::page::manifest::read_manifest(&rel, &meta);
    let mut bytes = 0u64;
    for e in &m.segments {
        drop(crate::cache::ensure(&rel, meta.incarnation, e));
        let path = crate::cache::segment_path(&rel, meta.incarnation, e);
        match crate::cache::read_through(&path) {
            Ok(n) => bytes += n,
            // removed since `ensure` (a VACUUM merge retired the segment, its sweep the file):
            // nothing a query will map
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => crate::diag::raise_io(&format!("read bitbm25 cache file {}", path.display()), err),
        }
    }
    if all {
        // SAFETY: the open index; each buffer released at once.
        unsafe {
            let blocks = pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
            for b in 0..blocks {
                pgrx::check_for_interrupts();
                let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, b, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
                pg_sys::ReleaseBuffer(buf);
                bytes += pg_sys::BLCKSZ as u64;
            }
        }
    }
    bytes as i64
}
