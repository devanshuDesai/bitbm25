//! Executing the custom scan (spec "Execution"): the engine's `Search` over the index's view,
//! each match fetched from the heap under the query's snapshot, best first or in heap order.
//! `bitbm25.score(ctid)` reads the score of the row the scan returned.

use std::collections::HashMap;

use bitbm25::{Cursor, Search};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::{cursor_position, raise_engine, EngineAt};
use crate::ids::{pack, unpack};
use crate::scan::plan::Private;

pub(crate) static mut EXEC_METHODS: pg_sys::CustomExecMethods = pg_sys::CustomExecMethods {
    CustomName: c"bitbm25".as_ptr(),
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

/// The scan's state: Postgres's node, then ours.
#[repr(C)]
pub(crate) struct ScanState {
    pub(crate) css: pg_sys::CustomScanState,
    pub(crate) inner: *mut Inner,
}

enum Mode {
    /// Best first: the cursor, kept in the scan's state.
    Ordered(Cursor),
    /// Every match, sorted by id (heap order), with its score or not.
    Sorted(std::vec::IntoIter<(u64, f32)>),
}

pub(crate) struct Inner {
    private: Private,
    /// The plan node this state runs: EvalPlanQual runs a second state of the same node.
    plan: *mut pg_sys::Plan,
    index: pg_sys::Relation,
    heap: pg_sys::Relation,
    /// The indexed column or expression, for rechecks.
    key: *mut pg_sys::ExprState,
    query: *mut pg_sys::ExprState,
    /// The caret's position for errors in the query text (0: none).
    cursor: i32,
    /// The query as a test of one row's text, and the index's analyzer: made at the first recheck.
    matcher: Option<(bitbm25::Matcher, bitbm25::Analyzer)>,
    fetch: *mut pg_sys::IndexFetchTableData,
    mode: Option<Mode>,
    /// The row just returned and its score.
    pub(crate) last: Option<(u64, Option<f32>)>,
    /// Every returned row's score, by the TID of the tuple returned, when the query uses scores.
    pub(crate) above: Option<HashMap<u64, Option<f32>>>,
}

/// The scored scans running now, each with its query's memory context (at most one per query;
/// several when one query runs another, as a function in its target list may).
static mut SCORED: Vec<(*mut Inner, pg_sys::MemoryContext)> = Vec::new();

#[pg_guard]
unsafe extern "C-unwind" fn free_inner(arg: *mut std::ffi::c_void) {
    // SAFETY: the Box made in `begin`, freed once: here, at the end of the query's memory.
    unsafe {
        let s = arg.cast::<ScanState>();
        if !(*s).inner.is_null() {
            let inner = (*s).inner;
            (*&raw mut SCORED).retain(|(i, _)| *i != inner);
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
        if eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32 != 0 {
            return; // EXPLAIN without ANALYZE: nothing to open
        }
        // Until the tree executor (foundation Task 11): one implied leaf on the index's one text
        // field, ordered by score or not, as before the tree; anything else is refused here
        // (never answered wrongly)
        if private.mode == crate::scan::plan::Mode::Matcher {
            unsupported_until("the matcher scan", 13);
        }
        let t = &private.tree;
        if t.leaves.len() != 1 || t.implied != [0] || private.keys.iter().any(|k| *k != bitbm25::SortKey::Score) {
            unsupported_until("this combination of ==>, OR, NOT, filters and sort keys", 11);
        }
        let leaf = &t.leaves[0];
        let exprs = pgrx::PgList::<pg_sys::Expr>::from_pg((*cs).custom_exprs);
        let key = pg_sys::ExecInitExpr(exprs.get_ptr(leaf.key as usize).expect("the indexed expression"), &mut (*node).ss.ps);
        let query_expr = exprs.get_ptr(leaf.query as usize).expect("the query text");
        let query = pg_sys::ExecInitExpr(query_expr, &mut (*node).ss.ps);
        let cursor = cursor_position(estate, pg_sys::exprLocation(query_expr.cast()));
        let index = pg_sys::index_open(private.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        crate::am::check_shape(index);
        let heap = (*node).ss.ss_currentRelation;
        let fetch = (*(*heap).rd_tableam).index_fetch_begin.expect("heap AM fetches")(heap);
        let score_used = private.score_used();
        let plan = (*node).ss.ps.plan;
        let inner = Box::into_raw(Box::new(Inner { private, plan, index, heap, key, query, cursor, matcher: None, fetch, mode: None, last: None, above: score_used.then(HashMap::new) }));
        (*s).inner = inner;
        if score_used {
            (*&raw mut SCORED).push((inner, (*estate).es_query_cxt));
        }
        // if the query errors out, End is never called: free our state with the query's memory
        let cb = pg_sys::MemoryContextAlloc((*estate).es_query_cxt, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
        (*cb).func = Some(free_inner);
        (*cb).arg = s.cast();
        pg_sys::MemoryContextRegisterResetCallback((*estate).es_query_cxt, cb);
    }
}

/// The query text: `==>`'s right side, evaluated (NULL is the empty query).
pub(crate) unsafe fn query_text(query: *mut pg_sys::ExprState, econtext: *mut pg_sys::ExprContext) -> String {
    // SAFETY: an initialized expression and its scan's context.
    unsafe {
        let mut isnull = false;
        // (through pgrx's guard: the expression may call a function that raises an error)
        let eval = (*query).evalfunc.expect("an ExprState evaluates");
        let datum = pg_sys::ffi::pg_guard_ffi_boundary(|| eval(query, econtext, &mut isnull));
        if isnull { String::new() } else { <&str as FromDatum>::from_polymorphic_datum(datum, false, pg_sys::TEXTOID).unwrap_or("").to_owned() }
    }
}

/// Starts the search: the index's view, the query text evaluated and parsed, the mode chosen.
unsafe fn start(node: *mut pg_sys::CustomScanState, inner: &mut Inner) {
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let estate = (*node).ss.ps.state;
        let heap = (*node).ss.ss_currentRelation;
        pg_sys::PredicateLockRelation(heap, (*estate).es_snapshot); // a no-op unless SERIALIZABLE
        let rel = PgRelation::from_pg(inner.index);
        let text = query_text(inner.query, (*node).ss.ps.ps_ExprContext);
        let view = crate::view::open_view(&rel);
        let at = || EngineAt::Query { text: &text, cursor: inner.cursor, relation: Some(((*inner.heap).rd_id, (*inner.index).rd_id)) };
        let q = bitbm25::Query::parse_tin(&view.options.analyzer, &text).unwrap_or_else(|e| raise_engine(e, at()));
        let search = Search::new(view.all_parts(), q)
            .unwrap_or_else(|e| raise_engine(e, at()))
            .interrupt(crate::diag::engine_interrupt);
        inner.mode = Some(if inner.private.ordered() {
            Mode::Ordered(search.cursor())
        } else {
            let mut hits = Vec::new();
            if inner.private.score_used() {
                for h in search.cursor() {
                    hits.push(h.unwrap_or_else(|e| raise_engine(e, EngineAt::Other)));
                }
            } else {
                search.for_each(|id| {
                    hits.push((id, 0.0));
                    std::ops::ControlFlow::Continue(())
                })
                .unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
            }
            hits.sort_unstable_by_key(|h| h.0); // heap order
            Mode::Sorted(hits.into_iter())
        });
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next(ss: *mut pg_sys::ScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: called by ExecScan with our node.
    unsafe {
        let node = ss.cast::<pg_sys::CustomScanState>();
        let inner = &mut *(*node.cast::<ScanState>()).inner;
        if inner.mode.is_none() {
            start(node, inner);
        }
        let slot = (*ss).ss_ScanTupleSlot;
        let snapshot = (*(*ss).ps.state).es_snapshot;
        let fetch_tuple = (*(*(*ss).ss_currentRelation).rd_tableam).index_fetch_tuple.expect("heap AM fetches");
        loop {
            pgrx::check_for_interrupts();
            let hit = match inner.mode.as_mut().unwrap() {
                Mode::Ordered(c) => c.next().map(|h| h.unwrap_or_else(|e| raise_engine(e, EngineAt::Other))),
                Mode::Sorted(it) => it.next(),
            };
            let Some((id, score)) = hit else {
                return pg_sys::ExecClearTuple(slot);
            };
            let mut tid = unpack(id);
            let (mut call_again, mut all_dead) = (false, false);
            if fetch_tuple(inner.fetch, &mut tid, snapshot, slot, &mut call_again, &mut all_dead) {
                let returned = pack((*slot).tts_tid);
                let score = inner.private.score_used().then_some(score);
                inner.last = Some((returned, score)); // the quals see it; `exec` keeps it once they pass
                return slot;
            }
        }
    }
}

/// EvalPlanQual's recheck (spec "Re-checks"): a concurrent update handed the scan a replacement
/// version of a row it returned, in `slot`. Whether that version still matches is asked of its
/// text alone: the index's column or expression evaluated on it (NULL never matches), tested by
/// the query's `Matcher`. ExecScan applies the other quals. A rechecked row has no score.
#[pg_guard]
unsafe extern "C-unwind" fn recheck(ss: *mut pg_sys::ScanState, slot: *mut pg_sys::TupleTableSlot) -> bool {
    // SAFETY: called by ExecScan with our node (EvalPlanQual's own state of it) and the test tuple.
    unsafe {
        let inner = &mut *(*ss.cast::<ScanState>()).inner;
        let econtext = (*ss).ps.ps_ExprContext;
        (*econtext).ecxt_scantuple = slot;
        let mut isnull = false;
        let datum = (*inner.key).evalfunc.expect("an ExprState evaluates")(inner.key, econtext, &mut isnull);
        let matches = !isnull && {
            let text = <&str as FromDatum>::from_polymorphic_datum(datum, false, pg_sys::TEXTOID).unwrap_or("");
            if inner.matcher.is_none() {
                let analyzer = crate::options::from_relation(&PgRelation::from_pg(inner.index)).analyzer;
                let text = query_text(inner.query, econtext);
                let at = || EngineAt::Query { text: &text, cursor: inner.cursor, relation: Some(((*inner.heap).rd_id, (*inner.index).rd_id)) };
                let q = bitbm25::Query::parse_tin(&analyzer, &text).unwrap_or_else(|e| raise_engine(e, at()));
                inner.matcher = Some((q.matcher().unwrap_or_else(|e| raise_engine(e, at())), analyzer));
            }
            let (matcher, analyzer) = inner.matcher.as_ref().unwrap();
            matcher.matches(analyzer, text)
        };
        // No score for this version: here (quals and projection above run next), and in the scan
        // whose row it replaces (the same plan node's other state: a RETURNING list reads that).
        let id = pack((*slot).tts_tid);
        inner.last = Some((id, None));
        if let Some(m) = &mut inner.above {
            m.insert(id, None);
        }
        let me: *mut Inner = inner;
        for (other, _) in (*&raw const SCORED).iter() {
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
        // only a row that passed every qual (row-level security's among them) keeps its score
        if slot.is_null() || (*slot).tts_flags & pg_sys::TTS_FLAG_EMPTY as u16 != 0 {
            inner.last = None;
        } else if let (Some(m), Some((id, s))) = (&mut inner.above, inner.last) {
            m.insert(id, s);
        }
        slot
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn end(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; its state is freed once (here, or by the memory callback if never ended).
    unsafe {
        let s = node.cast::<ScanState>();
        if (*s).inner.is_null() {
            return;
        }
        let inner = &mut *(*s).inner;
        let heap = (*node).ss.ss_currentRelation;
        (*(*heap).rd_tableam).index_fetch_end.expect("heap AM fetches")(inner.fetch);
        pg_sys::index_close(inner.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        free_inner(s.cast());
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn rescan(node: *mut pg_sys::CustomScanState) {
    // SAFETY: our node; the next fetch starts over (the query may have new parameters).
    unsafe {
        let s = node.cast::<ScanState>();
        if !(*s).inner.is_null() {
            let inner = &mut *(*s).inner;
            (inner.mode, inner.last) = (None, None);
            if let Some(m) = &mut inner.above {
                m.clear();
            }
        }
        pg_sys::ExecScanReScan(&mut (*node).ss);
    }
}

/// `bitbm25.score(tid)`: the score of the row the scored scan returned with this TID; NULL for a
/// row rechecked after a concurrent update.
pub(crate) fn score(tid: pg_sys::ItemPointerData) -> Option<f32> {
    // The caller's query is the one whose memory holds the current memory context: the nearest such
    // scored scan, so a query run inside another one never reads the other one's scores.
    // SAFETY: entries live from Begin to End of their scan; contexts are walked read-only.
    let inner = unsafe {
        let mut cx = pg_sys::CurrentMemoryContext;
        let mut found = None;
        while !cx.is_null() && found.is_none() {
            found = (*&raw const SCORED).iter().rev().find(|(_, q)| *q == cx).map(|(i, _)| &**i);
            cx = (*cx).parent;
        }
        found
    };
    let Some(inner) = inner else {
        crate::diag::Diag::new("score-without-search", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.score requires a bitbm25 index scan in the same query").hint("Call bitbm25.score(t.ctid) in a query whose WHERE clause has a ==> on table t.").raise()
    };
    score_of(inner, tid)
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

/// `bitbm25.score_bound(tid, k)`: the score of the row with this TID in the scan the planner
/// bound key `k` to, in the nearest query running.
pub(crate) fn score_bound(tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
    // SAFETY: entries live from Begin to End of their scan; contexts are walked read-only.
    let inner = unsafe {
        let mut cx = pg_sys::CurrentMemoryContext;
        let mut found = None;
        while !cx.is_null() && found.is_none() {
            found = (*&raw const SCORED).iter().rev().find(|(i, q)| *q == cx && (**i).private.scores.contains(&k)).map(|(i, _)| &**i);
            cx = (*cx).parent;
        }
        found
    };
    let Some(inner) = inner else {
        crate::diag::Diag::new("score-unbound", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.score can't find the scan it belongs to")
            .hint("Call bitbm25.score(t.ctid) in the select list or ORDER BY of the query whose WHERE clause has the ==> on t.")
            .raise()
    };
    score_of(inner, tid)
}

/// `bitbm25.leaf(s, i)`: the current row's value of leaf `i` of the scan with key `s`. The tree
/// executor (foundation Task 11) stores them; until then no plan calls it.
pub(crate) fn leaf(_s: i64, _i: i32) -> Option<bool> {
    crate::diag::Diag::new("score-unbound", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25.leaf can't find the scan it belongs to")
        .hint("bitbm25.leaf is written by the planner into a bitbm25 scan's quals; it isn't called directly.")
        .raise()
}
