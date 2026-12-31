//! `count(*)` and aggregates in the index (spec "Count", "Aggregates and MVCC"): for one table
//! whose restrictions the index's tree holds entirely, one custom scan returns `count(*)`, or the
//! keys and aggregates `scan::agg` recognized, computed by the engine over any number of keys.
//! The engine reads visibility through `HeapVisibility`: a range of ids on pages the visibility
//! map marks all-visible needs no heap read; other ids are fetched under the query's snapshot.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::io;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{Agg, AggParts, AggState, Aggregated, Group, GroupKey, Part, Search, Value, Visibility};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use crate::diag::{cursor_position, raise_engine, EngineAt};
use crate::ids::unpack;
use crate::scan::agg::{AggScan, Fin, Item};
use crate::scan::exec::{Counting, HostCounters};
use crate::scan::plan::Private;
use crate::scan::pred::PlanPred;
use crate::scan::spill::LogTapes;
use crate::view::View;
use crate::scan::Elements;

/// Heap rows fetched by counts in this backend (`bitbm25.test_heap_fetches`).
pub(crate) static HEAP_FETCHES: AtomicU64 = AtomicU64::new(0);
/// Full counts this backend's count scans made (for tests).
pub(crate) static PASSES: AtomicU64 = AtomicU64::new(0);
/// Counts and aggregates this backend corrected for rows excluded while they ran, without a new
/// pass (`newly_excluded`; `bitbm25.measure_count_corrections`).
#[cfg(feature = "measure")]
pub(crate) static CORRECTIONS: AtomicU64 = AtomicU64::new(0);

/// Counts a corrected count or aggregate (measure builds).
fn corrected() {
    #[cfg(feature = "measure")]
    CORRECTIONS.fetch_add(1, Relaxed);
}

pub(crate) static mut PATH_METHODS: pg_sys::CustomPathMethods =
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

/// The aggregate scan's plan from its path (`agg::create_group_paths` laid out its private list:
/// the Private, the heap, the rel, the `AggScan`, the tuple's expressions, HAVING, the values):
/// the tuple is the keys and aggregates (ruling A1); setrefs points the target list and the
/// HAVING qual at it. In window mode (`agg::create_window_paths`: one child plan, the tuple's
/// expressions the `WindowFunc`s) the tuple is the child's columns, then one placeholder per
/// window aggregate, which replaces it in the target list too (N1).
#[pg_guard]
unsafe extern "C-unwind" fn plan(
    _root: *mut pg_sys::PlannerInfo,
    _rel: *mut pg_sys::RelOptInfo,
    best: *mut pg_sys::CustomPath,
    tlist: *mut pg_sys::List,
    _clauses: *mut pg_sys::List,
    custom_plans: *mut pg_sys::List,
) -> *mut pg_sys::Plan {
    // SAFETY: the planner's arguments; a CustomScan node made as makeNode makes it.
    unsafe {
        let all = PgList::<pg_sys::Node>::from_pg((*best).custom_private);
        let at = |i: usize| all.at(i).unwrap_or(std::ptr::null_mut());
        let cs = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomScan>()).cast::<pg_sys::CustomScan>();
        (*cs).scan.plan.type_ = pg_sys::NodeTag::T_CustomScan;
        (*cs).scan.plan.targetlist = tlist;
        (*cs).scan.scanrelid = 0; // no relation scanned
        let mut tuple: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg(at(4).cast()).ptrs().collect();
        if let Some(child) = PgList::<pg_sys::Plan>::from_pg(custom_plans).at(0) {
            let funcs = std::mem::take(&mut tuple);
            tuple = PgList::<pg_sys::TargetEntry>::from_pg((*child).targetlist).ptrs().map(|t| (*t).expr.cast()).collect();
            let values: Vec<*mut pg_sys::Node> = funcs.iter().enumerate().map(|(i, &f)| window_value(i, f.cast())).collect();
            (*cs).scan.plan.targetlist = replace_nodes(tlist.cast(), &funcs, &values).cast();
            tuple.extend(values);
            (*cs).custom_plans = custom_plans;
        }
        let mut scan_tlist = PgList::<pg_sys::TargetEntry>::new();
        for (i, e) in tuple.into_iter().enumerate() {
            scan_tlist.push(pg_sys::makeTargetEntry(pg_sys::copyObjectImpl(e.cast()).cast(), (i + 1) as i16, std::ptr::null_mut(), false));
        }
        (*cs).custom_scan_tlist = scan_tlist.into_pg();
        (*cs).scan.plan.qual = pg_sys::copyObjectImpl(at(5).cast()).cast();
        let mut private = PgList::<pg_sys::Node>::new();
        (0..4).for_each(|i| private.push(at(i)));
        (*cs).custom_private = private.into_pg();
        (*cs).custom_exprs = at(6).cast();
        (*cs).flags = (*best).flags;
        (*cs).methods = &raw const SCAN_METHODS;
        cs.cast()
    }
}

/// `bitbm25.window_value(slot, NULL::type)`, the placeholder for window aggregate `slot` (`f`).
unsafe fn window_value(slot: usize, f: *mut pg_sys::WindowFunc) -> *mut pg_sys::Node {
    // SAFETY: nodes made as their make functions make them.
    unsafe {
        let mut args = PgList::<pg_sys::Node>::new();
        args.push(pg_sys::makeConst(pg_sys::INT4OID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(slot as i32), false, true).cast());
        args.push(pg_sys::makeNullConst((*f).wintype, -1, (*f).wincollid).cast());
        let func = crate::scan::window_value_function().expect("bitbm25.window_value exists with the extension");
        pg_sys::makeFuncExpr(func, (*f).wintype, args.into_pg(), (*f).wincollid, (*f).wincollid, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL).cast()
    }
}

/// `node` with each subexpression `equal()` to `from[i]` replaced by a copy of `to[i]`.
unsafe fn replace_nodes(node: *mut pg_sys::Node, from: &[*mut pg_sys::Node], to: &[*mut pg_sys::Node]) -> *mut pg_sys::Node {
    struct Cx<'a>(&'a [*mut pg_sys::Node], &'a [*mut pg_sys::Node]);
    #[pg_guard]
    unsafe extern "C-unwind" fn mutate(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> *mut pg_sys::Node {
        // SAFETY: the mutator protocol; `cx` is a Cx.
        unsafe {
            let c = &*cx.cast::<Cx>();
            if let Some(i) = (!node.is_null()).then(|| c.0.iter().position(|&f| pg_sys::equal(f.cast(), node.cast()))).flatten() {
                return pg_sys::copyObjectImpl(c.1[i].cast()).cast();
            }
            pg_sys::expression_tree_mutator_impl(node, Some(mutate), cx)
        }
    }
    let cx = Cx(from, to);
    // SAFETY: as above.
    unsafe { mutate(node, (&cx as *const Cx).cast_mut().cast()) }
}

#[repr(C)]
struct CountState {
    css: pg_sys::CustomScanState,
    heap: pg_sys::Relation,
    index: pg_sys::Relation,
    inner: *mut CountInner,
}

struct CountInner {
    private: Private,
    scan: AggScan,
    exprs: Vec<*mut pg_sys::ExprState>,
    carets: Vec<i32>,
    /// The output rows still to return (None: not computed yet).
    rows: Option<Rows>,
    /// What the executions before this one took of temporary files.
    spilled: Option<Spill>,
    /// Window mode: the aggregates' values, computed once (None: not yet).
    window: Option<Vec<(pg_sys::Datum, bool)>>,
    /// Each execution's memory, the run's and the window's values: the query's until the first
    /// rescan, then a child of it that each rescan resets.
    cx: pg_sys::MemoryContext,
    /// The moments' finalization calls, made once per scan.
    calls: crate::scan::agg::Calls,
    /// Under `EXPLAIN ANALYZE` (the node instrumented), what the scan reads (A4).
    counting: Option<Box<Counting>>,
}

/// The count scan's counters and what EXPLAIN checks them against, if `node` is an instrumented
/// count or aggregate scan's.
pub(crate) unsafe fn counters_of(node: *mut pg_sys::CustomScanState) -> Option<(HostCounters, pg_sys::Oid, Vec<pg_sys::Relation>)> {
    // SAFETY: a scan node of ours; its state lives until ExecutorEnd, after EXPLAIN.
    unsafe {
        if !std::ptr::eq((*node).methods, &raw const EXEC_METHODS) {
            return None;
        }
        let s = node.cast::<CountState>();
        let c = (*s).inner.as_ref()?.counting.as_ref()?.read();
        Some((c, (*(*s).heap).rd_id, vec![(*s).index]))
    }
}

/// `search`, counting if the scan counts.
fn count_search(inner: &CountInner, search: Search) -> Search {
    match &inner.counting {
        Some(c) => c.search(search),
        None => search,
    }
}

/// `view`'s pending rows, searched, counted if the scan counts.
fn count_pending(inner: &CountInner, view: &View) {
    if let Some(c) = &inner.counting {
        c.pending(view);
    }
}

/// Where opening views starts counting from: the cache files mapped and built so far
/// (`cache::files`) and the pending parts built and rewritten (`view::prepared_mark`).
fn opened_mark() -> ((u64, u64), crate::view::PreparedMark) {
    (crate::cache::files(), crate::view::prepared_mark())
}

/// What opening views did since `at` (`opened_mark` then): cache files mapped and built, pending
/// parts built and rewritten, and the compaction peak; counted if the scan counts.
fn count_opened(inner: &CountInner, at: ((u64, u64), crate::view::PreparedMark)) {
    if let Some(c) = &inner.counting {
        c.files_since(at.0);
        c.prepared_since(at.1);
    }
}

/// A count's heap fetches (`vis`), counted if the scan counts.
fn count_fetches(inner: &CountInner, vis: &HeapVisibility) {
    if let Some(c) = &inner.counting {
        c.fetched(vis.fetches, vis.pages.iter().flatten().copied());
    }
}

/// One output row: the keys' values (empty without GROUP BY), each aggregate's state.
struct OutRow {
    key: Vec<Value<'static>>,
    states: Vec<AggState>,
}

/// An execution's output rows.
enum Rows {
    /// All of them.
    Made(std::vec::IntoIter<OutRow>),
    /// Each made as it is asked for: the aggregate passed its budget. (In a box: a scan has room for
    /// this whether it needs it or not.)
    Parts(Box<Parts>),
}

struct Parts {
    groups: AggParts,
    tapes: LogTapes,
    shape: Shape,
}

impl Rows {
    /// The next row. With the last one the last temporary file is gone.
    fn next(&mut self) -> Option<OutRow> {
        match self {
            Rows::Made(rows) => rows.next(),
            Rows::Parts(p) => p.groups.next_group(&mut p.tapes).unwrap_or_else(|e| crate::scan::agg::raise_aggregate_error(e)).map(|g| p.shape.row(g)),
        }
    }

    /// Ends an execution that may not have read its last row. Not one that failed (`LogTapes`).
    fn close(&mut self) {
        if let Rows::Parts(p) = self {
            p.tapes.close_all();
        }
    }

    fn spill(&self) -> Option<Spill> {
        let Rows::Parts(p) = self else { return None };
        p.groups.spilled().map(|s| Spill { batches: s.batches, memory: s.peak as u64, disk: p.tapes.disk() })
    }
}

/// How the engine's groups become output rows: the first `aggs` states are the row's. Those after them
/// are the minimum and the maximum of a float sum's input, which it takes: `ranges` has the sum's
/// place and the first of the two's.
struct Shape {
    aggs: usize,
    ranges: Vec<(usize, usize)>,
}

impl Shape {
    fn row(&self, g: Group) -> OutRow {
        let mut states = g.states;
        for &(k, at) in &self.ranges {
            (states[k].min, states[k].max) = (states[at].min.clone(), states[at + 1].max.clone());
        }
        states.truncate(self.aggs);
        OutRow { key: g.key, states }
    }
}

/// What executions took of temporary files, as HashAggregate reports it: the tapes read into memory,
/// all together, and the most memory and disk of any, in bytes.
#[derive(Clone, Copy)]
pub(crate) struct Spill {
    pub(crate) batches: u64,
    pub(crate) memory: u64,
    pub(crate) disk: u64,
}

impl CountInner {
    /// The scan's executions', this one's included.
    fn spill(&self) -> Option<Spill> {
        match (self.spilled, self.rows.as_ref().and_then(Rows::spill)) {
            (Some(a), Some(b)) => Some(Spill { batches: a.batches + b.batches, memory: a.memory.max(b.memory), disk: a.disk.max(b.disk) }),
            (a, b) => a.or(b),
        }
    }
}

/// What `node`, if it is an aggregate scan, took of temporary files; None if it wrote none.
pub(crate) unsafe fn spill_of(node: *mut pg_sys::CustomScanState) -> Option<Spill> {
    // SAFETY: a scan node of ours; its state lives until ExecutorEnd, after EXPLAIN.
    unsafe {
        if !std::ptr::eq((*node).methods, &raw const EXEC_METHODS) {
            return None;
        }
        (*node.cast::<CountState>()).inner.as_ref()?.spill()
    }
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
unsafe extern "C-unwind" fn free_inner(arg: *mut std::ffi::c_void) {
    // SAFETY: the Box made in `begin`, freed once, at the end of the query's memory.
    unsafe {
        let s = arg.cast::<CountState>();
        if !(*s).inner.is_null() {
            drop(Box::from_raw((*s).inner));
            (*s).inner = std::ptr::null_mut();
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn begin(node: *mut pg_sys::CustomScanState, estate: *mut pg_sys::EState, eflags: std::ffi::c_int) {
    // SAFETY: our node, as `create_state` made it, during ExecInitNode.
    unsafe {
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        // window mode: the child, EXPLAIN's too
        if let Some(child) = PgList::<pg_sys::Plan>::from_pg((*cs).custom_plans).at(0) {
            let mut l = PgList::<pg_sys::PlanState>::new();
            l.push(pg_sys::ExecInitNode(child, estate, eflags));
            (*node).custom_ps = l.into_pg();
        }
        if eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32 != 0 {
            return;
        }
        let s = node.cast::<CountState>();
        let list = PgList::<pg_sys::Node>::from_pg((*cs).custom_private);
        let heap = pg_sys::Oid::from((*list.at(1).unwrap().cast::<pg_sys::Integer>()).ival as u32);
        let plan = list.at(3).unwrap().cast::<pg_sys::Const>();
        let private = Private::from_list((*cs).custom_private);
        (*s).heap = pg_sys::table_open(heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        (*s).index = pg_sys::index_open(private.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        // the plan as planning decided it (nothing re-derived from the target list), its constants
        // of their columns' kinds
        let rel = PgRelation::from_pg((*s).index);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let scan = AggScan::decode(<&[u8] as FromDatum>::from_polymorphic_datum((*plan).constvalue, false, pg_sys::BYTEAOID).unwrap_or(&[]), &desc);
        let (mut exprs, mut carets) = (Vec::new(), Vec::new());
        for e in PgList::<pg_sys::Expr>::from_pg((*cs).custom_exprs).ptrs() {
            exprs.push(pg_sys::ExecInitExpr(e, &mut (*node).ss.ps));
            carets.push(pg_sys::exprLocation(e.cast())); // (a caret only when an error needs one)
        }
        let cx = (*estate).es_query_cxt;
        (*s).inner = Box::into_raw(Box::new(CountInner { private, scan, exprs, carets, rows: None, spilled: None, window: None, cx, calls: crate::scan::agg::Calls::new(cx), counting: None }));
        let cb = pg_sys::MemoryContextAlloc((*estate).es_query_cxt, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
        (*cb).func = Some(free_inner);
        (*cb).arg = s.cast();
        pg_sys::MemoryContextRegisterResetCallback((*estate).es_query_cxt, cb);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next(ss: *mut pg_sys::ScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: called by ExecScan with our node; the scan slot holds the tuple: keys, aggregates.
    unsafe {
        let s = ss.cast::<CountState>();
        let inner = &mut *(*s).inner;
        let slot = (*ss).ss_ScanTupleSlot;
        pg_sys::ExecClearTuple(slot);
        // counted only on an instrumented node (set after `begin`, so read here)
        if inner.counting.is_none() && !(*s).css.ss.ps.instrument.is_null() {
            inner.counting = Some(Box::default());
        }
        if let Some(child) = PgList::<pg_sys::PlanState>::from_pg((*s).css.custom_ps).at(0) {
            return window_next(s, inner, child, slot);
        }
        if inner.rows.is_none() {
            inner.rows = Some(pgrx::PgMemoryContexts::For(inner.cx).switch_to(|_| run(s, inner)));
        }
        let Some(g) = inner.rows.as_mut().unwrap().next() else { return slot };
        // the row's values in the per-tuple memory ExecScan resets before the next fetch
        let (mut keys, mut states, calls) = (g.key.iter(), g.states.iter(), &mut inner.calls);
        pgrx::PgMemoryContexts::For((*(*ss).ps.ps_ExprContext).ecxt_per_tuple_memory).switch_to(|_| {
            for (i, item) in inner.scan.items.iter().enumerate() {
                let (d, null) = match item {
                    Item::Key(k) => crate::scan::agg::key_datum(k, keys.next().expect("a value per key")),
                    Item::Agg(a) => crate::scan::agg::finalize(a, states.next().expect("a state per aggregate"), calls),
                };
                *(*slot).tts_values.add(i) = d;
                *(*slot).tts_isnull.add(i) = null;
            }
        });
        pg_sys::ExecStoreVirtualTuple(slot)
    }
}

/// Window mode's next row: the child's next row, followed by the window aggregates' values, which
/// the first row computes over every match (no keys: one group), in the execution's memory, as
/// every row holds them (no row, nothing computed, as WindowAgg).
unsafe fn window_next(s: *mut CountState, inner: &mut CountInner, child: *mut pg_sys::PlanState, slot: *mut pg_sys::TupleTableSlot) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: our node, its child and its scan slot (the child's columns, then the values).
    unsafe {
        // (ExecProcNode, an inline function)
        if !(*child).chgParam.is_null() {
            pg_sys::ExecReScan(child);
        }
        let row = (*child).ExecProcNode.expect("an initialized node")(child);
        if row.is_null() || (*row).tts_flags & pg_sys::TTS_FLAG_EMPTY as u16 != 0 {
            return slot;
        }
        if inner.window.is_none() {
            let values = pgrx::PgMemoryContexts::For(inner.cx).switch_to(|_| {
                let mut rows = run(s, inner);
                let g = rows.next().expect("one row without keys");
                inner.rows = Some(rows); // (for `spill`)
                inner.scan.aggs().iter().zip(&g.states).map(|(a, st)| crate::scan::agg::finalize(a, st, &mut inner.calls)).collect::<Vec<_>>()
            });
            inner.window = Some(values);
        }
        pg_sys::slot_getallattrs(row);
        let n = (*(*row).tts_tupleDescriptor).natts as usize;
        std::ptr::copy_nonoverlapping((*row).tts_values, (*slot).tts_values, n);
        std::ptr::copy_nonoverlapping((*row).tts_isnull, (*slot).tts_isnull, n);
        for (j, &(d, null)) in inner.window.as_ref().unwrap().iter().enumerate() {
            *(*slot).tts_values.add(n + j) = d;
            *(*slot).tts_isnull.add(n + j) = null;
        }
        pg_sys::ExecStoreVirtualTuple(slot)
    }
}

/// The output rows: one without GROUP BY (zero rows included), one per group with it.
unsafe fn run(s: *mut CountState, inner: &mut CountInner) -> Rows {
    let keys = inner.scan.keys();
    let plans = inner.scan.aggs();
    // each aggregate with its FILTER (made the engine's `Filtered` per run, under its view)
    let mut asked: Vec<(Agg, Option<PlanPred>)> = plans.iter().map(|a| (a.agg.clone(), a.filter.clone())).collect();
    let n = asked.len();
    // count mode: count(*) alone, the count path and its protocol
    if keys.is_empty() && asked == [(Agg::Count(None), None)] {
        let opened = opened_mark();
        // SAFETY: our node.
        let n = unsafe { count(s, inner) };
        count_opened(inner, opened);
        let mut st = AggState::default();
        st.count = n;
        return Rows::Made(vec![OutRow { key: Vec::new(), states: vec![st] }].into_iter());
    }
    // a float sum's overflow is told from its inputs' range: min and max asked for too, under
    // the same FILTER (M5)
    let mut ranges = Vec::new();
    for (k, a) in plans.iter().enumerate() {
        if let (Agg::Sum(c) | Agg::Avg(c) | Agg::SumDistinct(c) | Agg::AvgDistinct(c), true) = (&a.agg, a.input == pg_sys::FLOAT4OID || a.input == pg_sys::FLOAT8OID) {
            ranges.push((k, asked.len()));
            asked.extend([(Agg::Min(*c), a.filter.clone()), (Agg::Max(*c), a.filter.clone())]);
        }
    }
    if asked.iter().any(|(a, _)| matches!(a, Agg::Percentile { cont: true, .. })) {
        crate::scan::agg::round_percentiles_as_server();
    }
    let opened = opened_mark();
    // SAFETY: our node.
    let (out, tapes) = unsafe { aggregate(s, inner, &asked, &keys) };
    count_opened(inner, opened);
    let shape = Shape { aggs: n, ranges };
    match out {
        Aggregated::Whole(out) => {
            let mut groups: Vec<OutRow> = out.groups.into_iter().map(|g| shape.row(g)).collect();
            if keys.is_empty() && groups.is_empty() {
                groups.push(OutRow { key: Vec::new(), states: vec![AggState::default(); n] });
            }
            Rows::Made(groups.into_iter())
        }
        Aggregated::Parts(mut groups) => {
            for (i, a) in plans.iter().enumerate() {
                // (a negative top raises, for a group with rows: `finalize`)
                if let Fin::Facet { top: Some(top @ 0..) } = a.fin {
                    groups.facet_top(i, top as usize);
                }
            }
            Rows::Parts(Box::new(Parts { groups, tapes, shape }))
        }
    }
}

/// The custom_exprs evaluated (None for NULL), with their types.
unsafe fn values(s: *mut CountState, inner: &CountInner) -> Vec<Option<(pg_sys::Datum, pg_sys::Oid)>> {
    // SAFETY: our node's expressions and context.
    unsafe {
        let econtext = (*s).css.ss.ps.ps_ExprContext;
        inner
            .exprs
            .iter()
            .map(|&e| {
                let mut isnull = false;
                let f = (*e).evalfunc.expect("an ExprState evaluates");
                let d = pg_sys::ffi::pg_guard_ffi_boundary(|| f(e, econtext, &mut isnull));
                (!isnull).then(|| (d, pg_sys::exprType((*e).expr.cast())))
            })
            .collect()
    }
}

/// The engine's predicate over `view`, under its descriptor.
unsafe fn pred_for(s: *mut CountState, inner: &CountInner, values: &[Option<(pg_sys::Datum, pg_sys::Oid)>], view: &View) -> (bitbm25::Pred, std::sync::Arc<bitbm25::Schema>, crate::scan::exec::LeafTexts) {
    // SAFETY: our node.
    let (pred, schema, _, texts) = unsafe { preds_for(s, inner, values, view, &[]) };
    (pred, schema, texts)
}

/// The engine's predicate over `view`, the aggregates `asked` with each FILTER the engine's
/// `Filtered` (a FILTER's tree is the scan's with its own top: the same leaves and values), and
/// the scan predicate's leaf texts, where its build errors are raised.
unsafe fn preds_for(s: *mut CountState, inner: &CountInner, values: &[Option<(pg_sys::Datum, pg_sys::Oid)>], view: &View, asked: &[(Agg, Option<PlanPred>)]) -> (bitbm25::Pred, std::sync::Arc<bitbm25::Schema>, Vec<Agg>, crate::scan::exec::LeafTexts) {
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    // SAFETY: our node's open relations.
    let relation = unsafe { Some(((*(*s).heap).rd_id, (*(*s).index).rd_id)) };
    // (as the row scan: the impure columns change only a typed jsonb filter's leaf)
    let json = inner.private.tree.pred.has_json_typed_filter() || asked.iter().any(|(_, f)| f.as_ref().is_some_and(PlanPred::has_json_typed_filter));
    let impure = if json { view.impure() } else { Default::default() };
    let pred_of = |tree: &crate::scan::pred::Tree| crate::scan::exec::engine_pred(tree, values, &view.desc, &schema, &impure, &inner.carets, (*s).css.ss.ps.state, relation, None);
    let (pred, _, _, texts) = pred_of(&inner.private.tree);
    let aggs = asked
        .iter()
        .map(|(a, f)| match f {
            Some(f) => Agg::Filtered(Box::new(a.clone()), pred_of(&crate::scan::pred::Tree { pred: f.clone(), ..inner.private.tree.clone() }).0),
            None => a.clone(),
        })
        .collect();
    (pred, schema, aggs, texts)
}

fn raise<T>(e: std::io::Error) -> T {
    raise_engine(e, EngineAt::Other)
}

/// The count under the query's snapshot, with the stale-view check (spec "Count"). The index may
/// change while it is counted: VACUUM excludes rows, removes them from the heap and marks their
/// pages all-visible, and a view opened before that still holds them. So the metapage is read
/// again after the count:
/// - the same generation: the count stands;
/// - only exclusions changed: the rows excluded meanwhile that the count took from the visibility
///   map are counted and subtracted;
/// - segments or the pending list changed: the count is made again on the new state, at most three
///   times, then with every match checked in the heap. The new state holds every row the snapshot
///   sees: VACUUM drops only rows dead to every snapshot, and on a standby replay stops before it
///   drops one that a snapshot there still sees (`page::reread::current`).
unsafe fn count(s: *mut CountState, inner: &CountInner) -> u64 {
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let ps = &raw mut (*s).css.ss.ps;
        let snapshot = (*(*ps).state).es_snapshot;
        pg_sys::PredicateLockRelation((*s).heap, snapshot); // a no-op unless SERIALIZABLE
        let rel = PgRelation::from_pg((*s).index);
        let values = values(s, inner);
        let search = |parts: Vec<Part>, view: &View| {
            // the plain case (one ==> on a one-field index): the query alone, as before the tree
            if crate::scan::exec::plain(&inner.private.tree, &view.desc) {
                let leaf = &inner.private.tree.leaves[0];
                let Some((d, _)) = values[leaf.query as usize] else { return None };
                let text = <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID).unwrap_or("");
                let schema = crate::descriptor::engine_schema_of(&view.desc);
                let at = EngineAt::Query { text, cursor: cursor_position((*s).css.ss.ps.state, inner.carets[leaf.query as usize]), relation: Some(((*(*s).heap).rd_id, (*(*s).index).rd_id)), column: Some(crate::scan::exec::leaf_column(&view.desc, 0)) };
                let (query, weight) = crate::tinql::parse(&schema.fields[0], text).unwrap_or_else(|e| raise_engine(e, at));
                let search = Search::new(parts, bitbm25::Pred::Leaf { field: 0, query, weight }).unwrap_or_else(|e| match crate::diag::query_leaf(&e) {
                    Some(_) => raise_engine(e, at),
                    None => raise(e),
                });
                return Some(count_search(inner, search.interrupt(crate::diag::engine_interrupt)));
            }
            let (pred, schema, texts) = pred_for(s, inner, &values, view);
            Some(count_search(inner, Search::in_schema(schema, parts, pred).unwrap_or_else(|e| texts.raise(e)).interrupt(crate::diag::engine_interrupt)))
        };
        for attempt in 0..3 {
            let view = crate::view::open_view(&rel);
            if attempt == 0 {
                crate::inject::injection_point(c"bitbm25-count-before-vm");
            }
            let mut vis = HeapVisibility::new((*s).heap, snapshot, true).counting(inner.counting.is_some());
            PASSES.fetch_add(1, Relaxed);
            count_pending(inner, &view);
            let n = search(view.all_parts(), &view).map_or(Ok(0), |s| s.count(&mut vis)).unwrap_or_else(raise);
            count_fetches(inner, &vis);
            if crate::page::meta::read_meta(&rel).generation == view.generation {
                return n;
            }
            if let Some(grown) = newly_excluded(&view, &crate::view::open_view(&rel)) {
                let over = if grown.is_empty() { 0 } else { search(grown, &view).map_or(Ok(0), |s| s.count(&mut MapOnly(&vis))).unwrap_or_else(raise) };
                corrected();
                return n - over;
            }
        }
        let view = crate::view::open_view(&rel);
        let mut vis = HeapVisibility::new((*s).heap, snapshot, false).counting(inner.counting.is_some());
        PASSES.fetch_add(1, Relaxed);
        count_pending(inner, &view);
        let n = search(view.all_parts(), &view).map_or(Ok(0), |s| s.count(&mut vis)).unwrap_or_else(raise);
        count_fetches(inner, &vis);
        n
    }
}

/// The aggregates under the query's snapshot, with the same stale-view check as `count` (spec
/// "Aggregates and MVCC"): when only exclusions changed, the rows excluded meanwhile are
/// aggregated with what the visibility map said the first time and subtracted if every aggregate
/// subtracts exactly (counts, integer and numeric sums); otherwise, and after a flush or merge, the
/// run is made again, at most three times, then with every row checked in the heap. A pushed
/// expression's error from a run whose view went stale may come from a row VACUUM removed meanwhile
/// (B6): that run is made again too, as is a failed subtraction; the last, heap-checked run sees
/// only rows its snapshot sees, and raises its error as is.
///
/// A run past its budget writes its rows to temporary files, which it returns with its groups: those are
/// made as they are asked for. The visibility of every row is settled before that, so the same
/// check covers it. Nothing is subtracted from such a run: on any change it is made again, from
/// nothing.
unsafe fn aggregate(s: *mut CountState, inner: &CountInner, asked: &[(Agg, Option<PlanPred>)], keys: &[GroupKey]) -> (Aggregated, LogTapes) {
    let budget = crate::scan::agg::budget();
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let ps = &raw mut (*s).css.ss.ps;
        let snapshot = (*(*ps).state).es_snapshot;
        pg_sys::PredicateLockRelation((*s).heap, snapshot);
        let rel = PgRelation::from_pg((*s).index);
        let values = values(s, inner);
        let search = |parts: Vec<Part>, view: &View| {
            let (pred, schema, aggs, texts) = preds_for(s, inner, &values, view, asked);
            (count_search(inner, Search::in_schema(schema, parts, pred).unwrap_or_else(|e| texts.raise(e)).interrupt(crate::diag::engine_interrupt)), aggs)
        };
        for attempt in 0..3 {
            let view = crate::view::open_view(&rel);
            if attempt == 0 {
                crate::inject::injection_point(c"bitbm25-count-before-vm");
            }
            let mut vis = HeapVisibility::new((*s).heap, snapshot, true).counting(inner.counting.is_some());
            PASSES.fetch_add(1, Relaxed);
            count_pending(inner, &view);
            let (search_all, aggs) = search(view.all_parts(), &view);
            let mut tapes = LogTapes::new(inner.cx, budget);
            let run = search_all.aggregate_spilling(&aggs, keys, budget, &mut vis, &mut tapes);
            count_fetches(inner, &vis);
            let current = crate::page::meta::read_meta(&rel).generation == view.generation;
            let mut out = match run {
                Ok(out) if current => return (out, tapes),
                Err(e) if current || !crate::scan::agg::expression_error(&e) => crate::scan::agg::raise_aggregate_error(e),
                Ok(Aggregated::Whole(out)) => Some(out),
                Ok(Aggregated::Parts(_)) | Err(_) => None,
            };
            tapes.close_all();
            match newly_excluded(&view, &crate::view::open_view(&rel)) {
                Some(grown) if out.is_some() && aggs.iter().all(|a| crate::scan::agg::subtractable(a, &view.desc)) => {
                    if grown.is_empty() {
                        corrected();
                        return (Aggregated::Whole(out.take().unwrap()), tapes);
                    }
                    let mut out = out.take().unwrap();
                    let over = search(grown, &view).0.aggregate_by(&aggs, keys, budget, &mut MapOnly(&vis));
                    if over.and_then(|over| out.subtract(&over)).is_ok() {
                        corrected();
                        return (Aggregated::Whole(out), tapes);
                    }
                }
                _ => {} // run again: another manifest or pending list, or min, max, float sums and the rest, which don't subtract
            }
        }
        let view = crate::view::open_view(&rel);
        let mut vis = HeapVisibility::new((*s).heap, snapshot, false).counting(inner.counting.is_some());
        PASSES.fetch_add(1, Relaxed);
        count_pending(inner, &view);
        let (search_all, aggs) = search(view.all_parts(), &view);
        let mut tapes = LogTapes::new(inner.cx, budget);
        let out = search_all.aggregate_spilling(&aggs, keys, budget, &mut vis, &mut tapes);
        count_fetches(inner, &vis);
        (out.unwrap_or_else(|e| crate::scan::agg::raise_aggregate_error(e)), tapes)
    }
}

/// If `new` differs from `old` in exclusions alone: each segment whose exclusion changed, with an
/// exclusion that leaves in only the rows excluded since `old` (none if no exclusion changed).
/// None if the segments or the pending list differ.
fn newly_excluded(old: &View, new: &View) -> Option<Vec<Part>> {
    let same = old.pending_at == new.pending_at && old.entries.len() == new.entries.len() && old.entries.iter().zip(new.entries.iter()).all(|(a, b)| a.chain.chain_id == b.chain.chain_id);
    if !same {
        return None;
    }
    let mut grown = Vec::new();
    for (i, (a, b)) in old.entries.iter().zip(new.entries.iter()).enumerate() {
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
        Ok(ids.iter().filter(|&&id| self.0.said_all_visible(id >> 16)).count() as u64)
    }

    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
        out.clear();
        out.extend(ids.iter().map(|&id| self.0.said_all_visible(id >> 16)));
        Ok(())
    }
}

/// The visibility map may be read at any time between the opening of the view and the check that it
/// isn't stale (`count`), whole or a block at a time. What it said of a block stands to the end:
/// `MapOnly` asks which rows were counted by it.
pub(crate) struct HeapVisibility {
    heap: pg_sys::Relation,
    snapshot: pg_sys::Snapshot,
    use_vm: bool,
    /// Blocks at the count's start: rows visible to the snapshot lie below.
    blocks: pg_sys::BlockNumber,
    /// The map, copied when it is first asked about more than one block.
    whole: OnceCell<Map>,
    /// Without it, what the map said of single blocks, and its page at hand.
    said: HashMap<pg_sys::BlockNumber, bool>,
    vmbuf: pg_sys::Buffer,
    fetch: *mut pg_sys::IndexFetchTableData,
    slot: *mut pg_sys::TupleTableSlot,
    pub(crate) fetches: u64,
    /// With `counting`: the heap blocks fetched from.
    pub(crate) pages: Option<std::collections::HashSet<pg_sys::BlockNumber>>,
}

impl HeapVisibility {
    unsafe fn new(heap: pg_sys::Relation, snapshot: pg_sys::Snapshot, use_vm: bool) -> HeapVisibility {
        // SAFETY: the caller's open heap.
        unsafe {
            let am = (*heap).rd_tableam;
            HeapVisibility {
                heap,
                snapshot,
                use_vm,
                blocks: pg_sys::RelationGetNumberOfBlocksInFork(heap, pg_sys::ForkNumber::MAIN_FORKNUM),
                whole: OnceCell::new(),
                said: HashMap::new(),
                vmbuf: pg_sys::InvalidBuffer as pg_sys::Buffer,
                fetch: (*am).index_fetch_begin.expect("heap AM fetches")(heap),
                slot: pg_sys::table_slot_create(heap, std::ptr::null_mut()),
                fetches: 0,
                pages: None,
            }
        }
    }

    /// Keeps the heap blocks it fetches from, if `on` (an instrumented scan's).
    fn counting(mut self, on: bool) -> HeapVisibility {
        self.pages = on.then(Default::default);
        self
    }
}

impl Drop for HeapVisibility {
    fn drop(&mut self) {
        // Where an error unwinds, the abort releases it all: pins by their owner, the rest with its memory.
        // It can't be ended here then: heapam lets a page go before it reads the next, and if that raises
        // `fetch` still names the first, whose release would raise a second error (t/064).
        if std::thread::panicking() {
            return;
        }
        // SAFETY: what `new` made, released once.
        unsafe {
            if self.vmbuf != pg_sys::InvalidBuffer as pg_sys::Buffer {
                pg_sys::ReleaseBuffer(self.vmbuf);
            }
            pg_sys::ExecDropSingleTupleTableSlot(self.slot);
            (*(*self.heap).rd_tableam).index_fetch_end.expect("heap AM fetches")(self.fetch);
        }
    }
}

impl Visibility for HeapVisibility {
    /// Every block the map covers is all-visible: every row the view holds lies below `blocks`
    /// (its heap insert came before the view), so the count is the engine's plain count.
    fn sees_everything(&self) -> bool {
        self.use_vm && self.blocks > 0 && self.map().not_before.last() == Some(&0)
    }

    /// Copying a page of the map takes as long as asking it about a few single blocks: it isn't
    /// copied for a count of fewer matches than that.
    fn rows_alone(&self) -> u64 {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        match TEST_ROWS_ALONE.load(Relaxed) {
            0 => {}
            n => return n * self.use_vm as u64,
        }
        if self.use_vm { ROWS_ALONE_PER_MAP_PAGE * (self.blocks / VM_BLOCKS_PER_PAGE) as u64 } else { 0 }
    }

    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool {
        let (first, last) = ((*ids.start() >> 16) as pg_sys::BlockNumber, (*ids.end() >> 16) as pg_sys::BlockNumber);
        if ids.is_empty() {
            return true; // a block without matches (the engine's fold of no ids)
        }
        if first == last {
            return self.is_all_visible(first.into()); // the engine asks about single rows too
        }
        if !self.use_vm || last >= self.blocks {
            return false;
        }
        self.map().not_visible_in(first, last) == 0
    }

    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
        let mut n = 0;
        for &id in ids {
            n += self.is_visible(id) as u64;
        }
        Ok(n)
    }

    /// Each row on a page the map marks all-visible is visible without a fetch
    /// (as `count_visible`); any other row is fetched under the snapshot.
    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
        out.clear();
        for &id in ids {
            let v = self.is_visible(id);
            out.push(v);
        }
        Ok(())
    }
}

impl HeapVisibility {
    /// Whether the row `id` is visible: all-visible by the map, else fetched under the snapshot.
    fn is_visible(&mut self, id: u64) -> bool {
        // a row on an all-visible page is visible, as for an index-only scan
        if self.is_all_visible(id >> 16) {
            return true;
        }
        pgrx::check_for_interrupts();
        self.fetches += 1;
        if let Some(p) = &mut self.pages {
            p.insert((id >> 16) as pg_sys::BlockNumber);
        }
        HEAP_FETCHES.fetch_add(1, Relaxed);
        let mut tid = unpack(id);
        let (mut call_again, mut all_dead) = (false, false);
        // SAFETY: an open heap and the fetch state made for it; the slot is the heap's own.
        // Through pgrx's guard: under SERIALIZABLE the fetch can raise a serialization failure,
        // which must unwind the engine's frames above this one rather than jump over them.
        unsafe {
            let fetch_tuple = (*(*self.heap).rd_tableam).index_fetch_tuple.expect("heap AM fetches");
            pg_sys::ffi::pg_guard_ffi_boundary(|| fetch_tuple(self.fetch, &mut tid, self.snapshot, self.slot, &mut call_again, &mut all_dead))
        }
    }
}

impl HeapVisibility {
    fn map(&self) -> &Map {
        // SAFETY: the open heap `new` was given.
        self.whole.get_or_init(|| Map::new(unsafe { read_vm(self.heap, self.blocks) }))
    }

    /// Whether the map marks `block` all-visible: by its copy, if there is one, else asked now.
    fn is_all_visible(&mut self, block: u64) -> bool {
        if !self.use_vm || block >= self.blocks as u64 {
            return false;
        }
        if let Some(map) = self.whole.get() {
            return map.has(block);
        }
        let (heap, vmbuf) = (self.heap, &mut self.vmbuf);
        // SAFETY: as in `map`; the map's page stays pinned in `vmbuf` until the next, or the end. The
        // bit is read without a lock, as Index Only Scan reads it (see nodeIndexonlyscan.c on why).
        *self.said.entry(block as u32).or_insert_with(|| unsafe { pg_sys::visibilitymap_get_status(heap, block as u32, vmbuf) as u32 & pg_sys::VISIBILITYMAP_ALL_VISIBLE != 0 })
    }

    /// Whether it has answered that `block` is all-visible, or would by its copy of the map.
    fn said_all_visible(&self, block: u64) -> bool {
        match self.whole.get() {
            Some(map) => block < self.blocks as u64 && map.has(block),
            None => self.said.get(&(block as u32)).is_some_and(|&v| v),
        }
    }
}

/// A copy of a visibility map's all-visible bits.
struct Map {
    /// 32 blocks to a word.
    vm: Vec<u32>,
    /// Blocks not all-visible in the words before each word, and in all of them last.
    not_before: Vec<u32>,
}

impl Map {
    fn new(vm: Vec<u32>) -> Map {
        let mut not_before = Vec::with_capacity(vm.len() + 1);
        not_before.push(0);
        for w in &vm {
            not_before.push(not_before.last().unwrap() + w.count_zeros());
        }
        Map { vm, not_before }
    }

    fn has(&self, block: u64) -> bool {
        self.vm.get(block as usize / 32).is_some_and(|w| w >> (block % 32) & 1 == 1)
    }

    /// Blocks in `first..=last` (both the map's) not marked all-visible.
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

/// Copying a map page takes about 1 µs, and reading a row's id and asking about its block under 0.1.
const ROWS_ALONE_PER_MAP_PAGE: u64 = 4;

/// Tests: `HeapVisibility::rows_alone`, whatever the heap's size (0: by its size).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static TEST_ROWS_ALONE: AtomicU64 = AtomicU64::new(0);

/// The visibility map's all-visible bits for heap blocks below `blocks`, 32 to a word, read
/// straight from the map's pages. The engine orders rows by length, so a block of its rows can
/// span the whole heap: asking `visibilitymap_get_status` page by page costs a count a call per
/// heap block per range, where this reads a map page per 32,672 heap blocks once.
unsafe fn read_vm(heap: pg_sys::Relation, blocks: u32) -> Vec<u32> {
    let mut words = vec![0u32; blocks.div_ceil(32) as usize];
    // SAFETY: the caller's open heap; a map page is read under its share lock.
    unsafe {
        // the map's size as vm_readbuf learns it: smgrexists only while the size isn't cached
        // (it closes and reopens the fork, a file open per count)
        let smgr = pg_sys::RelationGetSmgr(heap);
        let vm = pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM as usize;
        if (*smgr).smgr_cached_nblocks[vm] == pg_sys::InvalidBlockNumber {
            if pg_sys::smgrexists(smgr, pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM) {
                pg_sys::smgrnblocks(smgr, pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM);
            } else {
                (*smgr).smgr_cached_nblocks[vm] = 0;
            }
        }
        let mut pages = (*smgr).smgr_cached_nblocks[vm];
        if pages > 0 && pages < blocks.div_ceil(VM_BLOCKS_PER_PAGE) {
            pages = pg_sys::smgrnblocks(smgr, pg_sys::ForkNumber::VISIBILITYMAP_FORKNUM); // grown since
        }
        if blocks == 0 || pages == 0 {
            return words; // no map yet: nothing is all-visible
        }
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
        PgList::<pg_sys::PlanState>::from_pg((*node).custom_ps).ptrs().for_each(|c| pg_sys::ExecEndNode(c));
        if let Some(rows) = (*s).inner.as_mut().and_then(|inner| inner.rows.as_mut()) {
            rows.close();
        }
        if !(*s).heap.is_null() {
            pg_sys::index_close((*s).index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            pg_sys::table_close((*s).heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            (*s).heap = std::ptr::null_mut();
        }
        free_inner(s.cast());
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn rescan(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; the count is made again (the query may have new parameters), and the
    // child scanned again (B1; one with changed parameters is at its next call).
    unsafe {
        let s = node.cast::<CountState>();
        if !(*s).inner.is_null() {
            let inner = &mut *(*s).inner;
            if let Some(rows) = &mut inner.rows {
                rows.close(); // (the reset below frees the memory of its files, not them)
            }
            inner.spilled = inner.spill();
            (inner.rows, inner.window) = (None, None);
            if let Some(c) = &inner.counting {
                c.fold();
            }
            // each execution's memory in a context reset at the next rescan
            let query = (*(*node).ss.ps.state).es_query_cxt;
            if inner.cx == query {
                inner.cx = pg_sys::AllocSetContextCreateExtended(query, c"bitbm25 count run".as_ptr(), 0, 1024, 8 * 1024 * 1024);
            } else {
                pg_sys::MemoryContextReset(inner.cx);
            }
        }
        for c in PgList::<pg_sys::PlanState>::from_pg((*node).custom_ps).ptrs() {
            if (*c).chgParam.is_null() {
                pg_sys::ExecReScan(c);
            }
        }
        pg_sys::ExecScanReScan(&mut (*node).ss);
    }
}
