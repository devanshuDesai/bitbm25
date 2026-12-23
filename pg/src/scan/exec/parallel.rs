//! Parallel row scans (spec §3, R13): the leader's view, statistics and values in the query's DSA
//! area; parts claimed from a shared counter; an ordered participant's parts' cursors merged; a
//! threshold shared through the DSM.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::Arc;

use bitbm25::{CollectionStats, Cursor, Part, RowAt, Search, SharedThreshold, SortKey, SortTuple, Truth};
use pgrx::prelude::*;
use pgrx::PgRelation;

use super::{engine_pred, first_refill, raise_engine, EngineAt, HostCounters, Inner, Mode, ScanState};
use crate::descriptor::Descriptor;
use crate::page::manifest::{entries_from_bytes, entries_to_bytes};
use crate::page::meta::{PendingPos, PendingRef};
use crate::view::{PendingPart, PendingSource, View};

/// Tests: the leader writes no shared state, as with no DSA area (no DSM segment, so no workers).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static TEST_NO_DSA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn raise<T>(e: std::io::Error) -> T {
    raise_engine(e, EngineAt::Other)
}

/// Bytes in the query's DSA area.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Blob {
    at: pg_sys::dsa_pointer,
    len: u64,
}

const THRESHOLD_BYTES: usize = 1024;

/// The scan's fixed chunk of the DSM (`shm_toc`), shared by every participant (R13): counters,
/// the part counter, the threshold, and where the leader put its view, statistics and values.
#[repr(C)]
pub(super) struct Shared {
    /// The leader's build of the library, first in every build (`upgrade::check_leader`).
    build: [u8; 16],
    /// 1: the leader wrote what follows (0: it had no DSA area, so no worker either; a worker
    /// that finds 0 returns no row, the leader scanning every part).
    ready: AtomicU32,
    /// The next part to claim.
    parts_next: AtomicU32,
    /// Workers that added their counters this execution.
    launched_done: AtomicU32,
    /// The threshold: a spinlock, the tuple's length (0: none) and bytes (`SortTuple::to_bytes`).
    lock: AtomicU32,
    threshold_len: u32,
    threshold: [u8; THRESHOLD_BYTES],
    /// The parts (C2): the entries' segments, then by `pending_kind` 0: none; 1: the leader's
    /// pending parts, framed in `pending` (`frame_parts`), one claim each; 2: one claim, for the
    /// one logical segment every participant that needs it builds from the leader's range
    /// (`pending_ref`), under its capture.
    nparts: u32,
    pending_kind: u32,
    /// The leader's capture: its metapage's incarnation, generation and `blocks` (no
    /// participant's walk reads at or past them), and whether its reading began in recovery (R16:
    /// a participant checks its reads as the leader's capture says, and as its own start does).
    pending_capture: crate::pending::Capture,
    /// The leader's `Descriptor::encode`: a concurrent insert may publish a newer descriptor,
    /// which no participant reads.
    desc: Blob,
    entries: Blob,
    pending: Blob,
    /// The leader's `CollectionStats::to_bytes` over every part.
    stats: Blob,
    /// The evaluated `custom_exprs` the statistics were computed for (`encode_values`).
    values: Blob,
    /// The columns some part saw a value not of their kind in (u16 each), for a typed jsonb filter.
    impure: Blob,
    pending_ref: [u8; 40],
    /// The workers' `HostCounters` over the executions (`to_counters`): sums, the peak by max.
    counters: [AtomicU64; COUNTERS],
    /// Tests (`test_hold_worker_report`): 1 while workers wait for `release` before reporting
    /// their counters, on `report_cv`.
    hold: AtomicU32,
    release: AtomicU32,
    report_cv: pg_sys::ConditionVariable,
    /// Tests: a worker's last pending build's TIDs (`test_last_pending_tids`), 6 bytes each.
    #[cfg(any(feature = "pg_test", feature = "injection_points"))]
    tids: Blob,
    #[cfg(any(feature = "pg_test", feature = "injection_points"))]
    tids_ready: AtomicU32,
    /// Measurement builds: each worker's heap, by worker number (`measure_pending_peaks`).
    #[cfg(feature = "measure")]
    heaps: [crate::measure::WorkerHeap; HEAP_SLOTS],
    #[cfg(feature = "measure")]
    heaps_ready: [AtomicU32; HEAP_SLOTS],
}

const _: () = assert!(std::mem::offset_of!(Shared, build) == 0);

#[cfg(feature = "measure")]
const HEAP_SLOTS: usize = 64;

const COUNTERS: usize = 18;
/// `pending_peak`'s place among the counters: combined by max.
const PEAK_AT: usize = 16;

/// Tests: the next parallel scan's workers hold their counters until the leader's shutdown
/// releases them (`test_hold_worker_report`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static TEST_HOLD_REPORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tests: the shipping kind the last parallel scan's leader chose (C2).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static LAST_KIND: AtomicU32 = AtomicU32::new(u32::MAX);

/// The shared threshold (spec §3): a tuple of at most 1 kB under a spinlock, held only while it is
/// copied. The DSM chunk outlives every cursor holding it: the scan's state, which owns the
/// cursors, is freed before the leader's DSM is destroyed (ExecEndGather ends its child first)
/// and before a worker detaches.
pub(super) struct DsmThreshold(*mut Shared);

// SAFETY: the chunk is shared memory, read and written only under its lock.
unsafe impl Send for DsmThreshold {}
// SAFETY: as above.
unsafe impl Sync for DsmThreshold {}

impl DsmThreshold {
    fn locked<T>(&self, f: impl FnOnce(&mut [u8; THRESHOLD_BYTES], &mut u32) -> T) -> T {
        // SAFETY: the scan's chunk (see the type); `f` copies or compares bytes and calls nothing
        // that can raise, so the lock is always released.
        unsafe {
            let sh = self.0;
            let lock = &(*sh).lock;
            while lock.compare_exchange_weak(0, 1, Acquire, Relaxed).is_err() {
                std::hint::spin_loop();
            }
            let r = f(&mut (*sh).threshold, &mut (*sh).threshold_len);
            lock.store(0, Release);
            r
        }
    }

    /// The threshold becomes `t` if `t` sorts before it in `keys`' order. A tuple too long for
    /// the buffer (a long keyword key) leaves it as it is, which is only slower.
    fn raise(&self, t: &SortTuple, keys: &[SortKey]) {
        let b = t.to_bytes();
        if b.len() > THRESHOLD_BYTES {
            return;
        }
        self.locked(|buf, len| {
            let better = *len == 0 || SortTuple::from_bytes(&buf[..*len as usize]).map_or(true, |s| t.cmp_in(keys, &s).is_lt());
            if better {
                buf[..b.len()].copy_from_slice(&b);
                *len = b.len() as u32;
            }
        });
    }

    fn clear(&self) {
        self.locked(|_, len| *len = 0);
    }
}

impl SharedThreshold for DsmThreshold {
    fn get(&self) -> Option<SortTuple> {
        let b = self.locked(|buf, len| buf[..*len as usize].to_vec());
        (!b.is_empty()).then(|| SortTuple::from_bytes(&b).expect("bitbm25: a threshold the scan wrote"))
    }
}

/// The values the scan's statistics depend on (the query texts and filter values among its
/// evaluated `custom_exprs`), as bytes: equal bytes, equal values (a varlena compared detoasted).
unsafe fn encode_values(values: &[Option<(pg_sys::Datum, pg_sys::Oid)>]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        let Some((d, t)) = *v else {
            out.push(0);
            continue;
        };
        out.push(1);
        out.extend_from_slice(&t.to_u32().to_le_bytes());
        // SAFETY: an evaluated datum of type `t`, in the scan's memory.
        unsafe {
            let (mut len, mut byval) = (0i16, false);
            pg_sys::get_typlenbyval(t, &mut len, &mut byval);
            let bytes: &[u8] = if byval {
                &*std::ptr::slice_from_raw_parts(std::ptr::from_ref(&d).cast::<u8>(), std::mem::size_of::<pg_sys::Datum>())
            } else if len == -1 {
                let p = pg_sys::pg_detoast_datum_packed(d.cast_mut_ptr());
                std::slice::from_raw_parts(p.cast::<u8>(), pg_sys::varsize_any(p.cast()))
            } else {
                std::slice::from_raw_parts(d.cast_mut_ptr::<u8>(), pg_sys::datumGetSize(d, false, len as i32))
            };
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
    }
    out
}

fn ref_to_bytes(r: &PendingRef) -> [u8; 40] {
    let mut b = [0u8; 40];
    let mut w = 0;
    let mut put = |x: &[u8]| {
        b[w..w + x.len()].copy_from_slice(x);
        w += x.len();
    };
    for p in [r.head, r.tail] {
        put(&p.block.to_le_bytes());
        put(&p.ordinal.to_le_bytes());
        put(&p.offset.to_le_bytes());
    }
    put(&r.rows.to_le_bytes());
    put(&r.bytes.to_le_bytes());
    b
}

fn ref_from_bytes(b: &[u8; 40]) -> PendingRef {
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let pos = |i: usize| PendingPos { block: u32_at(i), ordinal: u32_at(i + 4), offset: u16_at(i + 8) };
    PendingRef { head: pos(0), tail: pos(10), rows: u64_at(20), bytes: u64_at(28) }
}

fn to_counters(c: &HostCounters) -> [u64; COUNTERS] {
    let e = &c.engine;
    [
        c.heap_fetches,
        c.heap_pages,
        c.cache_mapped,
        c.cache_built,
        c.pending_rows,
        e.segments,
        e.segments_pruned,
        e.blocks_scored,
        e.blocks_skipped_by_bound,
        e.blocks_skipped_by_filter,
        e.rows_scored,
        e.searches,
        c.pending_prepared,
        c.pending_built,
        c.pending_claims,
        c.pending_bytes,
        c.pending_peak,
        c.pending_rewritten,
    ]
}

fn from_counters(a: [u64; COUNTERS]) -> HostCounters {
    let mut e = bitbm25::ScanCounters::default();
    (e.segments, e.segments_pruned, e.blocks_scored, e.blocks_skipped_by_bound) = (a[5], a[6], a[7], a[8]);
    (e.blocks_skipped_by_filter, e.rows_scored, e.searches) = (a[9], a[10], a[11]);
    HostCounters {
        heap_fetches: a[0],
        heap_pages: a[1],
        cache_mapped: a[2],
        cache_built: a[3],
        pending_rows: a[4],
        engine: e,
        pending_prepared: a[12],
        pending_built: a[13],
        pending_claims: a[14],
        pending_bytes: a[15],
        pending_peak: a[PEAK_AT],
        pending_rewritten: a[17],
    }
}

/// `a` with `b` added: every count summed, the peaks' max.
pub(crate) fn add_counters(a: HostCounters, b: &HostCounters) -> HostCounters {
    let (x, y) = (to_counters(&a), to_counters(b));
    from_counters(std::array::from_fn(|i| if i == PEAK_AT { x[i].max(y[i]) } else { x[i] + y[i] }))
}

/// Kind 1's frame of `parts` (C2): a u32 count, then per part its range's positions (10 bytes
/// each: block, ordinal, offset), its rows and its serialized length (u64 each), then its bytes.
/// Its length, from the parts' cached lengths, before anything is written.
fn frame_len(parts: &[PendingPart]) -> u64 {
    4 + parts.iter().map(|p| 36 + p.len).sum::<u64>()
}

fn put_pos(out: &mut Vec<u8>, p: PendingPos) {
    out.extend_from_slice(&p.block.to_le_bytes());
    out.extend_from_slice(&p.ordinal.to_le_bytes());
    out.extend_from_slice(&p.offset.to_le_bytes());
}

/// Writes `parts`' frame into `out`, which holds exactly `frame_len(parts)` bytes; an internal
/// error if a part's bytes aren't its cached length.
fn frame_parts(parts: &[PendingPart], out: &mut [u8]) {
    let mut w = &mut out[..];
    let mut head = Vec::with_capacity(36);
    let put = |w: &mut &mut [u8], b: &[u8]| std::io::Write::write_all(w, b).unwrap_or_else(|_| frame_error("the frame overruns its cached length"));
    put(&mut w, &(parts.len() as u32).to_le_bytes());
    for p in parts {
        head.clear();
        put_pos(&mut head, p.from);
        put_pos(&mut head, p.to);
        head.extend_from_slice(&p.rows.to_le_bytes());
        head.extend_from_slice(&p.len.to_le_bytes());
        put(&mut w, &head);
        let before = w.len();
        let n = p.segment.write_to(&mut w).unwrap_or_else(|_| frame_error("a part's bytes overrun its cached length"));
        if n != p.len || before - w.len() != p.len as usize {
            frame_error("a part's bytes differ from its cached length");
        }
    }
    if !w.is_empty() {
        frame_error("the frame is shorter than its cached length");
    }
}

fn frame_error(what: &str) -> ! {
    crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25: a parallel scan's pending frame: {what}")).raise()
}

/// The parts in a frame the leader wrote, checked to run contiguously from its head to its tail
/// (C2): an internal error otherwise.
fn parts_of_frame(b: &[u8], head: PendingPos, tail: PendingPos) -> Vec<PendingPart> {
    let mut r = b;
    let mut take = |n: usize| -> &[u8] {
        let Some((x, rest)) = r.split_at_checked(n) else { frame_error("it is cut short") };
        r = rest;
        x
    };
    let u16_of = |b: &[u8]| u16::from_le_bytes(b.try_into().unwrap());
    let u32_of = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    let u64_of = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap());
    let count = u32_of(take(4));
    let mut parts = Vec::with_capacity(count.min(1 << 16) as usize);
    let mut at = head;
    for _ in 0..count {
        let h = take(36);
        let pos = |i: usize| PendingPos { block: u32_of(&h[i..i + 4]), ordinal: u32_of(&h[i + 4..i + 8]), offset: u16_of(&h[i + 8..i + 10]) };
        let (from, to, rows, len) = (pos(0), pos(10), u64_of(&h[20..28]), u64_of(&h[28..36]));
        if from != at {
            frame_error(&format!("a part starts at {from:?}, not where the last ended ({at:?})"));
        }
        let bytes = take(usize::try_from(len).unwrap_or_else(|_| frame_error("a part's length")));
        parts.push(PendingPart { from, to, rows, len, segment: crate::view::segment_from_bytes(bytes) });
        at = to;
    }
    if at != tail || !r.is_empty() {
        frame_error(&format!("its parts end at {at:?}, the leader's tail is {tail:?}"));
    }
    parts
}

/// This execution's part searches: what every part's is built from.
struct PartExec {
    schema: Arc<bitbm25::Schema>,
    pred: bitbm25::Pred,
    texts: super::LeafTexts,
    /// Each row's location is kept (`with_rows`): a rescored row is read from the index.
    rows: bool,
}

/// A participant's parallel state (the leader's, or a worker's).
pub(super) struct Parallel {
    /// The DSM chunk; null in a worker whose leader wrote none (it returns no row).
    shared: *mut Shared,
    area: *mut pg_sys::dsa_area,
    /// The leader's parallel context (its launched workers, read at shutdown); null in a worker.
    pcxt: *mut pg_sys::ParallelContext,
    /// The leader's descriptor, and its view as the participants read it, opened once (a
    /// matcher's only when it rescores): its segments by their entries, and under kind 1 the
    /// leader's pending parts (a worker's from the frame).
    desc: Option<Arc<Descriptor>>,
    view: Option<View>,
    /// Kind 2's logical segment, built here at most once: when claimed or rescored.
    pending: Option<PendingPart>,
    impure: BTreeSet<u16>,
    stats: CollectionStats,
    exec: Option<PartExec>,
    /// The leader's own view, the statistics' parts (ReInitializeDSM computes them again over
    /// it), and the values they were computed for.
    full: Option<View>,
    values: Vec<u8>,
    /// The leader's: the workers' counters at shutdown, `None` if some launched worker hadn't
    /// added its own (`Worker Engine Counters: not collected`).
    pub(super) workers: Option<Option<HostCounters>>,
}

impl Parallel {
    fn new(shared: *mut Shared, area: *mut pg_sys::dsa_area, pcxt: *mut pg_sys::ParallelContext) -> Parallel {
        Parallel { shared, area, pcxt, desc: None, view: None, pending: None, impure: BTreeSet::new(), stats: CollectionStats::default(), exec: None, full: None, values: Vec::new(), workers: None }
    }

    unsafe fn put(&self, b: &[u8]) -> Blob {
        if b.is_empty() {
            return Blob::default();
        }
        // SAFETY: the query's DSA area (dsa_allocate raises on failure, and on a size past
        // MaxAllocSize, which `parallel_pending_bytes` keeps the pending part under).
        unsafe {
            let at = pg_sys::dsa_allocate_extended(self.area, b.len(), 0);
            std::ptr::copy_nonoverlapping(b.as_ptr(), pg_sys::dsa_get_address(self.area, at).cast::<u8>(), b.len());
            Blob { at, len: b.len() as u64 }
        }
    }

    unsafe fn get(&self, b: Blob) -> &[u8] {
        if b.len == 0 {
            return &[];
        }
        // SAFETY: bytes `put` wrote in the query's DSA area, attached while the scan runs.
        unsafe { std::slice::from_raw_parts(pg_sys::dsa_get_address(self.area, b.at).cast::<u8>(), b.len as usize) }
    }

    unsafe fn free(&self, b: Blob) {
        if b.len > 0 {
            // SAFETY: a chunk `put` allocated, read by no participant now (none runs).
            unsafe { pg_sys::dsa_free(self.area, b.at) };
        }
    }

    fn claim(&self) -> Option<u32> {
        // SAFETY: the chunk, attached while the scan runs.
        unsafe {
            let i = (*self.shared).parts_next.fetch_add(1, Relaxed);
            (i < (*self.shared).nparts).then_some(i)
        }
    }

    fn kind(&self) -> u32 {
        // SAFETY: the chunk, attached while the scan runs.
        unsafe { (*self.shared).pending_kind }
    }

    /// Part `i` (C2): an entry's segment; under kind 1 the leader's pending part i − entries;
    /// under kind 2 (i = entries only) the logical segment, built here the first time (counted
    /// on `counting`). Its rows too when it is a pending part.
    fn part(&mut self, rel: &PgRelation, i: u32, counting: Option<&super::Counting>) -> (Part, Option<u64>) {
        let view = self.view.as_ref().expect("a participant's view");
        let entries = view.parts.len();
        let i = i as usize;
        if let Some(p) = view.parts.get(i) {
            return (p.clone(), None);
        }
        let pending = match self.kind() {
            1 => view.pending.get(i - entries),
            2 if i == entries => {
                if self.pending.is_none() {
                    // SAFETY: the chunk, attached while the scan runs.
                    let r = ref_from_bytes(unsafe { &(*self.shared).pending_ref });
                    let built = crate::view::pending_from_entries(rel, &r, &view.desc, view.capture);
                    if let Some(c) = counting {
                        c.pending_held(built.len, 1);
                    }
                    self.pending = Some(built);
                }
                self.pending.as_ref()
            }
            _ => None,
        };
        let Some(p) = pending else {
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25: a parallel scan claimed part {i} of kind {}, past its parts", self.kind())).raise()
        };
        (Part::new(p.segment.clone(), None), Some(p.rows))
    }

    fn all_parts(&mut self, rel: &PgRelation, counting: Option<&super::Counting>) -> Vec<Part> {
        // SAFETY: the chunk, attached while the scan runs.
        let n = unsafe { (*self.shared).nparts };
        (0..n).map(|i| self.part(rel, i, counting).0).collect()
    }
}

/// The scan's state, or None (EXPLAIN without ANALYZE opens nothing).
unsafe fn inner_of<'a>(node: *mut pg_sys::CustomScanState) -> Option<&'a mut Inner> {
    // SAFETY: our node.
    unsafe { (*node.cast::<ScanState>()).inner.as_mut() }
}

/// Where a matcher's parallel heap scan follows the chunk.
const PSCAN_AT: usize = std::mem::size_of::<Shared>().next_multiple_of(8);

fn pscan_of(sh: *mut Shared) -> pg_sys::ParallelTableScanDesc {
    // SAFETY: within the chunk `estimate_dsm` sized for a matcher.
    unsafe { sh.cast::<u8>().add(PSCAN_AT).cast() }
}

fn matcher(inner: &Inner) -> bool {
    inner.private.mode == crate::scan::plan::Mode::Matcher
}

/// The chunk, and after it a matcher's `ParallelTableScanDesc`.
#[pg_guard]
pub(super) unsafe extern "C-unwind" fn estimate_dsm(node: *mut pg_sys::CustomScanState, _pcxt: *mut pg_sys::ParallelContext) -> pg_sys::Size {
    // SAFETY: our node and its executor state.
    unsafe {
        match inner_of(node) {
            Some(inner) if matcher(inner) => PSCAN_AT + pg_sys::table_parallelscan_estimate(inner.heap, (*inner.estate).es_snapshot),
            _ => std::mem::size_of::<Shared>(),
        }
    }
}

/// The leader's view, values and statistics into the DSA area (R13), then `ready`. With no area
/// (no DSM segment, so no worker) it writes nothing and the scan runs serially.
#[pg_guard]
pub(super) unsafe extern "C-unwind" fn init_dsm(node: *mut pg_sys::CustomScanState, pcxt: *mut pg_sys::ParallelContext, coordinate: *mut std::ffi::c_void) {
    // SAFETY: our node and the chunk shm_toc allocated for it, `estimate_dsm`'s size.
    unsafe {
        let sh = coordinate.cast::<Shared>();
        std::ptr::write_bytes(sh, 0, 1);
        // before any return below, so a worker never takes an unwritten chunk for another build's
        (*sh).build = crate::upgrade::this_build();
        let Some(inner) = inner_of(node) else { return };
        let area = (*(*node).ss.ps.state).es_query_dsa;
        #[cfg(any(test, feature = "pg_test"))]
        if TEST_NO_DSA.load(Relaxed) {
            return;
        }
        if area.is_null() {
            return;
        }
        // counted from here on an instrumented node: the leader's preparation is its view's
        if inner.counting.is_none() && !(*node).ss.ps.instrument.is_null() {
            inner.counting = Some(Box::default());
        }
        let mut par = Parallel::new(sh, area, pcxt);
        pg_sys::ConditionVariableInit(&raw mut (*sh).report_cv);
        #[cfg(any(feature = "pg_test", feature = "injection_points"))]
        if TEST_HOLD_REPORT.load(Relaxed) {
            (*sh).hold.store(1, Relaxed);
        }
        publish(inner, &mut par);
        if matcher(inner) {
            pg_sys::table_parallelscan_initialize(inner.heap, pscan_of(sh), (*inner.estate).es_snapshot);
        }
        inner.parallel = Some(Box::new(par));
        (*sh).ready.store(1, Release);
        crate::inject::injection_point(c"bitbm25-parallel-after-dsm");
    }
}

/// The leader's view by its entries, its pending parts (C2: kind 1, framed, when they're needed
/// and their frame fits `parallel_pending_bytes`; else kind 2, the range; kind 0 when the list is
/// empty or nothing reads the parts), the impure columns, the values and the statistics over
/// every part.
unsafe fn publish(inner: &mut Inner, par: &mut Parallel) {
    // SAFETY: the scan's open index; the chunk and area `par` holds.
    unsafe {
        let rel = PgRelation::from_pg(inner.index);
        let prepared = crate::view::prepared_mark();
        let full = crate::view::open_view(&rel);
        if let Some(c) = &inner.counting {
            c.prepared_since(prepared);
            c.pending_held(full.pending_bytes(), 0);
        }
        let desc = full.desc.clone();
        let (head, tail) = full.pending_at;
        let r = PendingRef { head, tail, rows: full.pending_rows(), bytes: 0 };
        let cap = crate::scale::PARALLEL_PENDING_BYTES.get().max(0) as u64;
        // a matcher reads the parts only to rescore (its rows are the heap's)
        let parts = !matcher(inner) || inner.private.scores.needs_execution();
        let framed = frame_len(&full.pending);
        let kind = match (head == tail || !parts, framed <= cap) {
            (true, _) => 0,
            (false, true) => 1,
            (false, false) => 2,
        };
        #[cfg(any(test, feature = "pg_test"))]
        LAST_KIND.store(kind, Relaxed);
        let sh = par.shared;
        (*sh).desc = par.put(&desc.encode());
        (*sh).entries = par.put(&entries_to_bytes(&full.entries));
        if kind == 1 {
            // DSA allocation (raises past MaxAllocSize, which the cap keeps the frame under)
            let at = pg_sys::dsa_allocate_extended(par.area, framed as usize, 0);
            frame_parts(&full.pending, std::slice::from_raw_parts_mut(pg_sys::dsa_get_address(par.area, at).cast::<u8>(), framed as usize));
            (*sh).pending = Blob { at, len: framed };
        }
        (*sh).pending_ref = ref_to_bytes(&r);
        (*sh).pending_kind = kind;
        let pending_parts = match kind {
            1 => full.pending.len() as u32,
            2 => 1,
            _ => 0,
        };
        (*sh).nparts = full.entries.len() as u32 + pending_parts;
        (*sh).pending_capture = full.capture;
        par.impure = if inner.private.tree.pred.has_json_typed_filter() { full.impure() } else { BTreeSet::new() };
        let impure: Vec<u8> = par.impure.iter().flat_map(|c| c.to_le_bytes()).collect();
        (*sh).impure = par.put(&impure);
        let source = if kind == 1 { PendingSource::Parts(full.pending.clone()) } else { PendingSource::None };
        par.view = Some(crate::view::open_entries(&rel, full.capture, desc.clone(), full.entries.clone(), source));
        par.desc = Some(desc);
        par.full = Some(full);
        inner.values = None;
        par.values = encode_values(inner.values());
        (*sh).values = par.put(&par.values);
        par.stats = leader_stats(inner, par);
        (*sh).stats = par.put(&par.stats.to_bytes());
    }
}

/// `Search::stats` over every part of the leader's view, for the predicate its values make.
unsafe fn leader_stats(inner: &mut Inner, par: &Parallel) -> CollectionStats {
    // SAFETY: the scan's open relations and executor state.
    unsafe {
        let full = par.full.as_ref().expect("the leader's view");
        let desc = full.desc.clone();
        let schema = crate::descriptor::engine_schema_of(&desc);
        let relation = Some(((*inner.heap).rd_id, (*inner.index).rd_id));
        let (pred, _, _, texts) = engine_pred(&inner.private.tree, inner.values.as_ref().expect("evaluated values"), &desc, &schema, &par.impure, &inner.carets, inner.estate, relation, None);
        Search::in_schema(schema, full.all_parts(), pred).and_then(|s| s.stats()).unwrap_or_else(|e| texts.raise(e))
    }
}

/// Before a Gather's rescan (Postgres runs this before the leader's own rescan): the part
/// counter, the threshold and the workers' tally start over; the view stays (R13); the
/// statistics are computed again when an initplan parameter the Gather sends changed a value.
#[pg_guard]
pub(super) unsafe extern "C-unwind" fn reinit_dsm(node: *mut pg_sys::CustomScanState, pcxt: *mut pg_sys::ParallelContext, _coordinate: *mut std::ffi::c_void) {
    // SAFETY: our node; no participant runs (the Gather's workers have finished).
    unsafe {
        let Some(inner) = inner_of(node) else { return };
        let Some(mut par) = inner.parallel.take() else { return };
        par.pcxt = pcxt;
        let sh = par.shared;
        (*sh).parts_next.store(0, Relaxed);
        (*sh).launched_done.store(0, Relaxed);
        (*sh).release.store(0, Relaxed);
        #[cfg(feature = "measure")]
        (*sh).heaps_ready.iter().for_each(|r| r.store(0, Relaxed));
        DsmThreshold(sh).clear();
        if matcher(inner) {
            let heap = inner.heap;
            (*(*heap).rd_tableam).parallelscan_reinitialize.expect("heap AM scans in parallel")(heap, pscan_of(sh));
        }
        inner.values = None;
        let values = encode_values(inner.values());
        if values != par.values {
            par.values = values;
            par.free((*sh).values);
            (*sh).values = par.put(&par.values);
            par.stats = leader_stats(inner, &par);
            par.free((*sh).stats);
            (*sh).stats = par.put(&par.stats.to_bytes());
        }
        inner.parallel = Some(par);
    }
}

#[pg_guard]
pub(super) unsafe extern "C-unwind" fn init_worker(node: *mut pg_sys::CustomScanState, _toc: *mut pg_sys::shm_toc, coordinate: *mut std::ffi::c_void) {
    // SAFETY: our node; the chunk the leader initialized.
    unsafe {
        // an error, not a scan with no rows: the leader may take no part in it
        crate::upgrade::check_leader(coordinate.cast::<Shared>(), "scan");
        let Some(inner) = inner_of(node) else { return };
        let sh = coordinate.cast::<Shared>();
        let sh = if (*sh).ready.load(Acquire) == 1 { sh } else { std::ptr::null_mut() };
        inner.parallel = Some(Box::new(Parallel::new(sh, (*inner.estate).es_query_dsa, std::ptr::null_mut())));
    }
}

/// A worker adds its counters to the sums (its peak by max); the leader takes the sums if every
/// launched worker has (the Gather shuts its child down before it waits for its workers, which
/// may still run under a LIMIT): "Pending Accounting: complete", else incomplete. The leader's
/// snapshot is taken before it releases any worker held by `test_hold_worker_report`, so nothing
/// waits on a release issued after the statement returns.
#[pg_guard]
pub(super) unsafe extern "C-unwind" fn shutdown(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; the chunk, attached until the Gather's own shutdown.
    unsafe {
        let Some(inner) = inner_of(node) else { return };
        let Some(par) = inner.parallel.as_deref_mut() else { return };
        let sh = par.shared;
        if sh.is_null() {
            return;
        }
        if par.pcxt.is_null() {
            #[cfg(any(feature = "pg_test", feature = "injection_points"))]
            report_tids(sh, par.area);
            while (*sh).hold.load(Acquire) == 1 && (*sh).release.load(Acquire) == 0 {
                pg_sys::ConditionVariableSleep(&raw mut (*sh).report_cv, pg_sys::PG_WAIT_EXTENSION);
            }
            pg_sys::ConditionVariableCancelSleep();
            if let Some(c) = &inner.counting {
                for (i, (a, v)) in (*sh).counters.iter().zip(to_counters(&c.read())).enumerate() {
                    if i == PEAK_AT {
                        a.fetch_max(v, Relaxed);
                    } else {
                        a.fetch_add(v, Relaxed);
                    }
                }
            }
            #[cfg(feature = "measure")]
            if let Ok(n) = usize::try_from(pg_sys::ParallelWorkerNumber).map_err(drop).and_then(|n| if n < HEAP_SLOTS { Ok(n) } else { Err(()) }) {
                let len = par.view.as_ref().map_or(0, View::pending_bytes) + par.pending.as_ref().map_or(0, |p| p.len);
                (*sh).heaps[n] = crate::measure::worker_heap(n as i32 + 1, (len > 0).then_some(len as i64));
                (*sh).heaps_ready[n].store(1, Release);
            }
            (*sh).launched_done.fetch_add(1, Release);
        } else {
            let launched = (*par.pcxt).nworkers_launched.max(0) as u32;
            let all = (*sh).launched_done.load(Acquire) == launched;
            par.workers = Some(all.then(|| from_counters(std::array::from_fn(|i| (*sh).counters[i].load(Relaxed)))));
            #[cfg(any(feature = "pg_test", feature = "injection_points"))]
            take_tids(sh, par.area);
            #[cfg(feature = "measure")]
            crate::measure::took_workers((0..HEAP_SLOTS).filter(|&n| (*sh).heaps_ready[n].load(Acquire) == 1).map(|n| (*sh).heaps[n]));
            (*sh).release.store(1, Release);
            pg_sys::ConditionVariableBroadcast(&raw mut (*sh).report_cv);
        }
    }
}

/// Tests: a worker's last pending build's TIDs into the chunk, for its leader
/// (`test_last_pending_tids`).
#[cfg(any(feature = "pg_test", feature = "injection_points"))]
unsafe fn report_tids(sh: *mut Shared, area: *mut pg_sys::dsa_area) {
    let tids = crate::pending::last_tids();
    if tids.is_empty() || (*sh).tids_ready.compare_exchange(0, 2, Acquire, Relaxed).is_err() {
        return;
    }
    let b: Vec<u8> = tids.iter().flat_map(|t| [t.ip_blkid.bi_hi.to_le_bytes(), t.ip_blkid.bi_lo.to_le_bytes(), t.ip_posid.to_le_bytes()].concat()).collect();
    // SAFETY: the query's DSA area, attached in the worker.
    unsafe {
        let at = pg_sys::dsa_allocate_extended(area, b.len(), 0);
        std::ptr::copy_nonoverlapping(b.as_ptr(), pg_sys::dsa_get_address(area, at).cast::<u8>(), b.len());
        (*sh).tids = Blob { at, len: b.len() as u64 };
    }
    (*sh).tids_ready.store(1, Release);
}

/// Tests: the leader takes a worker's reported TIDs as its own last pending build's.
#[cfg(any(feature = "pg_test", feature = "injection_points"))]
unsafe fn take_tids(sh: *mut Shared, area: *mut pg_sys::dsa_area) {
    if (*sh).tids_ready.load(Acquire) != 1 {
        return;
    }
    let b = (*sh).tids;
    // SAFETY: bytes `report_tids` wrote in the query's DSA area.
    let bytes = unsafe { std::slice::from_raw_parts(pg_sys::dsa_get_address(area, b.at).cast::<u8>(), b.len as usize) };
    let tids = bytes
        .chunks_exact(6)
        .map(|c| {
            let mut t = pg_sys::ItemPointerData::default();
            t.ip_blkid.bi_hi = u16::from_le_bytes([c[0], c[1]]);
            t.ip_blkid.bi_lo = u16::from_le_bytes([c[2], c[3]]);
            t.ip_posid = u16::from_le_bytes([c[4], c[5]]);
            t
        })
        .collect();
    crate::pending::set_last_tids(tids);
}

/// Starts a participant's execution: the leader's view (a worker's opened from the DSA once),
/// its own values, predicate and scoring, then its parts: an ordered scan claims every part it
/// can, each cursor's first refill searched before the next claim, and merges them; an unordered
/// one claims a part, emits its matches in id order, then claims the next (`next_part`).
pub(super) unsafe fn start(inner: &mut Inner) {
    // SAFETY: the scan's open relations and executor state.
    unsafe {
        let mut par = inner.parallel.take().expect("a parallel scan");
        if par.shared.is_null() {
            inner.parallel = Some(par);
            inner.mode = Some(Mode::Sorted(Vec::new().into_iter()));
            return;
        }
        let rel = PgRelation::from_pg(inner.index);
        let worker = par.pcxt.is_null();
        let sh = par.shared;
        let matcher = matcher(inner);
        let rescores = inner.private.scores.needs_execution();
        if par.desc.is_none() {
            par.desc = Some(Arc::new(Descriptor::decode(par.get((*sh).desc), &crate::row::key_types(&rel))));
            par.impure = par.get((*sh).impure).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        }
        let desc = par.desc.clone().unwrap();
        if par.view.is_none() && (!matcher || rescores) {
            let entries = Arc::new(entries_from_bytes(par.get((*sh).entries)));
            let source = if (*sh).pending_kind == 1 {
                let r = ref_from_bytes(&(*sh).pending_ref);
                let parts = parts_of_frame(par.get((*sh).pending), r.head, r.tail);
                if let Some(c) = &inner.counting {
                    c.pending_held(parts.iter().map(|p| p.len).sum(), 0);
                }
                PendingSource::Parts(parts)
            } else {
                PendingSource::None
            };
            // the leader's capture, and whether its reading or this participant's began in recovery
            let mut capture = (*sh).pending_capture;
            capture.began_in_recovery |= pg_sys::RecoveryInProgress();
            par.view = Some(crate::view::open_entries(&rel, capture, desc.clone(), entries, source));
        }
        inner.values();
        if worker {
            // the Gather sends the leader's parameters: a value of its own would score with
            // statistics computed for another
            if encode_values(inner.values.as_deref().unwrap()) != par.get((*sh).values) {
                crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "bitbm25: a parallel worker's query values differ from the leader's".to_string()).raise();
            }
            par.stats = CollectionStats::from_bytes(par.get((*sh).stats)).unwrap_or_else(raise);
        }
        let schema = crate::descriptor::engine_schema_of(&desc);
        (inner.desc, inner.schema) = (Some(desc.clone()), Some(schema.clone()));
        let relation = Some(((*inner.heap).rd_id, (*inner.index).rd_id));
        let (pred, unknown, engine_idx, texts) = engine_pred(&inner.private.tree, inner.values.as_ref().unwrap(), &desc, &schema, &par.impure, &inner.carets, inner.estate, relation, None);
        (inner.unknown, inner.engine_idx) = (unknown, engine_idx);
        inner.arrays = (0..inner.private.tree.leaves.len()).map(|i| super::array_state(&inner.private.tree, inner.values.as_ref().unwrap(), i)).collect();
        let mut rows = false;
        if let Some(r) = rescores.then(|| inner.resolve()) {
            if r.max {
                // planning offers max_score no partial path (R14): never silently
                crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "bitbm25: max_score in a parallel scan".to_string()).raise();
            }
            // the policy over every part, as the serial scan's: its statistics, and each row's
            // location among them (`RowAt::among`)
            let whole = Search::in_schema(schema.clone(), par.all_parts(&rel, inner.counting.as_deref()), pred.clone()).unwrap_or_else(|e| texts.raise(e));
            let mut s = inner.scoring_for(r, &whole, &desc, &schema, matcher);
            if let Some(x) = s.explain.as_deref_mut() {
                x.queries = texts.texts.iter().map(|t| t.0.clone()).collect();
            }
            if !matcher && s.rescore.is_some() && (!s.variants.is_empty() || s.explain.is_some() || !s.own_is_policy) {
                rows = true;
                s.located = Some(HashMap::new());
            }
            inner.scoring = Some(Box::new(s));
        }
        if matcher {
            // the heap's blocks shared out by Postgres's parallel heap scan; each batch searched
            // with the leader's statistics
            let one = crate::scan::matcher::BatchSource { index: inner.index, desc, schema, pred, stats: par.stats.clone(), engine_idx: Vec::new() };
            inner.parallel = Some(par);
            inner.mode = Some(Mode::Matcher(Box::new(crate::scan::matcher::Batches::new_parallel(inner.heap, inner.estate, pscan_of(sh), vec![one], None))));
            return;
        }
        par.exec = Some(PartExec { schema, pred, texts, rows });
        inner.parallel = Some(par);
        if inner.private.ordered() {
            inner.mode = Some(Mode::Merged(Box::new(merge(inner))));
        } else {
            let hits = claim_hits(inner).unwrap_or_default();
            inner.mode = Some(Mode::Sorted(hits.into_iter()));
        }
    }
}

/// Part `i`'s search: the part alone, with every part's statistics.
unsafe fn part_search(inner: &mut Inner, i: u32) -> Search {
    // SAFETY: the scan's open index.
    let rel = unsafe { PgRelation::from_pg(inner.index) };
    let par = inner.parallel.as_deref_mut().expect("a parallel scan");
    let (part, pending_rows) = par.part(&rel, i, inner.counting.as_deref());
    let ex = par.exec.as_ref().expect("a started execution");
    let s = Search::in_schema(ex.schema.clone(), vec![part], ex.pred.clone()).unwrap_or_else(|e| ex.texts.raise(e)).interrupt(crate::diag::engine_interrupt);
    let mut s = match &inner.counting {
        Some(c) => {
            // every claim at i ≥ entries is a pending part's (C2)
            if let Some(rows) = pending_rows {
                c.pending_claim(rows);
            }
            c.search(s)
        }
        None => s,
    };
    // a policy that drives the scan weighs its elided terms 0 (pruning stays exact)
    if let Some(rs) = inner.scoring.as_deref().and_then(|s| s.rescore.as_ref().filter(|_| s.own_is_policy)) {
        s = s.without_scoring(|f, t| rs.elided(f, t));
    }
    if ex.rows {
        s = s.with_rows();
    }
    s.with_stats(par.stats.clone())
}

/// The next claimed part's matches with any, sorted by id (heap order); None when every part is
/// claimed.
unsafe fn claim_hits(inner: &mut Inner) -> Option<Vec<(u64, f32, Vec<Truth>)>> {
    loop {
        let i = inner.parallel.as_deref().expect("a parallel scan").claim()?;
        // SAFETY: as `part_search`.
        let search = unsafe { part_search(inner, i) };
        let mut hits = Vec::new();
        if inner.private.score_used() || inner.leaves_in_quals() {
            let mut c = search.cursor_from(usize::MAX);
            // (the last part's rows are all returned: their locations are needed no more)
            let mut located = inner.scoring.as_deref_mut().and_then(|s| s.located.as_mut());
            if let Some(m) = located.as_deref_mut() {
                m.clear();
            }
            while let Some(h) = c.next() {
                let (id, score) = h.unwrap_or_else(raise);
                hits.push((id, score, c.leaves().to_vec()));
                if let (Some(m), Some(at)) = (located.as_deref_mut(), c.row()) {
                    m.insert(id, at.among(i));
                }
            }
        } else {
            search
                .for_each(|id| {
                    hits.push((id, 0.0, Vec::new()));
                    std::ops::ControlFlow::Continue(())
                })
                .unwrap_or_else(raise);
        }
        if !hits.is_empty() {
            hits.sort_unstable_by_key(|h| h.0);
            return Some(hits);
        }
    }
}

/// An unordered participant's rows are spent: its next part's, if any is left (the heap stream
/// started over on them).
pub(super) unsafe fn next_part(inner: &mut Inner) -> bool {
    if !matches!(inner.mode, Some(Mode::Sorted(_))) || inner.parallel.as_deref().is_none_or(|p| p.shared.is_null()) {
        return false;
    }
    // SAFETY: the scan's open relations.
    let Some(hits) = (unsafe { claim_hits(inner) }) else { return false };
    if let Some(hs) = &mut inner.stream {
        // SAFETY: every row of the last part was fetched.
        unsafe { hs.restart() };
        hs.queue(hits.iter().map(|h| h.0));
    }
    inner.mode = Some(Mode::Sorted(hits.into_iter()));
    true
}

/// Every part this participant claims, its cursor's first refill searched before the next claim
/// (`bounded(k, shared)` under a LIMIT, score-only orders too), merged.
unsafe fn merge(inner: &mut Inner) -> Merged {
    let p = &inner.private;
    let (keys, k, first) = (p.keys.clone(), p.k, first_refill(p));
    let th: Arc<dyn SharedThreshold> = Arc::new(DsmThreshold(inner.parallel.as_deref().unwrap().shared));
    let mut m = Merged { keys: keys.clone(), cursors: Vec::new(), heads: Vec::new(), current: None };
    while let Some(i) = inner.parallel.as_deref().unwrap().claim() {
        // SAFETY: as `part_search`.
        let s = unsafe { part_search(inner, i) }.order(keys.clone()).unwrap_or_else(raise);
        let mut c = if k > 0 { s.bounded(first.max(k as usize), th.clone()) } else { s.cursor_from(first) };
        if let Some(head) = c.next().transpose().unwrap_or_else(raise) {
            m.cursors.push((c, i));
            m.heads.push(Some(head));
        }
    }
    m
}

/// The threshold, raised at the participant's k-th distinct row that passed every qual (exec.rs's
/// rule): `t` sorts at or after it in the merged order (a bound no tighter).
pub(super) fn raise_threshold(inner: &Inner, t: &SortTuple) {
    if let Some(par) = inner.parallel.as_deref().filter(|p| !p.shared.is_null()) {
        DsmThreshold(par.shared).raise(t, &inner.private.keys);
    }
}

/// What an ordered scan's batches are taken from: its cursor, or a participant's parts' cursors
/// merged.
pub(super) trait Rows {
    fn next_row(&mut self) -> Option<std::io::Result<(u64, f32)>>;
    fn leaves(&self) -> &[Truth];
    fn row(&self) -> Option<RowAt>;
    fn buffered(&self) -> usize;
    fn passes(&self) -> u32;
}

impl Rows for Cursor {
    #[inline(always)]
    fn next_row(&mut self) -> Option<std::io::Result<(u64, f32)>> {
        Iterator::next(self)
    }
    #[inline(always)]
    fn leaves(&self) -> &[Truth] {
        Cursor::leaves(self)
    }
    #[inline(always)]
    fn row(&self) -> Option<RowAt> {
        Cursor::row(self)
    }
    #[inline(always)]
    fn buffered(&self) -> usize {
        Cursor::buffered(self)
    }
    #[inline(always)]
    fn passes(&self) -> u32 {
        Cursor::passes(self)
    }
}

/// A participant's claimed parts' cursors merged by full sort tuple (Gather Merge needs each
/// participant's rows in the order's): each cursor's head is the row it yielded last, its leaves
/// and location still readable; the one taken is advanced at the next pull.
pub(super) struct Merged {
    keys: Vec<SortKey>,
    /// Each claimed part's cursor and its index among the scan's parts.
    cursors: Vec<(Cursor, u32)>,
    /// Each cursor's head not yet taken (None: exhausted).
    heads: Vec<Option<(u64, f32)>>,
    current: Option<usize>,
}

impl Merged {
    /// The tuple of the row taken last.
    pub(super) fn tuple(&self) -> Option<&SortTuple> {
        self.cursors[self.current?].0.tuple()
    }
}

impl Rows for Merged {
    fn next_row(&mut self) -> Option<std::io::Result<(u64, f32)>> {
        if let Some(i) = self.current.take() {
            match self.cursors[i].0.next() {
                Some(Ok(h)) => self.heads[i] = Some(h),
                Some(Err(e)) => {
                    self.heads[i] = None;
                    return Some(Err(e));
                }
                None => self.heads[i] = None,
            }
        }
        let (keys, cursors) = (&self.keys, &self.cursors);
        let head = |i: usize| cursors[i].0.tuple().expect("a cursor's head has its tuple");
        let best = (0..self.heads.len()).filter(|&i| self.heads[i].is_some()).min_by(|&a, &b| head(a).cmp_in(keys, head(b)))?;
        self.current = Some(best);
        self.heads[best].map(Ok)
    }

    fn leaves(&self) -> &[Truth] {
        self.current.map_or(&[], |i| self.cursors[i].0.leaves())
    }

    fn row(&self) -> Option<RowAt> {
        let (c, part) = &self.cursors[self.current?];
        c.row().map(|at| at.among(*part))
    }

    /// The rows taken without any cursor refilling: the fewest any cursor still holds.
    fn buffered(&self) -> usize {
        (0..self.cursors.len()).filter(|&i| self.heads[i].is_some() || self.current == Some(i)).map(|i| self.cursors[i].0.buffered()).min().unwrap_or(0)
    }

    fn passes(&self) -> u32 {
        self.cursors.iter().map(|c| c.0.passes()).sum()
    }
}
