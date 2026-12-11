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

/// `bitbm25.debug_multi_index`: forces a multi-source form where it applies (tests, comparisons).
pub(crate) static DEBUG_MULTI_INDEX: pgrx::GucSetting<MultiForm> = pgrx::GucSetting::<MultiForm>::new(MultiForm::Auto);

/// Registers query shape's settings, in `_PG_init` (before the prefix is reserved).
pub(crate) fn register_gucs() {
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

    /// `match_bound` over a partitioned table (review M1): `document ==> query` evaluated as the
    /// index of the row's partition (`tableoid`) attached under the partitioned index `index`
    /// analyzes its key column `column`, the form the planner gives a `==>` that a join evaluates
    /// above the table's Append. Callable by anyone; the indexes are opened and checked first.
    #[pg_extern(stable, strict, parallel_safe)]
    fn match_bound_part(document: &str, query: &str, tableoid: pg_sys::Oid, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate_part(fcinfo, ::bitbm25::TextValue::One(document), query, tableoid, index, column) }
    }

    /// `match_bound_part` for a `text[]` document.
    #[pg_extern(stable, strict, parallel_safe, name = "match_bound_part")]
    fn match_bound_part_array(document: pgrx::Array<&str>, query: &str, tableoid: pg_sys::Oid, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        let items: Vec<&str> = document.iter().flatten().collect();
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate_part(fcinfo, ::bitbm25::TextValue::Many(&items), query, tableoid, index, column) }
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

/// `bitbm25.match_bound_part`'s two overloads, looked up once per backend.
pub(crate) fn match_bound_part_oids() -> Option<[pg_sys::Oid; 2]> {
    use pg_sys::{INT2OID, OIDOID, TEXTARRAYOID, TEXTOID};
    let a = crate::scan::cached(c"match_bound_part_text", || crate::scan::bitbm25_function(c"match_bound_part", &[TEXTOID, TEXTOID, OIDOID, OIDOID, INT2OID], false))?;
    let b = crate::scan::cached(c"match_bound_part_array", || crate::scan::bitbm25_function(c"match_bound_part", &[TEXTARRAYOID, TEXTOID, OIDOID, OIDOID, INT2OID], false))?;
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
    // SAFETY: a relation open, its kind and access method read, closed keeping the lock.
    unsafe { relkind_of(index) };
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

/// `index`'s relkind, after an AccessShareLock open (held to the end of the transaction): a
/// missing oid is `index-not-found`.
unsafe fn relkind_of(index: pg_sys::Oid) -> (std::ffi::c_char, pg_sys::Oid) {
    // SAFETY: try_relation_open returns NULL for an oid that names nothing; closing with NoLock
    // keeps the lock.
    unsafe {
        let r = pg_sys::try_relation_open(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        if r.is_null() {
            crate::diag::Diag::new("index-not-found", PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT, format!("no index has oid {}", index.to_u32()))
                .hint("Pass the oid of a bitbm25 index; the planner writes this call itself.")
                .raise();
        }
        let kind = ((*(*r).rd_rel).relkind, (*(*r).rd_rel).relam);
        pg_sys::relation_close(r, pg_sys::NoLock as pg_sys::LOCKMODE);
        kind
    }
}

impl Bound {
    /// Whether `document` matches `query` as `==>` on this field does: the query parsed for the
    /// field (its weighting dropped; the last 16 texts' matchers kept), the row's value analyzed
    /// as the index does.
    fn matches(&mut self, document: ::bitbm25::TextValue, query: &str) -> bool {
        let at = match self.matchers.iter().position(|(t, _)| t == query) {
            Some(i) => i,
            None => {
                let m = crate::tinql::parse(&self.field, query).and_then(|(q, _)| crate::tinql::matcher(&self.field, q));
                let m = m.unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: -1, relation: Some(self.relation), column: Some(self.leaf_column) }));
                if self.matchers.len() == 16 {
                    self.matchers.pop_back();
                }
                self.matchers.push_front((query.to_string(), m));
                0
            }
        };
        self.matchers[at].1.matches_value(&self.field.analyzer, self.field.gaps, document)
    }
}

/// Whether `document` matches `query` as `==>` on `index`'s column `column` does.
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
    b.matches(document, query)
}

/// What one `match_bound_part` call site keeps for its statement: each leaf table's index under
/// the partitioned index (found on the first call), and the field of each partition a row came
/// from (opened on its first row): one lookup per partition per execution, a hash probe per row.
struct PartBound {
    index: pg_sys::Oid,
    column: i16,
    leaves: std::collections::HashMap<pg_sys::Oid, pg_sys::Oid>,
    fields: std::collections::HashMap<pg_sys::Oid, Bound>,
}

/// `index`'s leaf indexes by table: `index` itself if it is a bitbm25 index, else every index
/// attached under the partitioned bitbm25 index `index` at any depth (`pg_inherits`). A missing
/// oid is `index-not-found`, another relation `not-a-bitbm25-index`.
fn part_bound(index: pg_sys::Oid, column: i16) -> PartBound {
    // SAFETY: catalog lookups; the indexes are opened when a row of their table comes.
    unsafe {
        let (kind, am) = relkind_of(index);
        let kinds = [pg_sys::RELKIND_INDEX as std::ffi::c_char, pg_sys::RELKIND_PARTITIONED_INDEX as std::ffi::c_char];
        if !kinds.contains(&kind) || am != crate::am::bitbm25_am() {
            crate::diag::Diag::new("not-a-bitbm25-index", PgSqlErrorCode::ERRCODE_WRONG_OBJECT_TYPE, format!("\"{}\" is not a bitbm25 index", crate::scan::plan::name_of(index)))
                .hint("Pass a bitbm25 index or a partitioned one; the planner writes this call itself.")
                .raise();
        }
        let leaves = PgList::<pg_sys::Oid>::from_pg(pg_sys::find_all_inheritors(index, pg_sys::NoLock as pg_sys::LOCKMODE, std::ptr::null_mut()))
            .iter_oid()
            .filter(|&i| pg_sys::get_rel_relkind(i) == pg_sys::RELKIND_INDEX as std::ffi::c_char)
            .map(|i| (pg_sys::IndexGetRelation(i, false), i))
            .collect();
        PartBound { index, column, leaves, fields: Default::default() }
    }
}

/// Whether `document`, a row of the table `table`, matches `query` as `==>` on the column
/// `column` of `table`'s index under `index` does. A table with no index there (a foreign-table
/// partition, which partitioned indexes skip; a partition whose own index was never attached)
/// raises query-unsupported naming it, never a non-match.
unsafe fn evaluate_part(fcinfo: pg_sys::FunctionCallInfo, document: ::bitbm25::TextValue, query: &str, table: pg_sys::Oid, index: pg_sys::Oid, column: i16) -> bool {
    // SAFETY: the call's FmgrInfo, whose fn_extra lives in fn_mcxt (as long as the call site).
    let p = unsafe {
        let flinfo = (*fcinfo).flinfo;
        let mut p = (*flinfo).fn_extra.cast::<PartBound>();
        if p.is_null() || (*p).index != index || (*p).column != column {
            p = pgrx::PgMemoryContexts::For((*flinfo).fn_mcxt).leak_and_drop_on_delete(part_bound(index, column));
            (*flinfo).fn_extra = p.cast::<c_void>();
        }
        &mut *p
    };
    let PartBound { leaves, fields, .. } = p;
    let field = fields.entry(table).or_insert_with(|| {
        let Some(&leaf) = leaves.get(&table) else {
            let (t, i) = (crate::scan::plan::name_of(table), crate::scan::plan::name_of(index));
            crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("==> on a row of \"{t}\", which has no index under \"{i}\", is not supported yet"))
                .detail(format!("A join evaluates this ==> (its query text comes from another table) on each row with the index of the row's partition under \"{i}\"; \"{t}\" has none (a foreign table, which partitioned indexes skip, or a partition whose own index was never attached)."))
                .hint(format!("Attach the partition's index (ALTER INDEX {i} ATTACH PARTITION <its index>), or keep \"{t}\"'s rows out of the join."))
                .raise()
        };
        bound_field(leaf, column)
    });
    field.matches(document, query)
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

pgrx::extension_sql!(
    "ALTER FUNCTION bitbm25.match_bound_part(text, text, oid, oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound_part(text[], text, oid, oid, int2) SUPPORT bitbm25.match_bound_support;",
    name = "match_bound_part_support",
    requires = [bitbm25::match_bound_part, bitbm25::match_bound_part_array, bitbm25::match_bound_support]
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
    /// binding a partitioned table's join clauses (`bind_parent_matches`): `eligible` are a
    /// child's
    part: Option<Part>,
    n: usize,
}

/// A partitioned table whose join clauses are bound through one of its children: the child's
/// eligible indexes attached under an index of the table, each with that ancestor.
struct Part {
    parent: *mut pg_sys::RelOptInfo,
    child: *mut pg_sys::RelOptInfo,
    attached: Vec<(pg_sys::Oid, pg_sys::Oid)>,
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

    /// The partitioned index and column a `==>` of the partitioned table with this document is
    /// bound to: the ancestor on the table of the child's index (`target` over the child's
    /// attached indexes, the document translated to the child), which has the same columns.
    unsafe fn target_part(&self, p: &Part, left: *mut pg_sys::Node) -> Option<(pg_sys::Oid, i16)> {
        // SAFETY: the planner's relations and expressions.
        unsafe {
            let (leaf, col) = self.target(pg_sys::adjust_appendrel_attrs_multilevel(self.root, left, p.child, p.parent))?;
            let top = p.attached.iter().find(|a| a.0 == leaf).expect("an attached index").1;
            (*(*self.root).glob).relationOids = pg_sys::lappend_oid((*(*self.root).glob).relationOids, top);
            Some((top, col))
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
                        let found = match &b.part {
                            Some(p) => b.target_part(p, left),
                            None => b.target(left),
                        };
                        if let Some((oid, col)) = found {
                            b.n += 1;
                            let o = node.cast::<pg_sys::OpExpr>();
                            let index = pg_sys::makeConst(pg_sys::OIDOID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(oid), false, true);
                            let column = pg_sys::makeConst(pg_sys::INT2OID, -1, pg_sys::InvalidOid, 2, pg_sys::Datum::from(col), false, true);
                            let mut args = PgList::<pg_sys::Node>::new();
                            args.push(left);
                            args.push(right);
                            if let Some(p) = &b.part {
                                args.push(tableoid_of(left, (*p.parent).relid).cast());
                            }
                            args.push(index.cast());
                            args.push(column.cast());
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

/// The `tableoid` Var of relation `relid` beside the document `doc` of that relation: nulled by
/// the outer joins that null the document's Var (and a PlaceHolderVar around it), so the join
/// evaluating the clause finds it in its input as it finds the document.
unsafe fn tableoid_of(doc: *mut pg_sys::Node, relid: pg_sys::Index) -> *mut pg_sys::Var {
    unsafe fn nulling(n: *mut pg_sys::Node, relid: pg_sys::Index) -> *mut pg_sys::Bitmapset {
        // SAFETY: a planner expression's Vars and PlaceHolderVars.
        unsafe {
            for x in PgList::<pg_sys::Node>::from_pg(pg_sys::pull_var_clause(n, pg_sys::PVC_INCLUDE_PLACEHOLDERS as i32)).iter_ptr() {
                match tag(x) {
                    pg_sys::NodeTag::T_Var if (*x.cast::<pg_sys::Var>()).varno as pg_sys::Index == relid => return pg_sys::bms_copy((*x.cast::<pg_sys::Var>()).varnullingrels),
                    pg_sys::NodeTag::T_PlaceHolderVar => {
                        let ph = x.cast::<pg_sys::PlaceHolderVar>();
                        return pg_sys::bms_union((*ph).phnullingrels, nulling((*ph).phexpr.cast(), relid));
                    }
                    _ => {}
                }
            }
            std::ptr::null_mut()
        }
    }
    // SAFETY: as above.
    unsafe {
        let v = pg_sys::makeVar(relid as _, pg_sys::TableOidAttributeNumber as pg_sys::AttrNumber, pg_sys::OIDOID, -1, pg_sys::InvalidOid, 0);
        (*v).varnullingrels = nulling(doc, relid);
        v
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

/// `rel`'s bitbm25 indexes a `==>` may be bound to: valid, not retired, and a partial one only
/// when the relation's restrictions imply its predicate; every one of them (retired ones
/// included: un-retiring one replans the statement) joins the plan's dependencies.
unsafe fn eligible(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Vec<*mut pg_sys::IndexOptInfo> {
    // SAFETY: the planner's index infos for `rel`.
    unsafe {
        let am = crate::am::bitbm25_am();
        let all: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr().filter(|&i| (*i).relam == am).collect();
        for &i in &all {
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
        }
        all.into_iter().filter(|&i| ((*i).indpred.is_null() || (*i).predOK) && !crate::options::is_retired(&pgrx::PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE))).collect()
    }
}

/// Review M1: binds in place, at any depth, every `==>` of the partitioned table `parent`'s
/// join clauses (each clone) whose document is a column of an eligible bitbm25 index of `child`
/// (one of its partitions) attached under an index of the table, as
/// `bitbm25.match_bound_part(document, query, tableoid, partitioned index, column)`: the clause
/// a join evaluates above the table's Append (a hash or merge join, a semi- or anti-join, an
/// outer join), on each row with its own partition's index, as each child's bound copy
/// (`bind_matches`) does. A `==>` whose document no attached index of `child` holds stays, for a
/// later child to bind. Called from each child's planning (before the Append's paths, so
/// the caller's `tableoid` reaches every child's target); no work unless the table's join
/// clauses hold a `==>`. An inheritance parent's are left (refused when evaluated): its
/// children's indexes belong to no index of it. Returns how many it bound.
pub(crate) unsafe fn bind_parent_matches(root: *mut pg_sys::PlannerInfo, child: *mut pg_sys::RelOptInfo, parent: pg_sys::Index, op: MatchOps) -> usize {
    // SAFETY: the planner's structures for the table and its child.
    unsafe {
        let rel = *(*root).simple_rel_array.add(parent as usize);
        if rel.is_null() || (*rel).joininfo.is_null() {
            return 0;
        }
        let joins = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo);
        if !joins.iter_ptr().any(|r| has_match((*r).clause.cast(), op, None)) {
            return 0;
        }
        let table = (**(*root).simple_rte_array.add(parent as usize)).relid;
        if pg_sys::get_rel_relkind(table) != pg_sys::RELKIND_PARTITIONED_TABLE as std::ffi::c_char {
            return 0;
        }
        let Some(bound) = match_bound_part_oids() else { return 0 };
        let own = eligible(root, child);
        let attached: Vec<(pg_sys::Oid, pg_sys::Oid)> = own
            .iter()
            .filter_map(|&i| PgList::<pg_sys::Oid>::from_pg(pg_sys::get_partition_ancestors((*i).indexoid)).iter_oid().find(|&a| pg_sys::IndexGetRelation(a, false) == table).map(|a| ((*i).indexoid, a)))
            .collect();
        let eligible = own.into_iter().filter(|&i| attached.iter().any(|a| a.0 == (*i).indexoid)).collect();
        let mut b = Bind { root, op, bound, eligible, same_row: false, part: Some(Part { parent: rel, child, attached }), n: 0 };
        for r in joins.iter_ptr() {
            b.rinfo(r);
        }
        b.n
    }
}

/// Query-shape ruling 26: binds in place, at any depth, every `==>` of `rel->joininfo` (each
/// clone) and every `==>` of `rel->baserestrictinfo` whose query text holds a Var of this level,
/// whose document is a column of an eligible bitbm25 index of `rel`, as
/// `bitbm25.match_bound(document, query, index, column)`, which evaluates anywhere. Only when
/// such a clause exists (no work otherwise), every bitbm25 index of `rel` joins the plan's
/// dependencies. Returns how many it bound. `base_matches` are the `==>`s of
/// `rel->baserestrictinfo` (the caller's walk; one walk of the restrictions per plan, Task 22).
pub(crate) unsafe fn bind_matches(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps, base_matches: &[*mut pg_sys::Node]) -> usize {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let joins = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo);
        let base = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        let in_joins = joins.iter_ptr().any(|r| has_match((*r).clause.cast(), op, None));
        // (has_match's same-row test over the found ==>s: an `x ==> q` whose q holds a Var)
        let same_row = || base_matches.iter().any(|&m| match_args(m, op).is_some_and(|(_, right)| !pg_sys::pull_varnos(root, right).is_null()));
        if !in_joins && !same_row() {
            return 0;
        }
        let Some(bound) = match_bound_oids() else { return 0 };
        let mut b = Bind { root, op, bound, eligible: eligible(root, rel), same_row: false, part: None, n: 0 };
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
