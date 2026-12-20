//! Read-only observers for W0's measurement builds (feature `measure`; write-path plan Task 5,
//! W0m): the SQL functions `bitbm25.measure_*` the paired measurements call on both sides, and a
//! counting global allocator. Release builds have none of it. Nothing here changes an index:
//! `measure_hold_structure_lock` only holds a lock (and only a superuser may call it),
//! `measure_pending_peaks` runs the caller's query.

#[cfg(not(test))]
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use pgrx::prelude::*;
use pgrx::PgRelation;

/// Microseconds spent building pending rows into segments (`view::build_pending`, a parallel
/// claimant's `pending_from_entries`).
static BUILD_US: AtomicU64 = AtomicU64::new(0);
/// An inserter's waits for the structure lock (past four times the threshold, or to publish a
/// descriptor), and their microseconds; its flushes and theirs (lock held through the directory
/// sync). Cumulative in the process.
static WAITS: AtomicU64 = AtomicU64::new(0);
static WAIT_US: AtomicU64 = AtomicU64::new(0);
static FLUSHES: AtomicU64 = AtomicU64::new(0);
static FLUSH_US: AtomicU64 = AtomicU64::new(0);

pub(crate) fn built(d: Duration) {
    BUILD_US.fetch_add(d.as_micros() as u64, Relaxed);
}

pub(crate) fn waited(d: Duration) {
    WAITS.fetch_add(1, Relaxed);
    WAIT_US.fetch_add(d.as_micros() as u64, Relaxed);
}

pub(crate) fn flushed(d: Duration) {
    FLUSHES.fetch_add(1, Relaxed);
    FLUSH_US.fetch_add(d.as_micros() as u64, Relaxed);
}

/// The process's Rust heap: the system's allocator, counting the bytes live and the most live
/// since the scope was opened (`measure_heap_scope`). Postgres's palloc isn't counted.
#[cfg(not(test))]
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

#[cfg(not(test))]
fn grew(n: usize) {
    let live = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: forwards every call to System, counting sizes.
#[cfg(not(test))]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, size) };
        if !q.is_null() {
            if size >= l.size() {
                grew(size - l.size());
            } else {
                LIVE.fetch_sub(l.size() - size, Relaxed);
            }
        }
        q
    }
}

#[cfg(not(test))]
#[global_allocator]
static COUNTING: Counting = Counting;

/// The heap now: (live, the open scope's peak).
fn heap() -> (i64, i64) {
    let live = LIVE.load(Relaxed);
    (live as i64, PEAK.load(Relaxed).max(live) as i64)
}

/// Parallel workers an EXPLAIN (ANALYZE, FORMAT JSON) plan says were launched.
fn launched(plan: &serde_json::Value) -> i64 {
    match plan {
        serde_json::Value::Object(o) => o.iter().map(|(k, v)| if k == "Workers Launched" { v.as_i64().unwrap_or(0) } else { launched(v) }).sum(),
        serde_json::Value::Array(a) => a.iter().map(launched).sum(),
        _ => 0,
    }
}

#[pg_schema]
mod bitbm25 {
    use super::*;

    /// Full counts this backend's count scans made since the last call (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_count_passes() -> i64 {
        crate::scan::count::PASSES.swap(0, Relaxed) as i64
    }

    /// Counts and aggregates this backend corrected for rows excluded while they ran, without a
    /// new pass, since the last call (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_count_corrections() -> i64 {
        crate::scan::count::CORRECTIONS.swap(0, Relaxed) as i64
    }

    /// This backend's whole pending builds since it started and the microseconds building; W0
    /// has none of the other columns' producers (NULL; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    #[allow(clippy::type_complexity)]
    fn measure_pending_counters() -> TableIterator<
        'static,
        (
            name!(builds, i64),
            name!(part_builds, Option<i64>),
            name!(rows_added, Option<i64>),
            name!(compactions, Option<i64>),
            name!(rows_rewritten, Option<i64>),
            name!(expired, Option<i64>),
            name!(build_us, i64),
            name!(preflight_checked, Option<i64>),
        ),
    > {
        TableIterator::once((crate::view::PENDING_BUILDS.load(Relaxed) as i64, None, None, None, None, None, BUILD_US.load(Relaxed) as i64, None))
    }

    /// This process's Rust heap: `open` starts a scope (its peak set to what is live) and returns
    /// both; otherwise what is live and the scope's peak, the scope staying open across
    /// statements until opened again (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_heap_scope(open: bool) -> TableIterator<'static, (name!(live, i64), name!(peak, i64))> {
        if open {
            let live = LIVE.load(Relaxed);
            PEAK.store(live, Relaxed);
            return TableIterator::once((live as i64, live as i64));
        }
        TableIterator::once(heap())
    }

    /// Runs `query` (under EXPLAIN ANALYZE, which runs it once) inside the open heap scope: per
    /// participant, its pid, the scope's peak and what is live after it, and the serialized
    /// length of the pending segments it holds for `index`. W0 accounts the leader alone (its
    /// pending segment is built once, as a single segment): a run that launched workers is
    /// incomplete (measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    #[allow(clippy::type_complexity)]
    fn measure_pending_peaks(
        index: PgRelation,
        query: &str,
    ) -> TableIterator<'static, (name!(participant, i32), name!(pid, i32), name!(peak, i64), name!(live, i64), name!(len, Option<i64>), name!(complete, bool))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        // SPI refuses EXPLAIN when read-only (a utility statement counts as a write), so it runs
        // with read_only = false, but through SPI_execute itself: pgrx's update() first assigns the
        // transaction an id (it marks the transaction mutable), which a sampled read must not get.
        // The call must leave this backend's transaction id as it found it.
        // SAFETY: reads this backend's transaction state.
        let xid_before = unsafe { pg_sys::GetTopTransactionIdIfAny() };
        let explain = std::ffi::CString::new(format!("EXPLAIN (ANALYZE, FORMAT JSON) {query}")).unwrap_or_else(|e| panic!("{e}"));
        let (heap, plan) = Spi::connect(|_| {
            // SAFETY: inside Spi::connect's SPI_connect; the statement text is a valid C string.
            let rc = unsafe { pg_sys::SPI_execute(explain.as_ptr(), false, 0) };
            if rc != pg_sys::SPI_OK_UTILITY as i32 {
                error!("measure_pending_peaks: EXPLAIN returned SPI code {rc}");
            }
            let heap = heap(); // before the plan is read into this heap
            // SAFETY: SPI_execute just set SPI_tuptable and SPI_processed; SPI_getvalue palloc's
            // the text of row 0, column 1 in SPI's context, which SPI_finish frees.
            let text = unsafe {
                let t = pg_sys::SPI_tuptable;
                if t.is_null() || pg_sys::SPI_processed == 0 {
                    None
                } else {
                    let v = pg_sys::SPI_getvalue(*(*t).vals, (*t).tupdesc, 1);
                    (!v.is_null()).then(|| std::ffi::CStr::from_ptr(v).to_string_lossy().into_owned())
                }
            };
            let plan = text.map(|s| serde_json::from_str::<serde_json::Value>(&s).unwrap_or_else(|e| panic!("{e}")));
            (heap, plan)
        });
        // SAFETY: as above.
        if unsafe { pg_sys::GetTopTransactionIdIfAny() } != xid_before {
            error!("measure_pending_peaks: running the query assigned a transaction id; it must only read");
        }
        let workers = plan.as_ref().map_or(0, launched);
        let len = crate::view::measured::pending_len(&rel);
        drop(plan);
        // the scope stays the query's: what reading the plan and the lengths took isn't kept
        PEAK.store((heap.1 as usize).max(LIVE.load(Relaxed)), Relaxed);
        // SAFETY: this backend's pid.
        let pid = unsafe { pg_sys::MyProcPid };
        TableIterator::once((0, pid, heap.1, heap.0, len, workers == 0))
    }

    /// The pending rows of the capture (`generation`; `head` and `tail` as `ordinal << 16 |
    /// offset`, -1 for the metapage's own) built as one segment, as a backend with no cache of
    /// the index builds them: the most heap the build held at once, and what holding its segment
    /// takes, both above what was live at the call. Incomplete (zeros) if the index is no longer
    /// at that capture. Run it in a fresh backend (measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    fn measure_single_reference(index: PgRelation, generation: i64, head: i64, tail: i64) -> TableIterator<'static, (name!(peak, i64), name!(retained, i64), name!(complete, bool))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let base = LIVE.load(Relaxed);
        let outer = PEAK.swap(base, Relaxed);
        let seg = crate::view::measured::single(&rel, generation, head, tail);
        let (live, peak) = (LIVE.load(Relaxed), PEAK.load(Relaxed).max(LIVE.load(Relaxed)));
        let complete = seg.is_some();
        drop(seg);
        PEAK.fetch_max(outer, Relaxed); // an open scope keeps its own peak
        let over = |n: usize| n.saturating_sub(base) as i64;
        TableIterator::once(if complete { (over(peak), over(live), true) } else { (0, 0, false) })
    }

    /// This backend's segment and exclusion slots for the index, the bytes of the segment files
    /// it mapped, and how many of those files are no longer at their path (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_mappings(index: PgRelation) -> TableIterator<'static, (name!(slots, i64), name!(mapped_bytes, i64), name!(unlinked, i64))> {
        TableIterator::once(crate::view::measured::mappings(&crate::am::open_bitbm25_index(index.oid())))
    }

    /// The pending list's rows in list order (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_pending_ids(index: PgRelation) -> TableIterator<'static, (name!(ordinal, i64), name!(tid, pg_sys::ItemPointerData))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let meta = crate::page::meta::read_meta(&rel);
        let tids = crate::pending::tids(&rel, &meta.pending);
        TableIterator::new(tids.into_iter().enumerate().map(|(i, id)| (i as i64, crate::ids::unpack(id))))
    }

    /// Where every block of the index is (`test_page_accounting`'s columns; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_page_accounting(index: PgRelation) -> TableIterator<'static, (name!(reachable, i64), name!(free, i64), name!(retired, i64), name!(in_flight, i64), name!(unaccounted, i64))> {
        TableIterator::once(crate::page::accounting(&crate::am::open_bitbm25_index(index.oid())))
    }

    /// The metapage's generation and the manifest's segments, opening no segment, and the capture
    /// a matched reference is identified by (R25): the metapage's incarnation (its 64 bits as an
    /// int8) and the pending list's head and tail as `view::measured::position_key` gives them;
    /// head's columns, names and encoding (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_manifest_state(index: PgRelation) -> TableIterator<'static, (name!(generation, i64), name!(segments, i64), name!(incarnation, i64), name!(head, i64), name!(tail, i64))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let key = crate::view::measured::position_key;
        TableIterator::once((meta.generation as i64, m.segments.len() as i64, meta.incarnation as i64, key(meta.pending.head), key(meta.pending.tail)))
    }

    /// This process's inserter waits for the structure lock and their microseconds, and its
    /// inserter flushes and theirs (cumulative; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_waits() -> TableIterator<'static, (name!(waits, i64), name!(wait_us, i64), name!(flushes, i64), name!(flush_us, i64))> {
        let n = |a: &AtomicU64| a.load(Relaxed) as i64;
        TableIterator::once((n(&WAITS), n(&WAIT_US), n(&FLUSHES), n(&FLUSH_US)))
    }

    /// The most bytes this process's scratch files held at once since the last call: a merge's
    /// temporary files, counted as they are written (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_scratch_peak() -> i64 {
        ::bitbm25::take_scratch_peak() as i64
    }

    /// The server's scratch bytes (review M4; piece-wp's contract): every backend's and worker's
    /// merge scratch files, summed in a named DSM segment. `live` is what is held now and `peak`
    /// the most since the last reset. With `reset`, a new interval begins (peak := live) and this
    /// is its first reading: it is defined against a quiescent state or a synchronized interval,
    /// and clears the bytes the meter missed only when no counted scratch is held. Raises
    /// `scratch-meter-incomplete` while any process wrote scratch it did not count.
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_scratch_server(reset: bool) -> TableIterator<'static, (name!(live, i64), name!(peak, i64))> {
        TableIterator::once(crate::scratch_server::reading(reset))
    }

    /// Takes the index's structure lock, waits for the advisory lock `signal_key` (which the
    /// caller's driver holds), releases the structure lock, then takes and releases it
    /// `reacquire` times, holding it 1 ms each. Returns when it released it first, in seconds
    /// since the Unix epoch. Changes no data; only a superuser may call it, since it can keep
    /// every writer of the index waiting (measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    fn measure_hold_structure_lock(index: PgRelation, signal_key: i64, reacquire: i32) -> f64 {
        // SAFETY: reads the session's role.
        if !unsafe { pg_sys::superuser() } {
            crate::diag::Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, "bitbm25.measure_hold_structure_lock holds an index's structure lock: only a superuser may call it")
                .hint("Call it as a superuser (measurement builds only).")
                .raise();
        }
        let rel = crate::am::open_bitbm25_index(index.oid());
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        Spi::run(&format!("SELECT pg_advisory_lock({signal_key})")).unwrap_or_else(|e| panic!("{e}"));
        drop(guard);
        // SAFETY: the current time, microseconds since 2000-01-01.
        let released = unsafe { pg_sys::GetCurrentTimestamp() } as f64 / 1e6 + 946_684_800.0;
        Spi::run(&format!("SELECT pg_advisory_unlock({signal_key})")).unwrap_or_else(|e| panic!("{e}"));
        for _ in 0..reacquire.max(0) {
            let held = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            // SAFETY: a plain sleep, interruptible as any.
            unsafe { pg_sys::pg_usleep(1000) };
            drop(held);
            pgrx::check_for_interrupts();
        }
        released
    }
}
