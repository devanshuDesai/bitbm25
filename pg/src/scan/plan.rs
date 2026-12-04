//! Planning the custom scan (spec "Planning"): for a plain table with a top-level `col ==> q`, the
//! hook replaces the table's paths with custom scan paths over the one eligible bitbm25 index: one
//! unordered, and one ordered by `bitbm25.score(ctid) DESC` when the query asks for that order, so
//! no Sort is needed and `LIMIT` stops the scan early. Other restrictions become filters.

use std::ffi::{c_void, CStr};

use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use super::{match_operators, score_function, MatchOps};

pub(crate) static mut PATH_METHODS: pg_sys::CustomPathMethods =
    pg_sys::CustomPathMethods { CustomName: c"bitbm25".as_ptr(), PlanCustomPath: Some(plan_custom_path), ReparameterizeCustomPathByChild: None };

pub(crate) static mut SCAN_METHODS: pg_sys::CustomScanMethods = pg_sys::CustomScanMethods { CustomName: c"bitbm25".as_ptr(), CreateCustomScanState: Some(create_state) };

/// Registers the scan's methods by name (plans are copied and read back by it), in `_PG_init`.
pub(crate) fn register() {
    // SAFETY: a static that lives as long as the backend.
    unsafe { pg_sys::RegisterCustomScanMethods(&raw const SCAN_METHODS) }
}

/// What planning decided, kept in `custom_private` as Integer nodes.
pub(crate) struct Private {
    pub(crate) index: pg_sys::Oid,
    pub(crate) ordered: bool,
    pub(crate) score_used: bool,
}

impl Private {
    pub(crate) unsafe fn to_list(&self) -> *mut pg_sys::List {
        let mut l = PgList::<pg_sys::Node>::new();
        // SAFETY: Integer nodes; the oid's bits fit an i32.
        unsafe {
            l.push(pg_sys::makeInteger(self.index.to_u32() as i32).cast());
            l.push(pg_sys::makeInteger(self.ordered as i32).cast());
            l.push(pg_sys::makeInteger(self.score_used as i32).cast());
        }
        l.into_pg()
    }

    pub(crate) unsafe fn from_list(l: *mut pg_sys::List) -> Private {
        // SAFETY: a list `to_list` made.
        unsafe {
            let l = PgList::<pg_sys::Integer>::from_pg(l);
            let n = |i: usize| (*l.get_ptr(i).expect("three entries")).ival;
            Private { index: pg_sys::Oid::from(n(0) as u32), ordered: n(1) != 0, score_used: n(2) != 0 }
        }
    }
}

fn unsupported(what: &str) -> ! {
    crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} is not supported yet"))
        .hint("Rewrite the statement without it; the docs page lists what is supported and the alternatives.")
        .raise()
}

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

/// Whether `c` is `x ==> y` itself.
unsafe fn is_match(c: *mut pg_sys::Node, op: MatchOps) -> bool {
    // SAFETY: a node; an OpExpr's fields when it is one.
    unsafe { !c.is_null() && tag(c) == pg_sys::NodeTag::T_OpExpr && op.has((*c.cast::<pg_sys::OpExpr>()).opno) }
}

#[pg_guard]
unsafe extern "C-unwind" fn contains_walker(node: *mut pg_sys::Node, op: *mut c_void) -> bool {
    // SAFETY: Postgres's expression walker protocol; `op` points at the operators.
    unsafe {
        if node.is_null() {
            return false;
        }
        if is_match(node, *op.cast::<MatchOps>()) {
            return true;
        }
        pg_sys::expression_tree_walker_impl(node, Some(contains_walker), op)
    }
}

/// Whether `==>` appears anywhere in `node`.
unsafe fn contains(node: *mut pg_sys::Node, op: MatchOps) -> bool {
    let mut op = op;
    // SAFETY: as in `contains_walker`.
    unsafe { contains_walker(node, (&mut op as *mut MatchOps).cast()) }
}

#[pg_guard]
unsafe extern "C-unwind" fn score_walker(node: *mut pg_sys::Node, f: *mut c_void) -> bool {
    // SAFETY: as above; `f` points at the score function's oid.
    unsafe {
        if node.is_null() {
            return false;
        }
        if tag(node) == pg_sys::NodeTag::T_FuncExpr && (*node.cast::<pg_sys::FuncExpr>()).funcid == *f.cast::<pg_sys::Oid>() {
            return true;
        }
        pg_sys::expression_tree_walker_impl(node, Some(score_walker), f)
    }
}

/// Whether the query's target list or quals call `bitbm25.score` (ORDER BY keys are target entries).
unsafe fn uses_score(root: *mut pg_sys::PlannerInfo) -> bool {
    let Some(mut f) = score_function() else { return false };
    // SAFETY: the query being planned.
    // and its quals: a flattened subquery's `WHERE s > 0` puts the score in a qual of the scan
    unsafe {
        let parse = (*root).parse;
        let f = (&mut f as *mut pg_sys::Oid).cast();
        score_walker((*parse).targetList.cast(), f) || score_walker((*parse).jointree.cast(), f) || score_walker((*parse).returningList.cast(), f)
    }
}

/// The scans that use the score in the planning under way (reset by `planner` below).
static mut SCORED: u32 = 0;

static mut PREV_PLANNER: pg_sys::planner_hook_type = None;

/// Postgres's planner hook: each top-level planning starts with no scored scan counted.
#[pg_guard]
unsafe extern "C-unwind" fn planner(parse: *mut pg_sys::Query, text: *const std::ffi::c_char, options: std::ffi::c_int, params: pg_sys::ParamListInfo) -> *mut pg_sys::PlannedStmt {
    // SAFETY: the previous hook, or the standard planner, with the same arguments.
    unsafe {
        let outer = SCORED;
        SCORED = 0;
        let plan = match PREV_PLANNER {
            Some(prev) => prev(parse, text, options, params),
            None => pg_sys::standard_planner(parse, text, options, params),
        };
        SCORED = outer; // a planning nested in another (SPI from a function) leaves it as it was
        plan
    }
}

/// Installs `planner`, in `_PG_init`, chained after any previous planner hook.
pub(crate) fn install_planner_hook() {
    // SAFETY: once per backend, before any planning this hook could see.
    unsafe {
        PREV_PLANNER = pg_sys::planner_hook;
        pg_sys::planner_hook = Some(planner);
    }
}

/// Whether the query's first sort key is `bitbm25.score(<this rel>.ctid) DESC`.
unsafe fn wants_score_order(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Option<*mut pg_sys::PathKey> {
    let f = score_function()?;
    // SAFETY: the planner's query pathkeys and their equivalence classes.
    unsafe {
        let keys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
        let pk = keys.get_ptr(0)?;
        #[cfg(feature = "pg17")]
        let desc = (*pk).pk_strategy == pg_sys::BTGreaterStrategyNumber as i32;
        #[cfg(not(feature = "pg17"))]
        let desc = (*pk).pk_cmptype == pg_sys::CompareType::COMPARE_GT;
        if !desc {
            return None;
        }
        let members = PgList::<pg_sys::EquivalenceMember>::from_pg((*(*pk).pk_eclass).ec_members);
        let ours = members.iter_ptr().any(|m| {
            let e = (*m).em_expr.cast::<pg_sys::Node>();
            if tag(e) != pg_sys::NodeTag::T_FuncExpr || (*e.cast::<pg_sys::FuncExpr>()).funcid != f {
                return false;
            }
            let args = PgList::<pg_sys::Node>::from_pg((*e.cast::<pg_sys::FuncExpr>()).args);
            args.get_ptr(0).is_some_and(|a| {
                tag(a) == pg_sys::NodeTag::T_Var
                    && (*a.cast::<pg_sys::Var>()).varno as u32 == (*rel).relid
                    && (*a.cast::<pg_sys::Var>()).varattno == pg_sys::SelfItemPointerAttributeNumber as i16
            })
        });
        ours.then_some(pk)
    }
}

fn name_of(oid: pg_sys::Oid) -> String {
    // SAFETY: a catalog lookup; null if there is no such relation.
    unsafe {
        let n = pg_sys::get_rel_name(oid);
        if n.is_null() { oid.to_u32().to_string() } else { CStr::from_ptr(n).to_string_lossy().into_owned() }
    }
}

/// The hook's work for one base relation (called after any previous hook).
pub(crate) unsafe fn set_rel_pathlist(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry) {
    let Some(op) = match_operators() else { return };
    // SAFETY: the planner's structures for this relation, read as the planner leaves them.
    unsafe {
        if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || (*rel).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL {
            return;
        }
        let joins = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo);
        if joins.iter_ptr().any(|r| contains((*r).clause.cast(), op)) {
            unsupported("query text from another table");
        }
        let restrictions = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        let mut top = Vec::new();
        let mut any = false;
        for r in restrictions.iter_ptr() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if is_match(c, op) {
                top.push(c.cast::<pg_sys::OpExpr>());
            }
            any |= contains(c, op);
        }
        if !any {
            return;
        }
        if top.is_empty() {
            // ==> only under OR or NOT: the tree is built (and planned from Task 7 on)
            record_tree(root, rel, op, None);
            return;
        }
        // (the parent's own index is no index of its children's rows, and a partitioned table's
        // has no pages at all)
        if (*rte).inh {
            unsupported("==> on a partitioned table or an inheritance parent");
        }
        if !(*(*root).parse).onConflict.is_null() {
            unsupported("==> in INSERT ... ON CONFLICT");
        }
        let args = PgList::<pg_sys::Node>::from_pg((*top[0]).args);
        let (left, right) = (args.get_ptr(0).unwrap(), args.get_ptr(1).unwrap());
        if !pg_sys::pull_varnos(root, right).is_null() { // an empty Bitmapset is a null pointer
            unsupported("query text from another table");
        }

        // the eligible indexes
        let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
        let indexes = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist);
        let candidates: Vec<*mut pg_sys::IndexOptInfo> =
            indexes.iter_ptr().filter(|&i| (*i).relam == am && crate::scan::pred::leaf_matches(i, left)).collect();
        let eligible: Vec<*mut pg_sys::IndexOptInfo> = candidates.iter().copied().filter(|&i| (*i).indpred.is_null() || (*i).predOK).collect();
        let relid = (*rte).relid;
        if eligible.is_empty() {
            let column = if tag(left) == pg_sys::NodeTag::T_Var {
                let a = pg_sys::get_attname(relid, (*left.cast::<pg_sys::Var>()).varattno, true);
                if a.is_null() { "?".into() } else { CStr::from_ptr(a).to_string_lossy().into_owned() }
            } else {
                "(expression)".into()
            };
            let msg = format!("==> on {}.{column} needs a bitbm25 index on that column", name_of(relid));
            let d = crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT, msg);
            match candidates.first() {
                Some(&p) => d
                    .detail(format!("the partial index {} does not cover this query", name_of((*p).indexoid)))
                    .hint("Add the partial index's predicate to the query, or create a bitbm25 index without one.")
                    .raise(),
                None => d.hint(format!("CREATE INDEX ON {} USING bitbm25 ({column})", name_of(relid))).raise(),
            }
        }
        let settings = |i: *mut pg_sys::IndexOptInfo| {
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            let o = crate::options::from_relation(&r);
            (o.analyzer.to_string(), o.params.k1.to_bits(), o.params.b.to_bits(), o.tuning)
        };
        let first = settings(eligible[0]);
        if let Some(&other) = eligible.iter().find(|&&i| settings(i) != first) {
            let column = if tag(left) == pg_sys::NodeTag::T_Var {
                let a = pg_sys::get_attname(relid, (*left.cast::<pg_sys::Var>()).varattno, true);
                if a.is_null() { "?".into() } else { CStr::from_ptr(a).to_string_lossy().into_owned() }
            } else {
                "(expression)".into()
            };
            let mut names = [name_of((*eligible[0]).indexoid), name_of((*other).indexoid)];
            names.sort();
            crate::diag::Diag::new("index-settings-conflict", PgSqlErrorCode::ERRCODE_AMBIGUOUS_PARAMETER, format!("bitbm25 indexes {} and {} on {}.{column} have different settings; drop one", names[0], names[1], name_of(relid)))
                .hint(format!("Drop one, or take one out of planning: ALTER INDEX {} SET (retired = true).", names[1]))
                .raise();
        }
        let chosen = *eligible.iter().min_by_key(|&&i| ((*i).pages, (*i).indexoid.to_u32())).unwrap();
        let index = (*chosen).indexoid;
        check_built_with(index);
        record_tree(root, rel, op, Some(chosen));
        (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, index);

        let score_used = uses_score(root);
        if score_used {
            SCORED += 1;
            if SCORED > 1 {
                unsupported("bitbm25.score with two bitbm25 scans in one query");
            }
        }

        (*rel).pathlist = std::ptr::null_mut();
        (*rel).partial_pathlist = std::ptr::null_mut();
        let rows = ((*rel).tuples * 0.01).max(1.0); // ponytail: a fixed fraction; the index's df when q is constant, later
        let ordered = wants_score_order(root, rel);
        for keys in [None, ordered] {
            let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
            (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
            (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
            (*p).path.parent = rel;
            (*p).path.pathtarget = (*rel).reltarget;
            (*p).path.rows = rows;
            (*p).path.startup_cost = 0.0;
            (*p).path.total_cost = rows * 0.01 + 1.0;
            if let Some(pk) = keys {
                let mut l = PgList::<pg_sys::PathKey>::new();
                l.push(pk);
                (*p).path.pathkeys = l.into_pg();
            }
            (*p).custom_private = Private { index, ordered: keys.is_some(), score_used }.to_list();
            (*p).methods = &raw const PATH_METHODS;
            pg_sys::add_path(rel, p.cast());
            if ordered.is_none() {
                break;
            }
        }
    }
}

/// Raises the REINDEX error if the index's options were changed since it was built.
fn check_built_with(index: pg_sys::Oid) {
    // SAFETY: the planner holds a lock on the indexes it considers.
    let rel = unsafe { PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE) };
    let stored = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    let now = crate::descriptor::BaseDescriptor::from_catalog(&rel);
    if now.fingerprint() != stored.base.fingerprint() {
        crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "run REINDEX after changing k1, b or analysis options")
            .detail(crate::descriptor::difference(&stored.base, &now))
            .hint(format!("REINDEX INDEX {} (rebuilds every row; blocks writes while it runs).", name_of(index)))
            .raise();
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn plan_custom_path(
    _root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    best: *mut pg_sys::CustomPath,
    tlist: *mut pg_sys::List,
    clauses: *mut pg_sys::List,
    _custom_plans: *mut pg_sys::List,
) -> *mut pg_sys::Plan {
    let op = match_operators().expect("planned with the operator");
    // SAFETY: the planner's arguments; a CustomScan node made as makeNode makes it.
    unsafe {
        let cs = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomScan>()).cast::<pg_sys::CustomScan>();
        (*cs).scan.plan.type_ = pg_sys::NodeTag::T_CustomScan;
        (*cs).scan.plan.targetlist = tlist;
        (*cs).scan.scanrelid = (*rel).relid;
        let mut rest = PgList::<pg_sys::RestrictInfo>::new();
        let mut exprs = PgList::<pg_sys::Node>::new();
        for r in PgList::<pg_sys::RestrictInfo>::from_pg(clauses).iter_ptr() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if is_match(c, op) && exprs.is_empty() {
                let args = PgList::<pg_sys::Node>::from_pg((*c.cast::<pg_sys::OpExpr>()).args);
                exprs.push(args.get_ptr(0).unwrap()); // the indexed column or expression
                exprs.push(args.get_ptr(1).unwrap()); // the query text
            } else {
                rest.push(r);
            }
        }
        (*cs).scan.plan.qual = pg_sys::extract_actual_clauses(rest.into_pg(), false);
        (*cs).custom_exprs = exprs.into_pg();
        (*cs).custom_private = (*best).custom_private;
        (*cs).methods = &raw const SCAN_METHODS;
        cs.cast()
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn create_state(cscan: *mut pg_sys::CustomScan) -> *mut pg_sys::Node {
    // SAFETY: a CustomScanState as Postgres expects one; the executor fills in the rest.
    unsafe {
        let s = pg_sys::palloc0(std::mem::size_of::<super::exec::ScanState>()).cast::<pg_sys::CustomScanState>();
        (*s).ss.ps.type_ = pg_sys::NodeTag::T_CustomScanState;
        (*s).methods = &raw const super::exec::EXEC_METHODS;
        // the heap AM fetches into buffer-heap slots; the default would be a virtual one
        // ponytail: heap tables only; another table AM would need its own slot callbacks
        (*s).slotOps = &raw const pg_sys::TTSOpsBufferHeapTuple;
        let _ = cscan;
        s.cast()
    }
}

#[pg_guard]
pub(crate) unsafe extern "C-unwind" fn explain(node: *mut pg_sys::CustomScanState, _ancestors: *mut pg_sys::List, es: *mut pg_sys::ExplainState) {
    // SAFETY: our scan's plan node.
    unsafe {
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        let p = Private::from_list((*cs).custom_private);
        let name = std::ffi::CString::new(name_of(p.index)).unwrap();
        pg_sys::ExplainPropertyText(c"Index".as_ptr(), name.as_ptr(), es);
        let exprs = PgList::<pg_sys::Node>::from_pg((*cs).custom_exprs); // the query is the last
        let q = exprs.get_ptr(exprs.len().wrapping_sub(1));
        let text = match q {
            Some(c) if tag(c) == pg_sys::NodeTag::T_Const && !(*c.cast::<pg_sys::Const>()).constisnull => {
                <&str as FromDatum>::from_polymorphic_datum((*c.cast::<pg_sys::Const>()).constvalue, false, pg_sys::TEXTOID).unwrap_or("").to_owned()
            }
            _ => "(computed at execution)".to_owned(),
        };
        let text = std::ffi::CString::new(text).unwrap_or_default();
        pg_sys::ExplainPropertyText(c"Query".as_ptr(), text.as_ptr(), es);
    }
}

thread_local! {
    /// The last tree the planner built in this backend (tests: `bitbm25.test_tree`).
    pub(crate) static LAST_TREE: std::cell::RefCell<Option<crate::scan::pred::Tree>> = const { std::cell::RefCell::new(None) };
}

/// Builds `rel`'s restriction tree for `index` (or the first bitbm25 index of `rel`) and keeps it
/// for the tests. Task 7 plans from it.
unsafe fn record_tree(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps, index: Option<*mut pg_sys::IndexOptInfo>) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
        let index = index.or_else(|| PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr().find(|&i| (*i).relam == am));
        let Some(index) = index else { return };
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let desc = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
        let built = crate::scan::pred::build(root, rel, index, &desc, op);
        LAST_TREE.with(|t| *t.borrow_mut() = Some(built.tree));
    }
}
