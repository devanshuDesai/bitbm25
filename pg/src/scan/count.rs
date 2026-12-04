//! `count(*)` in the index (spec "Count"): for exactly `SELECT count(*) FROM t WHERE col ==> q`,
//! one custom scan returns the count. The engine counts through `HeapVisibility`: a range of ids on
//! pages the visibility map marks all-visible counts without heap reads; other ids are fetched
//! under the query's snapshot.

use std::io;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{Part, Search, Visibility};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use crate::diag::{cursor_position, raise_engine, EngineAt};
use crate::ids::unpack;
use crate::scan::plan::Private;
use crate::view::View;

/// Heap rows fetched by counts in this backend (`bitbm25.test_heap_fetches`).
pub(crate) static HEAP_FETCHES: AtomicU64 = AtomicU64::new(0);
/// Full counts this backend's count scans made (for tests).
pub(crate) static PASSES: AtomicU64 = AtomicU64::new(0);

static mut PATH_METHODS: pg_sys::CustomPathMethods =
    pg_sys::CustomPathMethods { CustomName: c"bitbm25 count".as_ptr(), PlanCustomPath: Some(plan), ReparameterizeCustomPathByChild: None };

static mut SCAN_METHODS: pg_sys::CustomScanMethods = pg_sys::CustomScanMethods { CustomName: c"bitbm25 count".as_ptr(), CreateCustomScanState: Some(create_state) };

static mut EXEC_METHODS: pg_sys::CustomExecMethods = pg_sys::CustomExecMethods {
    CustomName: c"bitbm25 count".as_ptr(),
    BeginCustomScan: Some(begin),
    ExecCustomScan: Some(exec),
    EndCustomScan: Some(end),
    ReScanCustomScan: Some(rescan),
    MarkPosCustomScan: None,
    RestrPosCustomScan: None,
    EstimateDSMCustomScan: None,
    InitializeDSMCustomScan: None,
    ReInitializeDSMCustomScan: None,
    InitializeWorkerCustomScan: None,
    ShutdownCustomScan: None,
    ExplainCustomScan: Some(crate::scan::plan::explain),
};

pub(crate) fn register() {
    // SAFETY: a static that lives as long as the backend.
    unsafe { pg_sys::RegisterCustomScanMethods(&raw const SCAN_METHODS) }
}

fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node pointer from the planner.
    unsafe { (*n).type_ }
}

/// The `create_upper_paths_hook`'s work: a count path beside the Aggregate, when the query is
/// exactly `count(*)` over one table whose only restriction is its `==>` (so row-level security,
/// which adds restrictions, keeps the Aggregate).
pub(crate) unsafe fn create_upper_paths(root: *mut pg_sys::PlannerInfo, stage: pg_sys::UpperRelationKind::Type, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo) {
    if stage != pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG {
        return;
    }
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let parse = (*root).parse;
        if (*parse).commandType != pg_sys::CmdType::CMD_SELECT
            || !(*parse).groupClause.is_null()
            || !(*parse).groupingSets.is_null()
            || !(*parse).havingQual.is_null()
            || !(*parse).distinctClause.is_null()
            || (*parse).hasWindowFuncs
            || (*parse).hasTargetSRFs
            || (*input).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL
        {
            return;
        }
        let rte = *(*root).simple_rte_array.add((*input).relid as usize);
        if (*rte).inh {
            return;
        }
        let paths = PgList::<pg_sys::Path>::from_pg((*input).pathlist);
        let Some(scan) = paths
            .iter_ptr()
            .find(|&p| tag(p.cast()) == pg_sys::NodeTag::T_CustomPath && (*p.cast::<pg_sys::CustomPath>()).methods == &raw const crate::scan::plan::PATH_METHODS)
        else {
            return;
        };
        let restrictions = PgList::<pg_sys::RestrictInfo>::from_pg((*input).baserestrictinfo);
        if restrictions.len() != 1 {
            return;
        }
        let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG as usize];
        let exprs = PgList::<pg_sys::Node>::from_pg((*target).exprs);
        let is_count_star = exprs.len() == 1
            && exprs.get_ptr(0).is_some_and(|e| {
                let a = e.cast::<pg_sys::Aggref>();
                tag(e) == pg_sys::NodeTag::T_Aggref
                    && (*a).aggfnoid == pg_sys::Oid::from(pg_sys::F_COUNT_)
                    && (*a).aggfilter.is_null()
                    && (*a).aggdistinct.is_null()
                    && (*a).aggorder.is_null()
                    && (*a).agglevelsup == 0
            });
        if !is_count_star {
            return;
        }
        let clause = (*restrictions.get_ptr(0).unwrap()).clause;
        // only `x ==> q` itself is counted by the index (any other restriction runs the Aggregate)
        let Some(op) = crate::scan::match_operators() else { return };
        if tag(clause.cast()) != pg_sys::NodeTag::T_OpExpr || !op.has((*clause.cast::<pg_sys::OpExpr>()).opno) {
            return;
        }
        let query = PgList::<pg_sys::Node>::from_pg((*clause.cast::<pg_sys::OpExpr>()).args).get_ptr(1).unwrap();

        let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
        (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
        (*p).path.parent = output;
        (*p).path.pathtarget = target;
        (*p).path.rows = 1.0;
        // the scan's own cost: the Aggregate over the scan costs that and more
        (*p).path.startup_cost = (*scan).total_cost;
        (*p).path.total_cost = (*scan).total_cost;
        let mut scan_private = Private::from_list((*scan.cast::<pg_sys::CustomPath>()).custom_private);
        (scan_private.keys, scan_private.scores) = (Vec::new(), Vec::new());
        let mut private = PgList::<pg_sys::Node>::from_pg(scan_private.to_list());
        private.push(pg_sys::makeInteger((*rte).relid.to_u32() as i64 as _).cast());
        private.push(query);
        (*p).custom_private = private.into_pg();
        (*p).methods = &raw const PATH_METHODS;
        pg_sys::add_path(output, p.cast());
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn plan(
    _root: *mut pg_sys::PlannerInfo,
    _rel: *mut pg_sys::RelOptInfo,
    best: *mut pg_sys::CustomPath,
    tlist: *mut pg_sys::List,
    _clauses: *mut pg_sys::List,
    _custom_plans: *mut pg_sys::List,
) -> *mut pg_sys::Plan {
    // SAFETY: the planner's arguments; a CustomScan node made as makeNode makes it.
    unsafe {
        let cs = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomScan>()).cast::<pg_sys::CustomScan>();
        (*cs).scan.plan.type_ = pg_sys::NodeTag::T_CustomScan;
        (*cs).scan.plan.targetlist = tlist;
        (*cs).scan.scanrelid = 0; // no relation scanned: the tuple is the count
        // the scan's tuple is the count(*) itself; setrefs points the target list at it
        (*cs).custom_scan_tlist = pg_sys::copyObjectImpl(tlist.cast()).cast();
        let all = PgList::<pg_sys::Node>::from_pg((*best).custom_private);
        let mut private = PgList::<pg_sys::Node>::new();
        for i in 0..all.len() - 1 {
            private.push(all.get_ptr(i).unwrap());
        }
        let mut exprs = PgList::<pg_sys::Node>::new();
        exprs.push(all.get_ptr(all.len() - 1).unwrap());
        (*cs).custom_private = private.into_pg();
        (*cs).custom_exprs = exprs.into_pg();
        (*cs).flags = (*best).flags;
        (*cs).methods = &raw const SCAN_METHODS;
        cs.cast()
    }
}

#[repr(C)]
struct CountState {
    css: pg_sys::CustomScanState,
    heap: pg_sys::Relation,
    index: pg_sys::Relation,
    query: *mut pg_sys::ExprState,
    cursor: i32,
    done: bool,
}

#[pg_guard]
unsafe extern "C-unwind" fn create_state(_cscan: *mut pg_sys::CustomScan) -> *mut pg_sys::Node {
    // SAFETY: a CustomScanState as Postgres expects one; the executor fills in the rest.
    unsafe {
        let s = pg_sys::palloc0(std::mem::size_of::<CountState>()).cast::<pg_sys::CustomScanState>();
        (*s).ss.ps.type_ = pg_sys::NodeTag::T_CustomScanState;
        (*s).methods = &raw const EXEC_METHODS;
        (*s).slotOps = &raw const pg_sys::TTSOpsVirtual;
        s.cast()
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn begin(node: *mut pg_sys::CustomScanState, _estate: *mut pg_sys::EState, eflags: std::ffi::c_int) {
    // SAFETY: our node, as `create_state` made it, during ExecInitNode.
    unsafe {
        if eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32 != 0 {
            return;
        }
        let s = node.cast::<CountState>();
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        let private = PgList::<pg_sys::Node>::from_pg((*cs).custom_private);
        let heap = pg_sys::Oid::from((*private.get_ptr(1).unwrap().cast::<pg_sys::Integer>()).ival as u32);
        (*s).heap = pg_sys::table_open(heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        (*s).index = pg_sys::index_open(Private::from_list((*cs).custom_private).index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        crate::am::check_shape((*s).index);
        let exprs = PgList::<pg_sys::Expr>::from_pg((*cs).custom_exprs);
        (*s).query = pg_sys::ExecInitExpr(exprs.get_ptr(0).unwrap(), &mut (*node).ss.ps);
        (*s).cursor = cursor_position((*node).ss.ps.state, pg_sys::exprLocation(exprs.get_ptr(0).unwrap().cast()));
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next(ss: *mut pg_sys::ScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: called by ExecScan with our node; the scan slot holds the one int8 column.
    unsafe {
        let s = ss.cast::<CountState>();
        let slot = (*ss).ss_ScanTupleSlot;
        pg_sys::ExecClearTuple(slot);
        if (*s).done {
            return slot;
        }
        (*s).done = true;
        let n = count(s);
        *(*slot).tts_values = pg_sys::Datum::from(n as i64);
        *(*slot).tts_isnull = false;
        pg_sys::ExecStoreVirtualTuple(slot)
    }
}

/// The count under the query's snapshot, with the stale-view check (spec "Count"). The index may
/// change while it is counted: VACUUM excludes rows, removes them from the heap and marks their
/// pages all-visible, and a view opened before that still holds them. So the metapage is read
/// again after the count:
/// - the same generation: the count stands;
/// - only exclusions changed: the rows excluded meanwhile that the count took from the visibility
///   map are counted and subtracted;
/// - segments or the pending list changed: on a primary the count is made again on the new state
///   (which holds every row the snapshot sees: VACUUM drops only rows dead to every snapshot), at
///   most three times, then with every match checked in the heap; during recovery the query is
///   cancelled as a serialization failure, since rows the primary dropped may still be visible to
///   an older snapshot here.
unsafe fn count(s: *mut CountState) -> u64 {
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let ps = &raw mut (*s).css.ss.ps;
        let snapshot = (*(*ps).state).es_snapshot;
        pg_sys::PredicateLockRelation((*s).heap, snapshot); // a no-op unless SERIALIZABLE
        let rel = PgRelation::from_pg((*s).index);
        let text = crate::scan::exec::query_text((*s).query, (*ps).ps_ExprContext).unwrap_or_default();
        let at = || EngineAt::Query { text: &text, cursor: (*s).cursor, relation: Some(((*(*s).heap).rd_id, (*(*s).index).rd_id)) };
        let parse = |view: &View| bitbm25::Query::parse_tin(&view.options.analyzer, &text).unwrap_or_else(|e| raise_engine(e, at()));
        let run = |parts: Vec<Part>, q: bitbm25::Query, vis: &mut dyn FnMut(&Search) -> std::io::Result<u64>| {
            let search = Search::new(parts, q).unwrap_or_else(|e| raise_engine(e, at())).interrupt(crate::diag::engine_interrupt);
            vis(&search).unwrap_or_else(|e| raise_engine(e, EngineAt::Other))
        };
        for attempt in 0..3 {
            let view = crate::view::open_view(&rel);
            if attempt == 0 {
                crate::inject::injection_point(c"bitbm25-count-before-vm");
            }
            let q = parse(&view);
            let mut vis = HeapVisibility::new((*s).heap, snapshot, true);
            PASSES.fetch_add(1, Relaxed);
            let n = run(view.all_parts(), q.clone(), &mut |search| search.count(&mut vis));
            if crate::page::meta::read_meta(&rel).generation == view.generation {
                return n;
            }
            if let Some(grown) = newly_excluded(&view, &crate::view::open_view(&rel)) {
                let over = if grown.is_empty() { 0 } else { run(grown, q, &mut |search| search.count(&mut MapOnly(&vis))) };
                return n - over;
            }
            if pg_sys::RecoveryInProgress() {
                crate::diag::Diag::new("replica-page-reused", PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE, "replay changed the index while this query counted its rows; retry")
                    .hint("Run the statement again.")
                    .raise();
            }
        }
        let view = crate::view::open_view(&rel);
        let mut vis = HeapVisibility::new((*s).heap, snapshot, false);
        PASSES.fetch_add(1, Relaxed);
        run(view.all_parts(), parse(&view), &mut |search| search.count(&mut vis))
    }
}

/// If `new` differs from `old` in exclusions alone: each segment whose exclusion changed, with an
/// exclusion that leaves in only the rows excluded since `old` (none if no exclusion changed).
/// None if the segments or the pending list differ.
fn newly_excluded(old: &View, new: &View) -> Option<Vec<Part>> {
    let same = old.pending_at == new.pending_at && old.entries.len() == new.entries.len() && old.entries.iter().zip(&new.entries).all(|(a, b)| a.chain.chain_id == b.chain.chain_id);
    if !same {
        return None;
    }
    let mut grown = Vec::new();
    for (i, (a, b)) in old.entries.iter().zip(&new.entries).enumerate() {
        if a.exclusion.map(|c| c.chain_id) == b.exclusion.map(|c| c.chain_id) {
            continue;
        }
        let segment = &old.parts[i].segment;
        let mut still: Vec<u64> = segment.live_ids(new.parts[i].exclusion.as_ref()).collect();
        still.sort_unstable();
        // what `old` excluded stays excluded, and so is every row still live: the rest is new
        let only_new = segment.exclude(old.parts[i].exclusion.as_ref(), |id| still.binary_search(&id).is_ok()).unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
        grown.push(Part::new(segment.clone(), Some(only_new)));
    }
    Some(grown)
}

/// A count's visibility map asked again, about the rows VACUUM excluded while it ran: those on a
/// page the map called all-visible were counted without a look at the heap.
struct MapOnly<'a>(&'a HeapVisibility);

impl Visibility for MapOnly<'_> {
    fn all_visible(&mut self, _: RangeInclusive<u64>) -> bool {
        false
    }

    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
        Ok(ids.iter().filter(|&&id| self.0.is_all_visible(id >> 16)).count() as u64)
    }
}

pub(crate) struct HeapVisibility {
    heap: pg_sys::Relation,
    snapshot: pg_sys::Snapshot,
    use_vm: bool,
    /// Blocks at the count's start: rows visible to the snapshot lie below.
    blocks: pg_sys::BlockNumber,
    /// The map's all-visible bits for those blocks, 32 to a word (none when `use_vm` is false).
    vm: Vec<u32>,
    /// Blocks not all-visible in the words before each word, and in all of them last.
    not_before: Vec<u32>,
    fetch: *mut pg_sys::IndexFetchTableData,
    slot: *mut pg_sys::TupleTableSlot,
    pub(crate) fetches: u64,
}

impl HeapVisibility {
    unsafe fn new(heap: pg_sys::Relation, snapshot: pg_sys::Snapshot, use_vm: bool) -> HeapVisibility {
        // SAFETY: the caller's open heap.
        unsafe {
            let am = (*heap).rd_tableam;
            let blocks = pg_sys::RelationGetNumberOfBlocksInFork(heap, pg_sys::ForkNumber::MAIN_FORKNUM);
            let vm = if use_vm { read_vm(heap, blocks) } else { Vec::new() };
            let mut not_before = Vec::with_capacity(vm.len() + 1);
            not_before.push(0);
            for w in &vm {
                not_before.push(not_before.last().unwrap() + w.count_zeros());
            }
            HeapVisibility {
                heap,
                snapshot,
                use_vm,
                blocks,
                vm,
                not_before,
                fetch: (*am).index_fetch_begin.expect("heap AM fetches")(heap),
                slot: pg_sys::table_slot_create(heap, std::ptr::null_mut()),
                fetches: 0,
            }
        }
    }
}

impl Drop for HeapVisibility {
    fn drop(&mut self) {
        // SAFETY: what `new` made, released once.
        unsafe {
            pg_sys::ExecDropSingleTupleTableSlot(self.slot);
            (*(*self.heap).rd_tableam).index_fetch_end.expect("heap AM fetches")(self.fetch);
        }
    }
}

impl Visibility for HeapVisibility {
    /// Every block the map covers is all-visible: every row the view holds lies below `blocks`
    /// (its heap insert came before the view), so the count is the engine's plain count.
    fn sees_everything(&self) -> bool {
        self.use_vm && self.blocks > 0 && self.not_before.last() == Some(&0)
    }

    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool {
        let (first, last) = ((*ids.start() >> 16) as pg_sys::BlockNumber, (*ids.end() >> 16) as pg_sys::BlockNumber);
        if ids.is_empty() {
            return true; // a block without matches (the engine's fold of no ids)
        }
        if !self.use_vm || last >= self.blocks {
            return false;
        }
        self.not_visible_in(first, last) == 0
    }

    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
        // SAFETY: an open heap and the fetch state made for it.
        let fetch_tuple = unsafe { (*(*self.heap).rd_tableam).index_fetch_tuple.expect("heap AM fetches") };
        let (mut n, mut fetched) = (0, 0);
        for &id in ids {
            // a row on an all-visible page is visible, as for an index-only scan
            if self.is_all_visible(id >> 16) {
                n += 1;
                continue;
            }
            pgrx::check_for_interrupts();
            fetched += 1;
            let mut tid = unpack(id);
            let (mut call_again, mut all_dead) = (false, false);
            // SAFETY: as above; the slot is the heap's own. Through pgrx's guard: under
            // SERIALIZABLE the fetch can raise a serialization failure, which must unwind the
            // engine's frames above this one rather than jump over them.
            if unsafe { pg_sys::ffi::pg_guard_ffi_boundary(|| fetch_tuple(self.fetch, &mut tid, self.snapshot, self.slot, &mut call_again, &mut all_dead)) } {
                n += 1;
            }
        }
        self.fetches += fetched;
        HEAP_FETCHES.fetch_add(fetched, Relaxed);
        Ok(n)
    }
}

impl HeapVisibility {
    fn is_all_visible(&self, block: u64) -> bool {
        block < self.blocks as u64 && self.vm.get(block as usize / 32).is_some_and(|w| w >> (block % 32) & 1 == 1)
    }

    /// Blocks in `first..=last` (both below `blocks`) the map doesn't mark all-visible.
    fn not_visible_in(&self, first: u32, last: u32) -> u32 {
        let (fw, lw) = (first as usize / 32, last as usize / 32);
        let not = |w: usize| !self.vm.get(w).copied().unwrap_or(0);
        let low = |b: u32| u32::MAX.checked_shl(b % 32 + 1).map_or(u32::MAX, |m| !m); // bits 0..=b
        if fw == lw {
            return (not(fw) & low(last) & u32::MAX << (first % 32)).count_ones();
        }
        (not(fw) >> (first % 32)).count_ones() + (self.not_before[lw] - self.not_before[fw + 1]) + (not(lw) & low(last)).count_ones()
    }
}

/// Layout of visibilitymap.c, unchanged since 9.6: after the page header, two bits a heap block,
/// four blocks a byte, the low bit of each pair all-visible.
const VM_BLOCKS_PER_PAGE: u32 = (pg_sys::BLCKSZ as u32 - crate::page::DATA_START as u32) * 4;

/// The visibility map's all-visible bits for heap blocks below `blocks`, 32 to a word, read
/// straight from the map's pages. The engine orders rows by length, so a block of its rows can
/// span the whole heap: asking `visibilitymap_get_status` page by page costs a count a call per
/// heap block per range, where this reads a map page per 32,672 heap blocks once.
unsafe fn read_vm(heap: pg_sys::Relation, blocks: u32) -> Vec<u32> {
    let mut words = vec![0u32; blocks.div_ceil(32) as usize];
    // SAFETY: the caller's open heap; a map page is read under its share lock.
    unsafe {
        if blocks == 0 || !pg_sys::smgrexists(pg_sys::RelationGetSmgr(heap), pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM) {
            return words; // no map yet: nothing is all-visible
        }
        let pages = pg_sys::RelationGetNumberOfBlocksInFork(heap, pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM);
        let per_page = VM_BLOCKS_PER_PAGE as usize / 32; // words a map page fills
        for p in 0..pages.min(blocks.div_ceil(VM_BLOCKS_PER_PAGE)) {
            let buf = pg_sys::ReadBufferExtended(heap, pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM, p, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pg_sys::LockBuffer(buf, pg_sys::BUFFER_LOCK_SHARE as i32);
            let map = pg_sys::BufferGetPage(buf).cast::<u8>().add(crate::page::DATA_START);
            let first = p as usize * per_page;
            for (i, w) in words[first..].iter_mut().take(per_page).enumerate() {
                *w = even_bits(map.add(i * 8).cast::<u64>().read_unaligned().to_le());
            }
            pg_sys::UnlockReleaseBuffer(buf);
        }
    }
    if blocks % 32 != 0 {
        *words.last_mut().unwrap() |= u32::MAX << (blocks % 32); // past the end: not counted as unknown
    }
    words
}

/// Bits 0, 2, ..., 62 of `x` as bits 0..32.
fn even_bits(mut x: u64) -> u32 {
    x &= 0x5555_5555_5555_5555;
    x = (x | x >> 1) & 0x3333_3333_3333_3333;
    x = (x | x >> 2) & 0x0f0f_0f0f_0f0f_0f0f;
    x = (x | x >> 4) & 0x00ff_00ff_00ff_00ff;
    x = (x | x >> 8) & 0x0000_ffff_0000_ffff;
    (x | x >> 16) as u32
}

#[pg_guard]
unsafe extern "C-unwind" fn exec(node: *mut pg_sys::CustomScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: ExecScan projects what `next` returns (no quals).
    unsafe { pg_sys::ExecScan(&mut (*node).ss, Some(next), Some(recheck)) }
}

#[pg_guard]
unsafe extern "C-unwind" fn recheck(_ss: *mut pg_sys::ScanState, _slot: *mut pg_sys::TupleTableSlot) -> bool {
    true
}

#[pg_guard]
unsafe extern "C-unwind" fn end(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; what `begin` opened.
    unsafe {
        let s = node.cast::<CountState>();
        if !(*s).heap.is_null() {
            pg_sys::index_close((*s).index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            pg_sys::table_close((*s).heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn rescan(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; the count is made again (the query may have new parameters).
    unsafe {
        (*node.cast::<CountState>()).done = false;
        pg_sys::ExecScanReScan(&mut (*node).ss);
    }
}
