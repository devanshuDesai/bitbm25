//! Query shape's SQL forms (piece 3): `bitbm25.alias` for several analyses of one column,
//! `bitbm25.match_bound` (a `==>` bound to its index, which evaluates anywhere: query text from
//! another relation or the same row, and every `==>` outside WHERE and ON), and the settings of
//! multi-source plans.

use std::ffi::c_void;

use pgrx::prelude::*;
use pgrx::PgList;

use crate::scan::MatchOps;
use crate::scan::Elements;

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
    /// same row, so a join node or a filter evaluates it (query-shape ruling 26), and a `==>`
    /// outside WHERE and ON (`bind_outside`). Callable by anyone; the index is opened and checked
    /// first.
    #[pg_extern(stable, strict, parallel_safe)]
    fn match_bound(document: &str, query: &str, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate(fcinfo, ::bitbm25::TextValue::One(document), super::Asked::One(query), index, column) }
    }

    /// `match_bound` for a `text[]` document (one field of its elements).
    #[pg_extern(stable, strict, parallel_safe, name = "match_bound")]
    fn match_bound_array(document: pgrx::Array<&str>, query: &str, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        let items: Vec<&str> = document.iter().flatten().collect();
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate(fcinfo, ::bitbm25::TextValue::Many(&items), super::Asked::One(query), index, column) }
    }

    /// `match_bound` over a partitioned table (review M1): `document ==> query` evaluated as the
    /// index of the row's partition (`tableoid`) attached under the partitioned index `index`
    /// analyzes its key column `column`, the form the planner gives a `==>` that a join evaluates
    /// above the table's Append, or that stands outside WHERE and ON. Callable by anyone; the
    /// indexes are opened and checked first.
    #[pg_extern(stable, strict, parallel_safe)]
    fn match_bound_part(document: &str, query: &str, tableoid: pg_sys::Oid, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate_part(fcinfo, ::bitbm25::TextValue::One(document), super::Asked::One(query), tableoid, index, column) }
    }

    /// `match_bound_part` for a `text[]` document.
    #[pg_extern(stable, strict, parallel_safe, name = "match_bound_part")]
    fn match_bound_part_array(document: pgrx::Array<&str>, query: &str, tableoid: pg_sys::Oid, index: pg_sys::Oid, column: i16, fcinfo: pg_sys::FunctionCallInfo) -> bool {
        let items: Vec<&str> = document.iter().flatten().collect();
        // SAFETY: this call's fcinfo.
        unsafe { super::evaluate_part(fcinfo, ::bitbm25::TextValue::Many(&items), super::Asked::One(query), tableoid, index, column) }
    }

    /// `document ==> ANY (queries)` evaluated as `match_bound` evaluates a `==>`: the form the planner
    /// gives it outside WHERE and ON. Not strict: over no queries it is false whatever the document.
    #[pg_extern(stable, parallel_safe, name = "match_bound")]
    fn match_bound_any(document: Option<&str>, queries: Option<pgrx::Array<&str>>, index: Option<pg_sys::Oid>, column: Option<i16>, fcinfo: pg_sys::FunctionCallInfo) -> Option<bool> {
        // SAFETY: this call's fcinfo.
        super::any(document.map(::bitbm25::TextValue::One), queries, |d, q| unsafe { Some(super::evaluate(fcinfo, d, q, index?, column?)) })
    }

    /// `match_bound` of an array of queries for a `text[]` document.
    #[pg_extern(stable, parallel_safe, name = "match_bound")]
    fn match_bound_array_any(document: Option<pgrx::Array<&str>>, queries: Option<pgrx::Array<&str>>, index: Option<pg_sys::Oid>, column: Option<i16>, fcinfo: pg_sys::FunctionCallInfo) -> Option<bool> {
        let items: Option<Vec<&str>> = document.as_ref().map(|d| d.iter().flatten().collect());
        // SAFETY: this call's fcinfo.
        super::any(items.as_deref().map(::bitbm25::TextValue::Many), queries, |d, q| unsafe { Some(super::evaluate(fcinfo, d, q, index?, column?)) })
    }

    /// `match_bound_part` of an array of queries.
    #[pg_extern(stable, parallel_safe, name = "match_bound_part")]
    fn match_bound_part_any(document: Option<&str>, queries: Option<pgrx::Array<&str>>, tableoid: Option<pg_sys::Oid>, index: Option<pg_sys::Oid>, column: Option<i16>, fcinfo: pg_sys::FunctionCallInfo) -> Option<bool> {
        // SAFETY: this call's fcinfo.
        super::any(document.map(::bitbm25::TextValue::One), queries, |d, q| unsafe { Some(super::evaluate_part(fcinfo, d, q, tableoid?, index?, column?)) })
    }

    /// `match_bound_part` of an array of queries for a `text[]` document.
    #[pg_extern(stable, parallel_safe, name = "match_bound_part")]
    fn match_bound_part_array_any(document: Option<pgrx::Array<&str>>, queries: Option<pgrx::Array<&str>>, tableoid: Option<pg_sys::Oid>, index: Option<pg_sys::Oid>, column: Option<i16>, fcinfo: pg_sys::FunctionCallInfo) -> Option<bool> {
        let items: Option<Vec<&str>> = document.as_ref().map(|d| d.iter().flatten().collect());
        // SAFETY: this call's fcinfo.
        super::any(items.as_deref().map(::bitbm25::TextValue::Many), queries, |d, q| unsafe { Some(super::evaluate_part(fcinfo, d, q, tableoid?, index?, column?)) })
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

/// The overloads of `bitbm25.match_bound` or `match_bound_part`, by `overload`; InvalidOid for those of an
/// array of queries where the extension's update hasn't added them.
pub(crate) type Overloads = [pg_sys::Oid; 4];

/// Which of the overloads takes a document and a query, or an array of them, of these types.
unsafe fn overload(document: *mut pg_sys::Node, query: *mut pg_sys::Node) -> usize {
    // SAFETY: planner expressions.
    let array = |n| unsafe { pg_sys::exprType(n) == pg_sys::TEXTARRAYOID } as usize;
    array(document) + 2 * array(query)
}

/// The overloads of `match_bound`, or of `match_bound_part`, looked up once per backend for each access
/// method and user, as `scan::cached` does. `any`: for a `==> ANY`, which looks again if those of an array
/// are missing, since an update adds them; nothing else pays for that.
fn overloads(part: bool, any: bool) -> Option<Overloads> {
    use pg_sys::{TEXTARRAYOID, TEXTOID};
    thread_local! {
        static KEPT: std::cell::RefCell<Vec<(bool, pg_sys::Oid, pg_sys::Oid, Option<Overloads>)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    // SAFETY: the current user.
    let (am, user) = (crate::am::bitbm25_am(), unsafe { pg_sys::GetUserId() });
    let kept = KEPT.with(|k| k.borrow().iter().find(|k| (k.0, k.1, k.2) == (part, am, user)).map(|k| k.3));
    if let Some(kept) = kept.filter(|k| !any || k.is_none_or(|k| k[2] != pg_sys::InvalidOid)) {
        return kept;
    }
    let (name, rest): (_, &[pg_sys::Oid]) = if part { (c"match_bound_part", &[pg_sys::OIDOID, pg_sys::OIDOID, pg_sys::INT2OID]) } else { (c"match_bound", &[pg_sys::OIDOID, pg_sys::INT2OID]) };
    let of = |document, query| crate::scan::bitbm25_function(name, &[&[document, query][..], rest].concat(), false);
    let one = of(TEXTOID, TEXTOID).zip(of(TEXTARRAYOID, TEXTOID));
    let arrays = of(TEXTOID, TEXTARRAYOID).zip(of(TEXTARRAYOID, TEXTARRAYOID));
    let found = one.map(|(a, b)| arrays.map_or([a, b, pg_sys::InvalidOid, pg_sys::InvalidOid], |(c, d)| [a, b, c, d]));
    KEPT.with(|k| {
        let mut k = k.borrow_mut();
        k.retain(|k| k.1 == am && (k.0, k.2) != (part, user));
        k.push((part, am, user, found));
    });
    found
}

/// `bitbm25.match_bound`'s overloads.
pub(crate) fn match_bound_oids() -> Option<Overloads> {
    overloads(false, false)
}

/// `bitbm25.match_bound_part`'s overloads.
pub(crate) fn match_bound_part_oids() -> Option<Overloads> {
    overloads(true, false)
}

/// What a `match_bound` call asks of its document.
#[derive(Clone, Copy)]
enum Asked<'a> {
    One(&'a str),
    /// The OR of these, each parsed alone, as an `==> ANY` leaf's elements are.
    Any(&'a [&'a str]),
}

impl Asked<'_> {
    fn texts(&self) -> &[&str] {
        match self {
            Asked::One(t) => std::slice::from_ref(t),
            Asked::Any(v) => v,
        }
    }
}

/// SQL's value of `document ==> ANY (queries)`, `matches` telling whether a document matches the OR of the
/// queries that aren't NULL.
fn any(document: Option<::bitbm25::TextValue>, queries: Option<pgrx::Array<&str>>, matches: impl FnOnce(::bitbm25::TextValue, Asked) -> Option<bool>) -> Option<bool> {
    use crate::scan::pred::ArrayState;
    let all: Option<Vec<Option<&str>>> = queries.as_ref().map(|q| q.iter().collect());
    let state = match &all {
        None => ArrayState::Null,
        Some(q) if q.is_empty() => ArrayState::Empty,
        Some(q) => ArrayState::Elements { null_element: q.contains(&None) },
    };
    let hit = match (state, document) {
        (ArrayState::Elements { .. }, Some(d)) => matches(d, Asked::Any(&all.unwrap_or_default().into_iter().flatten().collect::<Vec<_>>()))?,
        _ => false,
    };
    match crate::scan::pred::array_value(state, hit, document.is_none()) {
        ::bitbm25::Truth::True => Some(true),
        ::bitbm25::Truth::False => Some(false),
        ::bitbm25::Truth::Unknown => None,
    }
}

/// What one `match_bound` call site keeps (in `fn_extra`) for its statement: the field's settings
/// (REINDEX, the only thing that changes them, conflicts with the lock held) and the matchers of
/// the last 16 queries it saw, by their texts (an outer relation's text changes from call to call).
struct Bound {
    index: pg_sys::Oid,
    column: i16,
    relation: (pg_sys::Oid, pg_sys::Oid),
    leaf_column: crate::diag::LeafColumn,
    field: ::bitbm25::FieldSpec,
    matchers: std::collections::VecDeque<(Vec<String>, ::bitbm25::Matcher)>,
}

/// The field of `index`'s key column `column` (1-based): a text column's, or a jsonb column's
/// paths' (the index-level settings). Opens the index under AccessShareLock, held to the end of
/// the transaction; a missing oid is `index-not-found`, another relation `not-a-bitbm25-index`.
fn bound_field(index: pg_sys::Oid, column: i16) -> Bound {
    // SAFETY: a relation open, its kind and access method read, closed keeping the lock.
    unsafe { relkind_of(index) };
    let rel = crate::am::open_bitbm25_index(index);
    // (as the index's own scan is refused)
    crate::scan::plan::check_built_with(index);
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
    /// Whether `document` matches `asked` as `==>` on this field does: the query parsed for the
    /// field (its weighting dropped; the last 16 queries' matchers kept), the row's value analyzed
    /// as the index does.
    fn matches(&mut self, document: ::bitbm25::TextValue, asked: Asked) -> bool {
        let texts = asked.texts();
        let at = match self.matchers.iter().position(|(t, _)| t.iter().eq(texts)) {
            Some(i) => i,
            None => {
                let raise = |e: std::io::Error, text: &str| -> ! { crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text, cursor: -1, relation: Some(self.relation), column: Some(self.leaf_column) }) };
                let query = match asked {
                    Asked::One(t) => crate::tinql::parse(&self.field, t).map(|(q, _)| q).unwrap_or_else(|e| raise(e, t)),
                    Asked::Any(v) => ::bitbm25::Query::Or(v.iter().map(|t| crate::tinql::parse_element(&self.field, t).unwrap_or_else(|e| raise(e, t))).collect()),
                };
                let m = crate::tinql::matcher(&self.field, query).unwrap_or_else(|e| raise(e, &texts.join(" | ")));
                if self.matchers.len() == 16 {
                    self.matchers.pop_back();
                }
                self.matchers.push_front((texts.iter().map(|t| t.to_string()).collect(), m));
                0
            }
        };
        // a row past the builder's position limit (one an earlier version indexed) is refused
        self.matchers[at].1.matches_value(&self.field.analyzer, self.field.gaps, document).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other))
    }
}

/// Whether `document` matches `asked` as `==>` on `index`'s column `column` does.
unsafe fn evaluate(fcinfo: pg_sys::FunctionCallInfo, document: ::bitbm25::TextValue, asked: Asked, index: pg_sys::Oid, column: i16) -> bool {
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
    b.matches(document, asked)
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

/// Whether `document`, a row of the table `table`, matches `asked` as `==>` on the column
/// `column` of `table`'s index under `index` does. A table with no index there (a foreign-table
/// partition, which partitioned indexes skip; a partition whose own index was never attached)
/// raises query-unsupported naming it, never a non-match.
unsafe fn evaluate_part(fcinfo: pg_sys::FunctionCallInfo, document: ::bitbm25::TextValue, asked: Asked, table: pg_sys::Oid, index: pg_sys::Oid, column: i16) -> bool {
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
                .detail(format!("This ==> is evaluated on each row (its query text comes from another table, or it stands outside WHERE) with the index of the row's partition under \"{i}\"; \"{t}\" has none (a foreign table, which partitioned indexes skip, or a partition whose own index was never attached)."))
                .hint(format!("Attach the partition's index (ALTER INDEX {i} ATTACH PARTITION <its index>), or keep \"{t}\"'s rows out of the statement."))
                .raise()
        };
        bound_field(leaf, column)
    });
    field.matches(document, asked)
}

/// The match's support (`SupportRequestSelectivity`: `DEFAULT_MATCH_SEL`, restriction and join;
/// `SupportRequestCost`: `cost::c_probe()` a call; `SupportRequestSimplify`: `elsewhere::again`);
/// NULL for every other request.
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
                ((*r).startup, (*r).per_tuple) = (0.0, crate::scan::cost::c_probe());
                req
            }
            pg_sys::NodeTag::T_SupportRequestSimplify => {
                let r = req.cast::<pg_sys::SupportRequestSimplify>();
                crate::scan::elsewhere::again((*r).root, (*r).fcall)
            }
            _ => std::ptr::null_mut(),
        }
    }
}

pgrx::extension_sql!(
    "ALTER FUNCTION bitbm25.match_bound(text, text, oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound(text[], text, oid, int2) SUPPORT bitbm25.match_bound_support;
ALTER FUNCTION bitbm25.match_bound(text, text[], oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound(text[], text[], oid, int2) SUPPORT bitbm25.match_bound_support;",
    name = "match_bound_support",
    requires = [bitbm25::match_bound, bitbm25::match_bound_array, bitbm25::match_bound_any, bitbm25::match_bound_array_any, bitbm25::match_bound_support]
);

pgrx::extension_sql!(
    "ALTER FUNCTION bitbm25.match_bound_part(text, text, oid, oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound_part(text[], text, oid, oid, int2) SUPPORT bitbm25.match_bound_support;
ALTER FUNCTION bitbm25.match_bound_part(text, text[], oid, oid, int2) SUPPORT bitbm25.match_bound_support;\nALTER FUNCTION bitbm25.match_bound_part(text[], text[], oid, oid, int2) SUPPORT bitbm25.match_bound_support;",
    name = "match_bound_part_support",
    requires = [bitbm25::match_bound_part, bitbm25::match_bound_part_array, bitbm25::match_bound_part_any, bitbm25::match_bound_part_array_any, bitbm25::match_bound_support]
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
        (args.len() == 2).then(|| (args.at(0).unwrap(), args.at(1).unwrap()))
    }
}

/// `left` as an index operand: a copy with every nulling bit of `nulling` removed and no-op
/// PlaceHolderVars taken off (above an outer join a document carries the join's nulling bit, and
/// `match_index_to_operand` matches only a Var with none).
unsafe fn operand(left: *mut pg_sys::Node, nulling: *mut pg_sys::Bitmapset) -> *mut pg_sys::Node {
    // SAFETY: planner expressions; remove_nulling_relids works on a copy.
    unsafe {
        let mut n = pg_sys::remove_nulling_relids(pg_sys::copyObjectImpl(left.cast()).cast(), nulling, std::ptr::null_mut());
        while !n.is_null() && tag(n) == pg_sys::NodeTag::T_PlaceHolderVar {
            n = (*n.cast::<pg_sys::PlaceHolderVar>()).phexpr.cast();
        }
        crate::scan::pred::strip(n)
    }
}

/// The match of `left` with `right`, a query or an array of them, as a call on index `index`'s key column `column`:
/// `bitbm25.match_bound`, or, with the row's `tableoid`, a partitioned table's
/// `bitbm25.match_bound_part` (`bound`: that function's overloads).
pub(crate) unsafe fn bound_call((left, right): (*mut pg_sys::Node, *mut pg_sys::Node), bound: Overloads, (index, column): (pg_sys::Oid, i16), tableoid: Option<*mut pg_sys::Var>, collation: pg_sys::Oid, location: i32) -> *mut pg_sys::FuncExpr {
    // SAFETY: new nodes over the operator's own arguments.
    unsafe {
        let cell = |n: *mut pg_sys::Node| pg_sys::ListCell { ptr_value: n.cast() };
        let index = cell(pg_sys::makeConst(pg_sys::OIDOID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(index), false, true).cast());
        let column = cell(pg_sys::makeConst(pg_sys::INT2OID, -1, pg_sys::InvalidOid, 2, pg_sys::Datum::from(column), false, true).cast());
        let list = pg_sys::NodeTag::T_List;
        let args = match tableoid {
            Some(t) => pg_sys::list_make5_impl(list, cell(left), cell(right), cell(t.cast()), index, column),
            None => pg_sys::list_make4_impl(list, cell(left), cell(right), index, column),
        };
        let f = pg_sys::makeFuncExpr(bound[overload(left, right)], pg_sys::BOOLOID, args, pg_sys::InvalidOid, collation, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL);
        (*f).location = location;
        f
    }
}

/// The bind's state for one relation.
struct Bind {
    root: *mut pg_sys::PlannerInfo,
    op: MatchOps,
    bound: Overloads,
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

    /// The index key column (1-based) a `==>` on `doc` binds to in `index` (`bind_on`): a text
    /// key holding it, or the jsonb key a path expression reads.
    unsafe fn column(index: *mut pg_sys::IndexOptInfo, doc: *mut pg_sys::Node) -> Option<i16> {
        // SAFETY: the planner's index info and expressions.
        match unsafe { crate::scan::pred::bind_on(index, doc) }? {
            crate::scan::pred::KeyBind::Text(k) | crate::scan::pred::KeyBind::Path(k, _) => Some(k as i16 + 1),
        }
    }

    /// The index and column a `==>` with this document is bound to: the lowest-oid eligible index
    /// holding it (eligible ones must agree on the field's settings: `index-settings-conflict`).
    unsafe fn target(&self, left: *mut pg_sys::Node) -> Option<(pg_sys::Oid, i16)> {
        // SAFETY: as above.
        unsafe {
            let doc = operand(left, (*self.root).outer_join_rels);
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
                        if let Some(target) = found {
                            b.n += 1;
                            let (o, tableoid) = (node.cast::<pg_sys::OpExpr>(), b.part.as_ref().map(|p| tableoid_of(left, (*p.parent).relid)));
                            return bound_call((left, right), b.bound, target, tableoid, (*o).inputcollid, (*o).location).cast();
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
                    for a in PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::BoolExpr>()).args).ptrs() {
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
/// evaluating the clause finds it in its input as it finds the document; and of the same row
/// version in a RETURNING list (18's `old` and `new`).
pub(crate) unsafe fn tableoid_of(doc: *mut pg_sys::Node, relid: pg_sys::Index) -> *mut pg_sys::Var {
    unsafe fn nulling(n: *mut pg_sys::Node, relid: pg_sys::Index) -> *mut pg_sys::Bitmapset {
        // SAFETY: a planner expression's Vars and PlaceHolderVars.
        unsafe {
            for x in PgList::<pg_sys::Node>::from_pg(pg_sys::pull_var_clause(n, pg_sys::PVC_INCLUDE_PLACEHOLDERS as i32)).ptrs() {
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
        #[cfg(feature = "pg18")]
        if let Some(&d) = vars_in(doc).first() {
            (*v).varreturningtype = (*d).varreturningtype;
        }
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

/// The Vars in `n`, at any depth.
#[cfg(feature = "pg18")]
unsafe fn vars_in(n: *mut pg_sys::Node) -> Vec<*mut pg_sys::Var> {
    let flags = pg_sys::PVC_RECURSE_AGGREGATES | pg_sys::PVC_RECURSE_WINDOWFUNCS | pg_sys::PVC_RECURSE_PLACEHOLDERS;
    // SAFETY: a planner expression.
    unsafe { PgList::<pg_sys::Var>::from_pg(pg_sys::pull_var_clause(n, flags as i32)).ptrs().collect() }
}

/// `rel`'s bitbm25 indexes a `==>` may be bound to: valid, not retired, and a partial one only
/// when the relation's restrictions imply its predicate (`implied`); every one of them (retired
/// ones included: un-retiring one replans the statement) joins the plan's dependencies.
pub(crate) unsafe fn eligible(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, implied: impl Fn(*mut pg_sys::IndexOptInfo) -> bool) -> Vec<*mut pg_sys::IndexOptInfo> {
    // SAFETY: the planner's index infos for `rel`.
    unsafe {
        let am = crate::am::bitbm25_am();
        let all: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).ptrs().filter(|&i| (*i).relam == am).collect();
        for &i in &all {
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
        }
        all.into_iter().filter(|&i| ((*i).indpred.is_null() || implied(i)) && !crate::options::is_retired(&pgrx::PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE))).collect()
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
        if !joins.ptrs().any(|r| has_match((*r).clause.cast(), op, None)) {
            return 0;
        }
        let table = (**(*root).simple_rte_array.add(parent as usize)).relid;
        if pg_sys::get_rel_relkind(table) != pg_sys::RELKIND_PARTITIONED_TABLE as std::ffi::c_char {
            return 0;
        }
        let Some(bound) = match_bound_part_oids() else { return 0 };
        let own = eligible(root, child, |i| (*i).predOK);
        let attached: Vec<(pg_sys::Oid, pg_sys::Oid)> = own
            .iter()
            .filter_map(|&i| PgList::<pg_sys::Oid>::from_pg(pg_sys::get_partition_ancestors((*i).indexoid)).iter_oid().find(|&a| pg_sys::IndexGetRelation(a, false) == table).map(|a| ((*i).indexoid, a)))
            .collect();
        let eligible = own.into_iter().filter(|&i| attached.iter().any(|a| a.0 == (*i).indexoid)).collect();
        let mut b = Bind { root, op, bound, eligible, same_row: false, part: Some(Part { parent: rel, child, attached }), n: 0 };
        for r in joins.ptrs() {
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
        let in_joins = joins.ptrs().any(|r| has_match((*r).clause.cast(), op, None));
        // (has_match's same-row test over the found ==>s: an `x ==> q` whose q holds a Var)
        let same_row = || base_matches.iter().any(|&m| match_args(m, op).is_some_and(|(_, right)| !pg_sys::pull_varnos(root, right).is_null()));
        if !in_joins && !same_row() {
            return 0;
        }
        let Some(bound) = match_bound_oids() else { return 0 };
        let mut b = Bind { root, op, bound, eligible: eligible(root, rel, |i| (*i).predOK), same_row: false, part: None, n: 0 };
        for r in joins.ptrs() {
            b.rinfo(r);
        }
        b.same_row = true;
        for r in base.ptrs() {
            b.rinfo(r);
        }
        b.n
    }
}

// ---- a `==>` outside WHERE and ON ----

// `bind_outside` writes a call over the operator's own node
const _: () = assert!(std::mem::size_of::<pg_sys::FuncExpr>() <= std::mem::size_of::<pg_sys::OpExpr>() && std::mem::size_of::<pg_sys::FuncExpr>() <= std::mem::size_of::<pg_sys::ScalarArrayOpExpr>());

/// Whether `root`'s statement may hold a `==>` outside WHERE and ON for `rel`'s indexes to read. Not if
/// `rel` has no bitbm25 index, or if the statement has nothing beside its targets, no subquery in an
/// expression, and they are columns,
/// constants, and operators, functions and aggregates of such: what most are.
///
/// Plain reads, which can't fail: the hook calls this for each table of every statement, and pgrx's guard
/// and Postgres's walker cost planning more than the rest of it.
pub(crate) unsafe fn may_hold(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> bool {
    unsafe fn elements<'a, T>(list: *mut pg_sys::List) -> &'a [*mut T] {
        // SAFETY: the planner's list, whose cells are pointers.
        unsafe { if list.is_null() { &[] } else { std::slice::from_raw_parts((*list).elements.cast(), (*list).length as usize) } }
    }
    /// (No deeper than Postgres's own walks of the same expressions, which checked the stack before.)
    unsafe fn any(list: *mut pg_sys::List, op: MatchOps) -> bool {
        // SAFETY: a list of the statement's expressions, read by their tags.
        unsafe {
            for &n in elements::<pg_sys::Node>(list) {
                let n = if !n.is_null() && tag(n) == pg_sys::NodeTag::T_TargetEntry { (*n.cast::<pg_sys::TargetEntry>()).expr.cast() } else { n };
                if n.is_null() {
                    continue;
                }
                let args = match tag(n) {
                    pg_sys::NodeTag::T_Var | pg_sys::NodeTag::T_Const | pg_sys::NodeTag::T_Param => continue,
                    pg_sys::NodeTag::T_OpExpr if !op.has((*n.cast::<pg_sys::OpExpr>()).opno) => (*n.cast::<pg_sys::OpExpr>()).args,
                    pg_sys::NodeTag::T_FuncExpr => (*n.cast::<pg_sys::FuncExpr>()).args,
                    pg_sys::NodeTag::T_Aggref if (*n.cast::<pg_sys::Aggref>()).aggfilter.is_null() && (*n.cast::<pg_sys::Aggref>()).aggdirectargs.is_null() => (*n.cast::<pg_sys::Aggref>()).args,
                    _ => return true,
                };
                if !args.is_null() && any(args, op) {
                    return true;
                }
            }
            false
        }
    }
    /// Whether a condition may hold a subplan. (Postgres turns most subqueries of WHERE into joins; as deep as
    /// `any`.)
    unsafe fn subplan(n: *mut pg_sys::Node) -> bool {
        // SAFETY: the statement's join tree and conditions, read by their tags.
        unsafe {
            if n.is_null() {
                return false;
            }
            let args = match tag(n) {
                pg_sys::NodeTag::T_RangeTblRef | pg_sys::NodeTag::T_Var | pg_sys::NodeTag::T_Const | pg_sys::NodeTag::T_Param => return false,
                pg_sys::NodeTag::T_FromExpr => return subplan((*n.cast::<pg_sys::FromExpr>()).fromlist.cast()) || subplan((*n.cast::<pg_sys::FromExpr>()).quals),
                pg_sys::NodeTag::T_JoinExpr => {
                    let j = &*n.cast::<pg_sys::JoinExpr>();
                    return subplan(j.larg) || subplan(j.rarg) || subplan(j.quals);
                }
                pg_sys::NodeTag::T_RelabelType => return subplan((*n.cast::<pg_sys::RelabelType>()).arg.cast()),
                pg_sys::NodeTag::T_NullTest => return subplan((*n.cast::<pg_sys::NullTest>()).arg.cast()),
                pg_sys::NodeTag::T_List => n.cast(),
                pg_sys::NodeTag::T_OpExpr => (*n.cast::<pg_sys::OpExpr>()).args,
                pg_sys::NodeTag::T_FuncExpr => (*n.cast::<pg_sys::FuncExpr>()).args,
                pg_sys::NodeTag::T_BoolExpr => (*n.cast::<pg_sys::BoolExpr>()).args,
                pg_sys::NodeTag::T_ScalarArrayOpExpr => (*n.cast::<pg_sys::ScalarArrayOpExpr>()).args,
                _ => return true,
            };
            elements::<pg_sys::Node>(args).iter().any(|&a| subplan(a))
        }
    }
    // SAFETY: the planner's structures for this relation.
    unsafe {
        // (a child's expressions are made from its parent's)
        if (*rel).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL || (*rel).indexlist.is_null() {
            return false;
        }
        let Some(am) = crate::am::known_am() else { return true };
        if !elements::<pg_sys::IndexOptInfo>((*rel).indexlist).iter().any(|&i| (*i).relam == am) {
            return false;
        }
        let Some(op) = crate::scan::known_operators(am) else { return true };
        let parse = (*root).parse;
        let more = !(*parse).havingQual.is_null() || !(*parse).returningList.is_null() || !(*parse).mergeActionList.is_null() || !(*parse).withCheckOptions.is_null() || (*root).hasLateralRTEs || (*parse).hasSubLinks && (subplan((*parse).jointree.cast()) || !(**(*root).simple_rte_array.add((*rel).relid as usize)).securityQuals.is_null());
        more || any((*root).processed_tlist, op)
    }
}

/// Binds each `==>` and `==> ANY` that `root`'s statement holds outside WHERE and ON (`matches_outside`), and
/// whose document a bitbm25 index of `rel` holds, as `bitbm25.match_bound(document, query, index,
/// column)` (`match_bound_part` over a partitioned table), which evaluates in any expression. One
/// that no index holds, or that two read differently, stays: the operator raises when a row
/// reaches it, and a statement that never evaluates it plans as ever.
///
/// Called from `get_relation_info_hook`. By then the clauses that filter rows are in the jointree
/// (HAVING's without an aggregate too), which this leaves alone, so scans see the `==>`s they
/// always saw; and Postgres has made no relation's target, join clause or sort key yet, all of
/// which copy the expressions bound here. What already points at them (`AggTransInfo.aggfilter`,
/// which Postgres prices) sees the call as well: it is written over the operator's node.
pub(crate) unsafe fn bind_outside(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) {
    // SAFETY: the planner's structures for this relation; preprocessing copied the statement's
    // expressions for this planning, WHERE's and ON's apart from the ones changed here.
    unsafe {
        if !crate::am::has_bitbm25_index(rel) {
            return;
        }
        let Some(op) = crate::scan::match_operators() else { return };
        let found = matches_outside(root, op);
        if found.is_empty() {
            return;
        }
        let (parse, relid) = ((*root).parse, (*rel).relid);
        let rte = *(*root).simple_rte_array.add(relid as usize);
        // (of the tables with `inh`, Postgres lists indexes for the partitioned ones alone)
        let part = (*rte).inh.then_some(relid);
        let any = found.iter().any(|&o| tag(o) == pg_sys::NodeTag::T_ScalarArrayOpExpr);
        let Some(bound) = overloads(part.is_some(), any) else { return };
        let clauses = std::cell::OnceCell::<*mut pg_sys::List>::new();
        let live = eligible(root, rel, |i| {
            // (predOK isn't set yet)
            let clauses = *clauses.get_or_init(|| {
                let quals = crate::functions::restriction_clauses(parse, relid as i32);
                PgList::<pg_sys::List>::from_pg((*rte).securityQuals).ptrs().fold(quals, |all, q| pg_sys::list_concat(all, q))
            });
            pg_sys::predicate_implied_by((*i).indpred, clauses, false)
        });
        for o in found {
            let Some((left, right)) = crate::scan::pred::match_args(o) else { continue };
            if bound[overload(left, right)] == pg_sys::InvalidOid {
                continue;
            }
            let (collation, location) = match tag(o) {
                pg_sys::NodeTag::T_OpExpr => ((*o.cast::<pg_sys::OpExpr>()).inputcollid, (*o.cast::<pg_sys::OpExpr>()).location),
                _ => ((*o.cast::<pg_sys::ScalarArrayOpExpr>()).inputcollid, (*o.cast::<pg_sys::ScalarArrayOpExpr>()).location),
            };
            let doc = if tag(left) == pg_sys::NodeTag::T_Var && (*left.cast::<pg_sys::Var>()).varnullingrels.is_null() {
                left // (match_index_to_operand passes over its version)
            } else {
                // every relid: root->outer_join_rels isn't known yet, and 18's grouping step nulls too
                let doc = operand(left, pg_sys::bms_add_range(std::ptr::null_mut(), 1, pg_sys::list_length((*parse).rtable)));
                // (match_index_to_operand compares an expression whole, its Vars' versions too)
                #[cfg(feature = "pg18")]
                for v in vars_in(doc) {
                    (*v).varreturningtype = pg_sys::VarReturningType::VAR_RETURNING_DEFAULT;
                }
                doc
            };
            let holding: Vec<(pg_sys::Oid, i16, i16)> = live.iter().filter_map(|&i| Bind::column(i, doc).map(|c| ((*i).indexoid, c, attribute(i, doc)))).collect();
            let Some(target) = agreed(&holding) else { continue };
            let tableoid = part.map(|table| tableoid_of(left, table));
            let call = bound_call((left, right), bound, target, tableoid, collation, location);
            *o.cast::<pg_sys::FuncExpr>() = *call;
            // RETURNING and MERGE's actions read another table's columns from junk entries of the
            // scan's target, which Postgres has made: the row's tableoid joins them
            if let Some(tableoid) = tableoid.filter(|_| (*parse).resultRelation != 0 && (*parse).resultRelation as pg_sys::Index != relid) {
                let tableoid = tableoid.cast();
                let tlist = (*root).processed_tlist;
                if pg_sys::tlist_member(tableoid, tlist).is_null() {
                    let entry = pg_sys::makeTargetEntry(tableoid, pg_sys::list_length(tlist) as i16 + 1, std::ptr::null_mut(), true);
                    (*root).processed_tlist = pg_sys::lappend(tlist, entry.cast());
                }
            }
        }
    }
}

/// The `==>`s and `==> ANY`s of `root`'s statement outside WHERE and ON: in its targets (the select list, ORDER
/// BY, GROUP BY, aggregates and windows with their FILTERs, UPDATE's SET), HAVING, RETURNING,
/// MERGE's actions and join condition, WITH CHECK OPTIONs, and the functions and VALUES of its
/// LATERAL items. A `min(x)` or `max(x)` is planned a second time as `SELECT x .. WHERE x IS NOT
/// NULL ORDER BY x LIMIT 1`, whose WHERE holds a copy of the target: its `==>`s are no search
/// either. And in WHERE, ON and policies, a `==>` whose query is a row of a subquery that Postgres runs
/// beside the scan, as in `NOT (body ==> ANY (SELECT q ..))`: it is another for each row, which no scan
/// can start with. One unguarded walk inside one guard, as `plan::ctid_calls_in`'s, for the statements that
/// `may_hold` doesn't clear.
unsafe fn matches_outside(root: *mut pg_sys::PlannerInfo, op: MatchOps) -> Vec<*mut pg_sys::Node> {
    use crate::scan::plan::unguarded_walker;
    struct Found {
        op: MatchOps,
        out: Vec<*mut pg_sys::Node>,
    }
    unsafe extern "C-unwind" fn find(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a Found.
        unsafe {
            if node.is_null() {
                return false;
            }
            let f = &mut *cx.cast::<Found>();
            let found = match tag(node) {
                pg_sys::NodeTag::T_OpExpr => f.op.has((*node.cast::<pg_sys::OpExpr>()).opno),
                pg_sys::NodeTag::T_ScalarArrayOpExpr => f.op.has((*node.cast::<pg_sys::ScalarArrayOpExpr>()).opno) && (*node.cast::<pg_sys::ScalarArrayOpExpr>()).useOr,
                _ => false,
            };
            if found {
                f.out.push(node);
            }
            unguarded_walker(node, Some(find), cx)
        }
    }
    /// The matches in the tests of subplans whose query is what the subplan gives.
    unsafe extern "C-unwind" fn tests(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: as above.
        unsafe {
            if node.is_null() {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_SubPlan {
                let s = node.cast::<pg_sys::SubPlan>();
                let f = cx.cast::<Found>();
                let before = (*f).out.len();
                find((*s).testexpr, cx);
                let mut k = 0;
                (*f).out.retain(|&o| {
                    k += 1;
                    k <= before || crate::scan::pred::match_args(o).is_some_and(|(_, query)| given_by(query, (*s).paramIds))
                });
            }
            unguarded_walker(node, Some(tests), cx)
        }
    }
    let mut found = Found { op, out: Vec::new() };
    let cx = (&raw mut found).cast::<c_void>();
    // SAFETY: the statement's expressions and range table, read only.
    unsafe {
        let parse = (*root).parse;
        pg_sys::ffi::pg_guard_ffi_boundary(|| {
            for n in [(*root).processed_tlist.cast(), (*parse).havingQual, (*parse).returningList.cast(), (*parse).mergeActionList.cast(), (*parse).mergeJoinCondition, (*parse).withCheckOptions.cast()] {
                find(n, cx);
            }
            if (*parse).hasSubLinks {
                tests((*parse).jointree.cast(), cx);
                for i in 1..(*root).simple_rel_array_size as usize {
                    let rte = *(*root).simple_rte_array.add(i);
                    if !rte.is_null() && !(*rte).securityQuals.is_null() {
                        tests((*rte).securityQuals.cast(), cx);
                    }
                }
            }
            if (*root).hasLateralRTEs {
                for i in 1..(*root).simple_rel_array_size as usize {
                    let rte = *(*root).simple_rte_array.add(i);
                    if !rte.is_null() && (*rte).lateral {
                        for n in [(*rte).functions.cast(), (*rte).values_lists.cast(), (*rte).tablefunc.cast()] {
                            find(n, cx);
                        }
                    }
                }
            }
        });
        if !found.out.is_empty() {
            let first = PgList::<pg_sys::Node>::from_pg((*(*parse).jointree).quals.cast()).at(0);
            let target = PgList::<pg_sys::TargetEntry>::from_pg((*root).processed_tlist).at(0);
            if let (Some(q), Some(t)) = (first.filter(|&q| tag(q) == pg_sys::NodeTag::T_NullTest), target) {
                let x = (*q.cast::<pg_sys::NullTest>()).arg;
                if pg_sys::equal(x.cast(), (*t).expr.cast()) {
                    pg_sys::ffi::pg_guard_ffi_boundary(|| find(x.cast(), cx));
                }
            }
        }
    }
    found.out
}

/// Whether `query` holds an output of a subplan, one of `params` (its `paramIds`). (An unguarded walk: it
/// is part of one inside a guard.)
pub(crate) unsafe fn given_by(query: *mut pg_sys::Node, params: *mut pg_sys::List) -> bool {
    unsafe extern "C-unwind" fn find(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a list of integers.
        unsafe {
            if node.is_null() {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_Param {
                let p = &*node.cast::<pg_sys::Param>();
                let ids = cx.cast::<pg_sys::List>();
                return p.paramkind == pg_sys::ParamKind::PARAM_EXEC && (0..(*ids).length as usize).any(|i| (*(*ids).elements.add(i)).int_value == p.paramid);
            }
            crate::scan::plan::unguarded_walker(node, Some(find), cx)
        }
    }
    // SAFETY: a planner expression.
    !params.is_null() && unsafe { find(query, params.cast()) }
}

/// The attribute of `index`, which holds `doc`, whose options read it: its text key's, or 0, the
/// index's own options, for a jsonb path.
unsafe fn attribute(index: *mut pg_sys::IndexOptInfo, doc: *mut pg_sys::Node) -> i16 {
    // SAFETY: the planner's index info and an expression.
    match unsafe { crate::scan::pred::bind_on(index, doc) } {
        Some(crate::scan::pred::KeyBind::Text(k)) => k as i16 + 1,
        _ => 0,
    }
}

/// The options of attribute `attribute` of the locked index `index`, partitioned or not.
unsafe fn field(index: pg_sys::Oid, attribute: i16) -> crate::options::FieldOptions {
    // SAFETY: the caller holds a lock on the index.
    crate::options::field_options(&unsafe { pgrx::PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE) }, attribute)
}

/// How the index `index`, by the options of its attribute `attribute`, reads a document: the analyzers
/// and position gaps; over a partitioned table, in each partition.
unsafe fn reads(index: pg_sys::Oid, attribute: i16) -> Vec<(u32, ::bitbm25::Analyzer, Option<::bitbm25::Analyzer>, ::bitbm25::PositionGaps)> {
    // SAFETY: the caller holds a lock on the index; its partitions' are opened under one.
    unsafe {
        let mut each: Vec<_> = PgList::<pg_sys::Oid>::from_pg(pg_sys::find_all_inheritors(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE, std::ptr::null_mut()))
            .iter_oid()
            .filter(|&i| pg_sys::get_rel_relkind(i) == pg_sys::RELKIND_INDEX as std::ffi::c_char)
            .map(|i| {
                let f = field(i, attribute);
                (pg_sys::IndexGetRelation(i, false).to_u32(), f.analyzer, f.search_analyzer, f.gaps)
            })
            .collect();
        each.sort_by_key(|e| e.0);
        each
    }
}

/// The index and key column that a `==>` on a document is bound to, of the locked indexes that hold it
/// (each with its key column and the attribute whose options read it): one that keeps positions, which
/// answers the phrases another refuses, then the lowest oid. None if two read the document differently.
pub(crate) unsafe fn agreed(holding: &[(pg_sys::Oid, i16, i16)]) -> Option<(pg_sys::Oid, i16)> {
    // SAFETY: the caller holds a lock on each index.
    unsafe {
        let &(index, column, attribute) = holding.iter().min_by_key(|&&(i, _, a)| (holding.len() > 1 && !field(i, a).positions, i.to_u32()))?;
        holding.iter().all(|&(i, _, a)| i == index || reads(i, a) == reads(index, attribute)).then_some((index, column))
    }
}

/// The document and query, or array of them, of the `bitbm25.match_bound` call `call`, if `index`, an index of `rel`,
/// reads the document as the call's own index and column do (`bind_outside` chose them among the
/// indexes that agree; a call someone wrote may name any).
pub(crate) unsafe fn unbound(rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, call: *mut pg_sys::FuncExpr) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: the planner's index infos and the call's arguments.
    unsafe {
        let args = PgList::<pg_sys::Node>::from_pg((*call).args);
        let constant = |k: usize| {
            let c = args.at(k).map(|a| crate::scan::pred::strip(a)).filter(|&a| tag(a) == pg_sys::NodeTag::T_Const)?.cast::<pg_sys::Const>();
            (!(*c).constisnull).then(|| (*c).constvalue)
        };
        let (doc, query) = (args.at(0)?, args.at(1)?);
        let (oid, column) = (pg_sys::Oid::from(constant(2)?.value() as u32), constant(3)?.value() as i16);
        let own = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).ptrs().find(|&i| (*i).indexoid == oid)?;
        (Bind::column(own, doc) == Some(column) && (own == index || Bind::column(index, doc).is_some() && reads(oid, attribute(own, doc)) == reads((*index).indexoid, attribute(index, doc)))).then_some((doc, query))
    }
}

/// Whether an aggregate of the statement has a FILTER.
pub(crate) unsafe fn has_filter(root: *mut pg_sys::PlannerInfo) -> bool {
    // SAFETY: the planner's aggregates (`preprocess_aggrefs` lists every one of the statement).
    unsafe { PgList::<pg_sys::AggTransInfo>::from_pg((*root).aggtransinfos).ptrs().any(|t| !(*t).aggfilter.is_null()) }
}

/// Whether an aggregate of the statement has a match in its FILTER, and every match in one is
/// bound to its index: Postgres can compute it by testing each row, so an aggregate that the index
/// computes from its own rows is offered beside that. (`==> ALL`, and a `==>` that indexes read
/// differently, stay the operator's to refuse.)
pub(crate) unsafe fn filters_match(root: *mut pg_sys::PlannerInfo) -> bool {
    struct Found {
        op: MatchOps,
        bound: Overloads,
        calls: usize,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn find(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a Found.
        unsafe {
            if node.is_null() {
                return false;
            }
            let f = &mut *cx.cast::<Found>();
            match tag(node) {
                pg_sys::NodeTag::T_FuncExpr => f.calls += f.bound.contains(&(*node.cast::<pg_sys::FuncExpr>()).funcid) as usize,
                pg_sys::NodeTag::T_OpExpr if f.op.has((*node.cast::<pg_sys::OpExpr>()).opno) => return true,
                pg_sys::NodeTag::T_ScalarArrayOpExpr if f.op.has((*node.cast::<pg_sys::ScalarArrayOpExpr>()).opno) => return true,
                _ => {}
            }
            pg_sys::expression_tree_walker_impl(node, Some(find), cx)
        }
    }
    // SAFETY: the planner's aggregates (`preprocess_aggrefs` lists every one of the statement).
    unsafe {
        let infos = PgList::<pg_sys::AggTransInfo>::from_pg((*root).aggtransinfos);
        let mut filters = infos.ptrs().map(|t| (*t).aggfilter.cast::<pg_sys::Node>()).filter(|f| !f.is_null());
        let (Some(op), Some(bound)) = (crate::scan::match_operators(), match_bound_oids()) else { return false };
        let mut found = Found { op, bound, calls: 0 };
        !filters.any(|f| find(f, (&raw mut found).cast())) && found.calls > 0
    }
}
