//! Executing the custom scan (spec "Execution"): the engine's `Search` over the index's view,
//! each match fetched from the heap under the query's snapshot, best first or in heap order.
//! `bitbm25.score(ctid)` reads the score of the row the scan returned.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use bitbm25::{Cursor, Search, SharedThreshold, SortTuple, TextValue, Truth};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::{cursor_position, raise_engine, EngineAt, LeafColumn};
use crate::ids::{pack, unpack};
use crate::descriptor::Descriptor;
use crate::scan::plan::Private;
use crate::scan::pred::LeafTarget;

pub(crate) mod parallel;

#[cfg(any(test, feature = "pg_test"))]
pub(crate) use parallel::TEST_NO_DSA;
use parallel::Rows;

pub(crate) static mut EXEC_METHODS: pg_sys::CustomExecMethods = pg_sys::CustomExecMethods {
    CustomName: c"bitbm25".as_ptr(),
    BeginCustomScan: Some(begin),
    ExecCustomScan: Some(exec),
    EndCustomScan: Some(end),
    ReScanCustomScan: Some(rescan),
    MarkPosCustomScan: None,
    RestrPosCustomScan: None,
    EstimateDSMCustomScan: Some(parallel::estimate_dsm),
    InitializeDSMCustomScan: Some(parallel::init_dsm),
    ReInitializeDSMCustomScan: Some(parallel::reinit_dsm),
    InitializeWorkerCustomScan: Some(parallel::init_worker),
    ShutdownCustomScan: Some(parallel::shutdown),
    ExplainCustomScan: Some(crate::scan::plan::explain),
};

/// The scan's state: Postgres's node, then ours.
#[repr(C)]
pub(crate) struct ScanState {
    pub(crate) css: pg_sys::CustomScanState,
    pub(crate) inner: *mut Inner,
}

enum Mode {
    /// In the order's sort keys (or best first): the cursor, kept in the scan's state.
    Ordered(Cursor),
    /// A parallel participant's ordered rows: its parts' cursors merged.
    Merged(Box<parallel::Merged>),
    /// Every match, sorted by id (heap order), with its score and its leaves' values.
    Sorted(std::vec::IntoIter<(u64, f32, Vec<Truth>)>),
    /// Every heap row, in batches searched in memory (the tree admits every row).
    Matcher(Box<crate::scan::matcher::Batches>),
    /// A multi-source plan's candidates, in heap order.
    Multi(Box<crate::scan::multi_exec::Merge>),
}

/// A bounded cursor's threshold: the k-th distinct row that passed every qual.
#[derive(Default)]
struct HostThreshold(Mutex<Option<SortTuple>>);

impl SharedThreshold for HostThreshold {
    fn get(&self) -> Option<SortTuple> {
        self.0.lock().unwrap().clone()
    }
}

/// An ordered scan's rows: taken from the cursor a batch at a time and returned in the cursor's
/// order, each fetched as it is returned. A batch of more than one row first reads its rows' heap
/// pages into shared buffers in block order, each page once (the order a bitmap heap scan reads
/// them in: ruling 23's `heap_in_order`), so its fetches find them there. A batch is the
/// look-ahead distance's rows, which moves as a read stream's does (`read_stream.c`): from one
/// row, twice as far after a page read from storage, one row less after a page found in shared
/// buffers (with no I/O there is nothing to gain by looking ahead); at most the backend's share of
/// the buffer pool (`cost::batch_cap`), and under a LIMIT at most the rows the scan still expects
/// to read (`wanted`). A batch of one row is fetched as it is returned, its fetch moving the
/// distance.
struct Batch {
    rows: Vec<BatchRow>,
    /// The next row to return.
    pos: usize,
    /// The look-ahead distance: the next batch's rows (0: none taken yet this execution).
    distance: usize,
    cap: usize,
    /// The rows taken from the cursor this execution, and of them the rows that passed the quals.
    taken: usize,
    passed: usize,
}

impl Batch {
    /// A page read ahead, or a row of a batch of one fetched: twice the distance if it was read
    /// from storage, else one less.
    fn look_ahead(&mut self, read: bool) {
        self.distance = if read { self.distance.saturating_mul(2).min(self.cap) } else { self.distance.saturating_sub(1) }.max(1);
    }

    /// The rows the scan still expects to read for `k` (LIMIT + OFFSET; none: no bound) to pass
    /// its quals: before any has passed, the plan's `first` less those read, and at least as many
    /// again; after, the rows still wanted at the pass rate seen so far.
    fn wanted(&self, k: i64, first: i64) -> usize {
        let Ok(k) = usize::try_from(k) else { return usize::MAX };
        if self.passed == 0 {
            (first.max(0) as usize).max(k).saturating_sub(self.taken).max(self.taken).max(1)
        } else {
            k.saturating_sub(self.passed).saturating_mul(self.taken).div_ceil(self.passed).max(1)
        }
    }
}

/// The blocks this backend has read from storage so far (`pgBufferUsage`): a read that raised
/// them did I/O.
fn blocks_read() -> i64 {
    // SAFETY: plain reads of this backend's counters.
    unsafe { pg_sys::pgBufferUsage.shared_blks_read + pg_sys::pgBufferUsage.local_blks_read }
}

impl Default for Batch {
    fn default() -> Batch {
        Batch { rows: Vec::new(), pos: 0, distance: 0, cap: 0, taken: 0, passed: 0 }
    }
}

struct BatchRow {
    id: u64,
    score: f32,
    leaves: Vec<Truth>,
    /// Where the cursor found it (`Cursor::row`), read as the batch was taken: the cursor has
    /// moved past it by the time the row is returned.
    at: Option<bitbm25::RowAt>,
    /// Index-only output (A6): its values come from the index (its page all-visible), unfetched.
    from_index: bool,
}

/// Index-only output (A6, spec §6): the scan's slot is virtual, its columns (`Private.index_only`)
/// the engine's for a row on an all-visible page, the heap's (fetched, copied) for any other.
struct IndexOnly {
    /// The engine columns of the slot's covered columns, in order.
    cols: Vec<u16>,
    /// The highest heap attribute the slot copies from a fetched row.
    max_attno: i32,
    /// A fetched row (its page not all-visible), whose columns the slot copies.
    heap_slot: *mut pg_sys::TupleTableSlot,
    /// The visibility map page at hand.
    vmbuf: pg_sys::Buffer,
    /// The index's generation has moved since the scan's view was opened: every later row is
    /// fetched (VACUUM may have marked a page all-visible after excluding rows the view holds).
    stale: bool,
    /// A heap-order scan's search, for `Search::values_at`.
    search: Option<bitbm25::Search>,
    /// A heap-order scan's rows returned from the index, each at its location.
    at: HashMap<u64, bitbm25::RowAt>,
}

impl IndexOnly {
    /// Whether row `id`'s page is all-visible (`VM_ALL_VISIBLE`, as Index Only Scan reads it).
    unsafe fn all_visible(&mut self, heap: pg_sys::Relation, id: u64) -> bool {
        #[cfg(any(test, feature = "pg_test"))]
        match crate::scale::TEST_ALL_VISIBLE.load(Relaxed) {
            1 => return true,
            2 => return (id >> 16) % 2 == 0,
            _ => {}
        }
        // SAFETY: our open heap; the map buffer kept here, released at the end.
        unsafe { pg_sys::visibilitymap_get_status(heap, (id >> 16) as pg_sys::BlockNumber, &mut self.vmbuf) as u32 & pg_sys::VISIBILITYMAP_ALL_VISIBLE != 0 }
    }

    /// After reading the bits of the rows at hand: whether the index's generation is still the
    /// view's (ruling R9). VACUUM publishes its exclusions before it sets a bit, so then every bit
    /// read before stands; once it has moved, never again this execution.
    unsafe fn generation_holds(&mut self, index: pg_sys::Relation, view: u64) -> bool {
        // SAFETY: our open index.
        if !self.stale && crate::page::meta::read_meta(&unsafe { PgRelation::from_pg(index) }).generation != view {
            self.stale = true;
        }
        !self.stale
    }

    /// Releases the map page.
    unsafe fn release(&mut self) {
        if self.vmbuf != pg_sys::InvalidBuffer as pg_sys::Buffer {
            // SAFETY: our pin.
            unsafe { pg_sys::ReleaseBuffer(self.vmbuf) };
            self.vmbuf = pg_sys::InvalidBuffer as pg_sys::Buffer;
        }
    }
}

/// A read stream over the heap (`bitbm25.enable_read_stream`, A5, spec §6): the blocks of the rows
/// the scan will fetch, in the order it fetches them, a run of rows on one block yielding it once.
/// The scan keeps the buffer of the block at hand pinned (heapam's `xs_cbuf`), so a run's rows
/// take one pin and the page's pruning finds no pin of the scan's beside it, and fetches each row
/// from it with `heap_hot_search_buffer` under the snapshot, as `index_fetch_tuple` does.
struct HeapStream {
    stream: *mut pg_sys::ReadStream,
    /// The blocks the stream has yet to read (its callback's), boxed: the stream keeps a pointer.
    blocks: Box<std::collections::VecDeque<pg_sys::BlockNumber>>,
    /// The last block queued, so a run of rows on it queues it once.
    last: Option<pg_sys::BlockNumber>,
    /// The buffer of the block at hand (`InvalidBuffer`: none yet) and its block.
    buf: pg_sys::Buffer,
    block: pg_sys::BlockNumber,
}

/// The stream's callback: the next queued block, or the end of the stream.
#[pg_guard]
unsafe extern "C-unwind" fn next_block(_stream: *mut pg_sys::ReadStream, blocks: *mut std::ffi::c_void, _per_buffer: *mut std::ffi::c_void) -> pg_sys::BlockNumber {
    // SAFETY: the stream's private data is its HeapStream's boxed queue, alive while it is.
    unsafe { (*blocks.cast::<std::collections::VecDeque<pg_sys::BlockNumber>>()).pop_front().unwrap_or(pg_sys::InvalidBlockNumber) }
}

impl HeapStream {
    /// A stream over `heap`, if the switch is on and `heap` is heapam's (the stream fetches as
    /// heapam does; any other table access method fetches through its own `index_fetch_tuple`).
    unsafe fn open(heap: pg_sys::Relation) -> Option<HeapStream> {
        // SAFETY: an open relation and the read stream API.
        unsafe {
            if !crate::scale::ENABLE_READ_STREAM.get() || !std::ptr::eq((*heap).rd_tableam, pg_sys::GetHeapamTableAmRoutine()) {
                return None;
            }
            let mut blocks = Box::new(std::collections::VecDeque::new());
            let data = (&mut *blocks as *mut std::collections::VecDeque<pg_sys::BlockNumber>).cast();
            let stream = pg_sys::read_stream_begin_relation(pg_sys::READ_STREAM_DEFAULT as i32, std::ptr::null_mut(), heap, pg_sys::ForkNumber::MAIN_FORKNUM, Some(next_block), data, 0);
            Some(HeapStream { stream, blocks, last: None, buf: pg_sys::InvalidBuffer as pg_sys::Buffer, block: pg_sys::InvalidBlockNumber })
        }
    }

    /// Queues the blocks of rows `ids`, to be fetched in that order after those queued before.
    fn queue(&mut self, ids: impl IntoIterator<Item = u64>) {
        for id in ids {
            let block = (id >> 16) as pg_sys::BlockNumber;
            if self.last.replace(block) != Some(block) {
                self.blocks.push_back(block);
            }
        }
    }

    /// After the stream has read every block queued (and said so): it reads what is queued next.
    unsafe fn restart(&mut self) {
        // SAFETY: our open stream; no buffer of it is queued but unread (every row of the last
        // batch was fetched before this one was taken).
        unsafe { pg_sys::read_stream_reset(self.stream) };
        // the block at hand stays at hand: a next batch's first rows on it take no new buffer
        self.last = (self.buf != pg_sys::InvalidBuffer as pg_sys::Buffer).then_some(self.block);
    }

    /// Fetches row `id` (a HOT chain's root) as heapam's `index_fetch_tuple` does: its block's
    /// buffer (the one at hand, or the stream's next), then the chain's version visible to
    /// `snapshot` into `slot`, with its buffer. False if none is.
    unsafe fn fetch(&mut self, heap: pg_sys::Relation, id: u64, snapshot: pg_sys::Snapshot, slot: *mut pg_sys::TupleTableSlot) -> bool {
        let block = (id >> 16) as pg_sys::BlockNumber;
        // SAFETY: our open stream and heap; the scan's slot is a buffer heap tuple slot (the
        // heap's own); the buffer is pinned while its tuple is in the slot (which pins it too).
        unsafe {
            debug_assert!(std::ptr::eq((*slot).tts_ops, &raw const pg_sys::TTSOpsBufferHeapTuple));
            if self.buf == pg_sys::InvalidBuffer as pg_sys::Buffer || self.block != block {
                if self.buf != pg_sys::InvalidBuffer as pg_sys::Buffer {
                    pg_sys::ReleaseBuffer(self.buf);
                    self.buf = pg_sys::InvalidBuffer as pg_sys::Buffer;
                }
                let buf = pg_sys::read_stream_next_buffer(self.stream, std::ptr::null_mut());
                assert!(buf != pg_sys::InvalidBuffer as pg_sys::Buffer && pg_sys::BufferGetBlockNumber(buf) == block, "bitbm25: the read stream's buffers follow the scan's rows");
                (self.buf, self.block) = (buf, block);
                pg_sys::heap_page_prune_opt(heap, buf);
            }
            let mut tid = unpack(id);
            let tuple = &raw mut (*slot.cast::<pg_sys::BufferHeapTupleTableSlot>()).base.tupdata;
            let mut all_dead = false;
            pg_sys::LockBuffer(self.buf, pg_sys::BUFFER_LOCK_SHARE as i32);
            // (through pgrx's guard: under SERIALIZABLE the search can raise a serialization
            // failure; Postgres's abort releases the content lock and the pins)
            let found = pg_sys::ffi::pg_guard_ffi_boundary(|| pg_sys::heap_hot_search_buffer(&mut tid, heap, self.buf, snapshot, tuple, &mut all_dead, true));
            (*tuple).t_self = tid;
            pg_sys::LockBuffer(self.buf, pg_sys::BUFFER_LOCK_UNLOCK as i32);
            if found {
                (*slot).tts_tableOid = (*heap).rd_id;
                pg_sys::ExecStoreBufferHeapTuple(tuple, slot, self.buf);
            }
            found
        }
    }

    /// Releases the buffer at hand and ends the stream.
    unsafe fn close(self) {
        // SAFETY: what `open` and `fetch` took, released once.
        unsafe {
            if self.buf != pg_sys::InvalidBuffer as pg_sys::Buffer {
                pg_sys::ReleaseBuffer(self.buf);
            }
            pg_sys::read_stream_end(self.stream);
        }
    }
}

/// What an instrumented scan read (`EXPLAIN ANALYZE`, `auto_explain.log_analyze`: spec §8), as
/// EXPLAIN shows it: its heap fetches and the distinct heap blocks they read, the cache files it
/// mapped and built, the pending rows it searched, its searches' own counters, and the pending
/// parts' work (C2): parts built opening its view (`pending_prepared`), kind 2's logical segment
/// built by a participant (`pending_built`), pending part claims searched (`pending_claims`), the
/// pending parts' bytes held (`pending_bytes`), the largest compaction's bytes (`pending_peak`:
/// combined by max, never summed) and the rows compaction rewrote (`pending_rewritten`).
#[derive(Clone, Copy, Default)]
pub(crate) struct HostCounters {
    pub(crate) heap_fetches: u64,
    pub(crate) heap_pages: u64,
    pub(crate) cache_mapped: u64,
    pub(crate) cache_built: u64,
    pub(crate) pending_rows: u64,
    pub(crate) engine: bitbm25::ScanCounters,
    pub(crate) pending_prepared: u64,
    pub(crate) pending_built: u64,
    pub(crate) pending_claims: u64,
    pub(crate) pending_bytes: u64,
    pub(crate) pending_peak: u64,
    pub(crate) pending_rewritten: u64,
}

/// An instrumented scan's counting, kept while it runs (a scan that isn't runs without one).
/// Shared through `&self` (the count scan reaches it through its searches' closures). A rescan
/// folds the execution's searches and heap blocks into `done`: blocks are distinct per
/// execution, summed over executions, as Postgres's heap block counts are.
#[derive(Default)]
pub(crate) struct Counting(std::cell::RefCell<Tally>);

#[derive(Default)]
struct Tally {
    done: HostCounters,
    searches: Vec<Search>,
    pages: HashSet<pg_sys::BlockNumber>,
}

/// Tests: searches made to count (`Search::with_counters`).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static COUNTED_SEARCHES: AtomicU64 = AtomicU64::new(0);

impl Counting {
    /// `search`, counting; its counters are read when EXPLAIN asks.
    pub(crate) fn search(&self, search: Search) -> Search {
        let search = search.with_counters();
        #[cfg(any(test, feature = "pg_test"))]
        COUNTED_SEARCHES.fetch_add(1, Relaxed);
        self.0.borrow_mut().searches.push(search.clone());
        search
    }

    /// A search reads `view`'s pending rows, from the parts it holds.
    pub(crate) fn pending(&self, view: &crate::view::View) {
        let mut t = self.0.borrow_mut();
        t.done.pending_rows += view.pending_rows();
        t.done.pending_bytes += view.pending_bytes();
    }

    /// A parallel scan's pending part claimed and searched: its rows.
    fn pending_claim(&self, rows: u64) {
        let mut t = self.0.borrow_mut();
        t.done.pending_rows += rows;
        t.done.pending_claims += 1;
    }

    /// Pending parts a parallel participant holds (`bytes`), built here (`built`: kind 2's
    /// logical segment) or shipped.
    fn pending_held(&self, bytes: u64, built: u64) {
        let mut t = self.0.borrow_mut();
        t.done.pending_bytes += bytes;
        t.done.pending_built += built;
    }

    /// What opening views built and rewrote since `m` (`view::prepared_mark`).
    pub(crate) fn prepared_since(&self, m: crate::view::PreparedMark) {
        let (built, rewritten, peak) = crate::view::prepared_since(m);
        let mut t = self.0.borrow_mut();
        t.done.pending_prepared += built;
        t.done.pending_rewritten += rewritten;
        t.done.pending_peak = t.done.pending_peak.max(peak);
    }

    /// The row `id` fetched from the heap.
    pub(crate) fn fetch(&self, id: u64) {
        let mut t = self.0.borrow_mut();
        t.done.heap_fetches += 1;
        t.pages.insert((id >> 16) as pg_sys::BlockNumber);
    }

    /// `fetches` heap fetches, reading `pages` (distinct heap blocks).
    pub(crate) fn fetched(&self, fetches: u64, pages: impl IntoIterator<Item = pg_sys::BlockNumber>) {
        let mut t = self.0.borrow_mut();
        t.done.heap_fetches += fetches;
        t.pages.extend(pages);
    }

    /// The cache files mapped and built since `at` (`cache::files` then).
    pub(crate) fn files_since(&self, at: (u64, u64)) {
        let (mapped, built) = crate::cache::files();
        let mut t = self.0.borrow_mut();
        t.done.cache_mapped += mapped - at.0;
        t.done.cache_built += built - at.1;
    }

    /// At a rescan: the execution's searches and blocks into `done`.
    pub(crate) fn fold(&self) {
        let c = self.read();
        let mut t = self.0.borrow_mut();
        t.done = c;
        t.searches.clear();
        t.pages.clear();
    }

    pub(crate) fn read(&self) -> HostCounters {
        let t = self.0.borrow();
        let mut c = t.done;
        c.heap_pages += t.pages.len() as u64;
        for s in &t.searches {
            let n = s.counters();
            let e = &mut c.engine;
            e.segments += n.segments;
            e.segments_pruned += n.segments_pruned;
            e.blocks_scored += n.blocks_scored;
            e.blocks_skipped_by_bound += n.blocks_skipped_by_bound;
            e.blocks_skipped_by_filter += n.blocks_skipped_by_filter;
            e.rows_scored += n.rows_scored;
            e.searches += n.searches;
        }
        c
    }
}

/// EXPLAIN's counters for a scan of `heap` through `indexes` (spec §8): `ExplainPropertyInteger`
/// with no unit, in every format. The engine's row and block counters and the pending rows follow
/// `pg_stats`' rule (R19, `cost::may_see_stats` over the indexes' key columns): a user who may not
/// see them gets `Engine Counters: hidden (row-level security)` instead; the heap and cache
/// counters show as Postgres's own heap counters do.
pub(crate) unsafe fn explain_counters(es: *mut pg_sys::ExplainState, c: &HostCounters, heap: pg_sys::Oid, parent: pg_sys::Oid, indexes: &[pg_sys::Relation]) {
    // SAFETY: the caller's EXPLAIN state and open indexes.
    unsafe {
        let mut attnos = Vec::new();
        for &ix in indexes {
            let i = (*ix).rd_index;
            attnos.extend_from_slice(std::slice::from_raw_parts((*i).indkey.values.as_ptr(), (*i).indnkeyatts as usize));
        }
        let int = |label: &std::ffi::CStr, v: u64| pg_sys::ExplainPropertyInteger(label.as_ptr(), std::ptr::null(), i64::try_from(v).unwrap_or(i64::MAX), es);
        // (a partition's scan: its top parent's rules, R19)
        let visible = crate::scan::cost::may_see_stats_through(heap, parent, &attnos);
        if visible {
            let e = &c.engine;
            int(c"Segments", e.segments);
            int(c"Segments Pruned", e.segments_pruned);
            int(c"Blocks Scored", e.blocks_scored);
            int(c"Blocks Skipped By Bound", e.blocks_skipped_by_bound);
            int(c"Blocks Skipped By Filter", e.blocks_skipped_by_filter);
            int(c"Rows Scored", e.rows_scored);
            int(c"Searches", e.searches);
        } else {
            pg_sys::ExplainPropertyText(c"Engine Counters".as_ptr(), c"hidden (row-level security)".as_ptr(), es);
        }
        int(c"Heap Fetches", c.heap_fetches);
        int(c"Heap Pages", c.heap_pages);
        int(c"Cache Files Mapped", c.cache_mapped);
        int(c"Cache Files Built", c.cache_built);
        int(c"Pending Prepared", c.pending_prepared);
        // the pending counters that follow the rows (I30): as the engine's
        if visible {
            int(c"Pending Rows Searched", c.pending_rows);
            int(c"Pending Built", c.pending_built);
            int(c"Pending Claims", c.pending_claims);
            int(c"Pending Bytes", c.pending_bytes);
            int(c"Pending Peak", c.pending_peak);
            int(c"Pending Rewritten", c.pending_rewritten);
        }
    }
}

/// The row scan's counters and what EXPLAIN checks them against, if `node` is an instrumented row
/// scan's.
pub(crate) unsafe fn counters_of(node: *mut pg_sys::CustomScanState) -> Option<(HostCounters, pg_sys::Oid, Vec<pg_sys::Relation>)> {
    // SAFETY: a scan node of ours; its state lives until ExecutorEnd, after EXPLAIN.
    unsafe {
        if !std::ptr::eq((*node).methods, &raw const EXEC_METHODS) {
            return None;
        }
        let inner = (*node.cast::<ScanState>()).inner;
        let mut c = inner.as_ref()?.counting.as_ref()?.read();
        // a parallel scan's: the leader's and its workers' (when every launched one added its own)
        if let Some(Some(w)) = (*inner).parallel.as_ref().and_then(|p| p.workers) {
            c = parallel::add_counters(c, &w);
        }
        Some((c, (*(*inner).heap).rd_id, std::iter::once((*inner).index).chain((*inner).sources.iter().copied()).collect()))
    }
}

/// Whether `node` is a parallel row scan's leader whose workers' counters were not all added when
/// it shut down (a LIMIT above stopped it while they ran): `Worker Engine Counters: not collected`.
pub(crate) unsafe fn worker_counters_missing(node: *mut pg_sys::CustomScanState) -> bool {
    // SAFETY: a scan node of ours, as `counters_of`.
    unsafe { pending_accounting(node) == Some(false) }
}

/// A parallel row scan's leader's accounting, as its shutdown snapshotted it (C2): complete when
/// every launched worker had added its counters; None for any other node.
pub(crate) unsafe fn pending_accounting(node: *mut pg_sys::CustomScanState) -> Option<bool> {
    // SAFETY: a scan node of ours, as `counters_of`.
    unsafe {
        if !std::ptr::eq((*node).methods, &raw const EXEC_METHODS) {
            return None;
        }
        (*node.cast::<ScanState>()).inner.as_ref()?.parallel.as_ref()?.workers.map(|w| w.is_some())
    }
}

pub(crate) struct Inner {
    private: Private,
    /// The plan node this state runs: EvalPlanQual runs a second state of the same node.
    plan: *mut pg_sys::Plan,
    index: pg_sys::Relation,
    heap: pg_sys::Relation,
    estate: *mut pg_sys::EState,
    econtext: *mut pg_sys::ExprContext,
    /// custom_exprs, initialized, with their types and their carets' positions (0: none).
    exprs: Vec<*mut pg_sys::ExprState>,
    types: Vec<pg_sys::Oid>,
    carets: Vec<i32>,
    fetch: *mut pg_sys::IndexFetchTableData,
    mode: Option<Mode>,
    /// custom_exprs evaluated once per execution (None: NULL), copied into `values_cxt`, a child
    /// of the query's memory that each rescan resets.
    values: Option<Vec<Option<(pg_sys::Datum, pg_sys::Oid)>>>,
    values_cxt: pg_sys::MemoryContext,
    desc: Option<Arc<Descriptor>>,
    schema: Option<Arc<bitbm25::Schema>>,
    /// Leaves on several indexes: the plan's other sources (source k is `sources[k - 1]`), open
    /// for the scan, and their descriptors and engine schemas, read once per execution.
    sources: Vec<pg_sys::Relation>,
    source_descs: Vec<Option<(Arc<Descriptor>, Arc<bitbm25::Schema>)>>,
    /// Leaves UNKNOWN in every row (NULL query text, or a jsonb path still absent).
    unknown: BTreeSet<u16>,
    /// Each `==> ANY` leaf's array this execution (None: not an array leaf, or one tested per row).
    arrays: Vec<Option<crate::scan::pred::ArrayState>>,
    /// Each leaf's index among the engine's leaves (None: not in the engine's tree).
    engine_idx: Vec<Option<usize>>,
    /// Each leaf's query as a test of one row's value, made when first needed.
    matchers: Vec<Option<bitbm25::Matcher>>,
    /// The leaves' values for the row stored last (None: not evaluated yet), and when it was.
    truths: Vec<Option<Truth>>,
    /// A multi-source union's leaves known not TRUE on that row (its source didn't return it):
    /// FALSE or UNKNOWN by the row's own field, when asked.
    not_true: Vec<bool>,
    stored_at: u64,
    threshold: Option<Arc<HostThreshold>>,
    accepted: HashSet<u64>,
    /// The index's view, kept across rescans while it is current (`view::current`).
    view: Option<crate::view::View>,
    /// Whether this scan's quals are being evaluated now, on `slot` (what `leaf` answers for).
    in_quals: bool,
    slot: *mut pg_sys::TupleTableSlot,
    /// The row just returned and its score.
    pub(crate) last: Option<(u64, Option<f32>)>,
    /// The last multi-source execution's counts (EXPLAIN ANALYZE runs after the scan ended).
    multi_done: Option<MultiCounts>,
    /// An ordered scan's current batch.
    batch: Batch,
    /// The bitmap sources' bitmap quals, initialized (`custom_ps`, by `Source::Bitmap.plan`).
    children: Vec<*mut pg_sys::PlanState>,
    /// Every returned row's score, by the TID of the tuple returned, when the query uses scores.
    pub(crate) above: Option<HashMap<u64, Option<f32>>>,
    /// Part B's scoring this execution (None: the default score alone).
    scoring: Option<Box<Scoring>>,
    /// The quals `max_score` applies to a candidate (`max_qual`; NULL: none), when it is bound.
    max_qual: *mut pg_sys::ExprState,
    /// Under `EXPLAIN ANALYZE` (the node instrumented), what the scan reads (A4).
    counting: Option<Box<Counting>>,
    /// An ordered or heap-order scan's read stream, with `bitbm25.enable_read_stream` (A5; None:
    /// each row fetched through `index_fetch_tuple`).
    stream: Option<HeapStream>,
    /// Index-only output (A6; None: the heap's tuple in the scan's slot).
    index_only: Option<Box<IndexOnly>>,
    /// A parallel scan's participant (spec §3), from its DSM callbacks (None: serial, also a
    /// parallel-aware scan Postgres runs with no DSM).
    parallel: Option<Box<parallel::Parallel>>,
    /// This execution scores with every partition's statistics (C3: a scored scan of a partition
    /// read through its parent, under `bitbm25.partition_statistics = global`).
    global: bool,
}

/// Part B's scoring for one execution (spec "How it runs", "`max_score`"): the policy's
/// rescoring, each variant's `k1`/`b`, each returned row's variant scores by TID (beside
/// `above`), and `max_score`.
struct Scoring {
    /// The policy's scoring (None: the default policy and no variant).
    rescore: Option<bitbm25::Rescore>,
    /// The scan's own score is the policy's: the default, or a policy that drives the scan.
    own_is_policy: bool,
    /// A matcher scan under a policy: its own score is rescored per row, when first read.
    rescore_own: bool,
    /// The row returned last still has the matcher's score, not yet the policy's (`resolve_own`).
    own_pending: bool,
    variants: Vec<(Option<f64>, Option<f64>)>,
    /// Each scored engine field and its indexed expression (custom_exprs index): a row's text.
    fields: Vec<(u16, u16)>,
    /// The current row's engine leaves and its variants scored so far.
    truths: Vec<Truth>,
    /// Where the current row stands in the index (None: a matcher's row), what `rescore_row`
    /// reads its term frequencies and lengths from instead of its text; `located` holds each
    /// row of a Sorted scan's, for a scan whose search keeps them (`with_rows`).
    at: Option<bitbm25::RowAt>,
    located: Option<HashMap<u64, bitbm25::RowAt>>,
    current: Vec<Option<Option<f32>>>,
    above: HashMap<u64, Vec<Option<f32>>>,
    max: Option<Option<f32>>,
    max_from: Option<MaxFrom>,
    /// `explain_score` is bound: what it shows of the leaves, and the rows explained.
    explain: Option<Box<Explaining>>,
}

/// `explain_score`'s state: each engine field's name and each engine leaf's query as written, the
/// current row's explanation, and those of the rows that passed, by TID, for calls above the scan.
struct Explaining {
    /// The scan's own score is the policy's (its `value` is that, the f64 `sum` beside it).
    own: bool,
    /// Row-level security applies: the statistics of every row (`df`, `n`, `avglen`, `idf`) are
    /// null (R38).
    hidden: bool,
    names: Vec<String>,
    queries: Vec<String>,
    current: Option<serde_json::Value>,
    above: HashMap<u64, serde_json::Value>,
}

/// Where `max_score` looks: a clone of the scan's search, or every heap row through the
/// matcher's sources (and the tree, leaves on several indexes).
enum MaxFrom {
    Search(Search),
    Batches(Vec<crate::scan::matcher::BatchSource>, Option<crate::scan::pred::Tree>),
}

/// A scored field's value in one row.
enum RowText {
    Null,
    One(String),
    Many(Vec<String>),
}

/// `run` with a row's fields' values (`texts`) as `Rescore` reads them.
fn with_text<R>(texts: &[(u16, RowText)], run: impl for<'a> FnOnce(&'a dyn Fn(u16) -> Option<TextValue<'a>>) -> R) -> R {
    let many: Vec<Vec<&str>> = texts.iter().map(|(_, t)| if let RowText::Many(v) = t { v.iter().map(String::as_str).collect() } else { Vec::new() }).collect();
    let text = |f: u16| {
        let i = texts.iter().position(|t| t.0 == f)?;
        match &texts[i].1 {
            RowText::Null => None,
            RowText::One(s) => Some(TextValue::One(s)),
            RowText::Many(_) => Some(TextValue::Many(&many[i])),
        }
    };
    run(&text)
}

/// `r`'s score of a row: `truths` its engine leaves, `texts` its fields' values.
fn rescore_with(r: &bitbm25::Rescore, truths: &[Truth], texts: &[(u16, RowText)], k1: Option<f64>, b: Option<f64>) -> f32 {
    with_text(texts, |t| r.score(truths, t, k1, b)).unwrap_or_else(|e| raise_engine(e, EngineAt::Other))
}

/// `explain_score`'s document (spec): the row's value, each leaf's terms and numbers (dis-max
/// children marked `taken`, term-edit pseudo-leaves `"pseudo": true`), and the f64 sum.
fn explain_json(e: &bitbm25::ScoreExplain, value: f32, x: &Explaining) -> serde_json::Value {
    use serde_json::json;
    let truth = |t: Truth| match t {
        Truth::True => json!(true),
        Truth::False => json!(false),
        Truth::Unknown => serde_json::Value::Null,
    };
    let leaves: Vec<serde_json::Value> = e
        .leaves
        .iter()
        .map(|l| {
            let mut o = json!({"field": x.names.get(l.field as usize).cloned().unwrap_or_default(), "truth": truth(l.truth), "sum": l.sum});
            match l.leaf {
                Some(j) => {
                    o["query"] = json!(x.queries.get(j).cloned().unwrap_or_default());
                    o["weighting"] = json!(if l.constant.is_some() { "constant" } else { "bm25" });
                }
                None => o["pseudo"] = json!(true),
            }
            if let Some(c) = l.constant {
                o["constant"] = json!(c);
            }
            if let Some(t) = l.taken {
                o["taken"] = json!(t);
            }
            o["terms"] = l
                .terms
                .iter()
                .map(|t| {
                    // the row's own numbers and its contribution stay: `score` of the term alone
                    // gives that contribution anyway
                    let all = |v: f64| if x.hidden { serde_json::Value::Null } else { json!(v) };
                    json!({"term": t.term, "weight": t.weight, "tf": t.tf, "length": t.length, "avglen": all(t.avglen), "n": all(t.n), "df": all(t.df), "idf": all(t.idf), "k1": t.k1, "b": t.b, "contribution": t.contribution})
                })
                .collect();
            o
        })
        .collect();
    let mut out = json!({"value": value, "leaves": leaves, "sum": e.sum, "arithmetic": "f64 reference"});
    if x.hidden {
        out["hidden"] = json!("row-level security");
    }
    out
}

/// Each engine leaf's pinned terms (`Query::pinned_terms`: an explicit `^`), as `Rescore` takes
/// them: the leaf's query text (an ANY's elements) parsed again with its field's options.
fn pinned_terms(tree: &crate::scan::pred::Tree, engine_idx: &[Option<usize>], values: &[Option<(pg_sys::Datum, pg_sys::Oid)>], desc: &Descriptor, schema: &bitbm25::Schema) -> Vec<HashSet<String>> {
    let mut out = vec![HashSet::new(); engine_idx.iter().flatten().count()];
    for (i, l) in tree.leaves.iter().enumerate() {
        let (Some(j), Some(f)) = (engine_idx.get(i).copied().flatten(), Inner::field_of(desc, &l.target)) else { continue };
        let Some((d, _)) = values[l.query as usize] else { continue };
        let field = &schema.fields[f as usize];
        // SAFETY: the evaluated text or text[] datum of the leaf's query.
        if l.array {
            for e in unsafe { crate::row::text_array(d) } {
                if let Ok(q) = crate::tinql::parse_element(field, &e) {
                    out[j].extend(q.pinned_terms().into_iter().map(str::to_string));
                }
            }
        } else if let Ok((q, _)) = crate::tinql::parse(field, &unsafe { crate::row::text_of(d) }) {
            out[j].extend(q.pinned_terms().into_iter().map(str::to_string));
        }
    }
    out
}

/// The scans running now, each with its query's memory context: what `score_bound` and `leaf`
/// find their scan in (several when one query runs another, as a function in its target list may).
static mut SCANS: Vec<(*mut Inner, pg_sys::MemoryContext)> = Vec::new();

/// Orders the rows stored by scans, so `leaf` takes the state that stored last.
static STORES: AtomicU64 = AtomicU64::new(0);

#[pg_guard]
unsafe extern "C-unwind" fn free_inner(arg: *mut std::ffi::c_void) {
    // SAFETY: the Box made in `begin`, freed once: here, at the end of the query's memory.
    unsafe {
        let s = arg.cast::<ScanState>();
        if !(*s).inner.is_null() {
            let inner = (*s).inner;
            (*&raw mut SCANS).retain(|(i, _)| *i != inner);
            drop(Box::from_raw((*s).inner));
            (*s).inner = std::ptr::null_mut();
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn begin(node: *mut pg_sys::CustomScanState, estate: *mut pg_sys::EState, eflags: std::ffi::c_int) {
    // SAFETY: our node, as `create_state` made it, during ExecInitNode.
    unsafe {
        let s = node.cast::<ScanState>();
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        let private = Private::from_list((*cs).custom_private);
        // the bitmap sources' index scans: children EXPLAIN shows, run at the scan's start
        let mut ps = pgrx::PgList::<pg_sys::PlanState>::new();
        let mut children = Vec::new();
        for c in pgrx::PgList::<pg_sys::Plan>::from_pg((*cs).custom_plans).iter_ptr() {
            let st = pg_sys::ExecInitNode(c, estate, eflags);
            ps.push(st);
            children.push(st);
        }
        (*node).custom_ps = ps.into_pg();
        if eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32 != 0 {
            return; // EXPLAIN without ANALYZE: nothing to open
        }
        let list = pgrx::PgList::<pg_sys::Expr>::from_pg((*cs).custom_exprs);
        let (mut exprs, mut types, mut carets) = (Vec::new(), Vec::new(), Vec::new());
        for e in list.iter_ptr() {
            exprs.push(pg_sys::ExecInitExpr(e, &mut (*node).ss.ps));
            types.push(pg_sys::exprType(e.cast()));
            carets.push(pg_sys::exprLocation(e.cast())); // (a caret only when an error needs one)
        }
        let index = pg_sys::index_open(private.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        let sources: Vec<pg_sys::Relation> = private.sources.iter().map(|&o| pg_sys::index_open(o, pg_sys::AccessShareLock as pg_sys::LOCKMODE)).collect();
        let source_descs = vec![None; sources.len()];
        let heap = (*node).ss.ss_currentRelation;
        let fetch = (*(*heap).rd_tableam).index_fetch_begin.expect("heap AM fetches")(heap);
        let n = private.tree.leaves.len();
        let above = private.score_used().then(HashMap::new);
        let plan = (*node).ss.ps.plan;
        let econtext = (*node).ss.ps.ps_ExprContext;
        let max_qual = if private.scores.max { max_qual(node) } else { std::ptr::null_mut() };
        let index_only = (!private.index_only.is_empty()).then(|| {
            use crate::scan::plan::IndexOut;
            Box::new(IndexOnly {
                cols: private.index_only.iter().filter_map(|o| if let IndexOut::Column { col, .. } = o { Some(*col) } else { None }).collect(),
                max_attno: private.index_only.iter().map(|o| if let IndexOut::Column { attno, .. } = o { *attno as i32 } else { 0 }).max().unwrap_or(0),
                heap_slot: pg_sys::table_slot_create(heap, &mut (*estate).es_tupleTable),
                vmbuf: pg_sys::InvalidBuffer as pg_sys::Buffer,
                stale: false,
                search: None,
                at: HashMap::new(),
            })
        });
        let inner = Box::into_raw(Box::new(Inner {
            private,
            plan,
            index,
            heap,
            estate,
            econtext,
            exprs,
            types,
            carets,
            fetch,
            mode: None,
            values: None,
            values_cxt: std::ptr::null_mut(), // made at the first rescan (most scans run once)
            desc: None,
            schema: None,
            sources,
            source_descs,
            unknown: BTreeSet::new(),
            arrays: Vec::new(),
            engine_idx: vec![None; n],
            matchers: vec![None; n],
            truths: vec![None; n],
            not_true: vec![false; n],
            stored_at: 0,
            threshold: None,
            accepted: HashSet::new(),
            view: None,
            in_quals: false,
            slot: std::ptr::null_mut(),
            last: None,
            multi_done: None,
            batch: Batch::default(),
            children,
            above,
            scoring: None,
            max_qual,
            counting: None,
            stream: None,
            index_only,
            parallel: None,
            global: false,
        }));
        (*s).inner = inner;
        (*&raw mut SCANS).push((inner, (*estate).es_query_cxt));
        // if the query errors out, End is never called: free our state with the query's memory
        let cb = pg_sys::MemoryContextAlloc((*estate).es_query_cxt, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
        (*cb).func = Some(free_inner);
        (*cb).arg = s.cast();
        pg_sys::MemoryContextRegisterResetCallback((*estate).es_query_cxt, cb);
    }
}

/// The query text: `==>`'s right side, evaluated; None for NULL.
pub(crate) unsafe fn query_text(query: *mut pg_sys::ExprState, econtext: *mut pg_sys::ExprContext) -> Option<String> {
    // SAFETY: an initialized expression and its scan's context.
    unsafe {
        let (datum, isnull) = eval(query, econtext);
        (!isnull).then(|| <&str as FromDatum>::from_polymorphic_datum(datum, false, pg_sys::TEXTOID).unwrap_or("").to_owned())
    }
}

/// Evaluates `e` in `econtext` (through pgrx's guard: it may call a function that raises).
pub(crate) unsafe fn eval(e: *mut pg_sys::ExprState, econtext: *mut pg_sys::ExprContext) -> (pg_sys::Datum, bool) {
    // SAFETY: an initialized expression and its context.
    unsafe {
        let mut isnull = false;
        let f = (*e).evalfunc.expect("an ExprState evaluates");
        let d = pg_sys::ffi::pg_guard_ffi_boundary(|| f(e, econtext, &mut isnull));
        (d, isnull)
    }
}

impl Inner {
    /// custom_exprs evaluated once (a new execution's parameters after a rescan), each copied
    /// into the query's memory so it lives as long as the scan: the query texts and filter
    /// values, never the leaves' indexed expressions, which are evaluated per row.
    unsafe fn values(&mut self) -> &[Option<(pg_sys::Datum, pg_sys::Oid)>] {
        if self.values.is_none() {
            // the leaves' indexed expressions, and the queries of leaves outside the engine's tree
            // (any right side: a column, a volatile function), are evaluated per row
            let leaves = &self.private.tree.leaves;
            let once: BTreeSet<u16> = leaves.iter().filter(|l| l.in_tree).map(|l| l.query).collect();
            let keys: BTreeSet<u16> = leaves.iter().flat_map(|l| [Some(l.key), (!l.in_tree).then_some(l.query)]).flatten().filter(|e| !once.contains(e)).collect();
            // SAFETY: the scan's expressions and contexts.
            let v = unsafe {
                let old = pg_sys::MemoryContextSwitchTo(if self.values_cxt.is_null() { (*self.estate).es_query_cxt } else { self.values_cxt });
                let v = self
                    .exprs
                    .iter()
                    .zip(&self.types)
                    .enumerate()
                    .map(|(i, (&e, &t))| {
                        if keys.contains(&(i as u16)) {
                            return None;
                        }
                        let (d, isnull) = eval(e, self.econtext);
                        (!isnull).then(|| {
                            let (mut len, mut byval) = (0i16, false);
                            pg_sys::get_typlenbyval(t, &mut len, &mut byval);
                            (pg_sys::datumCopy(d, byval, len as i32), t)
                        })
                    })
                    .collect();
                pg_sys::MemoryContextSwitchTo(old);
                v
            };
            self.values = Some(v);
        }
        self.values.as_deref().unwrap()
    }

    /// The descriptor and the engine schema, read once per execution.
    fn desc(&mut self) -> Arc<Descriptor> {
        if self.desc.is_none() {
            // SAFETY: the index, open for the scan.
            let rel = unsafe { PgRelation::from_pg(self.index) };
            let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
            self.schema = Some(crate::descriptor::engine_schema_of(&d));
            self.desc = Some(d);
        }
        self.desc.clone().unwrap()
    }

    /// Source `k`'s descriptor and engine schema (0: the scan's index), read once per execution.
    fn desc_of(&mut self, k: u8) -> (Arc<Descriptor>, Arc<bitbm25::Schema>) {
        if k == 0 {
            let d = self.desc();
            return (d, self.schema.clone().unwrap());
        }
        let k = k as usize - 1;
        if self.source_descs[k].is_none() {
            // SAFETY: the source index, open for the scan.
            let rel = unsafe { PgRelation::from_pg(self.sources[k]) };
            let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
            self.source_descs[k] = Some((d.clone(), crate::descriptor::engine_schema_of(&d)));
        }
        self.source_descs[k].clone().unwrap()
    }

    /// The text of leaf `i`'s query (None: NULL).
    fn query_of(&self, i: usize) -> Option<String> {
        let q = self.private.tree.leaves[i].query as usize;
        // SAFETY: an evaluated text datum.
        self.values.as_ref().unwrap()[q].map(|(d, _)| unsafe { <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID) }.unwrap_or("").to_owned())
    }

    /// The engine field leaf `i` searches, if its target is in the descriptor; a path past the
    /// discovery limits (a plan made before the descriptor filled) raises `json-path-not-indexed`.
    fn field_of(desc: &Descriptor, t: &LeafTarget) -> Option<u16> {
        match t {
            LeafTarget::Field(f) => Some(*f),
            LeafTarget::Path(col, path) => match desc.paths.iter().position(|p| p.column == *col && &p.path == path) {
                Some(i) => Some(desc.path_field(i)),
                None if crate::scan::pred::past_limits(desc, *col, path) => crate::scan::pred::path_not_indexed(path),
                None => None,
            },
        }
    }

    /// Leaves UNKNOWN in every row: NULL query text, or a path the descriptor doesn't hold.
    fn unknown_leaves(&mut self) -> BTreeSet<u16> {
        let descs: Vec<Arc<Descriptor>> = (0..=self.sources.len() as u8).map(|k| self.desc_of(k).0).collect();
        let values = self.values.as_ref().unwrap();
        self.private.tree.leaves.iter().enumerate().filter(|(_, l)| (l.in_tree && values[l.query as usize].is_none()) || Self::field_of(&descs[l.source as usize], &l.target).is_none()).map(|(i, _)| i as u16).collect()
    }

    /// Where errors in leaf `i`'s query text point.
    fn at<'a>(&self, text: &'a str, i: usize) -> EngineAt<'a> {
        // SAFETY: the scan's relations, open.
        let leaf = &self.private.tree.leaves[i];
        let (index, desc) = match leaf.source {
            0 => (self.index, self.desc.clone()),
            k => (self.sources[k as usize - 1], self.source_descs[k as usize - 1].as_ref().map(|d| d.0.clone())),
        };
        // SAFETY: as above.
        let relation = unsafe { Some(((*self.heap).rd_id, (*index).rd_id)) };
        // SAFETY: the scan's executor state, alive while it runs.
        let cursor = unsafe { cursor_position(self.estate, self.carets[leaf.query as usize]) };
        let column = desc.as_ref().and_then(|d| Self::field_of(d, &leaf.target).map(|f| leaf_column(d, f)));
        EngineAt::Query { text, cursor, relation, column }
    }

    /// Leaf `i`'s value for the row in `slot`, tested on the row itself: the indexed expression
    /// evaluated (NULL is UNKNOWN), through the query's Matcher with the field's index analyzer,
    /// its gaps and the row's text value.
    unsafe fn evaluate_leaf(&mut self, i: usize, slot: *mut pg_sys::TupleTableSlot) -> Truth {
        if self.unknown.contains(&(i as u16)) {
            return Truth::Unknown;
        }
        let leaf = self.private.tree.leaves[i].clone();
        let (desc, schema) = self.desc_of(leaf.source);
        if leaf.array {
            // SAFETY: as below.
            return unsafe { self.evaluate_array_leaf(i, slot) };
        }
        let field = Self::field_of(&desc, &leaf.target).expect("a known leaf's field");
        // SAFETY: the scan's expression and context, the row in `slot`.
        let (d, isnull) = unsafe {
            (*self.econtext).ecxt_scantuple = slot;
            eval(self.exprs[leaf.key as usize], self.econtext)
        };
        if isnull {
            return Truth::Unknown;
        }
        if !leaf.in_tree || self.matchers[i].is_none() {
            // an in-tree leaf's query is the scan's, parsed once; another's may depend on the
            // row: evaluated and parsed for this row, never kept
            let text = if leaf.in_tree {
                self.query_of(i).unwrap_or_default()
            } else {
                self.matchers[i] = None;
                // SAFETY: the scan's expression and context, the row in `slot`.
                let (q, qnull) = unsafe { eval(self.exprs[leaf.query as usize], self.econtext) };
                if qnull {
                    return Truth::Unknown;
                }
                // SAFETY: a text datum.
                unsafe { crate::row::text_of(q) }
            };
            let parsed = crate::tinql::parse(&schema.fields[field as usize], &text).and_then(|(q, _)| crate::tinql::matcher(&schema.fields[field as usize], q));
            self.matchers[i] = Some(parsed.unwrap_or_else(|e| raise_engine(e, self.at(&text, i))));
        }
        let f = &schema.fields[field as usize];
        let m = self.matchers[i].as_ref().unwrap();
        // SAFETY: a text or text[] datum of the indexed expression's type.
        let hit = unsafe {
            if self.types[leaf.key as usize] == pg_sys::TEXTARRAYOID {
                let items = crate::row::text_array(d);
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                m.matches_value(&f.analyzer, f.gaps, TextValue::Many(&refs))
            } else {
                m.matches_value(&f.analyzer, f.gaps, TextValue::One(&crate::row::text_of(d)))
            }
        };
        // a row past the builder's position limit (one an earlier version indexed) is refused
        let hit = hit.unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        if hit { Truth::True } else { Truth::False }
    }

    /// An `==> ANY` leaf's value for the row in `slot`: SQL's `= ANY` (`pred::array_value`) over
    /// the Matcher of the OR of its elements; the array is this execution's, or (a volatile one)
    /// evaluated for this row.
    unsafe fn evaluate_array_leaf(&mut self, i: usize, slot: *mut pg_sys::TupleTableSlot) -> Truth {
        use crate::scan::pred::ArrayState;
        let leaf = self.private.tree.leaves[i].clone();
        let (desc, schema) = self.desc_of(leaf.source);
        let field = Self::field_of(&desc, &leaf.target).expect("a known leaf's field");
        // SAFETY: the scan's expressions and context, the row in `slot`.
        unsafe { (*self.econtext).ecxt_scantuple = slot };
        let (state, elems) = match self.arrays.get(i).copied().flatten() {
            Some(s) => (s, None),
            None => {
                // SAFETY: as above.
                let (q, qnull) = unsafe { eval(self.exprs[leaf.query as usize], self.econtext) };
                self.matchers[i] = None;
                // SAFETY: a text[] datum.
                if qnull { (ArrayState::Null, None) } else { unsafe { array_of(q) } }
            }
        };
        if matches!(state, ArrayState::Null | ArrayState::Empty) {
            return crate::scan::pred::array_value(state, false, false);
        }
        // SAFETY: as above.
        let (d, isnull) = unsafe { eval(self.exprs[leaf.key as usize], self.econtext) };
        if isnull {
            return crate::scan::pred::array_value(state, false, true);
        }
        if self.matchers[i].is_none() {
            let elems = match elems {
                Some(e) => e,
                // SAFETY: the execution's evaluated array.
                None => self.values.as_ref().unwrap()[leaf.query as usize].map(|(q, _)| unsafe { array_of(q) }.1.unwrap_or_default()).unwrap_or_default(),
            };
            let f = &schema.fields[field as usize];
            let parsed = elems.iter().map(|e| crate::tinql::parse_element(f, e)).collect::<std::io::Result<Vec<_>>>().and_then(|qs| crate::tinql::matcher(f, bitbm25::Query::Or(qs)));
            self.matchers[i] = Some(parsed.unwrap_or_else(|e| raise_engine(e, EngineAt::Other)));
        }
        let f = &schema.fields[field as usize];
        let m = self.matchers[i].as_ref().unwrap();
        // SAFETY: a text or text[] datum of the indexed expression's type.
        let hit = unsafe {
            if self.types[leaf.key as usize] == pg_sys::TEXTARRAYOID {
                let items = crate::row::text_array(d);
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                m.matches_value(&f.analyzer, f.gaps, TextValue::Many(&refs))
            } else {
                m.matches_value(&f.analyzer, f.gaps, TextValue::One(&crate::row::text_of(d)))
            }
        };
        // a row past the builder's position limit (one an earlier version indexed) is refused
        let hit = hit.unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        crate::scan::pred::array_value(state, hit, false)
    }

    /// Stores the leaves' values for the row just fetched: the engine's for leaves in its tree,
    /// UNKNOWN for unknown leaves, the others evaluated when `leaf` first asks.
    fn store(&mut self, engine: &[Truth]) {
        for (i, t) in self.truths.iter_mut().enumerate() {
            *t = if self.unknown.contains(&(i as u16)) { Some(Truth::Unknown) } else { self.engine_idx[i].and_then(|j| engine.get(j).copied()) };
            // an ANY with a NULL element: not TRUE is UNKNOWN (SQL's = ANY); a NULL field already is
            if *t == Some(Truth::False) && self.arrays.get(i).copied().flatten() == Some(crate::scan::pred::ArrayState::Elements { null_element: true }) {
                *t = Some(Truth::Unknown);
            }
        }
        self.stored_at = STORES.fetch_add(1, Relaxed) + 1;
    }

    /// Stores a multi-source candidate's leaf values (`store`'s rules for unknown leaves and an
    /// ANY with a NULL element) and which leaves are known not TRUE.
    fn store_all(&mut self, truths: Vec<Option<Truth>>, not_true: Vec<bool>) {
        self.truths = truths;
        self.not_true = not_true;
        for (i, t) in self.truths.iter_mut().enumerate() {
            if self.unknown.contains(&(i as u16)) {
                *t = Some(Truth::Unknown);
            }
            if *t == Some(Truth::False) && self.arrays.get(i).copied().flatten() == Some(crate::scan::pred::ArrayState::Elements { null_element: true }) {
                *t = Some(Truth::Unknown);
            }
        }
        self.stored_at = STORES.fetch_add(1, Relaxed) + 1;
    }

    /// A leaf known not TRUE on the row in `slot` (spec "Union"): UNKNOWN if the leaf is unknown
    /// or its indexed expression is NULL on the row, else FALSE; an array leaf by `array_value`.
    unsafe fn not_true_value(&mut self, i: usize, slot: *mut pg_sys::TupleTableSlot) -> Truth {
        if self.unknown.contains(&(i as u16)) {
            return Truth::Unknown;
        }
        let leaf = &self.private.tree.leaves[i];
        match (leaf.array, self.arrays.get(i).copied().flatten()) {
            // an array evaluated per row: the whole test
            // SAFETY: as below.
            (true, None) => unsafe { self.evaluate_array_leaf(i, slot) },
            (array, state) => {
                // SAFETY: the scan's expression and context, the row in `slot`.
                let (_, isnull) = unsafe {
                    (*self.econtext).ecxt_scantuple = slot;
                    eval(self.exprs[leaf.key as usize], self.econtext)
                };
                match state {
                    Some(st) if array => crate::scan::pred::array_value(st, false, isnull),
                    _ if isnull => Truth::Unknown,
                    _ => Truth::False,
                }
            }
        }
    }

    /// Drops the current row's score and leaf values: it was returned, or failed its quals.
    fn forget_row(&mut self) {
        self.last = None;
        self.truths.iter_mut().for_each(|t| *t = None);
        self.not_true.iter_mut().for_each(|t| *t = false);
        self.in_quals = false;
    }

    /// `search`, counting if the scan counts.
    fn count_search(&self, search: Search) -> Search {
        match &self.counting {
            Some(c) => c.search(search),
            None => search,
        }
    }

    /// The scan's view's pending rows, searched, counted if the scan counts.
    fn count_pending(&self) {
        if let (Some(c), Some(v)) = (&self.counting, &self.view) {
            c.pending(v);
        }
    }

    /// Whether the scan's quals call `leaf()`: a leaf left in them (not implied).
    fn leaves_in_quals(&self) -> bool {
        self.private.tree.leaves.len() > self.private.tree.implied.len()
    }

    /// The statistics a search of `index` (this scan's or another source's) with `pred` scores
    /// with, given its own parts' (`own`): under global partition statistics (`global`, C3) every
    /// leaf partition's summed (`scale::global_stats`), else `own`.
    unsafe fn stats_for(&self, index: pg_sys::Relation, desc: &Descriptor, pred: &bitbm25::Pred, own: bitbm25::CollectionStats) -> bitbm25::CollectionStats {
        if !self.global {
            return own;
        }
        // SAFETY: the scan's open index and executor state.
        unsafe { crate::scale::global_stats(self.estate, self.private.parent, index, desc, pred, &own) }
    }

    /// `search` (of `index` with `pred`) scoring with every leaf partition's statistics (`global`
    /// only): its own parts' statistics read by `own`, the rest gathered.
    unsafe fn with_global(&self, search: Search, index: pg_sys::Relation, desc: &Descriptor, pred: &bitbm25::Pred, own: impl FnOnce(&Search) -> bitbm25::CollectionStats) -> Search {
        let mine = own(&search);
        // SAFETY: as `stats_for`.
        let all = unsafe { self.stats_for(index, desc, pred, mine) };
        search.with_stats(all)
    }
}

/// Whether `node` (a row scan's) scores with every partition's statistics this execution (C3):
/// EXPLAIN ANALYZE's `Partition Statistics: global`.
pub(crate) unsafe fn global_statistics(node: *mut pg_sys::CustomScanState) -> bool {
    // SAFETY: a scan node of ours, as `counters_of`.
    unsafe { std::ptr::eq((*node).methods, &raw const EXEC_METHODS) && (*node.cast::<ScanState>()).inner.as_ref().is_some_and(|i| i.global) }
}

/// Up to `n` rows from `c` into the batch: with a read stream, only those `c` holds (a
/// read-ahead never forces a refill).
#[inline(always)]
fn take_batch<R: Rows>(c: &mut R, b: &mut Batch, mut n: usize, stream: bool, want_leaves: bool) {
    if stream {
        n = n.min(c.buffered().max(1));
    }
    while b.rows.len() < n {
        pgrx::check_for_interrupts();
        let Some(h) = c.next_row() else { break };
        let (id, score) = h.unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        let leaves = if want_leaves { c.leaves().to_vec() } else { Vec::new() };
        b.rows.push(BatchRow { id, score, leaves, at: c.row(), from_index: false });
    }
    #[cfg(any(test, feature = "pg_test"))]
    CURSOR_PASSES.store(c.passes() as u64, Relaxed);
}

impl Inner {
    /// Takes the next batch from the ordered cursor and reads its pages ahead; false when the
    /// cursor has no more rows. (Once a batch: kept out of `next`, whose every row of every mode
    /// it would otherwise slow, inlined there: +1.3% on an unordered scan's count.)
    #[inline(never)]
    unsafe fn refill(&mut self, want_leaves: bool) -> bool {
        let b = &mut self.batch;
        if b.distance == 0 {
            (b.distance, b.cap, b.taken, b.passed) = (1, crate::scan::cost::batch_cap(), 0, 0);
        }
        b.rows.clear();
        b.pos = 0;
        let n = b.distance.min(b.wanted(self.private.k, self.private.first));
        let stream = self.stream.is_some();
        match &mut self.mode {
            Some(Mode::Ordered(c)) => take_batch(c, b, n, stream, want_leaves),
            Some(Mode::Merged(m)) => take_batch(&mut **m, b, n, stream, want_leaves),
            _ => unreachable!("an ordered scan"),
        }
        b.taken += b.rows.len();
        if let Some(io) = self.index_only.as_deref_mut().filter(|io| !io.stale) {
            // the batch's bits, then the generation once (R9)
            let mut any = false;
            for r in &mut b.rows {
                // SAFETY: our open heap.
                r.from_index = r.at.is_some() && unsafe { io.all_visible(self.heap, r.id) };
                any |= r.from_index;
            }
            // SAFETY: our open index.
            if any && !unsafe { io.generation_holds(self.index, self.view.as_ref().expect("an open view").generation) } {
                b.rows.iter_mut().for_each(|r| r.from_index = false);
            }
        }
        if let Some(hs) = &mut self.stream {
            // the stream reads the batch's blocks ahead of its rows, its window doubling from
            // batch to batch up to `effective_io_concurrency`, the heap's tablespace's where it
            // sets one, as Postgres's own read-ahead (none: one row at a time)
            // SAFETY: our open stream, every buffer of the last batch fetched.
            unsafe { hs.restart() };
            hs.queue(b.rows.iter().filter(|r| !r.from_index).map(|r| r.id));
            // SAFETY: our open heap's tablespace, its settings read through the cache.
            let most = unsafe { pg_sys::get_tablespace_io_concurrency((*(*self.heap).rd_rel).reltablespace) };
            b.distance = b.distance.saturating_mul(2).min(most.max(1) as usize);
        } else if b.rows.len() > 1 {
            // SAFETY: our open heap.
            unsafe { self.read_ahead() };
        }
        !self.batch.rows.is_empty()
    }

    /// Index-only output (A6): the scan's virtual slot holds row `id`'s columns, the engine's at
    /// `from_index` (its location) or, with none, the heap slot's (the row fetched there); its
    /// `ctid` column and TID are the row's id (the one its score is found by) or the fetched
    /// version's. Values are built in the per-tuple memory ExecScan resets.
    unsafe fn fill_index_only(&mut self, slot: *mut pg_sys::TupleTableSlot, id: u64, from_index: Option<bitbm25::RowAt>) {
        use crate::scan::plan::IndexOut;
        let io = self.index_only.as_deref().expect("index-only output");
        // SAFETY: the scan's slot, its descriptor `custom_scan_tlist`'s (one column per output);
        // the heap slot holds the row fetched last, pinned while it does.
        unsafe {
            pg_sys::ExecClearTuple(slot);
            let old = pg_sys::MemoryContextSwitchTo((*self.econtext).ecxt_per_tuple_memory);
            let tid_at = &raw mut (*slot).tts_tid;
            let tid = if let Some(at) = from_index {
                let got = match &self.mode {
                    Some(Mode::Ordered(c)) => c.values_at(at, &io.cols),
                    _ => io.search.as_ref().expect("a heap-order scan's search").values_at(at, &io.cols),
                };
                let values = got.unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
                let mut v = values.iter();
                for (i, o) in self.private.index_only.iter().enumerate() {
                    let (d, null) = match o {
                        IndexOut::Column { ty, .. } => crate::scan::agg::datum_of(*ty, v.next().expect("a value per column")),
                        IndexOut::Tid => (pg_sys::Datum::from(tid_at), false),
                    };
                    *(*slot).tts_values.add(i) = d;
                    *(*slot).tts_isnull.add(i) = null;
                }
                unpack(id)
            } else {
                let h = io.heap_slot;
                if (*h).tts_nvalid < io.max_attno as i16 {
                    pg_sys::slot_getsomeattrs_int(h, io.max_attno);
                }
                for (i, o) in self.private.index_only.iter().enumerate() {
                    let (d, null) = match o {
                        IndexOut::Column { attno, .. } => (*(*h).tts_values.add(*attno as usize - 1), *(*h).tts_isnull.add(*attno as usize - 1)),
                        IndexOut::Tid => (pg_sys::Datum::from(tid_at), false),
                    };
                    *(*slot).tts_values.add(i) = d;
                    *(*slot).tts_isnull.add(i) = null;
                }
                (*h).tts_tid
            };
            pg_sys::MemoryContextSwitchTo(old);
            pg_sys::ExecStoreVirtualTuple(slot);
            (*slot).tts_tid = tid;
            (*slot).tts_tableOid = (*self.heap).rd_id;
        }
    }

    /// The ordered scan's next row from its batch (refilled when spent): id, score, leaves and
    /// where the cursor found it, and whether it comes from the index (A6); None when the cursor has
    /// no more rows.
    unsafe fn next_batched(&mut self, want_leaves: bool) -> Option<(u64, f32, Vec<Truth>, Option<bitbm25::RowAt>, bool)> {
        // SAFETY: our open heap (`refill` reads its pages).
        if self.batch.pos == self.batch.rows.len() && !unsafe { self.refill(want_leaves) } {
            return None;
        }
        let r = &mut self.batch.rows[self.batch.pos];
        self.batch.pos += 1;
        Some((r.id, r.score, std::mem::take(&mut r.leaves), r.at, r.from_index))
    }

    /// Reads the batch's heap pages into shared buffers in block order, each page once, each read
    /// from storage moving the look-ahead distance. (An id is its chain root's page: a HOT chain
    /// stays on its page.)
    unsafe fn read_ahead(&mut self) {
        let b = &mut self.batch;
        #[cfg(any(test, feature = "pg_test"))]
        fetched_ahead(None);
        let mut ids: Vec<u64> = b.rows.iter().filter(|r| !r.from_index).map(|r| r.id).collect();
        ids.sort_unstable();
        let mut last = None;
        for id in ids {
            pgrx::check_for_interrupts();
            #[cfg(any(test, feature = "pg_test"))]
            fetched_ahead(Some(id));
            let block = (id >> 16) as pg_sys::BlockNumber;
            if last.replace(block) == Some(block) {
                continue;
            }
            let read = blocks_read();
            // SAFETY: our open heap; the buffer is released at once.
            unsafe {
                let buf = pg_sys::ReadBufferExtended(self.heap, pg_sys::ForkNumber::MAIN_FORKNUM, block, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
                pg_sys::ReleaseBuffer(buf);
            }
            b.look_ahead(blocks_read() > read);
        }
    }
}

/// Tests: the ids whose pages ordered scans read ahead, in read order, a list per batch (and a
/// cancel set to arrive).
#[cfg(any(test, feature = "pg_test"))]
static FETCH_LOG: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::new());
#[cfg(any(test, feature = "pg_test"))]
static CANCEL_AT: AtomicU64 = AtomicU64::new(0);
/// Tests: the rows ordered scans fetched with no page read ahead (batches of one).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static FETCHED_LATER: AtomicU64 = AtomicU64::new(0);
/// Tests: the last engine cursor's ranking passes so far (an ordered scan's at each refill, an
/// unordered one's once it has read every match).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static CURSOR_PASSES: AtomicU64 = AtomicU64::new(0);

/// Tests: the fetch log since the last call (and no cancel set).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn take_fetch_log() -> Vec<Vec<u64>> {
    CANCEL_AT.store(0, Relaxed);
    std::mem::take(&mut *FETCH_LOG.lock().unwrap())
}

/// Tests: a cancel arrives at the `n`th row read ahead from the last `take_fetch_log`; a row after
/// it panics.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn cancel_at_fetch(n: u64) {
    CANCEL_AT.store(n, Relaxed);
}

#[cfg(any(test, feature = "pg_test"))]
fn fetched_ahead(id: Option<u64>) {
    let mut log = FETCH_LOG.lock().unwrap();
    let Some(id) = id else { return log.push(Vec::new()) }; // a batch begins
    log.last_mut().expect("a batch").push(id);
    let n = log.iter().map(Vec::len).sum::<usize>() as u64;
    match CANCEL_AT.load(Relaxed) {
        0 => {}
        // SAFETY: this backend's own flags, as the SIGINT handler sets them.
        at if n == at => unsafe { (pg_sys::QueryCancelPending, pg_sys::InterruptPending) = (1, 1) },
        at if n > at => panic!("a batch fetch ran past a pending cancel"),
        _ => {}
    }
}

impl Scoring {
    fn new(rescore: Option<bitbm25::Rescore>, own_is_policy: bool, rescore_own: bool, variants: Vec<(Option<f64>, Option<f64>)>, fields: Vec<(u16, u16)>) -> Scoring {
        let current = vec![None; variants.len()];
        Scoring { rescore, own_is_policy, rescore_own, own_pending: false, variants, fields, truths: Vec::new(), at: None, located: None, current, above: HashMap::new(), max: None, max_from: None, explain: None }
    }
}

impl Inner {
    /// The scoring calls' options this execution (`Scores::resolve`), an expression's value
    /// among the scan's custom_exprs evaluated once (`values`), of the option's type.
    unsafe fn resolve(&mut self) -> crate::scan::variants::Resolved {
        // SAFETY: the scan's heap and executor state.
        unsafe {
            let name = pg_sys::get_rel_name((*self.heap).rd_id);
            let table = if name.is_null() { String::new() } else { std::ffi::CStr::from_ptr(name).to_string_lossy().into_owned() };
            let base = self.private.scores.base as usize;
            let values = if self.exprs.len() > base { self.values()[base..].to_vec() } else { Vec::new() };
            self.private.scores.resolve(&table, &mut |i, typ| {
                let (d, t) = values.get(i as usize).copied().unwrap_or_else(|| pgrx::error!("bitbm25: score option expression {i} is not in the plan"))?;
                if t != typ {
                    let name = |t| std::ffi::CStr::from_ptr(pg_sys::format_type_be(t)).to_string_lossy().into_owned();
                    pgrx::ereport!(PgLogLevel::ERROR, PgSqlErrorCode::ERRCODE_DATATYPE_MISMATCH, format!("a score option's value is of type {}, not {}", name(t), name(typ)));
                }
                Some(d)
            })
        }
    }

    /// The execution's Scoring: the policy's `Rescore` over `search` (the scan's, before any
    /// elision) when there is a policy or a variant, the fields a row's text is read from, and
    /// whether the scan's own score is the policy's (`matcher`: its own score is rescored).
    fn scoring_for(&mut self, r: crate::scan::variants::Resolved, search: &Search, desc: &Descriptor, schema: &bitbm25::Schema, matcher: bool) -> Scoring {
        let stop_words = if r.dense_ratio.is_some() {
            // SAFETY: the scan's index, open while it runs.
            crate::options::score_stop_words(&unsafe { PgRelation::from_pg(self.index) })
        } else {
            Vec::new()
        };
        let policy = bitbm25::Policy { dense_ratio: r.dense_ratio.map(f64::from), stop_words, edit: r.edit };
        let default = policy == bitbm25::Policy::default();
        let drives = policy.dense_ratio.is_some() && policy.edit.is_none();
        let tree = &self.private.tree;
        let rescore = (!default || !r.variants.is_empty() || r.explain).then(|| {
            let pinned = pinned_terms(tree, &self.engine_idx, self.values.as_ref().unwrap(), desc, schema);
            bitbm25::Rescore::new(search, schema, &policy, &pinned).unwrap_or_else(|e| raise_engine(e, EngineAt::Other))
        });
        let mut fields: Vec<(u16, u16)> = Vec::new();
        for (i, l) in tree.leaves.iter().enumerate() {
            if l.source == 0 && self.engine_idx.get(i).copied().flatten().is_some() {
                if let Some(f) = Self::field_of(desc, &l.target).filter(|f| !fields.iter().any(|x| x.0 == *f)) {
                    fields.push((f, l.key));
                }
            }
        }
        let mut s = Scoring::new(rescore, !matcher && (default || drives), matcher && !default, r.variants, fields);
        if r.explain {
            // SAFETY: the scan's index, open while it runs.
            let index = unsafe { PgRelation::from_pg(self.index) };
            let names = crate::functions::field_names(&index, desc);
            // a matcher's own score is the policy's: the default's, or rescored (`rescore_own`)
            let own = matcher || default || drives;
            // a partition or inheritance child read through its parent: the parent's policies
            // SAFETY: the scan's heap, open while it runs.
            let hidden = crate::scan::cost::rls_restricts(unsafe { (*self.heap).rd_id }, self.private.parent);
            s.explain = Some(Box::new(Explaining { own, hidden, names, queries: Vec::new(), current: None, above: HashMap::new() }));
        }
        s
    }

    /// The row in `slot`: each scored field's value, its indexed expression evaluated with the
    /// row as the scan tuple, in memory `cxt`.
    unsafe fn row_texts(&self, fields: &[(u16, u16)], slot: *mut pg_sys::TupleTableSlot, cxt: pg_sys::MemoryContext) -> Vec<(u16, RowText)> {
        // SAFETY: the scan's expressions and context; a row of the scan's heap in `slot`.
        unsafe {
            let saved = (*self.econtext).ecxt_scantuple;
            (*self.econtext).ecxt_scantuple = slot;
            let old = pg_sys::MemoryContextSwitchTo(cxt);
            let out = fields
                .iter()
                .map(|&(f, key)| {
                    let (d, isnull) = eval(self.exprs[key as usize], self.econtext);
                    let t = if isnull {
                        RowText::Null
                    } else if self.types[key as usize] == pg_sys::TEXTARRAYOID {
                        RowText::Many(crate::row::text_array(d))
                    } else {
                        RowText::One(crate::row::text_of(d))
                    };
                    (f, t)
                })
                .collect();
            pg_sys::MemoryContextSwitchTo(old);
            (*self.econtext).ecxt_scantuple = saved;
            out
        }
    }

    /// The current row (in `slot`, its engine leaves stored) under the policy with `k1`, `b`.
    /// A row the index holds (`at`) is read from it, its text never analyzed.
    unsafe fn rescore_row(&self, slot: *mut pg_sys::TupleTableSlot, k1: Option<f64>, b: Option<f64>, cxt: pg_sys::MemoryContext) -> f32 {
        let s = self.scoring.as_deref().expect("a scoring scan");
        let r = s.rescore.as_ref().expect("a policy or a variant");
        if let Some(at) = s.at {
            return r.score_at(&s.truths, at, k1, b).unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        }
        #[cfg(any(test, feature = "pg_test"))]
        TEXT_RESCORES.fetch_add(1, Relaxed);
        // SAFETY: as `row_texts`.
        let texts = unsafe { self.row_texts(&s.fields, slot, cxt) };
        rescore_with(r, &s.truths, &texts, k1, b)
    }

    /// Variant `v` of the row the scan returned last (scored once).
    unsafe fn variant(&mut self, v: usize) -> Option<f32> {
        let s = self.scoring.as_deref().expect("a scoring scan");
        if let Some(x) = s.current[v] {
            return x;
        }
        let (k1, b) = s.variants[v];
        if k1.is_none() && b.is_none() && s.own_is_policy {
            // options evaluated to the fields' own: the scan's own score, as planning binds a
            // constant's (`score_bound`)
            return self.last.and_then(|l| l.1);
        }
        // SAFETY: the scan's slot holds the row it returned last; the scan's per-row memory.
        let x = Some(unsafe { self.rescore_row(self.slot, k1, b, (*self.econtext).ecxt_per_tuple_memory) });
        self.scoring.as_deref_mut().unwrap().current[v] = Some(x);
        x
    }

    /// `explain_score` of the row the scan returned last (explained once): the policy with the
    /// fields' own `k1` and `b`; its `value` the row's score (the scan's own when that is the
    /// policy's), `sum` the f64 reference.
    unsafe fn explain_row(&mut self) -> serde_json::Value {
        if self.scoring.as_ref().and_then(|s| s.explain.as_ref()).is_some_and(|x| x.current.is_none() && x.own) {
            self.resolve_own();
        }
        let s = self.scoring.as_deref().expect("a scoring scan");
        let x = s.explain.as_deref().expect("an explaining scan");
        if let Some(v) = &x.current {
            return v.clone();
        }
        let r = s.rescore.as_ref().expect("explain_score's rescore");
        let e = match s.at {
            Some(at) => r.explain_at(&s.truths, at, None, None),
            None => {
                // SAFETY: the scan's slot holds the row it returned last; the scan's per-row memory.
                let texts = unsafe { self.row_texts(&s.fields, self.slot, (*self.econtext).ecxt_per_tuple_memory) };
                with_text(&texts, |t| r.explain(&s.truths, t, None, None))
            }
        }
        .unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        let value = match self.last {
            Some((_, Some(own))) if x.own => own,
            _ => e.value,
        };
        let v = explain_json(&e, value, x);
        self.scoring.as_deref_mut().unwrap().explain.as_deref_mut().unwrap().current = Some(v.clone());
        v
    }

    /// Keeps the variants (and explanation) of the row that just passed the quals by its TID, for
    /// calls above the scan (a Sort's, a Limit's) to read.
    fn keep_variants(&mut self) {
        let Some((id, score)) = self.last else { return };
        let n = self.scoring.as_ref().map_or(0, |s| s.variants.len());
        // SAFETY: the scan's slot holds the row it returned last.
        let vals: Vec<Option<f32>> = (0..n).map(|v| if score.is_some() { unsafe { self.variant(v) } } else { None }).collect();
        self.scoring.as_deref_mut().unwrap().above.insert(id, vals);
        if score.is_some() && self.scoring.as_ref().is_some_and(|s| s.explain.is_some()) {
            // SAFETY: as above.
            let v = unsafe { self.explain_row() };
            self.scoring.as_deref_mut().unwrap().explain.as_deref_mut().unwrap().above.insert(id, v);
        }
    }

    /// The policy's own score of the row returned last, for a matcher scan under a policy: its
    /// first reading rescores it. Every reading follows the security quals (a scoring call isn't
    /// leakproof), so no index expression runs on a row they reject.
    fn resolve_own(&mut self) {
        if !self.scoring.as_ref().is_some_and(|s| s.own_pending) {
            return;
        }
        self.scoring.as_deref_mut().unwrap().own_pending = false;
        if let Some((id, Some(_))) = self.last {
            // SAFETY: the scan's slot holds the row it returned last; the scan's per-row memory.
            let x = unsafe { self.rescore_row(self.slot, None, None, (*self.econtext).ecxt_per_tuple_memory) };
            self.last = Some((id, Some(x)));
        }
    }

    /// Whether the candidate in `slot` (its engine leaves, the scan's own score) is a row the
    /// query could return: the scan's quals as ExecScan applies them to a row it returns (the
    /// plan's order, security quals first; `max_qual`), in `econtext`, the scan's current row put
    /// back after. If it is, its score under the policy (`rescore`: rescored, only now).
    unsafe fn counted(&mut self, econtext: *mut pg_sys::ExprContext, slot: *mut pg_sys::TupleTableSlot, own: f32, leaves: &[Truth], at: Option<bitbm25::RowAt>, rescore: bool) -> Option<f32> {
        // SAFETY: the scan's executor state; a row of its heap in `slot`.
        unsafe {
            let saved = (self.econtext, self.slot, self.in_quals, self.last, self.truths.clone(), self.stored_at);
            let s = self.scoring.as_deref_mut().expect("a scoring scan");
            let n = s.variants.len();
            let explained = s.explain.as_deref_mut().and_then(|x| x.current.take());
            let saved_s = (std::mem::replace(&mut s.truths, leaves.to_vec()), std::mem::replace(&mut s.current, vec![None; n]), s.own_pending, std::mem::replace(&mut s.at, at));
            s.own_pending = s.rescore_own;
            self.store(leaves);
            (self.econtext, self.slot, self.in_quals, self.last) = (econtext, slot, true, Some((pack((*slot).tts_tid), Some(own))));
            (*econtext).ecxt_scantuple = slot;
            let pass = self.max_qual.is_null() || {
                let old = pg_sys::MemoryContextSwitchTo((*econtext).ecxt_per_tuple_memory);
                let (d, isnull) = eval(self.max_qual, econtext);
                pg_sys::MemoryContextSwitchTo(old);
                !isnull && d.value() != 0
            };
            let x = pass.then(|| if rescore { self.rescore_row(slot, None, None, (*econtext).ecxt_per_tuple_memory) } else { own });
            (self.econtext, self.slot, self.in_quals, self.last, self.truths, self.stored_at) = saved;
            let s = self.scoring.as_deref_mut().unwrap();
            (s.truths, s.current, s.own_pending, s.at) = saved_s;
            if let Some(x) = s.explain.as_deref_mut() {
                x.current = explained;
            }
            x
        }
    }

    /// `max_score` (spec): the highest score of the policy (the fields' own `k1`, `b`) among the
    /// rows the query could return: each candidate the snapshot sees, fetched as the scan fetches
    /// it, that passes the scan's quals (`counted`: row-level security's first; every qual but
    /// one reading `max_score` itself); None without one. Best first over the search when its
    /// score is the policy's, else every candidate.
    unsafe fn compute_max(&mut self) -> Option<f32> {
        // SAFETY: the scan's heap, snapshot and executor state, open while it runs.
        unsafe {
            let s = self.scoring.as_deref_mut().expect("a scoring scan");
            let from = s.max_from.take().unwrap_or_else(|| unbound("bitbm25.max_score"));
            let (own_is_policy, rescore_own) = (s.own_is_policy, s.rescore_own);
            let heap = self.heap;
            let snapshot = (*self.estate).es_snapshot;
            fn raise<T>(e: std::io::Error) -> T {
                raise_engine(e, EngineAt::Other)
            }
            let old = pg_sys::MemoryContextSwitchTo((*self.estate).es_query_cxt);
            let econtext = pg_sys::CreateExprContext(self.estate);
            let slot = pg_sys::table_slot_create(heap, std::ptr::null_mut());
            pg_sys::MemoryContextSwitchTo(old);
            let saved_truths = std::mem::take(&mut self.scoring.as_deref_mut().unwrap().truths);
            let mut best: Option<f32> = None;
            match from {
                MaxFrom::Search(search) => {
                    // the scan's own score is the policy's: best first, the first row counted;
                    // else (a term-edit policy) every candidate counted is rescored
                    let fetch = (*(*heap).rd_tableam).index_fetch_begin.expect("heap AM fetches")(heap);
                    let fetch_tuple = (*(*heap).rd_tableam).index_fetch_tuple.expect("heap AM fetches");
                    let mut c = if own_is_policy { search.order(vec![bitbm25::SortKey::Score]).unwrap_or_else(raise).cursor() } else { search.cursor() };
                    while let Some(h) = c.next() {
                        pgrx::check_for_interrupts();
                        let (id, score) = h.unwrap_or_else(raise);
                        let (mut tid, mut call_again, mut all_dead) = (unpack(id), false, false);
                        if !pg_sys::ffi::pg_guard_ffi_boundary(|| fetch_tuple(fetch, &mut tid, snapshot, slot, &mut call_again, &mut all_dead)) {
                            continue;
                        }
                        let leaves = c.leaves().to_vec();
                        let x = self.counted(econtext, slot, score, &leaves, c.row(), !own_is_policy);
                        pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                        if let Some(x) = x {
                            best = Some(best.map_or(x, |b| b.max(x)));
                            if own_is_policy {
                                break;
                            }
                        }
                    }
                    (*(*heap).rd_tableam).index_fetch_end.expect("heap AM fetches")(fetch);
                }
                MaxFrom::Batches(srcs, tree) => {
                    // the matcher's rows (the snapshot's), as the scan returns them
                    let fetch_version = (*(*heap).rd_tableam).tuple_fetch_row_version.expect("heap AM fetches versions");
                    let mut b = crate::scan::matcher::Batches::new(heap, self.estate, srcs, tree);
                    while let Some((id, score, leaves)) = b.next() {
                        let mut tid = unpack(id);
                        if !pg_sys::ffi::pg_guard_ffi_boundary(|| fetch_version(heap, &mut tid, snapshot, slot)) {
                            continue;
                        }
                        let x = self.counted(econtext, slot, score, &leaves, None, rescore_own);
                        pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                        if let Some(x) = x {
                            best = Some(best.map_or(x, |b| b.max(x)));
                        }
                    }
                    b.close();
                }
            }
            self.scoring.as_deref_mut().unwrap().truths = saved_truths;
            pg_sys::ExecDropSingleTupleTableSlot(slot);
            pg_sys::FreeExprContext(econtext, true);
            best
        }
    }
}

/// The scan's quals as `max_score` applies them to a candidate: every qual but one that reads
/// `max_score` itself (it can't decide its own rows), in the plan's order (security quals first);
/// the node's own when none does.
unsafe fn max_qual(node: *mut pg_sys::CustomScanState) -> *mut pg_sys::ExprState {
    #[pg_guard]
    unsafe extern "C-unwind" fn reads(n: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
        // SAFETY: a plan expression; `cx` the function's oid.
        unsafe {
            if n.is_null() {
                return false;
            }
            if (*n).type_ == pg_sys::NodeTag::T_FuncExpr && (*n.cast::<pg_sys::FuncExpr>()).funcid == *cx.cast::<pg_sys::Oid>() {
                return true;
            }
            pg_sys::expression_tree_walker_impl(n, Some(reads), cx)
        }
    }
    // SAFETY: our node during ExecInitNode, its quals initialized.
    unsafe {
        let ps = &raw mut (*node).ss.ps;
        let Some(mut f) = crate::scan::max_score_bound_function() else { return (*ps).qual };
        let quals = pgrx::PgList::<pg_sys::Node>::from_pg((*(*ps).plan).qual);
        let kept: Vec<*mut pg_sys::Node> = quals.iter_ptr().filter(|&q| !reads(q, (&raw mut f).cast())).collect();
        if kept.len() == quals.len() {
            return (*ps).qual;
        }
        let mut list = pgrx::PgList::<pg_sys::Node>::new();
        for q in kept {
            list.push(q);
        }
        pg_sys::ExecInitQual(list.into_pg(), ps)
    }
}

/// The engine's predicate for `tree` under `desc` (`schema` its engine schema), with `values` the
/// evaluated custom_exprs: unknown leaves (NULL query text among the engine's, or a jsonb path
/// the descriptor doesn't hold) False with a NOT above them, impure typed jsonb filters True, every
/// residual True. Returns it with the unknown leaves and each leaf's index among the engine's.
/// Each engine leaf's text is parsed here first, so that an error points into its own text
/// (`carets`: each custom_exprs' location in `estate`'s source text).
pub(crate) fn engine_pred(
    tree: &crate::scan::pred::Tree,
    values: &[Option<(pg_sys::Datum, pg_sys::Oid)>],
    desc: &Descriptor,
    schema: &bitbm25::Schema,
    impure: &BTreeSet<u16>,
    carets: &[i32],
    estate: *mut pg_sys::EState,
    relation: Option<(pg_sys::Oid, pg_sys::Oid)>,
    only: Option<u8>,
) -> (bitbm25::Pred, BTreeSet<u16>, Vec<Option<usize>>, LeafTexts) {
    let text_of = |i: usize| {
        // SAFETY: an evaluated text datum.
        values[tree.leaves[i].query as usize].map(|(d, _)| unsafe { <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID) }.unwrap_or("").to_owned())
    };
    // (`only`: a multi-source plan's search of one source, whose descriptor holds only its leaves)
    let unknown: BTreeSet<u16> = tree.leaves.iter().enumerate().filter(|(_, l)| only.is_none_or(|k| l.source == k)).filter(|(_, l)| (l.in_tree && values[l.query as usize].is_none()) || Inner::field_of(desc, &l.target).is_none()).map(|(i, _)| i as u16).collect();
    let empty: BTreeSet<u16> = (0..tree.leaves.len() as u16).filter(|&i| array_state(tree, values, i as usize) == Some(crate::scan::pred::ArrayState::Empty)).collect();
    let null_elem: BTreeSet<u16> = (0..tree.leaves.len() as u16).filter(|&i| array_state(tree, values, i as usize) == Some(crate::scan::pred::ArrayState::Elements { null_element: true })).collect();
    let cand = tree.pred.candidate_with(impure, &unknown, &empty, &null_elem);
    let engine_idx = tree.engine_leaf_indexes(&cand);
    let mut texts = LeafTexts { texts: vec![(String::new(), -1, LeafColumn::Json); engine_idx.iter().flatten().count()], estate, relation };
    for (i, l) in tree.leaves.iter().enumerate() {
        if let Some(j) = engine_idx[i] {
            let field = Inner::field_of(desc, &l.target).unwrap();
            let column = leaf_column(desc, field);
            // an ANY's elements, each parsed alone (`^=c` is the whole leaf's, refused there)
            let (text, parsed) = match l.array {
                true => {
                    // SAFETY: an evaluated text[] datum.
                    let elems = values[l.query as usize].map(|(d, _)| unsafe { crate::row::text_array(d) }).unwrap_or_default();
                    let bad = elems.iter().find_map(|e| crate::tinql::parse_element(&schema.fields[field as usize], e).err().map(|err| (e.clone(), err)));
                    match bad {
                        Some((e, err)) => (e, Err(err)),
                        None => (elems.join(" | "), Ok(())),
                    }
                }
                false => {
                    let text = text_of(i).unwrap_or_default();
                    let r = crate::tinql::parse(&schema.fields[field as usize], &text).map(drop);
                    (text, r)
                }
            };
            if let Err(e) = parsed {
                // SAFETY: the caller's executor state.
                let cursor = unsafe { cursor_position(estate, carets[l.query as usize]) };
                raise_engine(e, EngineAt::Query { text: &text, cursor, relation, column: Some(column) });
            }
            texts.texts[j] = (text, carets[l.query as usize], column);
        }
    }
    let field_of = |t: &LeafTarget| Inner::field_of(desc, t);
    let inputs = crate::scan::pred::Inputs { values, desc, field_of: &field_of, fields: &schema.fields };
    let pred = crate::scan::pred::to_engine(&cand, tree, &inputs).unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
    (pred, unknown, engine_idx, texts)
}

/// A text[] datum's state and its non-NULL elements.
unsafe fn array_of(d: pg_sys::Datum) -> (crate::scan::pred::ArrayState, Option<Vec<String>>) {
    use crate::scan::pred::ArrayState;
    // SAFETY: a non-NULL text[] datum.
    let a = unsafe { pgrx::Array::<&str>::from_polymorphic_datum(d, false, pg_sys::TEXTARRAYOID) };
    let Some(a) = a else { return (ArrayState::Null, None) };
    let all: Vec<Option<&str>> = a.iter().collect();
    let state = if all.is_empty() { ArrayState::Empty } else { ArrayState::Elements { null_element: all.iter().any(Option::is_none) } };
    (state, Some(all.into_iter().flatten().map(str::to_owned).collect()))
}

/// Leaf `i`'s array this execution, if it is an `==> ANY` leaf whose array is evaluated once.
fn array_state(tree: &crate::scan::pred::Tree, values: &[Option<(pg_sys::Datum, pg_sys::Oid)>], i: usize) -> Option<crate::scan::pred::ArrayState> {
    let l = &tree.leaves[i];
    if !l.array || !l.in_tree {
        return None;
    }
    Some(match values[l.query as usize] {
        None => crate::scan::pred::ArrayState::Null,
        // SAFETY: an evaluated text[] datum.
        Some((d, _)) => unsafe { array_of(d) }.0,
    })
}

/// The index column field `f` of `desc` comes from, for the positions HINT.
pub(crate) fn leaf_column(desc: &Descriptor, f: u16) -> LeafColumn {
    desc.base.fields.get(f as usize).map_or(LeafColumn::Json, |fd| LeafColumn::Text(fd.column))
}

/// The engine leaves' query texts, caret locations and columns, by the engine's leaf number
/// (`("leaf", n)` in its errors), to raise an error found while a search is built at its leaf's
/// text.
pub(crate) struct LeafTexts {
    texts: Vec<(String, i32, LeafColumn)>,
    estate: *mut pg_sys::EState,
    relation: Option<(pg_sys::Oid, pg_sys::Oid)>,
}

impl LeafTexts {
    /// Raises `e` at the leaf it names (caret, CONTEXT, index), else as `EngineAt::Other`.
    pub(crate) fn raise(&self, e: std::io::Error) -> ! {
        match crate::diag::query_leaf(&e).and_then(|n| self.texts.get(n)) {
            Some((text, location, column)) => {
                // SAFETY: the executor state of the scan that built the search, still running.
                let cursor = unsafe { cursor_position(self.estate, *location) };
                raise_engine(e, EngineAt::Query { text, cursor, relation: self.relation, column: Some(*column) })
            }
            None => raise_engine(e, EngineAt::Other),
        }
    }
}

/// An ordered scan's first cursor refill: the rows the plan expects to read under its LIMIT
/// (`Private::first`), else the engine's 10.
fn first_refill(p: &Private) -> usize {
    if p.first > 0 { p.first as usize } else { 10 }
}

/// The plain case's mode, as before the tree: best first by score (the cursor ranking `first` rows
/// first), or every match in heap order (with its score when the query uses scores: ranked in one
/// pass).
fn start_mode(search: Search, ordered: bool, score_used: bool, first: usize) -> Mode {
    fn raise<T>(e: std::io::Error) -> T {
        raise_engine(e, EngineAt::Other)
    }
    if ordered {
        return Mode::Ordered(search.cursor_from(first));
    }
    let mut hits = Vec::new();
    if score_used {
        let mut c = search.cursor_from(usize::MAX);
        for h in c.by_ref() {
            let (id, score) = h.unwrap_or_else(raise);
            hits.push((id, score, Vec::new()));
        }
        #[cfg(any(test, feature = "pg_test"))]
        CURSOR_PASSES.store(c.passes() as u64, Relaxed);
    } else {
        search
            .for_each(|id| {
                hits.push((id, 0.0, Vec::new()));
                std::ops::ControlFlow::Continue(())
            })
            .unwrap_or_else(raise);
    }
    hits.sort_unstable_by_key(|h| h.0); // heap order
    Mode::Sorted(hits.into_iter())
}

/// Whether `tree` is the plain case: one `==>` on a one-field index with nothing else pushed
/// down, the leaf implied (none in the quals). The scan then calls the engine as before the tree:
/// the query parsed with the field's search analyzer, searched over the parts, with no
/// predicate, impurity or leaf work (the engine's answer is the same).
pub(crate) fn plain(tree: &crate::scan::pred::Tree, desc: &Descriptor) -> bool {
    use crate::scan::pred::PlanPred;
    tree.leaves.len() == 1
        && !tree.leaves[0].array
        && tree.implied == [0]
        && matches!(&tree.pred, PlanPred::And(v) if v.as_slice() == [PlanPred::Leaf(0)])
        && tree.leaves[0].target == LeafTarget::Field(0)
        && desc.field_count() == 1
        && desc.column_count() == 0
}

/// Starts the search: the expressions evaluated, the index's view, the candidate tree as the
/// engine's predicate, the mode chosen.
unsafe fn start(node: *mut pg_sys::CustomScanState, inner: &mut Inner) {
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let estate = (*node).ss.ps.state;
        let heap = (*node).ss.ss_currentRelation;
        pg_sys::PredicateLockRelation(heap, (*estate).es_snapshot); // a no-op unless SERIALIZABLE
        let timing = crate::scan::plan::DEBUG_TIMING.get().then(std::time::Instant::now);
        let mut marks: Vec<(&str, u128)> = Vec::new();
        let mut mark = |name: &'static str| {
            if let Some(t) = timing {
                marks.push((name, t.elapsed().as_micros()));
            }
        };
        // C3: a scored scan of a partition read through its parent, under global statistics,
        // scores with every partition's (read when the scan starts, so a cached plan follows SET)
        inner.global = inner.private.parent != pg_sys::InvalidOid
            && (inner.private.score_used() || inner.private.keys.contains(&bitbm25::SortKey::Score))
            && crate::scale::PARTITION_STATISTICS.get() == crate::scale::PartitionStatistics::Global;
        if inner.global {
            if inner.private.scores.needs_execution() {
                // a variant, a policy or an explanation rescores rows with the parts' own statistics
                crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "scoring options and bitbm25.explain_score under bitbm25.partition_statistics = global are not supported yet")
                    .detail("A score with k1, b, dense_ratio, term_add or term_replace, and explain_score, rescore a row with its own partition's statistics, not every partition's.")
                    .hint("SET bitbm25.partition_statistics = partition, or score with bitbm25.score(ctid) alone.")
                    .raise();
            }
            // planning gives scored children no partial paths (C2), so no worker scores here
            assert!(inner.parallel.is_none(), "bitbm25: a parallel scan under global partition statistics");
        }
        if inner.parallel.is_some() {
            parallel::start(inner);
            return;
        }
        inner.values();
        mark("values");
        // the view kept across rescans while the index is unchanged (a LATERAL's inner scan)
        let rel = PgRelation::from_pg(inner.index);
        let view = match inner.view.take() {
            Some(v) if crate::view::current(&rel, &v) => v,
            _ => {
                #[cfg(any(test, feature = "pg_test"))]
                VIEW_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                crate::view::open_view(&rel)
            }
        };
        mark("view");
        let parts = view.all_parts();
        let impure = if inner.private.tree.pred.has_json_typed_filter() { view.impure() } else { BTreeSet::new() };
        let desc = view.desc.clone();
        inner.view = Some(view);
        let schema = crate::descriptor::engine_schema_of(&desc);
        (inner.desc, inner.schema) = (Some(desc.clone()), Some(schema.clone()));
        fn raise<T>(e: std::io::Error) -> T {
            raise_engine(e, EngineAt::Other)
        }
        // the scoring calls' options, parameters read and checked (spec "Scoring controls")
        let resolved = inner.private.scores.needs_execution().then(|| inner.resolve());
        let p = &inner.private;
        if resolved.is_none() && p.mode == crate::scan::plan::Mode::Row && p.keys.iter().all(|k| *k == bitbm25::SortKey::Score) && plain(&p.tree, &desc) {
            let Some(text) = inner.query_of(0) else {
                inner.mode = Some(Mode::Sorted(Vec::new().into_iter())); // NULL query text: no row
                return;
            };
            let (query, weight) = crate::tinql::parse(&schema.fields[0], &text).unwrap_or_else(|e| raise_engine(e, inner.at(&text, 0)));
            let pred = bitbm25::Pred::Leaf { field: 0, query, weight };
            let global = inner.global.then(|| pred.clone());
            let search = Search::new(parts, pred).unwrap_or_else(|e| match crate::diag::query_leaf(&e) {
                Some(_) => raise_engine(e, inner.at(&text, 0)),
                None => raise(e),
            });
            let search = match &global {
                Some(pred) => inner.with_global(search, inner.index, &desc, pred, |s| s.stats().unwrap_or_else(|e| raise_engine(e, inner.at(&text, 0)))),
                None => search,
            };
            let search = inner.count_search(search.interrupt(crate::diag::engine_interrupt));
            inner.count_pending();
            mark("plain");
            inner.mode = Some(start_mode(search, inner.private.ordered(), inner.private.score_used(), first_refill(&inner.private)));
            if timing.is_some() {
                pgrx::notice!("bitbm25 timing (us since start, plain): {}", marks.iter().map(|(n, t)| format!("{n} {t}")).collect::<Vec<_>>().join(", "));
            }
            return;
        }
        if inner.private.mode == crate::scan::plan::Mode::Multi {
            // planning offers part B's scoring no multi-source plan (`multi_paths`): never silently
            assert!(resolved.is_none(), "bitbm25: a multi-source plan with scoring options");
            start_multi(heap, estate, inner, parts, desc, schema, impure);
            mark("multi");
            if timing.is_some() {
                pgrx::notice!("bitbm25 timing (us since start, multi): {}", marks.iter().map(|(n, t)| format!("{n} {t}")).collect::<Vec<_>>().join(", "));
            }
            return;
        }
        if !inner.sources.is_empty() {
            // leaves on several indexes (Tasks 16-17): the matcher with one source per index, each
            // searching its own leaves under its own analysis and statistics
            let tree = inner.private.tree.clone();
            let n = tree.leaves.len();
            let heap_oid = (*inner.heap).rd_id;
            let (mut unknown, mut held, mut srcs) = (BTreeSet::new(), vec![None; n], Vec::new());
            for k in 0..=inner.sources.len() {
                let (index, parts, desc, schema) = if k == 0 {
                    (inner.index, parts.clone(), desc.clone(), schema.clone())
                } else {
                    let v = crate::view::open_view(&PgRelation::from_pg(inner.sources[k - 1]));
                    let d = v.desc.clone();
                    let sc = crate::descriptor::engine_schema_of(&d);
                    inner.source_descs[k - 1] = Some((d.clone(), sc.clone()));
                    (inner.sources[k - 1], v.all_parts(), d, sc)
                };
                let sub = crate::scan::pred::Tree { pred: tree.source_pred(k as u8), leaves: tree.leaves.clone(), residuals: tree.residuals.clone(), implied: Vec::new() };
                let (pred, u, engine_idx, texts) = engine_pred(&sub, inner.values.as_ref().unwrap(), &desc, &schema, &BTreeSet::new(), &inner.carets, inner.estate, Some((heap_oid, (*index).rd_id)), Some(k as u8));
                let mine = |i: usize| tree.leaves[i].source as usize == k;
                unknown.extend(u.into_iter().filter(|&i| mine(i as usize)));
                for i in (0..n).filter(|&i| mine(i) && engine_idx[i].is_some()) {
                    held[i] = Some(i);
                }
                if engine_idx.iter().any(Option::is_some) {
                    let stats = Search::in_schema(schema.clone(), parts, pred.clone()).and_then(|s| s.stats()).unwrap_or_else(|e| texts.raise(e));
                    let stats = inner.stats_for(index, &desc, &pred, stats);
                    srcs.push(crate::scan::matcher::BatchSource { index, desc, schema, pred, stats, engine_idx });
                }
            }
            (inner.unknown, inner.engine_idx) = (unknown, held);
            inner.arrays = (0..n).map(|i| array_state(&tree, inner.values.as_ref().unwrap(), i)).collect();
            if let Some(r) = resolved {
                // planning refused a policy or a variant here: max_score alone, every candidate
                let mut s = Scoring::new(None, true, false, r.variants, Vec::new());
                s.max_from = r.max.then(|| MaxFrom::Batches(srcs.clone(), Some(tree.clone())));
                inner.scoring = Some(Box::new(s));
            }
            inner.mode = Some(Mode::Matcher(Box::new(crate::scan::matcher::Batches::new(heap, estate, srcs, Some(tree)))));
            return;
        }
        let relation = Some(((*inner.heap).rd_id, (*inner.index).rd_id));
        let impure = &impure;
        mark("schema");
        let (pred, unknown, engine_idx, texts) = engine_pred(&inner.private.tree, inner.values.as_ref().unwrap(), &desc, &schema, impure, &inner.carets, inner.estate, relation, None);
        mark("pred");
        (inner.unknown, inner.engine_idx) = (unknown, engine_idx);
        // index-only output was planned for leaves the engine answers: one it doesn't would be
        // evaluated on a row the scan never read
        if inner.index_only.is_some() && (0..inner.engine_idx.len()).any(|i| inner.engine_idx[i].is_none() && !inner.unknown.contains(&(i as u16))) {
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "bitbm25: an index-only scan's leaf is not the engine's".to_string()).raise();
        }
        inner.arrays = (0..inner.private.tree.leaves.len()).map(|i| array_state(&inner.private.tree, inner.values.as_ref().unwrap(), i)).collect();
        if inner.private.mode == crate::scan::plan::Mode::Matcher {
            // the index's statistics for the leaves, taken once; each batch is scored with them
            let search = Search::in_schema(schema.clone(), parts, pred.clone()).unwrap_or_else(|e| texts.raise(e));
            let stats = search.stats().unwrap_or_else(|e| texts.raise(e));
            let stats = inner.stats_for(inner.index, &desc, &pred, stats);
            if let Some(r) = resolved {
                // a policy rescores the matcher's own score per row; max_score reads every row
                let mut s = inner.scoring_for(r.clone(), &search, &desc, &schema, true);
                if let Some(x) = s.explain.as_deref_mut() {
                    x.queries = texts.texts.iter().map(|t| t.0.clone()).collect();
                }
                let one = crate::scan::matcher::BatchSource { index: inner.index, desc: desc.clone(), schema: schema.clone(), pred: pred.clone(), stats: stats.clone(), engine_idx: Vec::new() };
                s.max_from = r.max.then(|| MaxFrom::Batches(vec![one], None));
                inner.scoring = Some(Box::new(s));
            }
            let one = crate::scan::matcher::BatchSource { index: inner.index, desc, schema, pred, stats, engine_idx: Vec::new() };
            inner.mode = Some(Mode::Matcher(Box::new(crate::scan::matcher::Batches::new(heap, estate, vec![one], None))));
            return;
        }
        let global = inner.global.then(|| pred.clone());
        let mut search = Search::in_schema(schema.clone(), parts, pred).unwrap_or_else(|e| texts.raise(e));
        if let Some(pred) = &global {
            search = inner.with_global(search, inner.index, &desc, pred, |s| s.stats().unwrap_or_else(|e| texts.raise(e)));
        }
        let mut search = inner.count_search(search.interrupt(crate::diag::engine_interrupt));
        inner.count_pending();
        if let Some(r) = resolved {
            // a policy that drives the scan weighs its elided terms 0 (pruning stays exact)
            let mut s = inner.scoring_for(r.clone(), &search, &desc, &schema, false);
            if let Some(x) = s.explain.as_deref_mut() {
                x.queries = texts.texts.iter().map(|t| t.0.clone()).collect();
            }
            if let Some(rs) = s.rescore.as_ref().filter(|_| s.own_is_policy) {
                search = search.without_scoring(|f, t| rs.elided(f, t));
            }
            // a row rescored (a variant, explain_score, a policy the scan's score isn't) is read
            // from the index, where the search left it: its text is never analyzed again
            if s.rescore.is_some() && (!s.variants.is_empty() || s.explain.is_some() || !s.own_is_policy) {
                search = search.with_rows();
                s.located = Some(HashMap::new());
            }
            s.max_from = r.max.then(|| MaxFrom::Search(search.clone()));
            inner.scoring = Some(Box::new(s));
        }
        mark("in_schema");
        if inner.index_only.is_some() {
            search = search.with_rows(); // each row's location, for its values (A6)
        }
        let p = &inner.private;
        inner.mode = Some(if p.ordered() {
            let search = search.order(p.keys.clone()).unwrap_or_else(raise);
            if p.k > 0 && p.keys.iter().any(|k| matches!(k, bitbm25::SortKey::Column { .. })) {
                let th = Arc::new(HostThreshold::default());
                inner.threshold = Some(th.clone());
                // (its first refill the rows it expects to read: at least k)
                Mode::Ordered(search.bounded(first_refill(p).max(p.k as usize), th))
            } else {
                Mode::Ordered(search.cursor_from(first_refill(p)))
            }
        } else {
            let mut hits = Vec::new();
            // index-only output: every hit's location, then those returned from the index
            let mut locs: Option<HashMap<u64, bitbm25::RowAt>> = inner.index_only.as_ref().map(|_| HashMap::new());
            let values_from = inner.index_only.as_ref().map(|_| search.clone());
            if p.score_used() || inner.leaves_in_quals() {
                let mut c = search.cursor_from(usize::MAX);
                let mut located = inner.scoring.as_deref_mut().and_then(|s| s.located.as_mut());
                while let Some(h) = c.next() {
                    let (id, score) = h.unwrap_or_else(raise);
                    hits.push((id, score, c.leaves().to_vec()));
                    if let (Some(m), Some(at)) = (located.as_deref_mut(), c.row()) {
                        m.insert(id, at);
                    }
                    if let (Some(m), Some(at)) = (locs.as_mut(), c.row()) {
                        m.insert(id, at);
                    }
                }
                #[cfg(any(test, feature = "pg_test"))]
                CURSOR_PASSES.store(c.passes() as u64, Relaxed);
            } else if let Some(m) = locs.as_mut() {
                search
                    .for_each_at(|id, at| {
                        hits.push((id, 0.0, Vec::new()));
                        m.insert(id, at);
                        std::ops::ControlFlow::Continue(())
                    })
                    .unwrap_or_else(raise);
            } else {
                search
                    .for_each(|id| {
                        hits.push((id, 0.0, Vec::new()));
                        std::ops::ControlFlow::Continue(())
                    })
                    .unwrap_or_else(raise);
            }
            hits.sort_unstable_by_key(|h| h.0); // heap order
            if let (Some(io), Some(locs)) = (inner.index_only.as_deref_mut(), locs) {
                // every hit's bit, then the generation once (R9): the heap-order scan's one batch
                let mut from_index = HashMap::new();
                if !io.stale {
                    for h in &hits {
                        if let Some(&at) = locs.get(&h.0) {
                            if io.all_visible(inner.heap, h.0) {
                                from_index.insert(h.0, at);
                            }
                        }
                    }
                    if !from_index.is_empty() && !io.generation_holds(inner.index, inner.view.as_ref().expect("an open view").generation) {
                        from_index.clear();
                    }
                }
                (io.at, io.search) = (from_index, values_from);
            }
            Mode::Sorted(hits.into_iter())
        });
        mark("cursor");
        if timing.is_some() {
            pgrx::notice!("bitbm25 timing (us since start): {}", marks.iter().map(|(n, t)| format!("{n} {t}")).collect::<Vec<_>>().join(", "));
        }
    }
}

/// A multi-source scan's rows read per source, candidates probed, and each bitmap's exact and
/// lossy pages (EXPLAIN ANALYZE).
pub(crate) type MultiCounts = (Vec<(u8, u64)>, u64, Vec<(u8, u64, u64)>);

pub(crate) fn multi_counts(inner: &Inner) -> Option<MultiCounts> {
    match &inner.mode {
        Some(Mode::Multi(m)) => Some((m.read.clone(), m.probes, m.pages.clone())),
        _ => inner.multi_done.clone(),
    }
}

/// Starts a multi-source scan (spec "Sources and the two plan forms"): each streamed source's
/// search (`multi::source_pred` through `engine_pred` under its own descriptor, schema and view;
/// source 0's view is the scan's), the probed sources' statistics when scores are needed, then
/// the merge.
#[allow(clippy::too_many_arguments)]
unsafe fn start_multi(heap: pg_sys::Relation, estate: *mut pg_sys::EState, inner: &mut Inner, parts: Vec<bitbm25::Part>, desc: Arc<Descriptor>, schema: Arc<bitbm25::Schema>, impure: BTreeSet<u16>) {
    // SAFETY: the scan's open relations and executor state.
    unsafe {
        let plan = inner.private.multi.clone().expect("a multi-source plan");
        let tree = inner.private.tree.clone();
        let scores = inner.private.score_used();
        let leaves = inner.leaves_in_quals() || scores;
        let streamed = plan.streamed(&tree);
        let probed = if scores { plan.probed(&tree) } else { Vec::new() };
        let heap_oid = (*inner.heap).rd_id;
        let (mut searched, mut probes) = (Vec::new(), Vec::new());
        // top-k (Task 19): a union's streams are each probed for the rows the others return; a
        // negative weight found here makes it collect and sort instead (ruling 19)
        let union = matches!(plan.form, crate::scan::multi::Form::Union);
        let (mut ta_probes, mut negative) = (Vec::new(), false);
        let mut all: Vec<u8> = streamed.iter().chain(&probed).copied().collect();
        all.sort();
        for k in all {
            let (index, parts, desc, schema, impure) = if k == 0 {
                if streamed.contains(&k) {
                    inner.count_pending();
                }
                (inner.index, parts.clone(), desc.clone(), schema.clone(), impure.clone())
            } else {
                // each execution reads the other sources afresh (a rescan's too: ledger round 2)
                let v = crate::view::open_view(&PgRelation::from_pg(inner.sources[k as usize - 1]));
                if let (Some(c), true) = (&inner.counting, streamed.contains(&k)) {
                    c.pending(&v);
                }
                let d = v.desc.clone();
                let sc = crate::descriptor::engine_schema_of(&d);
                inner.source_descs[k as usize - 1] = Some((d.clone(), sc.clone()));
                let imp = if tree.pred.has_json_typed_filter() { v.impure() } else { BTreeSet::new() };
                (inner.sources[k as usize - 1], v.all_parts(), d, sc, imp)
            };
            let pred = if streamed.contains(&k) { crate::scan::multi::source_pred(&tree, k, &plan.form, &plan.sources) } else { tree.source_pred(k) };
            let sub = crate::scan::pred::Tree { pred, leaves: tree.leaves.clone(), residuals: tree.residuals.clone(), implied: Vec::new() };
            let (pred, _, engine_idx, texts) = engine_pred(&sub, inner.values.as_ref().unwrap(), &desc, &schema, &impure, &inner.carets, inner.estate, Some((heap_oid, (*index).rd_id)), Some(k));
            if streamed.contains(&k) {
                negative |= crate::scan::multi::negative(&pred);
                if plan.nra && union {
                    let sub = crate::scan::pred::Tree { pred: tree.source_pred(k), leaves: tree.leaves.clone(), residuals: tree.residuals.clone(), implied: Vec::new() };
                    let (ppred, _, pidx, ptexts) = engine_pred(&sub, inner.values.as_ref().unwrap(), &desc, &schema, &impure, &inner.carets, inner.estate, Some((heap_oid, (*index).rd_id)), Some(k));
                    let stats = Search::in_schema(schema.clone(), parts.clone(), ppred.clone()).and_then(|s| s.stats()).unwrap_or_else(|e| ptexts.raise(e));
                    let stats = inner.stats_for(index, &desc, &ppred, stats);
                    ta_probes.push(crate::scan::matcher::BatchSource { index, desc: desc.clone(), schema: schema.clone(), pred: ppred, stats, engine_idx: pidx });
                }
                let global = inner.global.then(|| pred.clone());
                let mut search = Search::in_schema(schema, parts, pred).unwrap_or_else(|e| texts.raise(e));
                if let Some(pred) = &global {
                    search = inner.with_global(search, index, &desc, pred, |s| s.stats().unwrap_or_else(|e| texts.raise(e)));
                }
                let mut search = inner.count_search(search.interrupt(crate::diag::engine_interrupt));
                if scores {
                    search = search.with_contributions();
                }
                if plan.key_source == Some(k) {
                    search = search.order(inner.private.keys.clone()).unwrap_or_else(|e| texts.raise(e));
                }
                searched.push(crate::scan::multi_exec::Searched { src: k, search, engine_idx });
            } else {
                let stats = Search::in_schema(schema.clone(), parts, pred.clone()).and_then(|s| s.stats()).unwrap_or_else(|e| texts.raise(e));
                let stats = inner.stats_for(index, &desc, &pred, stats);
                probes.push(crate::scan::matcher::BatchSource { index, desc, schema, pred, stats, engine_idx });
            }
        }
        // each bitmap source's bitmap, from its index scans (rescanned with the scan)
        let mut bitmaps = Vec::new();
        for k in plan.bitmaps() {
            let crate::scan::multi::Source::Bitmap { plan: at, .. } = &plan.sources[k as usize] else { unreachable!("bitmaps() lists bitmap sources") };
            let tbm = pg_sys::MultiExecProcNode(inner.children[*at as usize]).cast::<pg_sys::TIDBitmap>();
            bitmaps.push(crate::scan::multi_exec::bitmap_ids(k, tbm));
        }
        inner.unknown = inner.unknown_leaves();
        let n = tree.leaves.len();
        inner.engine_idx = vec![None; n];
        inner.arrays = (0..n).map(|i| array_state(&tree, inner.values.as_ref().unwrap(), i)).collect();
        let m = match plan.key_source {
            _ if plan.nra && !negative => crate::scan::multi_exec::top_k(heap, estate, &tree, &plan.form, searched, bitmaps, ta_probes),
            Some(key) => crate::scan::multi_exec::keyed(heap, estate, &tree, key, searched, bitmaps, probes, leaves, scores),
            None => crate::scan::multi_exec::merge(heap, estate, &tree, &plan.form, searched, bitmaps, probes, leaves, scores, plan.nra),
        };
        inner.multi_done = Some((m.read.clone(), m.probes, m.pages.clone()));
        inner.mode = Some(Mode::Multi(Box::new(m)));
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next(ss: *mut pg_sys::ScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: called by ExecScan with our node.
    unsafe {
        let node = ss.cast::<pg_sys::CustomScanState>();
        let inner = &mut *(*node.cast::<ScanState>()).inner;
        if inner.mode.is_none() {
            // counted only on an instrumented node (set after `begin`, so read here)
            if inner.counting.is_none() && !(*node).ss.ps.instrument.is_null() {
                inner.counting = Some(Box::default());
            }
            let (files, prepared) = (crate::cache::files(), crate::view::prepared_mark());
            start(node, inner);
            if let Some(c) = &inner.counting {
                c.files_since(files);
                c.prepared_since(prepared);
            }
            inner.stream = match &inner.mode {
                Some(Mode::Ordered(_) | Mode::Merged(_)) => HeapStream::open((*ss).ss_currentRelation),
                Some(Mode::Sorted(it)) => HeapStream::open((*ss).ss_currentRelation).map(|mut hs| {
                    let from_index = inner.index_only.as_ref().map(|io| &io.at);
                    hs.queue(it.as_slice().iter().map(|h| h.0).filter(|id| !from_index.is_some_and(|m| m.contains_key(id))));
                    hs
                }),
                _ => None,
            };
        }
        let slot = (*ss).ss_ScanTupleSlot;
        let snapshot = (*(*ss).ps.state).es_snapshot;
        let heap = (*ss).ss_currentRelation;
        let fetch_tuple = (*(*heap).rd_tableam).index_fetch_tuple.expect("heap AM fetches");
        let fetch_version = (*(*heap).rd_tableam).tuple_fetch_row_version.expect("heap AM fetches versions");
        let keep_leaves = inner.leaves_in_quals();
        let want_leaves = keep_leaves || inner.scoring.as_ref().is_some_and(|s| s.rescore.is_some());
        loop {
            pgrx::check_for_interrupts();
            // the previous row passed (exec kept what it needed) or failed its quals: nothing of
            // it stays readable
            inner.forget_row();
            let (mut multi_row, mut at, mut alone, mut from_index) = (None, None, false, None);
            let hit = match inner.mode.as_mut().unwrap() {
                // an ordered scan's next row comes from its batch (taken from the cursor ahead of
                // it); a batch of one has no page read ahead, so its fetch moves the look-ahead
                Mode::Ordered(_) | Mode::Merged(_) => inner.next_batched(want_leaves).map(|(id, score, leaves, row, index)| {
                    (at, alone) = (row, inner.batch.rows.len() == 1);
                    from_index = row.filter(|_| index);
                    (id, score, leaves)
                }),
                Mode::Sorted(it) => it.next().inspect(|h| from_index = inner.index_only.as_deref_mut().and_then(|io| io.at.remove(&h.0))),
                Mode::Matcher(b) => b.next(),
                Mode::Multi(m) => match m.next() {
                    Some(r) => {
                        multi_row = Some((r.truths, r.not_true));
                        Some((r.id, r.score, Vec::new()))
                    }
                    None => None,
                },
            };
            let Some((id, score, leaves)) = hit else {
                // a parallel participant's part spent: its next one's rows
                if inner.parallel.is_some() && parallel::next_part(inner) {
                    continue;
                }
                return pg_sys::ExecClearTuple(slot);
            };
            let mut tid = unpack(id);
            let (mut call_again, mut all_dead) = (false, false);
            // the matcher's ids are the heap scan's own versions (a HOT member's too), fetched as
            // they are; the index's ids are chain roots, fetched through their HOT chain
            // (through pgrx's guard: under SERIALIZABLE the fetch can raise a serialization
            // failure, which must unwind this frame rather than jump over it)
            let matcher = matches!(inner.mode, Some(Mode::Matcher(_)));
            #[cfg(any(test, feature = "pg_test"))]
            if alone {
                FETCHED_LATER.fetch_add(1, Relaxed);
            }
            // index-only output: a row the index returns isn't fetched; any other is fetched into
            // the heap slot and its columns copied into the scan's (virtual) slot
            let fetch_slot = inner.index_only.as_ref().map_or(slot, |io| io.heap_slot);
            let found = if from_index.is_some() {
                true
            } else if let (Some(hs), false) = (&mut inner.stream, matcher) {
                if let Some(c) = &inner.counting {
                    c.fetch(id);
                }
                hs.fetch(heap, id, snapshot, fetch_slot)
            } else {
                if let Some(c) = &inner.counting {
                    c.fetch(id);
                }
                let read = if alone { blocks_read() } else { 0 };
                let fetch = inner.fetch;
                let found = pg_sys::ffi::pg_guard_ffi_boundary(|| {
                    if matcher {
                        fetch_version(heap, &mut tid, snapshot, slot)
                    } else {
                        fetch_tuple(fetch, &mut tid, snapshot, fetch_slot, &mut call_again, &mut all_dead)
                    }
                });
                if alone {
                    inner.batch.look_ahead(blocks_read() > read);
                }
                found
            };
            if found {
                if inner.index_only.is_some() {
                    inner.fill_index_only(slot, id, from_index);
                }
                let returned = pack((*slot).tts_tid);
                if let Some(s) = inner.scoring.as_deref_mut() {
                    s.truths.clone_from(&leaves);
                    s.at = at.or_else(|| s.located.as_ref().and_then(|m| m.get(&id).copied()));
                    s.current.iter_mut().for_each(|v| *v = None);
                    if let Some(x) = s.explain.as_deref_mut() {
                        x.current = None;
                    }
                    // the policy's own score waits for the quals before the first reading of it (the
                    // security quals come first): no index expression runs on a row they reject
                    s.own_pending = s.rescore_own;
                }
                let score = inner.private.score_used().then_some(score);
                inner.last = Some((returned, score)); // the quals see it; `exec` keeps it once they pass
                if let Some((truths, not_true)) = multi_row {
                    inner.store_all(truths, not_true);
                } else if keep_leaves {
                    inner.store(&leaves);
                }
                (inner.in_quals, inner.slot) = (true, slot); // ExecScan runs the quals next
                return slot;
            }
        }
    }
}

/// EvalPlanQual's recheck (spec "Re-checks"): a concurrent update handed the scan a replacement
/// version of a row it returned, in `slot`. This state never ran `start`, so it applies the same
/// rules itself: the implied leaves are evaluated on the version (UNKNOWN for a NULL query text or
/// a jsonb path still absent; else the Matcher on the indexed value), and the result is their AND
/// (UNKNOWN is false), since they aren't in the quals ExecScan runs next; the other leaves are
/// evaluated by `leaf()` as the quals reach them. A rechecked row has no score.
#[pg_guard]
unsafe extern "C-unwind" fn recheck(ss: *mut pg_sys::ScanState, slot: *mut pg_sys::TupleTableSlot) -> bool {
    // SAFETY: called by ExecScan with our node (EvalPlanQual's own state of it) and the test tuple.
    unsafe {
        let inner = &mut *(*ss.cast::<ScanState>()).inner;
        inner.values();
        inner.unknown = inner.unknown_leaves();
        inner.arrays = (0..inner.private.tree.leaves.len()).map(|i| array_state(&inner.private.tree, inner.values.as_ref().unwrap(), i)).collect();
        // only the implied leaves now (the scan's own answer); every other leaf is evaluated
        // when the quals reach its leaf() call, after the row-level security quals before it,
        // so no user code in a leaf's query sees a version those quals hide
        inner.truths.iter_mut().for_each(|t| *t = None);
        let mut matches = true;
        for i in inner.private.tree.implied.clone() {
            let t = inner.evaluate_leaf(i as usize, slot);
            inner.truths[i as usize] = Some(t);
            matches &= t == Truth::True;
        }
        inner.stored_at = STORES.fetch_add(1, Relaxed) + 1;
        (inner.in_quals, inner.slot) = (true, slot); // ExecScan runs the quals on this version next
        // No score for this version: here (quals and projection above run next), and in the scan
        // whose row it replaces (the same plan node's other state: a RETURNING list reads that).
        let id = pack((*slot).tts_tid);
        inner.last = Some((id, None));
        if let Some(m) = &mut inner.above {
            m.insert(id, None);
        }
        let me: *mut Inner = inner;
        for (other, _) in (*&raw const SCANS).iter() {
            if *other != me && (**other).plan == (*me).plan {
                if let Some(last) = &mut (**other).last {
                    last.1 = None;
                }
            }
        }
        matches
    }
}

/// The newest version of the row at `tid`: where its chain of updates ends.
unsafe fn latest_version(heap: pg_sys::Relation, tid: pg_sys::ItemPointerData) -> pg_sys::ItemPointerData {
    // SAFETY: heap_get_latest_tid reads only the scan's relation and snapshot; with SnapshotAny it
    // follows every update link (each checked against the next version's xmin) to the chain's end.
    unsafe {
        let mut scan: pg_sys::TableScanDescData = std::mem::zeroed();
        (scan.rs_rd, scan.rs_snapshot) = (heap, &raw mut pg_sys::SnapshotAnyData);
        let mut latest = tid;
        pg_sys::heap_get_latest_tid(&mut scan, &mut latest);
        latest
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn exec(node: *mut pg_sys::CustomScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: ExecScan applies the quals and the projection to what `next` returns.
    unsafe {
        let slot = pg_sys::ExecScan(&mut (*node).ss, Some(next), Some(recheck));
        let inner = &mut *(*node.cast::<ScanState>()).inner;
        inner.in_quals = false;
        // only a row that passed every qual (row-level security's among them) keeps its score
        if slot.is_null() || (*slot).tts_flags & pg_sys::TTS_FLAG_EMPTY as u16 != 0 {
            inner.forget_row();
            return slot;
        }
        inner.resolve_own();
        if let (Some(m), Some((id, s))) = (&mut inner.above, inner.last) {
            m.insert(id, s);
        }
        if let Some(Mode::Ordered(_) | Mode::Merged(_)) = inner.mode {
            inner.batch.passed += 1;
        }
        if inner.scoring.as_ref().is_some_and(|s| !s.variants.is_empty() || s.explain.is_some()) {
            inner.keep_variants();
        }
        // a bounded cursor may skip what sorts after the k-th distinct row that passed
        // (the cursor's last row: this row, or one after it in its batch, a bound no tighter)
        if let (Some(th), Some((id, _)), Some(Mode::Ordered(c))) = (&inner.threshold, inner.last, &inner.mode) {
            if inner.accepted.insert(id) && inner.accepted.len() as i64 == inner.private.k {
                *th.0.lock().unwrap() = c.tuple().cloned();
            }
        } else if let (Some((id, _)), Some(Mode::Merged(m))) = (inner.last, &inner.mode) {
            // a parallel participant's, shared (spec §3): never from a row MVCC or a qual rejected
            if inner.private.k > 0 && inner.accepted.insert(id) && inner.accepted.len() as i64 == inner.private.k {
                if let Some(t) = m.tuple() {
                    parallel::raise_threshold(inner, t);
                }
            }
        }
        slot
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn end(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; its state is freed once (here, or by the memory callback if never ended).
    unsafe {
        let s = node.cast::<ScanState>();
        for c in pgrx::PgList::<pg_sys::PlanState>::from_pg((*node).custom_ps).iter_ptr() {
            pg_sys::ExecEndNode(c);
        }
        if (*s).inner.is_null() {
            return;
        }
        let inner = &mut *(*s).inner;
        if let Some(Mode::Matcher(b)) = &mut inner.mode {
            b.close();
        }
        if let Some(hs) = inner.stream.take() {
            hs.close();
        }
        if let Some(io) = inner.index_only.as_deref_mut() {
            io.release();
        }
        let heap = (*node).ss.ss_currentRelation;
        (*(*heap).rd_tableam).index_fetch_end.expect("heap AM fetches")(inner.fetch);
        pg_sys::index_close(inner.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        for &i in &inner.sources {
            pg_sys::index_close(i, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        }
        free_inner(s.cast());
    }
}

/// Views the scans opened (tests: a rescan keeps its view while the index is unchanged).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static VIEW_OPENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Rows rescored from their text (none the index holds; tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static TEXT_RESCORES: AtomicU64 = AtomicU64::new(0);

#[pg_guard]
unsafe extern "C-unwind" fn rescan(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; the next fetch starts over (the query may have new parameters).
    unsafe {
        let s = node.cast::<ScanState>();
        if !(*s).inner.is_null() {
            let inner = &mut *(*s).inner;
            if let Some(Mode::Matcher(b)) = &mut inner.mode {
                b.close();
            }
            // a top-k or keyed scan counts its reads as it goes: keep the last scan's
            if let Some(Mode::Multi(_)) = &inner.mode {
                inner.multi_done = multi_counts(inner);
            }
            if let Some(c) = &inner.counting {
                c.fold();
            }
            if let Some(hs) = inner.stream.take() {
                hs.close();
            }
            if let Some(io) = inner.index_only.as_deref_mut() {
                (io.search, io.at) = (None, HashMap::new()); // `stale` stays: the generation moved
            }
            (inner.mode, inner.values, inner.desc, inner.threshold, inner.scoring) = (None, None, None, None, None);
            inner.source_descs.iter_mut().for_each(|d| *d = None);
            // each execution's values in a context reset at the next rescan
            if inner.values_cxt.is_null() {
                inner.values_cxt = pg_sys::AllocSetContextCreateExtended((*inner.estate).es_query_cxt, c"bitbm25 scan values".as_ptr(), 0, 1024, 8 * 1024 * 1024);
            } else {
                pg_sys::MemoryContextReset(inner.values_cxt);
            }
            inner.forget_row();
            (inner.batch.rows, inner.batch.pos, inner.batch.distance) = (Vec::new(), 0, 0);
            inner.matchers.iter_mut().for_each(|m| *m = None);
            inner.accepted.clear();
            if let Some(m) = &mut inner.above {
                m.clear();
            }
        }
        // the bitmap sources' index scans start over too (as a BitmapOr's children do)
        for c in pgrx::PgList::<pg_sys::PlanState>::from_pg((*node).custom_ps).iter_ptr() {
            if !(*node).ss.ps.chgParam.is_null() {
                pg_sys::UpdateChangedParamSet(c, (*node).ss.ps.chgParam);
            }
            if (*c).chgParam.is_null() {
                pg_sys::ExecReScan(c);
            }
        }
        pg_sys::ExecScanReScan(&mut (*node).ss);
    }
}

/// The nearest query's scans (the current memory context's, else its parents'), as the
/// executor registered them, that `want` accepts.
fn nearest(want: impl Fn(&Inner) -> bool) -> Vec<*mut Inner> {
    // SAFETY: entries live from Begin to End of their scan; contexts are walked read-only.
    unsafe {
        let mut cx = pg_sys::CurrentMemoryContext;
        while !cx.is_null() {
            let found: Vec<*mut Inner> = (*&raw const SCANS).iter().filter(|(i, q)| *q == cx && want(&**i)).map(|(i, _)| *i).collect();
            if !found.is_empty() {
                return found;
            }
            cx = (*cx).parent;
        }
        Vec::new()
    }
}

/// Whether the nearest query has a scan that searches: a filter-only scan (a table with no
/// `==>`) scores nothing, so an unbound call raises the same id under it as under a heap scan.
fn searching() -> bool {
    !nearest(|i| !i.private.tree.leaves.is_empty()).is_empty()
}

pub(crate) fn unbound(what: &str) -> ! {
    crate::diag::Diag::new("score-unbound", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} can't find the scan it belongs to"))
        .hint("Call bitbm25.score in the select list of the query that has the ==>; for a score per joined row, search inside a LATERAL subquery: .. CROSS JOIN LATERAL (SELECT .., bitbm25.score(ctid) FROM t WHERE col ==> outer.text ..)")
        .raise()
}

/// `bitbm25.score(tid)` left unbound: the planner binds every call it sees (`score_bound`), so
/// this one is in an expression it never showed us (a correlated subquery).
pub(crate) fn score(_tid: pg_sys::ItemPointerData) -> Option<f32> {
    if !searching() {
        crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.score requires a bitbm25 index scan in the same query").hint("Call bitbm25.score(t.ctid) in a query whose WHERE clause has a ==> on table t.").raise()
    }
    unbound("bitbm25.score")
}

/// The score `inner` returned for the row with this TID.
fn score_of(inner: &Inner, tid: pg_sys::ItemPointerData) -> Option<f32> {
    let id = pack(tid);
    if let Some((last, s)) = inner.last {
        if last == id {
            return s;
        }
    }
    if let Some(s) = inner.above.as_ref().and_then(|m| m.get(&id)) {
        return *s;
    }
    // An UPDATE's RETURNING list names the row's new version, which no scan returned: it is the
    // row the scan returned last if that row's updates end at this TID.
    if let Some((last, s)) = inner.last {
        // SAFETY: the scan's heap, open while the scan is.
        if pack(unsafe { latest_version(inner.heap, unpack(last)) }) == id {
            return s;
        }
    }
    crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.score requires a bitbm25 index scan in the same query").hint("Call bitbm25.score(t.ctid) in a query whose WHERE clause has a ==> on table t.").raise()
}

fn unsupported_until(what: &str, task: u32) -> ! {
    crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} is not supported yet"))
        .detail(format!("It is planned, and executes from foundation task {task} on."))
        .hint("Rewrite the statement with one ==> and plain filters for now.")
        .raise()
}

/// A scoring function the planner didn't bind (a correlated subquery's call): `score-unbound`, or
/// `score-without-search` where no scan searches.
pub(crate) fn unbound_call(what: &str) -> ! {
    if !searching() {
        crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} requires a bitbm25 index scan in the same query")).hint("Call it with t.ctid in a query whose WHERE clause has a ==> on table t.").raise()
    }
    unbound(what)
}

/// `bitbm25.score_variant_bound(tid, k, v)`: variant `v` of the scan bound to key `k`, for the
/// row with this TID: scored when the scan returned it, read back by TID above it.
/// Whether `i` is a scan bound to key `k`, and over partitions (`rel`) the one of that table.
fn bound_to(i: &Inner, k: i64, rel: Option<pg_sys::Oid>) -> bool {
    // SAFETY: a registered scan's heap, open while the scan is.
    i.private.scores.contains(&k) && rel.is_none_or(|r| unsafe { (*i.heap).rd_id } == r)
}
pub(crate) fn score_variant_bound(tid: pg_sys::ItemPointerData, k: i64, v: i32) -> Option<f32> {
    variant_bound_in(tid, None, k, v)
}
/// `score_variant_bound` over partitions: the scan of key `k` whose table is `rel`.
pub(crate) fn score_variant_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> Option<f32> {
    variant_bound_in(tid, Some(rel), k, v)
}
fn variant_bound_in(tid: pg_sys::ItemPointerData, rel: Option<pg_sys::Oid>, k: i64, v: i32) -> Option<f32> {
    let found = nearest(|i| bound_to(i, k, rel));
    let Some(&inner) = found.last() else { unbound("bitbm25.score") };
    // SAFETY: a registered scan, alive while its query runs.
    let inner = unsafe { &mut *inner };
    let v = usize::try_from(v).ok().filter(|&v| inner.scoring.as_ref().is_some_and(|s| v < s.variants.len())).unwrap_or_else(|| unbound("bitbm25.score"));
    let id = pack(tid);
    let current = |inner: &mut Inner| match inner.last {
        Some((_, None)) => None, // a rechecked version has no score
        // SAFETY: the scan's slot holds the row it returned last.
        _ => unsafe { inner.variant(v) },
    };
    if inner.last.is_some_and(|(last, _)| last == id) {
        return current(inner);
    }
    if let Some(vals) = inner.scoring.as_ref().and_then(|s| s.above.get(&id)) {
        return vals[v];
    }
    // an UPDATE's RETURNING list names the new version of the row the scan returned last
    if let Some((last, _)) = inner.last {
        // SAFETY: the scan's heap, open while the scan is.
        if pack(unsafe { latest_version(inner.heap, unpack(last)) }) == id {
            return current(inner);
        }
    }
    crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.score requires a bitbm25 index scan in the same query").hint("Call bitbm25.score(t.ctid) in a query whose WHERE clause has a ==> on table t.").raise()
}

/// `bitbm25.explain_score_bound(tid, k, v)`: the row's score explained (the policy with the
/// fields' own `k1` and `b`; `v`, the policy's variant, has no `k1` or `b` of its own), for the row
/// the scan bound to key `k` returned last, or read back by TID above it.
pub(crate) fn explain_score_bound(tid: pg_sys::ItemPointerData, k: i64, v: i32) -> Option<pgrx::JsonB> {
    explain_bound_in(tid, None, k, v)
}
/// `explain_score_bound` over partitions: the scan of key `k` whose table is `rel`.
pub(crate) fn explain_score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> Option<pgrx::JsonB> {
    explain_bound_in(tid, Some(rel), k, v)
}
fn explain_bound_in(tid: pg_sys::ItemPointerData, rel: Option<pg_sys::Oid>, k: i64, _v: i32) -> Option<pgrx::JsonB> {
    let found = nearest(|i| bound_to(i, k, rel) && i.scoring.as_ref().is_some_and(|s| s.explain.is_some()));
    let Some(&inner) = found.last() else { unbound("bitbm25.explain_score") };
    // SAFETY: a registered scan, alive while its query runs.
    let inner = unsafe { &mut *inner };
    let id = pack(tid);
    let current = |inner: &mut Inner| match inner.last {
        Some((_, None)) => None, // a rechecked version has no score
        // SAFETY: the scan's slot holds the row it returned last.
        _ => Some(pgrx::JsonB(unsafe { inner.explain_row() })),
    };
    if inner.last.is_some_and(|(last, _)| last == id) {
        return current(inner);
    }
    if let Some(v) = inner.scoring.as_ref().and_then(|s| s.explain.as_ref()).and_then(|x| x.above.get(&id)) {
        return Some(pgrx::JsonB(v.clone()));
    }
    if let Some((last, _)) = inner.last {
        // SAFETY: the scan's heap, open while the scan is.
        if pack(unsafe { latest_version(inner.heap, unpack(last)) }) == id {
            return current(inner);
        }
    }
    crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.explain_score requires a bitbm25 index scan in the same query").hint("Call bitbm25.explain_score(t.ctid) in a query whose WHERE clause has a ==> on table t.").raise()
}

/// `bitbm25.max_score_bound(tid, k)`: the highest score of the policy among the visible
/// candidates of the scan bound to key `k`, computed once per execution.
pub(crate) fn max_score_bound(_tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
    let found = nearest(|i| i.private.scores.contains(&k) && i.scoring.is_some());
    let Some(&inner) = found.last() else { unbound("bitbm25.max_score") };
    // SAFETY: a registered scan, alive while its query runs.
    let inner = unsafe { &mut *inner };
    if let Some(m) = inner.scoring.as_ref().and_then(|s| s.max) {
        return m;
    }
    // SAFETY: the scan's relations and executor state, open while it runs.
    let m = unsafe { inner.compute_max() };
    inner.scoring.as_mut().unwrap().max = Some(m);
    m
}

/// `bitbm25.score_bound(tid, k)`: the score of the row with this TID in the scan the planner
/// bound key `k` to, in the nearest query running.
pub(crate) fn score_bound(tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
    score_bound_in(tid, None, k)
}
/// `score_bound` over partitions (spec §4 "Scores"): among the scans of key `k`, the one whose
/// table is `rel`, the row's `tableoid`, so two partitions' equal ctids never mix.
pub(crate) fn score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64) -> Option<f32> {
    score_bound_in(tid, Some(rel), k)
}
fn score_bound_in(tid: pg_sys::ItemPointerData, rel: Option<pg_sys::Oid>, k: i64) -> Option<f32> {
    let found = nearest(|i| bound_to(i, k, rel));
    let Some(&inner) = found.last() else { unbound("bitbm25.score") };
    // SAFETY: a registered scan, alive while its query runs.
    let inner = unsafe { &mut *inner };
    inner.resolve_own();
    score_of(inner, tid)
}

/// `bitbm25.leaf(s, i)`: the current row's value of leaf `i` of the scan with key `s`, answered
/// only while that scan's quals run on its own row (the planner writes it there, ruling R1): of
/// that query's states with key `s` (EvalPlanQual's shares it), the one that stored a row last.
/// Anything else, a direct call included, raises `leaf-unbound`.
pub(crate) fn leaf(s: i64, i: i32) -> Option<bool> {
    fn refuse(msg: String) -> ! {
        crate::diag::Diag::new("leaf-unbound", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, msg)
            .hint("bitbm25.leaf is written by the planner into a bitbm25 scan's quals; it isn't called directly.")
            .raise()
    }
    let found = nearest(|x| x.private.scan_key == s && x.in_quals);
    // SAFETY: registered scans, alive while their query runs.
    let Some(inner) = found.into_iter().max_by_key(|&x| unsafe { (*x).stored_at }) else { refuse("bitbm25.leaf can't find the scan it belongs to".into()) };
    let inner = unsafe { &mut *inner };
    // SAFETY: the scan's own context: ExecScan set its scan tuple to the row being qualified.
    if unsafe { (*inner.econtext).ecxt_scantuple } != inner.slot || inner.slot.is_null() {
        refuse("bitbm25.leaf can't find the scan it belongs to".into());
    }
    let Some(i) = usize::try_from(i).ok().filter(|&i| i < inner.private.tree.leaves.len()) else { refuse(format!("bitbm25.leaf has no leaf {i}")) };
    let t = match inner.truths[i] {
        Some(t) => t,
        None => {
            // a leaf outside the engine's tree: tested on the row the scan returned (a union
            // source's leaf known not TRUE there: only FALSE or UNKNOWN is left to tell)
            let slot = inner.slot;
            // SAFETY: the scan's own slot, holding the row its quals are running on.
            let t = unsafe { if inner.not_true.get(i) == Some(&true) { inner.not_true_value(i, slot) } else { inner.evaluate_leaf(i, slot) } };
            inner.truths[i] = Some(t);
            t
        }
    };
    match t {
        Truth::True => Some(true),
        Truth::False => Some(false),
        Truth::Unknown => None,
    }
}
