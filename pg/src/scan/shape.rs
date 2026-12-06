//! Query shape's SQL forms (piece 3): `bitbm25.alias` for several analyses of one column,
//! `bitbm25.match_bound` (a `==>` bound to its index, which evaluates anywhere: query text from
//! another relation or the same row), and the settings of multi-source plans.

use std::ffi::c_void;

use pgrx::prelude::*;
use pgrx::PgList;

use crate::scan::MatchOps;

/// Which multi-source form a query is forced to (`bitbm25.debug_multi_index`), where it applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, pgrx::PostgresGucEnum)]
pub(crate) enum MultiForm {
    #[name = c"auto"]
    Auto,
    #[name = c"intersect"]
    Intersect,
    #[name = c"union"]
    Union,
    #[name = c"matcher"]
    Matcher,
}

/// `bitbm25.enable_index_probe`: residual atoms other Postgres indexes answer become bitmap
/// sources of a multi-source scan (TIN's index probe). Off: they stay filters.
pub(crate) static ENABLE_INDEX_PROBE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);
/// `bitbm25.debug_multi_index`: forces a multi-source form where it applies (tests, comparisons).
pub(crate) static DEBUG_MULTI_INDEX: pgrx::GucSetting<MultiForm> = pgrx::GucSetting::<MultiForm>::new(MultiForm::Auto);

/// Registers query shape's settings, in `_PG_init` (before the prefix is reserved).
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_index_probe",
        c"Lets other Postgres indexes (btree and the like) narrow a bitbm25 scan as bitmap sources.",
        c"Off: a restriction another index answers stays a filter on the bitbm25 scan's rows.",
        &ENABLE_INDEX_PROBE,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_enum_guc(
        c"bitbm25.debug_multi_index",
        c"Forces how a query with leaves on several indexes combines them: auto, intersect, union or matcher.",
        c"A form that does not apply to the query is ignored with a NOTICE.",
        &DEBUG_MULTI_INDEX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;

    /// `value` itself: in an index definition and a query alike, `bitbm25.alias(col, 'name')` is an
    /// index column of its own (its own analysis, statistics and positions) over `col`'s value.
    /// A C function, not SQL: Postgres would inline a SQL one back to `col` (query-shape ruling 5).
    #[pg_extern(immutable, strict, parallel_safe)]
    fn alias(value: pgrx::AnyElement, name: &str) -> pgrx::AnyElement {
        let _ = name; // the alias's name tells two analyses of one column apart; it changes nothing
        value
    }

    /// SQL's `OR` of `preds` (TRUE if any is TRUE, else NULL if any is NULL or the array is, else
    /// FALSE), which Postgres's recheck evaluates; the planner reads a call whose first argument
    /// is `ARRAY[..]` as dis-max over the elements: a row scores its best element's score plus
    /// `tie_breaker` times the others' (ParadeDB's `disjunction_max`).
    #[pg_extern(immutable, parallel_safe)]
    fn disjunction_max(preds: Option<pgrx::Array<bool>>, tie_breaker: pgrx::default!(Option<f32>, 0.0)) -> Option<bool> {
        let _ = tie_breaker; // a scoring setting: the value is the OR whatever it is
        let mut unknown = false;
        for p in preds?.iter() {
            match p {
                Some(true) => return Some(true),
                None => unknown = true,
                Some(false) => {}
            }
        }
        if unknown { None } else { Some(false) }
    }

    /// `document ==> query` evaluated as `index`'s key column `column` (1-based) analyzes it:
    /// the form the planner gives a `==>` whose query text comes from another relation or the
    /// same row, so a join node or a filter evaluates it (query-shape ruling 26). Callable by
    /// anyone; the index is opened and checked first.
    #[pg_extern(stable, strict, parallel_safe)]
    fn match_bound(document: &str, query: &str, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate(fcinfo, ::bitbm25::TextValue::One(document), query, index, column) }
    }

    /// `match_bound` for a `text[]` document (one field of its elements).
    #[pg_extern(stable, strict, parallel_safe, name = "match_bound")]
    fn match_bound_array(document: pgrx::Array<&str>, query: &str, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        let items: Vec<&str> = document.iter().flatten().collect();
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate(fcinfo, ::bitbm25::TextValue::Many(&items), query, index, column) }
    }

    /// `match_bound`'s planner support: its selectivity and cost (no index condition).
    #[pg_extern(immutable, parallel_safe)]
    fn match_bound_support(req: pgrx::Internal) -> pgrx::Internal {
        // SAFETY: the planner passes a support request node.
        // (a request it doesn't answer gets a NULL pointer, never an SQL NULL: the planner's
        // FunctionCall raises "function returned NULL" on that)
        unsafe {
            let out = match req.unwrap() {
                Some(d) => super::support(d.cast_mut_ptr()),
                None => std::ptr::null_mut(),
            };
            pgrx::Internal::from(Some(pg_sys::Datum::from(out)))
        }
    }
}

/// `bitbm25.disjunction_max(boolean[], real)`, looked up once per backend.
pub(crate) fn dismax_oid() -> Option<pg_sys::Oid> {
    crate::scan::cached(c"disjunction_max", || crate::scan::bitbm25_function(c"disjunction_max", &[pg_sys::BOOLARRAYOID, pg_sys::FLOAT4OID], false))
}

/// `bitbm25.match_bound`'s two overloads (`text`, `text[]` document), looked up once per backend.
pub(crate) fn match_bound_oids() -> Option<[pg_sys::Oid; 2]> {
    use pg_sys::{INT2OID, OIDOID, TEXTARRAYOID, TEXTOID};
    let a = crate::scan::cached(c"match_bound_text", || crate::scan::bitbm25_function(c"match_bound", &[TEXTOID, TEXTOID, OIDOID, INT2OID], false))?;
    let b = crate::scan::cached(c"match_bound_array", || crate::scan::bitbm25_function(c"match_bound", &[TEXTARRAYOID, TEXTOID, OIDOID, INT2OID], false))?;
    Some([a, b])
}

/// What one `match_bound` call site keeps (in `fn_extra`) for its statement: the field's settings
/// (REINDEX, the only thing that changes them, conflicts with the lock held) and the matchers of
/// the last 16 query texts it saw (an outer relation's text changes from call to call).
struct Bound {
    index: pg_sys::Oid,
    column: i16,
    relation: (pg_sys::Oid, pg_sys::Oid),
    leaf_column: crate::diag::LeafColumn,
    field: ::bitbm25::FieldSpec,
    matchers: std::collections::VecDeque<(String, ::bitbm25::Matcher)>,
}

/// The field of `index`'s key column `column` (1-based): a text column's, or a jsonb column's
/// paths' (the index-level settings). Opens the index under AccessShareLock, held to the end of
/// the transaction; a missing oid is `index-not-found`, another relation `not-a-bitbm25-index`.
fn bound_field(index: pg_sys::Oid, column: i16) -> Bound {
    // SAFETY: try_relation_open returns NULL for an oid that names nothing; closing with NoLock
    // keeps the lock.
    unsafe {
        let r = pg_sys::try_relation_open(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        if r.is_null() {
            crate::diag::Diag::new("index-not-found", PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT, format!("no index has oid {}", index.to_u32()))
                .hint("Pass the oid of a bitbm25 index; the planner writes this call itself.")
                .raise();
        }
        pg_sys::relation_close(r, pg_sys::NoLock as pg_sys::LOCKMODE);
    }
    let rel = crate::am::open_bitbm25_index(index);
    let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    let heap = unsafe { (*rel.as_ptr()).rd_index.as_ref().map_or(pg_sys::InvalidOid, |i| i.indrelid) };
    let (field, leaf_column) = match desc.base.fields.iter().position(|f| f.column == column) {
        Some(f) => (desc.engine_schema().fields[f].clone(), crate::diag::LeafColumn::Text(column)),
        None if desc.base.json_columns.contains(&column) => (desc.base.json.as_ref().expect("a jsonb column's settings").spec(), crate::diag::LeafColumn::Json),
        None => crate::diag::Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("column {column} of index \"{}\" is not a text or jsonb key column", rel.name()))
            .hint("Pass a key column of the index (1-based) that holds text; the planner writes this call itself.")
            .raise(),
    };
    Bound { index, column, relation: (heap, index), leaf_column, field, matchers: Default::default() }
}

/// Whether `document` matches `query` as `==>` on `index`'s column `column` does: the query
/// parsed for that field (its weighting dropped), the row's value analyzed as the index does.
unsafe fn evaluate(fcinfo: pg_sys::FunctionCallInfo, document: ::bitbm25::TextValue, query: &str, index: pg_sys::Oid, column: i16) -> bool {
    // SAFETY: the call's FmgrInfo, whose fn_extra lives in fn_mcxt (as long as the call site).
    let b = unsafe {
        let flinfo = (*fcinfo).flinfo;
        let mut b = (*flinfo).fn_extra.cast::<Bound>();
        if b.is_null() || (*b).index != index || (*b).column != column {
            b = pgrx::PgMemoryContexts::For((*flinfo).fn_mcxt).leak_and_drop_on_delete(bound_field(index, column));
            (*flinfo).fn_extra = b.cast::<c_void>();
        }
        &mut *b
    };
    let at = match b.matchers.iter().position(|(t, _)| t == query) {
        Some(i) => i,
        None => {
            let m = crate::tinql::parse(&b.field, query).and_then(|(q, _)| q.matcher());
            let m = m.unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: -1, relation: Some(b.relation), column: Some(b.leaf_column) }));
            if b.matchers.len() == 16 {
                b.matchers.pop_back();
            }
            b.matchers.push_front((query.to_string(), m));
            0
        }
    };
    b.matchers[at].1.matches_value(&b.field.analyzer, b.field.gaps, document)
}

/// The cost of one analysis of a row's field and one Matcher run (`match_bound`'s per call, a
/// probed leaf's per candidate): 200 × cpu_operator_cost, until piece 5 calibrates it.
pub(crate) fn c_probe() -> f64 {
    // SAFETY: a planner GUC, read on the backend's thread.
    200.0 * unsafe { pg_sys::cpu_operator_cost }
}

/// The match's support (`SupportRequestSelectivity`: `DEFAULT_MATCH_SEL`, restriction and join;
/// `SupportRequestCost`: `c_probe()` a call); NULL for every other request.
unsafe fn support(req: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: the planner's support request node, read by its tag.
    unsafe {
        match (*req).type_ {
            pg_sys::NodeTag::T_SupportRequestSelectivity => {
                (*req.cast::<pg_sys::SupportRequestSelectivity>()).selectivity = crate::scan::cost::DEFAULT_MATCH_SEL;
                req
            }
            pg_sys::NodeTag::T_SupportRequestCost => {
                let r = req.cast::<pg_sys::SupportRequestCost>();
                ((*r).startup, (*r).per_tuple) = (0.0, c_probe());
                req
            }
            _ => std::ptr::null_mut(),
        }
    }
}

pgrx::extension_sql!(
    "ALTER FUNCTION bitbm25.match_bound(text, text, oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound(text[], text, oid, int2) SUPPORT bitbm25.match_bound_support;",
    name = "match_bound_support",
    requires = [bitbm25::match_bound, bitbm25::match_bound_array, bitbm25::match_bound_support]
);

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

/// A `==>`'s two sides, if `n` is one.
unsafe fn match_args(n: *mut pg_sys::Node, op: MatchOps) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: an OpExpr's fields when it is one.
    unsafe {
        if n.is_null() || tag(n) != pg_sys::NodeTag::T_OpExpr || !op.has((*n.cast::<pg_sys::OpExpr>()).opno) {
            return None;
        }
        let args = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args);
        (args.len() == 2).then(|| (args.get_ptr(0).unwrap(), args.get_ptr(1).unwrap()))
    }
}

/// The bind's state for one relation.
struct Bind {
    root: *mut pg_sys::PlannerInfo,
    op: MatchOps,
    bound: [pg_sys::Oid; 2],
    eligible: Vec<*mut pg_sys::IndexOptInfo>,
    /// binding a restriction clause: only `==>`s whose query text holds a Var of this level
    same_row: bool,
    n: usize,
}

impl Bind {
    /// Whether this `==>` is one to bind here.
    unsafe fn wants(&self, right: *mut pg_sys::Node) -> bool {
        // SAFETY: a planner expression.
        !self.same_row || unsafe { !pg_sys::pull_varnos(self.root, right).is_null() }
    }

    /// `left` as an index operand: a copy with every nulling bit removed and no-op
    /// PlaceHolderVars taken off (an outer join's qual clones carry the lower join's nulling bit,
    /// and `match_index_to_operand` matches only a Var with none).
    unsafe fn operand(&self, left: *mut pg_sys::Node) -> *mut pg_sys::Node {
        // SAFETY: planner expressions; remove_nulling_relids works on a copy.
        unsafe {
            let mut n = pg_sys::remove_nulling_relids(pg_sys::copyObjectImpl(left.cast()).cast(), (*self.root).outer_join_rels, std::ptr::null_mut());
            while !n.is_null() && tag(n) == pg_sys::NodeTag::T_PlaceHolderVar {
                n = (*n.cast::<pg_sys::PlaceHolderVar>()).phexpr.cast();
            }
            while !n.is_null() && tag(n) == pg_sys::NodeTag::T_RelabelType {
                n = (*n.cast::<pg_sys::RelabelType>()).arg.cast();
            }
            n
        }
    }

    /// The index key column (1-based) `doc` is in `index`: the column itself, or the jsonb column
    /// a path expression reads.
    unsafe fn column(index: *mut pg_sys::IndexOptInfo, doc: *mut pg_sys::Node) -> Option<i16> {
        // SAFETY: the planner's index info and expressions.
        unsafe {
            if !crate::scan::pred::leaf_matches(index, doc) {
                return None;
            }
            let mut n = doc;
            loop {
                if let Some(c) = (0..(*index).nkeycolumns).find(|&c| pg_sys::match_index_to_operand(n, c, index)) {
                    return Some(c as i16 + 1);
                }
                if tag(n) != pg_sys::NodeTag::T_OpExpr {
                    return None;
                }
                n = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args).get_ptr(0)?;
                while tag(n) == pg_sys::NodeTag::T_RelabelType {
                    n = (*n.cast::<pg_sys::RelabelType>()).arg.cast();
                }
            }
        }
    }

    /// The index and column a `==>` with this document is bound to: the lowest-oid eligible index
    /// holding it (eligible ones must agree on the field's settings: `index-settings-conflict`).
    unsafe fn target(&self, left: *mut pg_sys::Node) -> Option<(pg_sys::Oid, i16)> {
        // SAFETY: as above.
        unsafe {
            let doc = self.operand(left);
            let found: Vec<(*mut pg_sys::IndexOptInfo, i16)> = self.eligible.iter().filter_map(|&i| Self::column(i, doc).map(|c| (i, c))).collect();
            let &(first, col) = found.iter().min_by_key(|(i, _)| (**i).indexoid.to_u32())?;
            crate::scan::plan::check_same_settings(&found.iter().map(|f| f.0).collect::<Vec<_>>(), doc);
            Some(((*first).indexoid, col))
        }
    }

    /// `n` with each `==>` this bind places replaced by `bitbm25.match_bound(..)`, at any depth.
    unsafe fn mutate(&mut self, n: *mut pg_sys::Node) -> *mut pg_sys::Node {
        #[pg_guard]
        unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut c_void) -> *mut pg_sys::Node {
            // SAFETY: the mutator protocol; `cx` is the Bind.
            unsafe {
                if node.is_null() {
                    return node;
                }
                let b = &mut *cx.cast::<Bind>();
                if let Some((left, right)) = match_args(node, b.op) {
                    if b.wants(right) {
                        if let Some((oid, col)) = b.target(left) {
                            b.n += 1;
                            let o = node.cast::<pg_sys::OpExpr>();
                            let index = pg_sys::makeConst(pg_sys::OIDOID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(oid), false, true);
                            let column = pg_sys::makeConst(pg_sys::INT2OID, -1, pg_sys::InvalidOid, 2, pg_sys::Datum::from(col), false, true);
                            let mut args = PgList::<pg_sys::Node>::new();
                            for a in [left, right, index.cast(), column.cast()] {
                                args.push(a);
                            }
                            let func = if pg_sys::exprType(left) == pg_sys::TEXTARRAYOID { b.bound[1] } else { b.bound[0] };
                            let f = pg_sys::makeFuncExpr(func, pg_sys::BOOLOID, args.into_pg(), pg_sys::InvalidOid, (*o).inputcollid, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL);
                            (*f).location = (*o).location;
                            return f.cast();
                        }
                    }
                }
                pg_sys::expression_tree_mutator_impl(node, Some(walk), cx)
            }
        }
        // SAFETY: as above.
        unsafe { walk(n, (self as *mut Bind).cast()) }
    }

    /// Binds `r`'s clause and its OR arms' sub-RestrictInfos in place, resetting the cached
    /// selectivities and costs of each it touched (so `match_bound`'s own apply).
    unsafe fn rinfo(&mut self, r: *mut pg_sys::RestrictInfo) {
        // SAFETY: the planner's RestrictInfo; its clause and OR arms are replaced, never freed.
        unsafe {
            let before = self.n;
            if has_match((*r).clause.cast(), self.op, self.same_row.then_some(self.root)) {
                (*r).clause = self.mutate((*r).clause.cast()).cast();
            }
            if !(*r).orclause.is_null() {
                self.arms((*r).orclause.cast());
            }
            if self.n > before {
                (*r).norm_selec = -1.0;
                (*r).outer_selec = -1.0;
                (*r).eval_cost.startup = -1.0;
            }
        }
    }

    /// An `orclause`'s arms: sub-RestrictInfos, or AND BoolExprs of them.
    unsafe fn arms(&mut self, n: *mut pg_sys::Node) {
        // SAFETY: as above.
        unsafe {
            match tag(n) {
                pg_sys::NodeTag::T_RestrictInfo => self.rinfo(n.cast()),
                pg_sys::NodeTag::T_BoolExpr => {
                    for a in PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::BoolExpr>()).args).iter_ptr() {
                        self.arms(a);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Whether `n` holds a `==>` (with `same_row`: one whose query text holds a Var of this level).
unsafe fn has_match(n: *mut pg_sys::Node, op: MatchOps, same_row: Option<*mut pg_sys::PlannerInfo>) -> bool {
    struct Cx {
        op: MatchOps,
        root: Option<*mut pg_sys::PlannerInfo>,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a Cx.
        unsafe {
            if node.is_null() {
                return false;
            }
            let c = &*cx.cast::<Cx>();
            if let Some((_, right)) = match_args(node, c.op) {
                if c.root.is_none_or(|root| !pg_sys::pull_varnos(root, right).is_null()) {
                    return true;
                }
            }
            pg_sys::expression_tree_walker_impl(node, Some(walk), cx)
        }
    }
    let mut cx = Cx { op, root: same_row };
    // SAFETY: as above.
    unsafe { walk(n, (&mut cx as *mut Cx).cast()) }
}

/// Query-shape ruling 26: binds in place, at any depth, every `==>` of `rel->joininfo` (each
/// clone) and every `==>` of `rel->baserestrictinfo` whose query text holds a Var of this level,
/// whose document is a column of an eligible bitbm25 index of `rel`, as
/// `bitbm25.match_bound(document, query, index, column)`, which evaluates anywhere. Only when
/// such a clause exists (no work otherwise), every bitbm25 index of `rel` joins the plan's
/// dependencies. Returns how many it bound.
pub(crate) unsafe fn bind_matches(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps) -> usize {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let joins = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo);
        let base = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        let in_joins = joins.iter_ptr().any(|r| has_match((*r).clause.cast(), op, None));
        if !in_joins && !base.iter_ptr().any(|r| has_match((*r).clause.cast(), op, Some(root))) {
            return 0;
        }
        let Some(bound) = match_bound_oids() else { return 0 };
        let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
        let all: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr().filter(|&i| (*i).relam == am).collect();
        // retired ones included: un-retiring one replans the statement
        for &i in &all {
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
        }
        let eligible = all.into_iter().filter(|&i| ((*i).indpred.is_null() || (*i).predOK) && !crate::options::is_retired(&pgrx::PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE))).collect();
        let mut b = Bind { root, op, bound, eligible, same_row: false, n: 0 };
        for r in joins.iter_ptr() {
            b.rinfo(r);
        }
        b.same_row = true;
        for r in base.iter_ptr() {
            b.rinfo(r);
        }
        b.n
    }
}
