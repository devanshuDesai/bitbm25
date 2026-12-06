//! `count(*)` and aggregates in the index (spec "Count", "Aggregates and MVCC"): for one table
//! whose restrictions the index's tree holds entirely, one custom scan returns `count(*)`, or the
//! aggregates it computes exactly, grouped by at most one covered column. The engine reads
//! visibility through `HeapVisibility`: a range of ids on pages the visibility map marks
//! all-visible needs no heap read; other ids are fetched under the query's snapshot.

use std::io;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{Agg, AggOutput, AggState, BigSum, ColumnKind, Decimal, Group, Part, Search, Sum, Value, Visibility};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use crate::descriptor::Descriptor;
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

/// What one aggregate the index answers needs: the engine's aggregate, and how to finalize it.
#[derive(Clone)]
struct AggSpec {
    agg: Agg,
    name: String,
    /// The aggregate's result type, and its input column's type (InvalidOid for count(*)).
    result: pg_sys::Oid,
    input: pg_sys::Oid,
}

/// One target of the count scan's tuple: the group key, an aggregate, or a NULL (what Postgres
/// leaves of a subquery's target nothing reads).
#[derive(Clone)]
enum Item {
    Key,
    Agg(AggSpec),
    Null,
}

/// The engine column a Var of `relid` is (any rel when 0: the plan's one table, its range table
/// index offset by setrefs), for `index` under `desc`.
unsafe fn column_of(index: pg_sys::Relation, desc: &Descriptor, relid: u32, n: *mut pg_sys::Node) -> Option<u16> {
    // SAFETY: planner or plan nodes read by tag; the index's catalog row.
    unsafe {
        let mut n = n;
        while !n.is_null() && tag(n) == pg_sys::NodeTag::T_RelabelType {
            n = (*n.cast::<pg_sys::RelabelType>()).arg.cast();
        }
        if n.is_null() || tag(n) != pg_sys::NodeTag::T_Var {
            return None;
        }
        let v = n.cast::<pg_sys::Var>();
        if (*v).varlevelsup != 0 || (relid != 0 && (*v).varno as u32 != relid) || (*v).varattno <= 0 {
            return None;
        }
        let ix = (*index).rd_index;
        let keys = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnkeyatts as usize);
        let c = keys.iter().position(|&a| a == (*v).varattno)? as i16 + 1;
        desc.base.columns.iter().position(|d| d.column == c).map(|j| j as u16)
    }
}

/// The engine's aggregate for `a`, if the index answers it exactly (plan "Aggregate mode").
unsafe fn agg_of(index: pg_sys::Relation, desc: &Descriptor, relid: u32, a: *mut pg_sys::Aggref) -> Option<AggSpec> {
    // SAFETY: an Aggref from the planner or the plan.
    unsafe {
        if !(*a).aggfilter.is_null() || !(*a).aggdistinct.is_null() || !(*a).aggorder.is_null() || (*a).agglevelsup != 0 || (*a).aggkind != pg_sys::AGGKIND_NORMAL as std::ffi::c_char {
            return None;
        }
        if pg_sys::get_func_namespace((*a).aggfnoid) != pg_sys::Oid::from(pg_sys::PG_CATALOG_NAMESPACE) {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pg_sys::get_func_name((*a).aggfnoid)).to_string_lossy().into_owned();
        let spec = |agg, input| Some(AggSpec { agg, name: name.clone(), result: (*a).aggtype, input });
        if name == "count" && (*a).aggstar {
            return spec(Agg::Count(None), pg_sys::InvalidOid);
        }
        let args = PgList::<pg_sys::TargetEntry>::from_pg((*a).args);
        if args.len() != 1 {
            return None;
        }
        let col = column_of(index, desc, relid, (*args.get_ptr(0)?).expr.cast())?;
        let d = &desc.base.columns[col as usize];
        if d.multi {
            return None;
        }
        let collation_c = (*a).inputcollid == pg_sys::C_COLLATION_OID || (*a).inputcollid == pg_sys::Oid::from(951u32); // POSIX
        match (name.as_str(), &d.kind) {
            ("count", k) if !matches!(k, ColumnKind::Range(_)) => spec(Agg::Count(Some(col)), d.pg_type),
            ("sum", ColumnKind::Int | ColumnKind::Float | ColumnKind::Numeric { .. }) => spec(Agg::Sum(col), d.pg_type),
            ("avg", ColumnKind::Int | ColumnKind::Float | ColumnKind::Numeric { .. }) => spec(Agg::Avg(col), d.pg_type),
            ("min" | "max", ColumnKind::Int | ColumnKind::Float | ColumnKind::Numeric { .. } | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz) => {
                spec(if name == "min" { Agg::Min(col) } else { Agg::Max(col) }, d.pg_type)
            }
            ("min" | "max", ColumnKind::Keyword) if collation_c => spec(if name == "min" { Agg::Min(col) } else { Agg::Max(col) }, d.pg_type),
            _ => None,
        }
    }
}

/// Whether every filter on a numeric or numrange column has a constant value the index holds
/// exactly (at the column's scale; numrange bounds within 38 digits): the engine's tree is then
/// exact without a heap recheck.
unsafe fn exact_filters(p: &crate::scan::pred::PlanPred, index: pg_sys::Oid, exprs: &PgList<pg_sys::Node>) -> bool {
    use crate::scan::pred::{FilterKind, PlanPred};
    // SAFETY: the planner's expressions; the index's descriptor.
    unsafe {
        match p {
            PlanPred::And(v) | PlanPred::Or(v) => v.iter().all(|c| exact_filters(c, index, exprs)),
            PlanPred::Not(c) => exact_filters(c, index, exprs),
            PlanPred::Filter { kind, col, arg, .. } => {
                let rel = PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE);
                let k = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel)).column_kind(*col);
                let elem = match &k {
                    ColumnKind::Range(inner) => &**inner,
                    k => k,
                };
                if !matches!(elem, ColumnKind::Numeric { .. } | ColumnKind::NumericAny) || matches!(kind, FilterKind::IsNull) {
                    return true;
                }
                let Some(e) = exprs.get_ptr(*arg as usize) else { return false };
                if tag(e) != pg_sys::NodeTag::T_Const {
                    return false;
                }
                let c = e.cast::<pg_sys::Const>();
                if (*c).constisnull {
                    return true;
                }
                match kind {
                    FilterKind::In => crate::row::array_exact((*c).constvalue, &k).is_some(),
                    // `@>` an element: a value of the subtype (as `pred::filter` converts it)
                    FilterKind::Range(_) if !pg_sys::type_is_range((*c).consttype) => crate::row::value_exact((*c).constvalue, (*c).consttype, elem).is_some(),
                    _ => crate::row::value_exact((*c).constvalue, (*c).consttype, &k).is_some(),
                }
            }
            _ => true,
        }
    }
}

/// Whether a column of this kind groups exactly as Postgres's equality does.
fn groupable(d: &crate::descriptor::ColumnDesc) -> bool {
    // SAFETY: a catalog lookup of the column's collation.
    let deterministic = || d.collation == pg_sys::InvalidOid || unsafe { pg_sys::get_collation_isdeterministic(d.collation) };
    !d.multi
        && match d.kind {
            ColumnKind::Int | ColumnKind::Float | ColumnKind::Numeric { .. } | ColumnKind::Bool | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz | ColumnKind::Uuid => true,
            ColumnKind::Keyword => deterministic(),
            _ => false,
        }
}

/// The count scan's targets, from the target expressions: the group key (if `group` is Some) and
/// aggregates the index answers; None if any target is something else.
unsafe fn items_of(index: pg_sys::Relation, desc: &Descriptor, relid: u32, exprs: &[*mut pg_sys::Node], group: Option<*mut pg_sys::Node>) -> Option<Vec<Item>> {
    // SAFETY: planner or plan nodes read by tag.
    unsafe {
        exprs
            .iter()
            .map(|&e| {
                if tag(e) == pg_sys::NodeTag::T_Aggref {
                    agg_of(index, desc, relid, e.cast()).map(Item::Agg)
                } else if group.is_some_and(|g| pg_sys::equal(e.cast(), g.cast())) {
                    Some(Item::Key)
                } else if tag(e) == pg_sys::NodeTag::T_Const && (*e.cast::<pg_sys::Const>()).constisnull {
                    Some(Item::Null)
                } else {
                    None
                }
            })
            .collect()
    }
}

/// The `create_upper_paths_hook`'s work: beside the Aggregate, a count or aggregate path that the
/// index answers whole, when the query is one table whose restrictions the tree holds entirely (no
/// residual: row-level security's quals are residuals; no typed jsonb filter, whose cast error an
/// impurity found at execution couldn't keep), its targets aggregates the index computes exactly
/// and at most one covered column it groups by.
pub(crate) unsafe fn create_upper_paths(root: *mut pg_sys::PlannerInfo, stage: pg_sys::UpperRelationKind::Type, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo) {
    if stage != pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG {
        return;
    }
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let parse = (*root).parse;
        if (*parse).commandType != pg_sys::CmdType::CMD_SELECT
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
        let Some(scan) = paths.iter_ptr().find(|&p| {
            tag(p.cast()) == pg_sys::NodeTag::T_CustomPath
                && (*p.cast::<pg_sys::CustomPath>()).methods == &raw const crate::scan::plan::PATH_METHODS
                && Private::from_list((*p.cast::<pg_sys::CustomPath>()).custom_private).mode == crate::scan::plan::Mode::Row
        }) else {
            return;
        };
        let cp = scan.cast::<pg_sys::CustomPath>();
        let mut private = Private::from_list((*cp).custom_private);
        if private.tree.pred.has_residual() || private.tree.pred.has_json_typed_filter() {
            return;
        }
        // a numeric filter whose value isn't a constant exact at the column's scale would be True
        // in the engine's tree (Postgres rechecks it, but this scan has no heap qual): no path
        let scan_exprs = PgList::<pg_sys::Node>::from_pg(PgList::<pg_sys::Node>::from_pg((*cp).custom_private).get_ptr(1).unwrap_or(std::ptr::null_mut()).cast());
        if !exact_filters(&private.tree.pred, private.index, &scan_exprs) {
            return;
        }
        let groups = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).groupClause);
        if groups.len() > 1 {
            return;
        }
        let index = pg_sys::index_open(private.index, pg_sys::NoLock as pg_sys::LOCKMODE);
        let rel = PgRelation::from_pg(index);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let relid = (*input).relid;
        let group = groups.get_ptr(0).map(|g| pg_sys::get_sortgroupclause_expr(g, (*parse).targetList).cast::<pg_sys::Node>());
        let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG as usize];
        let exprs: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg((*target).exprs).iter_ptr().collect();
        let ok = group.is_none_or(|g| column_of(index, &desc, relid, g).is_some_and(|c| groupable(&desc.base.columns[c as usize])))
            && items_of(index, &desc, relid, &exprs, group).is_some_and(|items| !items.is_empty());
        pg_sys::index_close(index, pg_sys::NoLock as pg_sys::LOCKMODE);
        if !ok {
            return;
        }
        let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
        (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
        (*p).path.parent = output;
        (*p).path.pathtarget = target;
        (*p).path.rows = if group.is_some() { (*input).rows.max(1.0).sqrt() } else { 1.0 };
        let info = PgList::<pg_sys::IndexOptInfo>::from_pg((*input).indexlist).iter_ptr().find(|&i| (*i).indexoid == private.index).unwrap();
        let est = crate::scan::cost::estimate(root, input, info, crate::scan::plan::tree_restrictions(input, &private.tree));
        let cost = crate::scan::cost::count(&est, input);
        (*p).path.startup_cost = cost;
        (*p).path.total_cost = cost;
        (private.keys, private.scores) = (Vec::new(), Vec::new());
        let mut list = PgList::<pg_sys::Node>::from_pg(private.to_list());
        list.push(pg_sys::makeInteger((*rte).relid.to_u32() as i64 as _).cast());
        list.push(pg_sys::makeInteger(relid as i64 as _).cast());
        // the scan's expressions, the indexed ones (never evaluated here: this scan reads no row)
        // replaced by NULLs, so that only values reach the plan
        let keys: std::collections::BTreeSet<u16> = private.tree.leaves.iter().map(|l| l.key).collect();
        let scan_exprs = PgList::<pg_sys::Node>::from_pg(PgList::<pg_sys::Node>::from_pg((*cp).custom_private).get_ptr(1).unwrap_or(std::ptr::null_mut()).cast());
        let mut values = PgList::<pg_sys::Node>::new();
        for (i, e) in scan_exprs.iter_ptr().enumerate() {
            values.push(if keys.contains(&(i as u16)) { pg_sys::makeNullConst(pg_sys::TEXTOID, -1, pg_sys::InvalidOid).cast() } else { e });
        }
        list.push(values.into_pg().cast());
        (*p).custom_private = list.into_pg();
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
        (*cs).scan.scanrelid = 0; // no relation scanned: the tuple is the group key and aggregates
        // the scan's tuple is the targets themselves; setrefs points the target list at it
        (*cs).custom_scan_tlist = pg_sys::copyObjectImpl(tlist.cast()).cast();
        let all = PgList::<pg_sys::Node>::from_pg((*best).custom_private);
        let mut private = PgList::<pg_sys::Node>::new();
        for i in 0..all.len() - 1 {
            private.push(all.get_ptr(i).unwrap());
        }
        (*cs).custom_private = private.into_pg();
        (*cs).custom_exprs = all.get_ptr(all.len() - 1).unwrap().cast();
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
    inner: *mut CountInner,
}

struct CountInner {
    private: Private,
    items: Vec<Item>,
    /// The group key's engine column and its Postgres type.
    group: Option<(u16, pg_sys::Oid)>,
    exprs: Vec<*mut pg_sys::ExprState>,
    carets: Vec<i32>,
    /// The output rows still to return (None: not computed yet).
    rows: Option<std::vec::IntoIter<OutRow>>,
}

/// One output row: the group key (empty without GROUP BY), the rows, each aggregate's state.
struct OutRow {
    key: Vec<Value<'static>>,
    rows: u64,
    states: Vec<AggState>,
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
        if eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32 != 0 {
            return;
        }
        let s = node.cast::<CountState>();
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        let list = PgList::<pg_sys::Node>::from_pg((*cs).custom_private);
        let int = |i: usize| (*list.get_ptr(i).unwrap().cast::<pg_sys::Integer>()).ival as u32;
        // (the Vars' range table index changed with setrefs: the plan scans one table)
        let (heap, relid) = (pg_sys::Oid::from(int(1)), 0);
        let private = Private::from_list((*cs).custom_private);
        (*s).heap = pg_sys::table_open(heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        (*s).index = pg_sys::index_open(private.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        let rel = PgRelation::from_pg((*s).index);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        // the targets as the planner chose them (their Vars still name the table's columns)
        let tlist: Vec<*mut pg_sys::Node> = PgList::<pg_sys::TargetEntry>::from_pg((*cs).custom_scan_tlist).iter_ptr().map(|t| (*t).expr.cast()).collect();
        let group_expr = tlist.iter().copied().find(|&e| !matches!(tag(e), pg_sys::NodeTag::T_Aggref | pg_sys::NodeTag::T_Const));
        let items = items_of((*s).index, &desc, relid, &tlist, group_expr).unwrap_or_else(|| {
            let shown: Vec<String> = tlist.iter().map(|&e| std::ffi::CStr::from_ptr(pg_sys::nodeToString(e.cast())).to_string_lossy().chars().take(400).collect()).collect();
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "a bitbm25 count scan's targets changed since planning").detail(shown.join(" | ")).raise()
        });
        let group = group_expr.map(|g| {
            let c = column_of((*s).index, &desc, relid, g).expect("the planned group key");
            (c, desc.base.columns[c as usize].pg_type)
        });
        let (mut exprs, mut carets) = (Vec::new(), Vec::new());
        for e in PgList::<pg_sys::Expr>::from_pg((*cs).custom_exprs).iter_ptr() {
            exprs.push(pg_sys::ExecInitExpr(e, &mut (*node).ss.ps));
            carets.push(pg_sys::exprLocation(e.cast())); // (a caret only when an error needs one)
        }
        (*s).inner = Box::into_raw(Box::new(CountInner { private, items, group, exprs, carets, rows: None }));
        let cb = pg_sys::MemoryContextAlloc((*estate).es_query_cxt, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
        (*cb).func = Some(free_inner);
        (*cb).arg = s.cast();
        pg_sys::MemoryContextRegisterResetCallback((*estate).es_query_cxt, cb);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next(ss: *mut pg_sys::ScanState) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: called by ExecScan with our node; the scan slot holds the targets.
    unsafe {
        let s = ss.cast::<CountState>();
        let inner = &mut *(*s).inner;
        let slot = (*ss).ss_ScanTupleSlot;
        pg_sys::ExecClearTuple(slot);
        if inner.rows.is_none() {
            let groups = run(s, inner);
            inner.rows = Some(groups.into_iter());
        }
        let Some(g) = inner.rows.as_mut().unwrap().next() else { return slot };
        for (i, item) in inner.items.iter().enumerate() {
            let (d, null) = match item {
                Item::Key => value_datum(&g.key[0], inner.group.unwrap().1),
                Item::Agg(a) => finalize(a, &g.states[agg_index(&inner.items, i)], g.rows),
                Item::Null => (pg_sys::Datum::from(0), true),
            };
            *(*slot).tts_values.add(i) = d;
            *(*slot).tts_isnull.add(i) = null;
        }
        pg_sys::ExecStoreVirtualTuple(slot)
    }
}

/// The position among the aggregates of item `i` (an aggregate).
fn agg_index(items: &[Item], i: usize) -> usize {
    items[..i].iter().filter(|x| matches!(x, Item::Agg(_))).count()
}

/// The output groups: one row without GROUP BY (zero rows included), one per group with it.
unsafe fn run(s: *mut CountState, inner: &mut CountInner) -> Vec<OutRow> {
    let aggs: Vec<Agg> = inner.items.iter().filter_map(|x| if let Item::Agg(a) = x { Some(a.agg.clone()) } else { None }).collect();
    // count mode: count(*) alone, the count path and its protocol
    if inner.group.is_none() && aggs == [Agg::Count(None)] {
        // SAFETY: our node.
        let n = unsafe { count(s, inner) };
        let mut st = AggState::default();
        st.count = n;
        return vec![OutRow { key: Vec::new(), rows: n, states: vec![st] }];
    }
    // a float sum's overflow is told from its inputs' range: min and max asked for too
    let mut asked = aggs.clone();
    let mut ranges = Vec::new();
    for (k, a) in aggs.iter().enumerate() {
        if let (Agg::Sum(c) | Agg::Avg(c), Some(Item::Agg(spec))) = (a, inner.items.iter().filter(|x| matches!(x, Item::Agg(_))).nth(k)) {
            if spec.input == pg_sys::FLOAT4OID || spec.input == pg_sys::FLOAT8OID {
                ranges.push((k, asked.len()));
                asked.extend([Agg::Min(*c), Agg::Max(*c)]);
            }
        }
    }
    // SAFETY: our node.
    let out = unsafe { aggregate(s, inner, &asked) };
    let mut groups: Vec<OutRow> = out
        .groups
        .into_iter()
        .map(|g: Group| {
            let mut states = g.states;
            for &(k, at) in &ranges {
                (states[k].min, states[k].max) = (states[at].min.clone(), states[at + 1].max.clone());
            }
            states.truncate(aggs.len());
            OutRow { key: g.key, rows: g.rows, states }
        })
        .collect();
    if inner.group.is_none() && groups.is_empty() {
        groups.push(OutRow { key: Vec::new(), rows: 0, states: vec![AggState::default(); aggs.len()] });
    }
    groups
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
unsafe fn pred_for(s: *mut CountState, inner: &CountInner, values: &[Option<(pg_sys::Datum, pg_sys::Oid)>], view: &View) -> (bitbm25::Pred, std::sync::Arc<bitbm25::Schema>) {
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    // SAFETY: our node's open relations.
    let relation = unsafe { Some(((*(*s).heap).rd_id, (*(*s).index).rd_id)) };
    let (pred, _, _) = crate::scan::exec::engine_pred(&inner.private.tree, values, &view.desc, &schema, &view.impure(), &inner.carets, (*s).css.ss.ps.state, relation);
    (pred, schema)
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
/// - segments or the pending list changed: on a primary the count is made again on the new state
///   (which holds every row the snapshot sees: VACUUM drops only rows dead to every snapshot), at
///   most three times, then with every match checked in the heap; during recovery the query is
///   cancelled as a serialization failure, since rows the primary dropped may still be visible to
///   an older snapshot here.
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
                let f = &schema.fields[0];
                let at = EngineAt::Query { text, cursor: cursor_position((*s).css.ss.ps.state, inner.carets[leaf.query as usize]), relation: Some(((*(*s).heap).rd_id, (*(*s).index).rd_id)) };
                let q = bitbm25::Query::parse_tin(f.search_analyzer.as_ref().unwrap_or(&f.analyzer), text).unwrap_or_else(|e| raise_engine(e, at));
                return Some(Search::new(parts, q).unwrap_or_else(raise).interrupt(crate::diag::engine_interrupt));
            }
            let (pred, schema) = pred_for(s, inner, &values, view);
            Some(Search::in_schema(schema, parts, pred).unwrap_or_else(raise).interrupt(crate::diag::engine_interrupt))
        };
        for attempt in 0..3 {
            let view = crate::view::open_view(&rel);
            if attempt == 0 {
                crate::inject::injection_point(c"bitbm25-count-before-vm");
            }
            let mut vis = HeapVisibility::new((*s).heap, snapshot, true);
            PASSES.fetch_add(1, Relaxed);
            let n = search(view.all_parts(), &view).map_or(Ok(0), |s| s.count(&mut vis)).unwrap_or_else(raise);
            if crate::page::meta::read_meta(&rel).generation == view.generation {
                return n;
            }
            if let Some(grown) = newly_excluded(&view, &crate::view::open_view(&rel)) {
                let over = if grown.is_empty() { 0 } else { search(grown, &view).map_or(Ok(0), |s| s.count(&mut MapOnly(&vis))).unwrap_or_else(raise) };
                return n - over;
            }
            stale_on_replica();
        }
        let view = crate::view::open_view(&rel);
        let mut vis = HeapVisibility::new((*s).heap, snapshot, false);
        PASSES.fetch_add(1, Relaxed);
        search(view.all_parts(), &view).map_or(Ok(0), |s| s.count(&mut vis)).unwrap_or_else(raise)
    }
}

/// During recovery a changed index can't be made consistent with an older snapshot.
unsafe fn stale_on_replica() {
    // SAFETY: a plain read of the recovery state.
    if unsafe { pg_sys::RecoveryInProgress() } {
        crate::diag::Diag::new("replica-page-reused", PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE, "replay changed the index while this query counted its rows; retry")
            .hint("Run the statement again.")
            .raise();
    }
}

/// The aggregates under the query's snapshot, with the same stale-view check as `count` (spec
/// "Aggregates and MVCC"): when only exclusions changed, the rows excluded meanwhile are
/// aggregated with the visibility map captured at the start and subtracted if every aggregate
/// subtracts exactly (counts, integer and numeric sums); otherwise, and after a flush or merge, the
/// run is made again, at most three times, then with every row checked in the heap.
unsafe fn aggregate(s: *mut CountState, inner: &CountInner, aggs: &[Agg]) -> AggOutput {
    // SAFETY: an initialized scan node and its executor state.
    unsafe {
        let ps = &raw mut (*s).css.ss.ps;
        let snapshot = (*(*ps).state).es_snapshot;
        pg_sys::PredicateLockRelation((*s).heap, snapshot);
        let rel = PgRelation::from_pg((*s).index);
        let values = values(s, inner);
        let group: Vec<u16> = inner.group.map(|g| g.0).into_iter().collect();
        let search = |parts: Vec<Part>, view: &View| {
            let (pred, schema) = pred_for(s, inner, &values, view);
            Search::in_schema(schema, parts, pred).unwrap_or_else(raise).interrupt(crate::diag::engine_interrupt)
        };
        let subtractable = |view: &View| {
            aggs.iter().all(|a| match a {
                Agg::Count(_) => true,
                Agg::Sum(c) | Agg::Avg(c) => matches!(view.desc.base.columns[*c as usize].kind, ColumnKind::Int | ColumnKind::Numeric { .. }),
                _ => false,
            })
        };
        for attempt in 0..3 {
            let view = crate::view::open_view(&rel);
            if attempt == 0 {
                crate::inject::injection_point(c"bitbm25-count-before-vm");
            }
            let mut vis = HeapVisibility::new((*s).heap, snapshot, true);
            PASSES.fetch_add(1, Relaxed);
            let mut out = search(view.all_parts(), &view).aggregate(aggs, &group, &mut vis).unwrap_or_else(raise);
            if crate::page::meta::read_meta(&rel).generation == view.generation {
                return out;
            }
            match newly_excluded(&view, &crate::view::open_view(&rel)) {
                Some(grown) if subtractable(&view) => {
                    if !grown.is_empty() {
                        let over = search(grown, &view).aggregate(aggs, &group, &mut MapOnly(&vis)).unwrap_or_else(raise);
                        out.subtract(&over).unwrap_or_else(raise);
                    }
                    return out;
                }
                Some(_) => {} // run again: min, max and float sums don't subtract
                None => stale_on_replica(),
            }
        }
        let view = crate::view::open_view(&rel);
        let mut vis = HeapVisibility::new((*s).heap, snapshot, false);
        PASSES.fetch_add(1, Relaxed);
        search(view.all_parts(), &view).aggregate(aggs, &group, &mut vis).unwrap_or_else(raise)
    }
}

// ---- finalization: Postgres's own types and rules ----

fn overflow() -> ! {
    pgrx::ereport!(PgLogLevel::ERROR, PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow");
    unreachable!()
}

/// An exact sum's decimal text (Postgres's numeric input), with NaN and infinities by its rules.
fn big_text(b: &BigSum) -> String {
    if b.nan > 0 || (b.pos_inf > 0 && b.neg_inf > 0) {
        return "NaN".into();
    }
    if b.pos_inf > 0 {
        return "Infinity".into();
    }
    if b.neg_inf > 0 {
        return "-Infinity".into();
    }
    // the magnitude's decimal digits: repeated division by 10 (sums are short)
    let mut m = b.magnitude.clone();
    let mut digits = Vec::new();
    while m.iter().any(|&x| x != 0) {
        let mut rem = 0u32;
        for x in m.iter_mut() {
            let cur = rem * 256 + *x as u32;
            *x = (cur / 10) as u8;
            rem = cur % 10;
        }
        digits.push(b'0' + rem as u8);
    }
    if digits.is_empty() {
        digits.push(b'0');
    }
    digits.reverse();
    let mut s = String::from_utf8(digits).unwrap();
    if b.scale > 0 {
        let sc = b.scale as usize;
        if s.len() <= sc {
            s = format!("{}{s}", "0".repeat(sc - s.len() + 1));
        }
        s.insert(s.len() - sc, '.');
    } else if b.scale < 0 && s != "0" {
        s.push_str(&"0".repeat((-b.scale) as usize));
    }
    if b.negative && s.trim_start_matches(['0', '.']).is_empty() == false {
        s.insert(0, '-');
    }
    s
}

unsafe fn call(f: unsafe fn(pg_sys::FunctionCallInfo) -> pg_sys::Datum, args: &[pg_sys::Datum]) -> pg_sys::Datum {
    // SAFETY: a builtin called with arguments of its types.
    unsafe { pgrx::direct_function_call_as_datum(f, &args.iter().map(|&d| Some(d)).collect::<Vec<_>>()).expect("a non-NULL result") }
}

unsafe fn numeric_of(text: &str) -> pg_sys::Datum {
    let c = std::ffi::CString::new(text).unwrap();
    // SAFETY: numeric_in(cstring, oid, typmod).
    unsafe { call(pg_sys::numeric_in, &[pg_sys::Datum::from(c.as_ptr()), pg_sys::Datum::from(pg_sys::InvalidOid), pg_sys::Datum::from(-1i32)]) }
}

/// A float aggregate result, after Postgres's overflow rule: an infinite result from finite
/// inputs raises `value out of range: overflow`.
fn checked_float(f: f64, st: &AggState) -> f64 {
    let finite = |v: &Option<Value>| matches!(v, Some(Value::Float(x)) if x.is_finite());
    if f.is_infinite() && finite(&st.min) && finite(&st.max) {
        overflow();
    }
    f
}

/// Aggregate `a`'s value from its state: (datum, is NULL).
unsafe fn finalize(a: &AggSpec, st: &AggState, rows: u64) -> (pg_sys::Datum, bool) {
    // SAFETY: Postgres's own functions over datums of their types.
    unsafe {
        let null = (pg_sys::Datum::from(0), true);
        match a.agg {
            Agg::Count(None) => (pg_sys::Datum::from(rows as i64), false),
            Agg::Count(Some(_)) => (pg_sys::Datum::from(st.count as i64), false),
            _ if st.count == 0 => null,
            Agg::Sum(_) | Agg::Avg(_) => {
                let is_avg = a.name == "avg";
                match st.sum.as_ref() {
                    None => null,
                    Some(Sum::Exact(b)) => {
                        let n = numeric_of(&big_text(b));
                        if is_avg {
                            let count = call(pg_sys::int8_numeric, &[pg_sys::Datum::from(st.count as i64)]);
                            (call(pg_sys::numeric_div, &[n, count]), false)
                        } else if a.result == pg_sys::INT8OID {
                            (call(pg_sys::numeric_int8, &[n]), false)
                        } else {
                            (n, false)
                        }
                    }
                    Some(Sum::Float(f)) => {
                        let f = checked_float(*f, st);
                        if is_avg {
                            ((f / st.count as f64).into_datum().unwrap(), false)
                        } else if a.result == pg_sys::FLOAT4OID {
                            let g = f as f32;
                            if g.is_infinite() && f.is_finite() {
                                overflow();
                            }
                            (g.into_datum().unwrap(), false)
                        } else {
                            (f.into_datum().unwrap(), false)
                        }
                    }
                }
            }
            Agg::Min(_) => st.min.as_ref().map_or(null, |v| value_datum(v, a.input)),
            Agg::Max(_) => st.max.as_ref().map_or(null, |v| value_datum(v, a.input)),
            _ => null, // (agg_of makes no other)
        }
    }
}

/// An engine value as a datum of Postgres type `t` (the column's): (datum, is NULL).
unsafe fn value_datum(v: &Value, t: pg_sys::Oid) -> (pg_sys::Datum, bool) {
    // SAFETY: datums built as their types' input would.
    unsafe {
        let d = match (v, t) {
            (Value::Null, _) => return (pg_sys::Datum::from(0), true),
            (Value::Int(i), pg_sys::INT2OID) => pg_sys::Datum::from(*i as i16),
            (Value::Int(i), pg_sys::INT4OID) => pg_sys::Datum::from(*i as i32),
            (Value::Int(i), _) => pg_sys::Datum::from(*i),
            (Value::Float(f), pg_sys::FLOAT4OID) => (*f as f32).into_datum().unwrap(),
            (Value::Float(f), _) => f.into_datum().unwrap(),
            (Value::Numeric(d), _) => numeric_of(&match d {
                Decimal::NaN => "NaN".to_string(),
                Decimal::PosInf => "Infinity".to_string(),
                Decimal::NegInf => "-Infinity".to_string(),
                Decimal::Finite { digits, scale } => {
                    let b = BigSum { negative: *digits < 0, magnitude: digits.unsigned_abs().to_be_bytes().iter().copied().skip_while(|&x| x == 0).collect(), scale: *scale, ..Default::default() };
                    big_text(&b)
                }
            }),
            (Value::Bool(b), _) => pg_sys::Datum::from(*b),
            (Value::Date(d), _) => pg_sys::Datum::from(*d),
            (Value::Time(t), _) => pg_sys::Datum::from(*t),
            (Value::Uuid(u), _) => pgrx::Uuid::from_bytes(*u).into_datum().unwrap(),
            (Value::Keyword(k), _) => String::from_utf8_lossy(k).as_ref().into_datum().unwrap(),
            // (no column of an index holds one until piece 7 lifts the unconstrained-numeric refusal)
            (Value::WideNumeric(_), _) => crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "a wide numeric aggregate value, which no pg_bitbm25 column holds yet").raise(),
            _ => crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("an aggregate value {v:?} of no column type")).raise(),
        };
        (d, false)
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

    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
        out.clear();
        out.extend(ids.iter().map(|&id| self.0.is_all_visible(id >> 16)));
        Ok(())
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
        let mut n = 0;
        for &id in ids {
            n += self.is_visible(id) as u64;
        }
        Ok(n)
    }

    /// Each row on a page the map marked all-visible at the start is visible without a fetch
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
    // SAFETY: our node; the count is made again (the query may have new parameters).
    unsafe {
        let s = node.cast::<CountState>();
        if !(*s).inner.is_null() {
            (*(*s).inner).rows = None;
        }
        pg_sys::ExecScanReScan(&mut (*node).ss);
    }
}
