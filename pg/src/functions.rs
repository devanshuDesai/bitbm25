//! Piece 4's SQL functions over a row's text (`docs/superpowers/specs/2026-12-04-functions-design.md`):
//! `tokenize`, `maybe_quote`, the highlight and snippet functions, and the planner support
//! function that binds a highlight to its statement's `==>`. The declarations are in `sql.rs`.

use pgrx::prelude::*;
use pgrx::{FromDatum, IntoDatum, PgRelation};

use crate::diag::Diag;
use crate::scan::Elements;

/// The analysis options a function takes as arguments (ruling R24), in their argument order:
/// TIN's `tin.tokenize` options, then Analysis's.
pub(crate) const ANALYSIS_ARGS: [&str; 23] = [
    "tokenizer",
    "case_folding",
    "accent_folding",
    "long_tokens",
    "max_token_bytes",
    "graphemes",
    "position_gaps",
    "stemmer",
    "regex_pattern",
    "ngram_min",
    "ngram_max",
    "ngram_prefix_only",
    "token_chars",
    "jieba_search_mode",
    "chinese_convert",
    "lindera_nfkc",
    "lindera_reading_form",
    "lindera_keep_whitespace",
    "stopwords",
    "stopword_list",
    "min_token_bytes",
    "alpha_num_only",
    "trim",
];

/// One call's analysis option arguments (R24's order), integers and booleans as text; `None` for
/// NULL (TIN's default, or the field's on a bound call).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AnalysisArgs(pub(crate) [Option<String>; 23]);

impl AnalysisArgs {
    pub(crate) fn any(&self) -> bool {
        self.0.iter().any(Option::is_some)
    }

    /// `(name, value)` pairs, for `options::analysis_from_args`.
    pub(crate) fn pairs(&self) -> Vec<(&'static str, Option<String>)> {
        ANALYSIS_ARGS.iter().copied().zip(self.0.iter().cloned()).collect()
    }
}

/// A text field of a bitbm25 index, as a function names it.
#[derive(Clone, Debug)]
pub(crate) struct BoundField {
    pub(crate) index: pg_sys::Oid,
    pub(crate) heap: pg_sys::Oid,
    /// The index column (1-based); for a jsonb sub-field, its jsonb column.
    pub(crate) attno: i16,
    pub(crate) path: Option<Vec<String>>,
    /// The engine field.
    pub(crate) field: u16,
    pub(crate) spec: bitbm25::FieldSpec,
}

/// Index column `c`'s name (1-based): a `bitbm25.alias(col, 'name')` column's is its name (Query
/// shape's alias), another expression column's `expr`, as Postgres names it.
fn column_name(index: &PgRelation, c: i16) -> String {
    if let Some(name) = alias_name(index, c) {
        return name;
    }
    // SAFETY: an open index's tuple descriptor.
    let att = unsafe { pgrx::PgTupleDesc::from_pg_unchecked((*index.as_ptr()).rd_att) };
    att.get(c as usize - 1).map_or_else(String::new, |a| a.name().to_string())
}

/// The name of index column `c` when it is `bitbm25.alias(col, 'name')`.
fn alias_name(index: &PgRelation, c: i16) -> Option<String> {
    // SAFETY: an open index's pg_index row and its expressions (a copy), read only.
    unsafe {
        let ix = (*index.as_ptr()).rd_index;
        let keys = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnatts as usize);
        if keys.get(c as usize - 1) != Some(&0) {
            return None;
        }
        let k = keys[..c as usize - 1].iter().filter(|&&a| a == 0).count();
        let e = *nodes(pg_sys::RelationGetIndexExpressions(index.as_ptr())).get(k)?;
        if tag(e) != T::T_FuncExpr {
            return None;
        }
        let f = e.cast::<pg_sys::FuncExpr>();
        let name = pg_sys::get_func_name((*f).funcid);
        let ns = pg_sys::get_namespace_name(pg_sys::get_func_namespace((*f).funcid));
        if name.is_null() || ns.is_null() || std::ffi::CStr::from_ptr(name) != c"alias" || std::ffi::CStr::from_ptr(ns) != c"bitbm25" {
            return None;
        }
        const_text(*nodes((*f).args).get(1)?)
    }
}

fn heap_of(index: &PgRelation) -> pg_sys::Oid {
    // SAFETY: an open index's pg_index row.
    unsafe { (*(*index.as_ptr()).rd_index).indrelid }
}

/// A table's schema-qualified name.
pub(crate) fn table_name(oid: pg_sys::Oid) -> String {
    // SAFETY: catalog lookups; NULL for a relation that is gone.
    unsafe {
        let ns = pg_sys::get_namespace_name(pg_sys::get_rel_namespace(oid));
        let ns = if ns.is_null() { String::new() } else { format!("{}.", std::ffi::CStr::from_ptr(ns).to_string_lossy()) };
        format!("{ns}{}", rel_name(oid))
    }
}

fn rel_name(oid: pg_sys::Oid) -> String {
    // SAFETY: a catalog lookup; NULL for a relation that is gone.
    unsafe {
        let n = pg_sys::get_rel_name(oid);
        if n.is_null() { format!("{}", oid.to_u32()) } else { std::ffi::CStr::from_ptr(n).to_string_lossy().into_owned() }
    }
}

/// Whether row-level security restricts what the caller sees of the table of an index named
/// directly (`cost::rls_restricts`, no parent: a partition's index is checked against the
/// partition's own policies, as Postgres reads a partition named directly), so data derived from
/// every row (jsonb paths, `df`) is hidden from it, as `pg_stats` hides a table's (ruling R38).
pub(crate) fn rls_applies(index: &PgRelation) -> bool {
    crate::scan::cost::rls_restricts(heap_of(index), pg_sys::InvalidOid)
}

/// Whether the caller has `SELECT` on the index's table, or on each of `columns` (index column
/// numbers mapped to the table's; an expression column needs the table).
fn may_select(index: &PgRelation, columns: &[i16]) -> bool {
    let heap = heap_of(index);
    // SAFETY: an open index's pg_index row; catalog lookups for the current user.
    unsafe {
        let user = pg_sys::GetUserId();
        let ix = (*index.as_ptr()).rd_index;
        let keys = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnkeyatts as usize);
        pg_sys::pg_class_aclcheck(heap, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
            || columns.iter().all(|&c| {
                let attnum = keys.get(c as usize - 1).copied().unwrap_or(0);
                attnum != 0 && pg_sys::pg_attribute_aclcheck(heap, attnum, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
            })
    }
}

/// `SELECT` on the index's table, or on each of `columns` (index column numbers mapped to the
/// table's; an expression column needs the table), else `permission-denied` (ruling R13).
pub(crate) fn require_select(index: &PgRelation, columns: &[i16]) {
    if !may_select(index, columns) {
        let heap = heap_of(index);
        let table = rel_name(heap);
        Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("permission denied for table {table}"))
            .detail(format!("Reading index \"{}\" needs SELECT on table \"{table}\", or on each column the call reads.", index.name()))
            .hint(format!("GRANT SELECT ON {table} TO <role>, or SELECT on the columns the call reads, as the table's owner"))
            .relation(heap, index.oid())
            .raise()
    }
}

/// Why a caller may not see an index's jsonb paths (which come from every row): row-level
/// security restricts it (R38, `pg_stats`' rule), or it lacks `SELECT` on the jsonb columns.
#[derive(Clone, Copy, PartialEq)]
enum Hidden {
    No,
    RowSecurity,
    Privilege,
}

/// Whether, and why, the index's jsonb paths are hidden from the caller: checked before any
/// list of fields is built, so no error text names a path the caller may not read.
fn paths_hidden(index: &PgRelation, d: &crate::descriptor::Descriptor) -> Hidden {
    if d.base.json_columns.is_empty() {
        Hidden::No
    } else if rls_applies(index) {
        Hidden::RowSecurity
    } else if !may_select(index, &d.base.json_columns) {
        Hidden::Privilege
    } else {
        Hidden::No
    }
}

/// Analysis's `field_names` with an alias column named by its alias: how `explain_score` names
/// a leaf's field.
pub(crate) fn field_names(index: &PgRelation, d: &crate::descriptor::Descriptor) -> Vec<String> {
    listed(index, d, Hidden::No)
}

/// The index's text fields as functions name them (Analysis's `field_names`: `body`, `expr`,
/// `meta #>> '{k}'`); with its paths hidden, each jsonb column is one entry saying why.
fn listed(index: &PgRelation, d: &crate::descriptor::Descriptor, hidden: Hidden) -> Vec<String> {
    let why = match hidden {
        Hidden::No => {
            // Analysis's names, an alias column named by its alias
            let mut names = crate::synonyms::field_names(index, d);
            for (n, f) in names.iter_mut().zip(&d.base.fields) {
                *n = column_name(index, f.column);
            }
            return names;
        }
        Hidden::RowSecurity => "hidden: row-level security",
        Hidden::Privilege => "hidden: needs SELECT on the column",
    };
    let mut names: Vec<String> = d.base.fields.iter().map(|f| column_name(index, f.column)).collect();
    names.extend(d.base.json_columns.iter().map(|&c| format!("{} #>> '{{…}}' ({why})", column_name(index, c))));
    names
}

/// `field`/`path` as one text field of bitbm25 index `index` (after `SELECT` is checked on its
/// column): an index column's name (`expr` for an expression), a jsonb column with `path` (or
/// `path` alone when the index has one jsonb column), or a discovered path's full name. No
/// `field` with several text fields is `field-ambiguous` (DETAIL lists them); a name that is no
/// text field, `field-unknown` (HINT lists them). Privileges come first: under row-level
/// security, or without `SELECT` on the jsonb columns, no list names a path and naming one is
/// `permission-denied` (R38).
pub(crate) fn resolve_field(index: pg_sys::Oid, field: Option<&str>, path: Option<&[String]>) -> BoundField {
    let rel = crate::am::open_bitbm25_index(index);
    let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    let hidden = paths_hidden(&rel, &d);
    let hide = hidden != Hidden::No;
    let names = listed(&rel, &d, hidden);
    let list = names.join(", ");
    let unknown = |what: String| -> ! {
        let hint = if names.is_empty() { "Pass an index with a text field.".to_string() } else { format!("Name one of the index's text fields: {list}.") };
        Diag::new("field-unknown", PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN, what).hint(hint).relation(heap_of(&rel), rel.oid()).raise()
    };
    let json_cols: Vec<(i16, String)> = d.base.json_columns.iter().map(|&c| (c, column_name(&rel, c))).collect();
    let schema = crate::descriptor::engine_schema_of(&d);
    let bound = |attno: i16, path: Option<Vec<String>>, f: u16| {
        require_select(&rel, &[attno]);
        BoundField { index, heap: heap_of(&rel), attno, path, field: f, spec: schema.fields[f as usize].clone() }
    };
    if let Some(p) = path {
        if hidden == Hidden::Privilege {
            require_select(&rel, &d.base.json_columns)
        }
        if hidden == Hidden::RowSecurity {
            let table = rel_name(heap_of(&rel));
            Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("row-level security hides rows of table \"{table}\" from you, and a jsonb path of index \"{}\" comes from every row", rel.name()))
                .hint("Call it as a role row-level security doesn't restrict, or name a field that is not a jsonb path.")
                .relation(heap_of(&rel), rel.oid())
                .raise()
        }
        let col = match field {
            Some(name) => json_cols.iter().find(|(_, n)| n == name).map(|c| c.0).unwrap_or_else(|| unknown(format!("\"{name}\" is not a jsonb column of index \"{}\"", rel.name()))),
            None => match json_cols.as_slice() {
                [(c, _)] => *c,
                [] => unknown(format!("index \"{}\" has no jsonb column for path {p:?}", rel.name())),
                _ => ambiguous(&rel, &list),
            },
        };
        let Some(i) = d.paths.iter().position(|pd| pd.column == col && pd.path == p) else {
            unknown(format!("path {p:?} names no text field of index \"{}\" (no row has had it)", rel.name()))
        };
        return bound(col, Some(p.to_vec()), d.path_field(i));
    }
    let base: Vec<String> = d.base.fields.iter().map(|f| column_name(&rel, f.column)).collect();
    match field {
        Some(name) => {
            if let Some(i) = base.iter().position(|n| n == name) {
                return bound(d.base.fields[i].column, None, i as u16);
            }
            // a discovered path by its full name (`meta #>> '{k}'`), as `expand_synonyms` takes it
            match (hide, names.iter().position(|n| n == name)) {
                (false, Some(i)) if i >= base.len() => {
                    let p = &d.paths[i - base.len()];
                    bound(p.column, Some(p.path.clone()), d.path_field(i - base.len()))
                }
                _ => unknown(format!("\"{name}\" is not a text field of index \"{}\"", rel.name())),
            }
        }
        None => {
            // with paths hidden a jsonb column counts as a field whatever it holds, so the answer
            // says nothing of its paths
            let others = if hide { json_cols.len() } else { d.paths.len() };
            match (base.len(), others) {
                (1, 0) => bound(d.base.fields[0].column, None, 0),
                (0, 1) if !hide => {
                    let p = &d.paths[0];
                    bound(p.column, Some(p.path.clone()), d.path_field(0))
                }
                (0, 0) => unknown(format!("index \"{}\" has no text field", rel.name())),
                _ => ambiguous(&rel, &list),
            }
        }
    }
}

fn ambiguous(rel: &PgRelation, list: &str) -> ! {
    Diag::new("field-ambiguous", PgSqlErrorCode::ERRCODE_AMBIGUOUS_COLUMN, format!("index \"{}\" has several text fields: name one", rel.name()))
        .detail(format!("The index's text fields are {list}."))
        .hint("Pass field => '<name>' (and path => '{<key>}' for a jsonb field), one of the fields the detail lists.")
        .relation(heap_of(rel), rel.oid())
        .raise()
}

/// The field a standalone call analyzes with: the option arguments over TIN's defaults
/// (`analysis_from_args(None, ..)`), positions on.
pub(crate) fn standalone_field(args: &AnalysisArgs) -> bitbm25::FieldSpec {
    let (a, gaps) = crate::options::analysis_from_args(None, &args.pairs());
    let mut f = bitbm25::FieldSpec::new(a);
    (f.positions, f.gaps) = (true, gaps);
    f
}

/// A text[] argument's elements; a NULL element is refused (`what` names the argument).
pub(crate) fn text_elements(a: &pgrx::Array<&str>, what: &str) -> Vec<String> {
    a.iter()
        .map(|e| {
            e.map(str::to_string).unwrap_or_else(|| {
                Diag::new("field-unknown", PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN, format!("{what} holds a NULL element")).hint(format!("Pass {what} without NULLs.")).raise()
            })
        })
        .collect()
}

/// `bitbm25.tokenize`: `document`'s tokens with their positions (`try_field_tokens`: 0 increments
/// for stacked tokens, preserved gaps) and byte ranges, through the field's index analyzer (its
/// search analyzer with `search`), or through the option arguments without an index.
pub(crate) fn tokenize(document: Option<&str>, index: Option<PgRelation>, field: Option<&str>, path: Option<pgrx::Array<&str>>, search: Option<bool>, args: AnalysisArgs) -> Vec<(String, i32, i32, i32)> {
    let path = path.map(|p| text_elements(&p, "path"));
    let (analyzer, gaps) = match index {
        Some(rel) => {
            if args.any() {
                let given: Vec<&str> = ANALYSIS_ARGS.iter().zip(&args.0).filter(|(_, v)| v.is_some()).map(|(k, _)| *k).collect();
                Diag::new("tokenize-options-with-index", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("analysis options ({}) given with an index", given.join(", ")))
                    .detail("With an index, the field's own analysis applies.")
                    .hint("Drop the options, or the index.")
                    .raise()
            }
            let b = resolve_field(rel.oid(), field, path.as_deref());
            let a = if search.unwrap_or(false) { crate::tinql::search_analyzer(&b.spec).clone() } else { b.spec.analyzer.clone() };
            (a, b.spec.gaps)
        }
        None => {
            if let Some(f) = field.map(str::to_string).or(path.as_ref().map(|p| format!("{p:?}"))) {
                Diag::new("field-unknown", PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN, format!("field {f} names no index's field: no index was given")).hint("Pass index => '<bitbm25 index>' with field, or drop field and path.").raise()
            }
            let f = standalone_field(&args);
            (f.analyzer, f.gaps)
        }
    };
    let Some(document) = document else { return Vec::new() };
    let mut out = Vec::new();
    // a stacking analyzer reads the prefix highlights read, so the rows are bounded
    let (truncated, read) = bitbm25::placed_tokens(&analyzer, gaps, bitbm25::TextValue::One(document), |t, pos, _, r| {
        if out.len() % 4096 == 4095 {
            pgrx::check_for_interrupts();
        }
        out.push((t.to_string(), pos as i32, r.start as i32, r.end as i32))
    })
    .unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    if truncated {
        notice_truncated(read, document.len(), "tokenized");
    }
    out
}

// ---- highlights (spec "Highlighting") ----

/// What a call site prepares once for its query texts (ruling R31): the highlighter of its
/// queries with the field it analyzes with, and for a bound call the index field it reads
/// statistics of.
pub(crate) struct Prepared {
    pub(crate) hl: bitbm25::FieldHighlighter,
    pub(crate) bound: Option<BoundField>,
    /// Whether snippets score by the field's `df`: a bound call whose caller row-level security
    /// doesn't restrict (the index's df counts every row, hidden ones too: `pg_stats`' rule).
    pub(crate) uses_df: bool,
}

/// What a call site's cache was prepared for.
#[derive(Clone, PartialEq)]
pub(crate) enum Key {
    Standalone(String, AnalysisArgs),
    Bound { queries: Vec<Option<String>>, index: pg_sys::Oid, attno: i16, path: Option<Vec<String>>, args: AnalysisArgs },
}

/// One call site's cache, in `flinfo->fn_extra` (Postgres's per-call-site cache, in `fn_mcxt`).
#[derive(Default)]
pub(crate) struct Site {
    key: Option<Key>,
    prepared: Option<Prepared>,
    pub(crate) df: Dfs,
}

/// For snippets: the `df` in the bound field of each term the call site has looked up (R31). It
/// grows with the terms of the documents seen, so it shares `bitbm25.highlight_memory_limit` with
/// each call (fixes-fr8 item 3): where a call and what is kept here don't fit it together, this is
/// let go whole (`Dfs::default()`) and its terms are looked up again, so no call is refused for
/// it. Each lookup counts the index as it is then, not as the statement's snapshot has it: with a
/// commit in between, one statement can score a term by two counts, one before its table was let go
/// and one after, as it always could count two terms at two moments.
#[derive(Default)]
pub(crate) struct Dfs {
    of: std::collections::HashMap<String, u64>,
    /// Its heap: the table's, exact, and its terms' bytes.
    heap: u64,
}

impl Dfs {
    /// The table's heap at `capacity`.
    fn table(capacity: usize) -> u64 {
        bitbm25::table_heap(capacity, std::mem::size_of::<(String, u64)>())
    }

    /// Its heap, at its most, while it takes `more` terms, whose own bytes their call counts
    /// (`cost::snippet`): the table that holds them all, and the one it moves from.
    fn growing(&self, more: usize) -> u64 {
        let (n, capacity) = (self.of.len() + more, self.of.capacity());
        self.heap + if n > capacity { Dfs::table(n.max(capacity + 1)) } else { 0 }
    }

    /// Takes `terms` and their `df`s; false where the allocator refuses the table.
    fn take(&mut self, terms: Vec<String>, dfs: Vec<u64>) -> bool {
        let before = Dfs::table(self.of.capacity());
        if self.of.try_reserve(terms.len()).is_err() {
            return false;
        }
        self.heap += Dfs::table(self.of.capacity()) - before + terms.iter().map(|t| t.capacity() as u64).sum::<u64>();
        self.of.extend(terms.into_iter().zip(dfs));
        true
    }
}

/// The call site's cache, prepared for `key` (by `make`, when it was prepared for another key or
/// not yet).
pub(crate) fn site(fcinfo: pg_sys::FunctionCallInfo, key: Key, make: impl FnOnce() -> Prepared) -> &'static mut Site {
    // SAFETY: the function's own call info; fn_extra is ours, allocated in fn_mcxt (freed with it,
    // the Site dropped then).
    let site = unsafe {
        let fl = (*fcinfo).flinfo;
        if (*fl).fn_extra.is_null() {
            let p = pgrx::PgMemoryContexts::For((*fl).fn_mcxt).leak_and_drop_on_delete(Site::default());
            (*fl).fn_extra = p.cast();
        }
        &mut *(*fl).fn_extra.cast::<Site>()
    };
    if site.key.as_ref() != Some(&key) {
        (site.key, site.prepared) = (None, None);
        site.df = Dfs::default();
        site.prepared = Some(make());
        site.key = Some(key);
    }
    site
}

/// `text` parsed for `field`, its errors raised as the scan raises them (R21). A `(q)^=c` text's
/// constant is dropped: it changes scores, never marks (spec "Which query").
pub(crate) fn parse_or_raise(field: &bitbm25::FieldSpec, text: &str, relation: Option<(pg_sys::Oid, pg_sys::Oid)>) -> bitbm25::Query {
    crate::tinql::parse(field, text).map(|(q, _)| q).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text, cursor: 0, relation, column: None }))
}

/// A standalone call's preparation: `query` through the option arguments over TIN's defaults.
fn standalone(fcinfo: pg_sys::FunctionCallInfo, query: &str, args: AnalysisArgs) -> &'static Prepared {
    let key = Key::Standalone(query.to_string(), args.clone());
    let site = site(fcinfo, key, || {
        let field = standalone_field(&args);
        let q = parse_or_raise(&field, query, None);
        let hl = bitbm25::Highlighter::new(&[q]).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        Prepared { hl: bitbm25::FieldHighlighter::new(hl, field.analyzer, field.gaps), bound: None, uses_df: false }
    });
    site.prepared.as_ref().expect("prepared")
}

/// `highlight-no-query`: a call with no `query` that the planner bound to no `==>`.
pub(crate) fn no_query() -> ! {
    Diag::new("highlight-no-query", PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, "no query to highlight: query is NULL and no ==> of the statement searches this document")
        .hint("pass query => '<tinql>', or call it on the column the ==> searches")
        .raise()
}

/// `bitbm25.highlight_memory_limit` (fixes-fr2 F2), in kB: the most one highlight or snippet
/// call's memory bound may count, the bound the engine derives from the document's bytes, its
/// analyzer and its query, and what the call builds from the marks. A call whose bound passes it
/// is held to it as the document is read, and refused when its tokens or marks would pass it
/// (fixes-fr3 I1). It covers what grows with the document or the query, and not state of a fixed
/// size built once for the backend or a call site; the error's page lists both (fixes-fr8).
pub(crate) static HIGHLIGHT_MEMORY_LIMIT: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(1 << 20);

pub(crate) fn register_guc() {
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.highlight_memory_limit",
        c"Sets the most memory one bitbm25 highlight or snippet call's memory bound may count.",
        c"The bound counts what grows with the document, its analyzer and its query, not what is built once and kept (dictionaries, prepared queries) or PostgreSQL's own memory. A call whose bound passes this is held to it as it reads the document, and refused with an error when its tokens or marks would pass it.",
        &HIGHLIGHT_MEMORY_LIMIT,
        64,
        i32::MAX,
        pgrx::GucContext::Suset,
        pgrx::GucFlags::UNIT_KB,
    );
}

/// The setting's bytes.
fn memory_limit() -> u64 {
    HIGHLIGHT_MEMORY_LIMIT.get() as u64 * 1024
}

/// What each output builds from a highlight's marks, for its budget (fixes-fr2 F2): read off the
/// code that builds it, below; a vector grown by doubling counted at three times its items (its
/// old and new buffers while it moves), a merged mark per raw mark (merges only shrink).
mod cost {
    use bitbm25::Downstream;
    use std::mem::size_of;

    /// `merge_touching`'s output: a mark and a part per raw mark, grown.
    const MERGED: u64 = 3 * (size_of::<bitbm25::Mark>() as u64 + 4);

    /// `tagged` and `tagged_array`: the merge, and `render_tags`' output, the document and each
    /// mark's tags (grown: `fill` pushes past the exact reservation), a `$QUERY_PART` filling a
    /// part's text HTML-escaped (6 bytes a byte at most) and `; `, a `$QUERY_LABEL` its label
    /// (`explain::label`: at most 2 bytes a byte) and a space, once per part of the mark (each
    /// part of a merged mark is one raw mark's); an array's output slots (its present elements'
    /// slices are held apart, `tagged_array`; fixes-fr6 I1).
    pub(super) fn tags(hl: &bitbm25::FieldHighlighter, begin: &str, end: &str, bytes: usize, elements: usize) -> Downstream {
        use std::num::Saturating as S;
        let n = |k: usize| S(k as u64);
        let (parts, _, longest) = hl.parts_size();
        // only the opening tag is filled (`render_tags`); the closing tag is charged as written
        // (fixes-fr6 M1)
        let count = |p: &str| n(begin.matches(p).count());
        // a tag without `$` fills nothing, and one byte search says so: the two substring
        // searches would cost a short value's highlight more than the rest of its bound
        let (fill, label) = if begin.contains('$') { (count("$QUERY_PART"), count("$QUERY_LABEL")) } else { (S(0), S(0)) };
        let tags = n(begin.len()) + n(end.len()) + fill * (S(2) + S(6) * n(longest)) + label * (S(1) + S(2) * n(longest));
        let slot = S(size_of::<Option<String>>() as u64);
        Downstream { fixed: (S(3) * n(bytes) + S(2) * n(longest) + n(elements) * slot + n(parts / 8) + S(64)).0, per_mark: (S(MERGED) + S(3) * tags).0, ..Downstream::default() }
    }

    /// `ansi`: each merged range (grown), its two events and 9 bytes of escapes; the document;
    /// rewrapped, the non-whitespace runs and their joins (at most one per two bytes, grown: the
    /// two bytes more hold the four items a short list reserves), the breaks (as many), their
    /// events and a byte each.
    pub(super) fn ansi(bytes: usize, wraps: bool) -> Downstream {
        let b = bytes as u64;
        let wrap = if wraps { 3 * 16 * (b + 2) / 2 * 3 + 24 * (b + 1) / 2 + b / 2 + 256 } else { 0 };
        Downstream { fixed: b + wrap, per_mark: 3 * 16 + 2 * 24 + 9, ..Downstream::default() }
    }

    /// `info`: the merge, and per mark its JSON (an array of its offsets and parts, each part a
    /// string value and a copy of its text) and its text (two offsets, punctuation, each part
    /// quoted and escaped: 6 bytes a byte at most; grown); the parts and the other keys.
    pub(super) fn info(hl: &bitbm25::FieldHighlighter) -> Downstream {
        let (parts, part_bytes, longest) = hl.parts_size();
        let (parts, part_bytes, longest) = (parts as u64, part_bytes as u64, longest as u64);
        let value = size_of::<serde_json::Value>() as u64;
        let per_mark = MERGED + 5 * value + longest + 3 * (2 * 20 + 8 + 3 + 6 * longest);
        Downstream { fixed: 1024 + parts * (value + 3 * 8) + part_bytes * (1 + 18), per_mark, ..Downstream::default() }
    }

    /// The snippets: each mark's score, `fragments`' sorted marks, reaches, fragment marks
    /// (grown), merged marks and fragments (grown), `top_fragments`' order; a token not in a mark
    /// (grown); a bound call's df lookup per term of a mark: its copy, its query term, its df
    /// entry (a table of the call's own terms; one that keeps earlier calls' is charged apart,
    /// `Dfs`), the search's lookup of it, its pending rows' flag and index
    /// (`pending::count_terms`). Their HTML is checked before it is built (`html_room`).
    pub(super) fn snippet() -> Downstream {
        let fragment = size_of::<bitbm25::Fragment>() as u64;
        let per_mark = 24 + 8 + 8 + 3 * 24 + 24 + 3 * fragment + 8;
        let per_term = 3 * 24 + size_of::<bitbm25::Query>() as u64 + 24 + 4 * 40 + 512 + 1 + 8;
        Downstream { fixed: 1024, per_token: 3 * 16, per_mark, per_term, per_term_byte: 8 }
    }

    /// `snippet_positions`: each merged range (grown), its two datums.
    pub(super) fn positions() -> Downstream {
        Downstream { per_mark: 3 * 16 + 16, ..Downstream::default() }
    }
}

/// The marks of one value (no `tokens`: nothing cuts fragments at them), the NOTICE raised when
/// they stopped early; refused past `bitbm25.highlight_memory_limit` with `then` built from them.
pub(crate) fn marks_of(p: &Prepared, value: bitbm25::TextValue, then: bitbm25::Downstream) -> bitbm25::Highlights {
    highlights_of(p, value, false, then, 0, None)
}

/// `marks_of`, with the value's tokens and marks' terms when fragments are cut and scored (`cut`).
/// - `held`: bytes the caller holds through the highlight (an array's present elements, fixes-fr6
///   I1), checked against the limit before it reserved them: the engine gets what the limit
///   leaves past them, and the heap noted and refused counts them.
/// - `df`: what a snippet's call site keeps, let go where it and the call don't fit the limit
///   together, before the call is refused (fixes-fr8 item 3): the call is first held to what it
///   leaves, so a large document that fits there keeps it (fixes-fr10).
fn highlights_of(p: &Prepared, value: bitbm25::TextValue, cut: bool, then: bitbm25::Downstream, held: u64, df: Option<&mut Dfs>) -> bitbm25::Highlights {
    let total = match value {
        bitbm25::TextValue::One(t) => t.len(),
        bitbm25::TextValue::Many(ts) => ts.iter().map(|t| t.len()).sum(),
    };
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::arm_expansion();
    let budget = bitbm25::Budget { bytes: memory_limit().saturating_sub(held), then };
    let mut found = p.hl.highlights_beside(value, cut, &budget, df.as_ref().map_or(0, |df| df.heap));
    if let (Err(e), Some(df)) = (&found, df) {
        if e.kind() == std::io::ErrorKind::QuotaExceeded && df.heap > 0 {
            *df = Dfs::default();
            found = p.hl.highlights_within(value, cut, &budget);
        }
    }
    let h = found.unwrap_or_else(|e| match e.kind() {
        std::io::ErrorKind::QuotaExceeded => over_limit(total, p.hl.bound(&value, cut, &then).saturating_add(held), None),
        _ => engine::<bitbm25::Highlights>(Err(e), total),
    });
    if h.truncated {
        notice_truncated(h.read_bytes, total, "highlighted");
    }
    noted(h.heap.saturating_add(held));
    h
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// The last highlight call's heap as its budget counted it, for tests (fixes-fr2 F2).
    pub(crate) static LAST_HEAP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// The terms bound snippets have looked up the df of, for tests (fixes-fr10).
    pub(crate) static DF_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn noted(_heap: u64) {
    #[cfg(any(test, feature = "pg_test"))]
    LAST_HEAP.with(|h| h.set(_heap));
}

/// ERROR 53400 for a highlight of a document of `bytes` bytes whose heap passes
/// `bitbm25.highlight_memory_limit`: past its bound `need`, held to the limit, its tokens or marks
/// did; or within it, its marks did; or (`then`: what it would build next) what it ran into past
/// the bound does.
fn over_limit(bytes: usize, need: u64, then: Option<(&str, u64)>) -> ! {
    let (limit, kb) = (memory_limit(), |b: u64| b.div_ceil(1024));
    let detail = match then {
        // the engine refuses before placement where the bound of a single token passes the
        // limit (a most of none is charged as one token, `heap_bound::bound`), else as tokens
        // and marks come: this wording holds for both (fixes-fr6 M6, fixes-fr7 M6)
        None if need > limit => format!("Its memory bound, from the document's bytes, its analyzer and its query, is {} kB. Held to the limit, it was refused before it read the document, where that bound for a single token passes the limit (its analyzer's buffers, its query's largest pattern, and one token and its mark, the mark's tags included), or as it read the document, where its tokens or marks did.", kb(need)),
        None => format!("Its memory bound is {} kB, and its phrase or span marks, or its marks' terms, need more than the {} kB left.", kb(need), kb(limit - need)),
        Some((what, more)) => format!("It uses up to {} kB, and {what} would take {} kB more.", kb(need), kb(more)),
    };
    Diag::new("highlight-memory-limit", PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED, format!("highlighting a document of {bytes} bytes would pass bitbm25.highlight_memory_limit ({} kB)", kb(limit)))
        .detail(detail)
        .hint("Highlight a shorter document or with a simpler query, or have a superuser raise bitbm25.highlight_memory_limit.")
        .raise()
}

/// The engine's answer for a highlight of a document of `bytes` bytes, or its error raised:
/// running out of memory as ERROR 53200 naming the highlight and its bytes.
fn engine<T>(r: std::io::Result<T>, bytes: usize) -> T {
    r.unwrap_or_else(|e| match e.kind() {
        std::io::ErrorKind::OutOfMemory => out_of_memory(bytes, &e),
        _ => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
    })
}

/// ERROR 53200 for a highlight of a document of `bytes` bytes.
fn out_of_memory(bytes: usize, what: &dyn std::fmt::Display) -> ! {
    crate::diag::out_of_memory(format!("bitbm25 highlight of a document of {bytes} bytes: {what}"))
}

/// Room for exactly `extra` more items in `v`, reserved fallibly, for a highlight of `bytes`
/// bytes: what is counted for them is what they take (fixes-fr8 item 6).
pub(crate) fn reserve<T>(v: &mut Vec<T>, extra: usize, bytes: usize) {
    if v.capacity() - v.len() < extra && v.try_reserve_exact(extra).is_err() {
        out_of_memory(bytes, &format_args!("{extra} more of its {}", std::any::type_name::<T>()))
    }
}

/// `item` added to `v`, whose length nothing gives beforehand: it doubles as it grows, at least
/// to four items, reserved fallibly, for a highlight of `bytes` bytes.
fn push<T>(v: &mut Vec<T>, item: T, bytes: usize) {
    if v.len() == v.capacity() && v.try_reserve(1).is_err() {
        out_of_memory(bytes, &format_args!("one more of its {}", std::any::type_name::<T>()))
    }
    v.push(item);
}

/// A copy of `t`, fallibly, for a highlight of `bytes` bytes.
fn copy(t: &str, bytes: usize) -> String {
    let mut c = String::new();
    if c.try_reserve_exact(t.len()).is_err() {
        out_of_memory(bytes, &format_args!("a copy of {} bytes", t.len()))
    }
    c.push_str(t);
    c
}

/// `document` with TIN's tags around its merged marks.
pub(crate) fn tagged(p: &Prepared, document: &str, begin: &str, end: &str) -> String {
    let h = marks_of(p, bitbm25::TextValue::One(document), cost::tags(&p.hl, begin, end, document.len(), 1));
    let merged = engine(bitbm25::merge_touching(&h.marks, &crate::diag::engine_interrupt), document.len());
    engine(bitbm25::render_tags(document, &merged, &h.parts, begin, end), document.len())
}

/// Each element tagged (NULL ones stay NULL), the elements placed as the field places an array.
/// The present elements' slices, held through the highlight, are counted first and checked
/// against `bitbm25.highlight_memory_limit` with the output's fixed part (its slots,
/// `cost::tags`) before they are reserved, and the engine gets what the limit leaves past them;
/// a NULL element takes nothing until its output slot (fixes-fr6 I1, fixes-fr7 I1).
pub(crate) fn tagged_array(p: &Prepared, document: &pgrx::Array<'_, &str>, begin: &str, end: &str) -> Vec<Option<String>> {
    let (mut present_n, mut total) = (0usize, 0usize);
    for t in document.iter().flatten() {
        (present_n, total) = (present_n + 1, total + t.len());
    }
    let held = (present_n as u64).saturating_mul(std::mem::size_of::<&str>() as u64);
    let then = cost::tags(&p.hl, begin, end, total, document.len());
    // the slices and the output's fixed part (its slots), before either is held (fixes-fr7 I1)
    let unavoidable = held.saturating_add(then.fixed);
    if unavoidable > memory_limit() {
        over_limit(total, 0, Some(("holding its non-NULL elements and its output", unavoidable)));
    }
    let mut present: Vec<&str> = Vec::new();
    reserve(&mut present, present_n, total);
    present.extend(document.iter().flatten());
    let h = highlights_of(p, bitbm25::TextValue::Many(&present), false, then, held, None);
    let merged = engine(bitbm25::merge_touching(&h.marks, &crate::diag::engine_interrupt), total);
    let mut out = Vec::new();
    reserve(&mut out, document.len(), total);
    // the merged marks are ascending by element: each element's lead those left
    let (mut k, mut left) = (0, merged.as_slice());
    for e in document.iter() {
        out.push(e.map(|t| {
            let (mine, rest) = left.split_at(left.partition_point(|m| m.element == k));
            (k, left) = (k + 1, rest);
            engine(bitbm25::render_tags(t, mine, &h.parts, begin, end), total)
        }));
    }
    out
}

/// `document` with marks in bold (`ESC[1m`, `ESC[22m`), rewrapped first, with `wrap_to > 0`, at
/// whitespace to lines of at most that many characters where words allow; a mark is never split.
pub(crate) fn ansi(p: &Prepared, document: &str, wrap_to: Option<i32>) -> String {
    let h = marks_of(p, bitbm25::TextValue::One(document), cost::ansi(document.len(), wrap_to.is_some_and(|w| w > 0)));
    // TIN's merge of marks that overlap or touch, of their ranges alone (a render needs no parts
    // or terms): one pass
    let total = document.len();
    let mut marks: Vec<std::ops::Range<usize>> = Vec::new();
    reserve(&mut marks, h.marks.len(), total);
    for (n, m) in h.marks.iter().enumerate() {
        if n % 4096 == 0 {
            pgrx::check_for_interrupts();
        }
        match marks.last_mut() {
            Some(last) if m.range.start <= last.end => last.end = last.end.max(m.range.end),
            _ => marks.push(m.range.clone()),
        }
    }
    // the whitespace each line break replaces
    let mut breaks: Vec<std::ops::Range<usize>> = Vec::new();
    if let Some(width) = wrap_to.filter(|&w| w > 0).map(|w| w as usize) {
        // units: maximal non-whitespace runs, those a mark joins counted as one
        let mut units: Vec<std::ops::Range<usize>> = Vec::new();
        let mut at = None;
        for (i, c) in document.char_indices().chain([(document.len(), ' ')]) {
            match (c.is_whitespace(), at) {
                (false, None) => at = Some(i),
                (true, Some(s)) => {
                    push(&mut units, s..i, total);
                    at = None;
                }
                _ => {}
            }
        }
        // the marks are ascending and apart (merged), so of those ending past a unit's start only
        // the first can join it to the one before: one pass over both
        let mut joined: Vec<std::ops::Range<usize>> = Vec::new();
        let mut next = 0;
        for (n, u) in units.into_iter().enumerate() {
            if n % 4096 == 0 {
                pgrx::check_for_interrupts();
            }
            while marks.get(next).is_some_and(|m| m.end <= u.start) {
                next += 1;
            }
            match joined.last_mut() {
                Some(last) if marks.get(next).is_some_and(|m| m.start < last.end) => last.end = u.end,
                _ => push(&mut joined, u, total),
            }
        }
        let chars = |r: std::ops::Range<usize>| document[r].chars().count();
        // a run's last line feed, by byte: a line feed is never part of a longer UTF-8 sequence
        let feed = |r: std::ops::Range<usize>| document.as_bytes()[r].iter().rposition(|&b| b == b'\n');
        // a mark is never split: a break replaces only the run's whitespace outside marks (a
        // regex or n-gram token can hold whitespace, so a mark can end or start inside the run),
        // and the whitespace a mark holds stays on its line, so it counts there. The marks are
        // ascending and apart, and the runs ascending: one pass over both.
        let mut next = 0;
        let mut cut = |mut b: std::ops::Range<usize>| {
            while marks.get(next).is_some_and(|m| m.end <= b.start) {
                next += 1;
            }
            // the first mark ending past the run's start, and the one after it
            let (first, second) = (marks.get(next), marks.get(next + 1));
            let after = match first {
                // a mark starting the run (one starting before it would join the words around the
                // run, and joined words are never broken): the break takes what follows the mark,
                // or nothing, before the mark, when the mark goes past the run
                Some(m) if m.start <= b.start => {
                    if m.end > b.end {
                        b.end = b.start;
                        None
                    } else {
                        b.start = m.end;
                        second
                    }
                }
                _ => first,
            };
            if let Some(m) = after.filter(|m| m.start < b.end) {
                b.end = m.start;
            }
            b
        };
        if let Some(first) = joined.first() {
            let mut line = 0usize;
            // the run before this unit, its last line feed, and what of it a break replaces
            let (mut gap, mut nl, mut replaced) = (0..first.start, feed(0..first.start), first.start..first.start);
            for (n, u) in joined.iter().enumerate() {
                if n % 4096 == 0 {
                    pgrx::check_for_interrupts();
                }
                let w = chars(u.clone());
                // the run after this unit, as the run before: the whitespace a mark holds at its
                // start stays on this unit's line when it breaks (`tail`)
                let (after, after_nl, after_replaced, tail) = match joined.get(n + 1) {
                    Some(v) => {
                        let (r, f) = (cut(u.end..v.start), feed(u.end..v.start));
                        let tail = if f.is_none() && r.start > u.end { chars(u.end..r.start) } else { 0 };
                        (u.end..v.start, f, r, tail)
                    }
                    None => (u.end..u.end, None, u.end..u.end, 0),
                };
                match nl {
                    Some(nl) => line = chars(gap.start + nl + 1..gap.end) + w,
                    None => {
                        let g = chars(gap.clone());
                        if line > 0 && line + g + w + tail > width {
                            line = chars(replaced.end..gap.end) + w;
                            push(&mut breaks, replaced, total);
                        } else {
                            line += g + w;
                        }
                    }
                }
                (gap, nl, replaced) = (after, after_nl, after_replaced);
            }
        }
    }
    // the document, 9 bytes a mark (`ESC[1m`, `ESC[22m`) and a byte a break at most
    let mut out = String::new();
    if out.try_reserve_exact(document.len() + marks.len() * 9 + breaks.len()).is_err() {
        out_of_memory(total, &"its rendering")
    }
    let mut at = 0;
    // at one byte: a mark's end, then a break, then a mark's start
    let mut events: Vec<(usize, u8, usize)> = Vec::new();
    reserve(&mut events, 2 * marks.len() + breaks.len(), total);
    events.extend(marks.iter().flat_map(|m| [(m.start, 2, m.start), (m.end, 0, m.end)]));
    events.extend(breaks.iter().map(|b| (b.start, 1, b.end)));
    events.sort_unstable();
    for (pos, kind, to) in events {
        out.push_str(&document[at..pos]);
        match kind {
            2 => out.push_str("\x1b[1m"),
            0 => out.push_str("\x1b[22m"),
            _ => out.push('\n'),
        }
        at = to;
    }
    out.push_str(&document[at..]);
    out
}

/// `highlight_info`'s value: the merged marks (byte offsets, half-open, with their parts' texts),
/// the parts, whether the analyzer stopped early, the bytes read and the document's bytes.
pub(crate) fn info(p: &Prepared, document: &str) -> serde_json::Value {
    let h = marks_of(p, bitbm25::TextValue::One(document), cost::info(&p.hl));
    let marks: Vec<serde_json::Value> = engine(bitbm25::merge_touching(&h.marks, &crate::diag::engine_interrupt), document.len())
        .iter()
        .map(|m| serde_json::json!([m.range.start, m.range.end, m.parts.iter().map(|&i| h.parts[i as usize].clone()).collect::<Vec<_>>()]))
        .collect();
    serde_json::json!({"marks": marks, "parts": h.parts, "truncated": h.truncated, "read_bytes": h.read_bytes, "document_bytes": document.len()})
}

/// The standalone highlight functions' bodies: NULL for a NULL document or tag, the call's query
/// or `highlight-no-query`.
pub(crate) fn highlight(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, begin: Option<&str>, end: Option<&str>, query: Option<&str>, args: AnalysisArgs) -> Option<String> {
    let (document, begin, end) = (document?, begin?, end?);
    let p = standalone(fcinfo, query.unwrap_or_else(|| no_query()), args);
    Some(tagged(p, document, begin, end))
}

pub(crate) fn highlight_array(fcinfo: pg_sys::FunctionCallInfo, document: Option<pgrx::Array<&str>>, begin: Option<&str>, end: Option<&str>, query: Option<&str>, args: AnalysisArgs) -> Option<Vec<Option<String>>> {
    let (document, begin, end) = (document?, begin?, end?);
    let p = standalone(fcinfo, query.unwrap_or_else(|| no_query()), args);
    Some(tagged_array(p, &document, begin, end))
}

pub(crate) fn highlight_ansi(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, wrap_to: Option<i32>, query: Option<&str>, args: AnalysisArgs) -> Option<String> {
    let document = document?;
    let p = standalone(fcinfo, query.unwrap_or_else(|| no_query()), args);
    Some(ansi(p, document, wrap_to))
}

pub(crate) fn highlight_info(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, query: Option<&str>, args: AnalysisArgs) -> Option<pgrx::JsonB> {
    let document = document?;
    let p = standalone(fcinfo, query.unwrap_or_else(|| no_query()), args);
    Some(pgrx::JsonB(info(p, document)))
}

// ---- bound calls: the `_bound` twins (R16) ----

/// A FieldDesc's engine spec (as `descriptor.rs` builds it).
fn spec_of(f: &crate::descriptor::FieldDesc) -> bitbm25::FieldSpec {
    let parse = |a: &str| a.parse::<bitbm25::Analyzer>().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    let mut s = bitbm25::FieldSpec::new(parse(&f.analyzer));
    s.search_analyzer = (!f.search_analyzer.is_empty()).then(|| parse(&f.search_analyzer));
    s.params = bitbm25::Params { k1: f.k1, b: f.b };
    (s.positions, s.gaps) = (f.positions, f.gaps);
    s
}

/// The field a bound call names (index column `attno`, a jsonb column's `path`), resolved from
/// the index's descriptor at execution (a path discovered after planning resolves). The `_bound`
/// twins are callable by anyone with any index, so nothing derived from rows is read here: the
/// index's definition and field settings are public (`pg_get_indexdef`). Only a `trusted` caller
/// (who may read the field and whom row-level security doesn't restrict) has a jsonb path looked
/// up among the discovered ones (whose list comes from every row); for anyone else a path takes
/// the jsonb sub-fields' shared settings, the same analysis, and no field to read statistics of.
pub(crate) fn bound_field(index: pg_sys::Oid, attno: i16, path: Option<Vec<String>>, trusted: bool) -> BoundField {
    let rel = crate::am::open_bitbm25_index(index);
    let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    let schema = crate::descriptor::engine_schema_of(&d);
    let found = match &path {
        Some(p) if trusted => d.paths.iter().position(|pd| pd.column == attno && pd.path == *p).map(|i| d.path_field(i)),
        Some(_) => None,
        None => d.base.fields.iter().position(|f| f.column == attno).map(|i| i as u16),
    };
    match found {
        Some(f) => BoundField { index, heap: heap_of(&rel), attno, path, field: f, spec: schema.fields[f as usize].clone() },
        // a path not looked up, or no row has had: the jsonb sub-fields' shared settings
        None if path.is_some() && d.base.json.is_some() => {
            BoundField { index, heap: heap_of(&rel), attno, path, field: u16::MAX, spec: spec_of(d.base.json.as_ref().unwrap()) }
        }
        None => Diag::new("field-unknown", PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN, format!("index \"{}\" no longer has the field of column {attno} the statement was planned with", rel.name()))
            .hint("Run the statement again (it is planned anew).")
            .relation(heap_of(&rel), index)
            .raise(),
    }
}

/// A `_bound` twin's binding arguments: the statement's query texts, and the index column (and
/// jsonb path) the document is.
pub(crate) struct Bound {
    pub(crate) queries: Vec<Option<String>>,
    pub(crate) index: Option<pg_sys::Oid>,
    pub(crate) attno: Option<i16>,
    pub(crate) path: Option<Vec<String>>,
}

impl Bound {
    pub(crate) fn of(queries: Option<pgrx::Array<&str>>, index: Option<pg_sys::Oid>, attno: Option<i16>, path: Option<pgrx::Array<&str>>) -> Bound {
        let queries = queries.map(|a| a.iter().map(|q| q.map(str::to_string)).collect()).unwrap_or_default();
        Bound { queries, index, attno, path: path.map(|p| text_elements(&p, "path")) }
    }
}

/// A bound call's preparation: its field's analysis (options must equal the field's, R25), its
/// non-NULL queries parsed with the field's search analyzer (R20, R21), one matcher each.
fn bound(fcinfo: pg_sys::FunctionCallInfo, to: Bound, args: AnalysisArgs) -> &'static mut Site {
    let Bound { queries, index, attno, path } = to;
    let (index, attno) = (index.unwrap_or(pg_sys::InvalidOid), attno.unwrap_or(0));
    let key = Key::Bound { queries: queries.clone(), index, attno, path: path.clone(), args: args.clone() };
    site(fcinfo, key, || {
        // decided once per call site: df and discovered paths count every row, so only for a
        // caller who may read the field and whom row-level security doesn't restrict (anyone
        // else, a direct caller of a twin or a reader through a view, scores as standalone)
        let rel = crate::am::open_bitbm25_index(index);
        let trusted = !rls_applies(&rel) && may_select(&rel, &[attno]);
        let b = bound_field(index, attno, path.clone(), trusted);
        if args.any() {
            let (a, gaps) = crate::options::analysis_from_args(Some((&rel, if path.is_some() { 0 } else { attno })), &args.pairs());
            if a.to_string() != b.spec.analyzer.to_string() || gaps != b.spec.gaps {
                Diag::new("highlight-options-conflict", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("the analysis options given differ from those of the field of index \"{}\" this call highlights", rel.name()))
                    .detail(format!("The field analyzes as \"{}\" with position_gaps {:?}; with the options it would be \"{a}\" with {gaps:?}.", b.spec.analyzer, b.spec.gaps))
                    .hint("drop the options; the field's analysis applies")
                    .relation(b.heap, index)
                    .raise()
            }
        }
        let qs: Vec<bitbm25::Query> = queries.iter().flatten().map(|q| parse_or_raise(&b.spec, q, Some((b.heap, index)))).collect();
        let hl = bitbm25::Highlighter::new(&qs).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        Prepared { hl: bitbm25::FieldHighlighter::new(hl, b.spec.analyzer.clone(), b.spec.gaps), bound: Some(b), uses_df: trusted }
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn highlight_bound(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, begin: Option<&str>, end: Option<&str>, to: Bound, args: AnalysisArgs) -> Option<String> {
    let (document, begin, end) = (document?, begin?, end?);
    let site = bound(fcinfo, to, args);
    Some(tagged(site.prepared.as_ref().unwrap(), document, begin, end))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn highlight_bound_array(fcinfo: pg_sys::FunctionCallInfo, document: Option<pgrx::Array<&str>>, begin: Option<&str>, end: Option<&str>, to: Bound, args: AnalysisArgs) -> Option<Vec<Option<String>>> {
    let (document, begin, end) = (document?, begin?, end?);
    let site = bound(fcinfo, to, args);
    Some(tagged_array(site.prepared.as_ref().unwrap(), &document, begin, end))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn highlight_ansi_bound(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, wrap_to: Option<i32>, to: Bound, args: AnalysisArgs) -> Option<String> {
    let document = document?;
    let site = bound(fcinfo, to, args);
    Some(ansi(site.prepared.as_ref().unwrap(), document, wrap_to))
}

pub(crate) fn highlight_info_bound(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, to: Bound, args: AnalysisArgs) -> Option<pgrx::JsonB> {
    let document = document?;
    let site = bound(fcinfo, to, args);
    Some(pgrx::JsonB(info(site.prepared.as_ref().unwrap(), document)))
}

// ---- snippets (spec "Snippets (ParadeDB)") ----

fn snippet_option(message: String, valid: &str) -> ! {
    Diag::new("snippet-option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, message).detail(valid.to_string()).hint("Pass a value the detail allows").raise()
}

fn check_count(name: &str, v: Option<i32>) -> Option<usize> {
    v.map(|n| usize::try_from(n).unwrap_or_else(|_| snippet_option(format!("\"{name}\" is {n}"), &format!("\"{name}\" is 0 or more (NULL: the default)."))))
}

fn check_max(max: i32) -> usize {
    if max < 1 {
        snippet_option(format!("max_num_chars is {max}"), "max_num_chars is 1 or more: the fragment's length in bytes.")
    }
    max as usize
}

/// One standalone site's preparation (no analysis options: the snippet functions take none).
fn standalone_site(fcinfo: pg_sys::FunctionCallInfo, query: &str) -> &'static mut Site {
    let args = AnalysisArgs::default();
    let key = Key::Standalone(query.to_string(), args.clone());
    site(fcinfo, key, || {
        let field = standalone_field(&args);
        let q = parse_or_raise(&field, query, None);
        let hl = bitbm25::Highlighter::new(&[q]).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        Prepared { hl: bitbm25::FieldHighlighter::new(hl, field.analyzer, field.gaps), bound: None, uses_df: false }
    })
}


fn snippet_site(fcinfo: pg_sys::FunctionCallInfo, query: Option<&str>, bound_to: Option<Bound>) -> &'static mut Site {
    match bound_to {
        Some(to) => bound(fcinfo, to, AnalysisArgs::default()),
        None => standalone_site(fcinfo, query.unwrap_or_else(|| no_query())),
    }
}

/// Each mark's score (R7): standalone, each term counts as `df = 1`; bound, `1/(1+df)` of the
/// field's terms over every part, each term looked up once per call site (R31), and again once the
/// site has let its table go (`Dfs`); bound under row-level security, as standalone (the df would
/// count hidden rows).
fn scored(site: &mut Site, h: &bitbm25::Highlights, total: usize) -> Vec<(std::ops::Range<usize>, f32)> {
    let Some(b) = site.prepared.as_ref().filter(|p| p.uses_df).and_then(|p| p.bound.clone()) else { return engine(bitbm25::mark_scores(h, None), total) };
    let mut missing = unseen(h, &site.df, total);
    // the call's heap counts a table of its own terms: with one that keeps earlier calls' too, the
    // two may not fit the limit while it grows, and it is let go
    if !missing.is_empty() && !site.df.of.is_empty() && h.heap.saturating_add(site.df.growing(missing.len())) > memory_limit() {
        site.df = Dfs::default();
        drop(missing);
        missing = unseen(h, &site.df, total);
    }
    if !missing.is_empty() && b.field != u16::MAX {
        #[cfg(any(test, feature = "pg_test"))]
        DF_LOOKUPS.with(|n| n.set(n.get() + missing.len()));
        let rel = crate::am::open_bitbm25_index(b.index);
        // fixes-fr6 I2: the segments and the pending parts this backend holds are searched,
        // the rest of the pending list counted a record at a time: a backend holding none of it
        // built the whole list, outside the call's budget
        let df = crate::page::reread::current(&rel, |meta| {
            let (view, held, unheld) = crate::view::open_held(&rel, meta)?;
            let schema = crate::descriptor::engine_schema_of(&view.desc);
            let mut terms = Vec::new();
            reserve(&mut terms, missing.len(), total);
            terms.extend(missing.iter().map(|t| bitbm25::Query::Term(copy(t, total))));
            let leaf = bitbm25::Pred::Leaf { field: b.field, query: bitbm25::Query::Or(terms), weight: bitbm25::Weighting::Bm25 };
            let mut parts = view.all_parts();
            reserve(&mut parts, held.len(), total);
            parts.extend(held.into_iter().map(|p| bitbm25::Part::new(p.segment, None)));
            let st = bitbm25::Search::in_schema(schema, parts, leaf).and_then(|s| s.stats()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
            let fs = st.fields.get(&b.field);
            let mut df = Vec::new();
            reserve(&mut df, missing.len(), total);
            df.extend(missing.iter().map(|t| fs.and_then(|f| f.df.get(t)).copied().unwrap_or(0)));
            for range in unheld {
                crate::pending::count_terms(&rel, range, &view.desc, view.capture, b.field, &missing, &mut df)?;
            }
            Ok(df)
        });
        if !site.df.take(missing, df) {
            out_of_memory(total, &"its terms' df")
        }
    }
    let df = &site.df.of;
    engine(bitbm25::mark_scores(h, Some(&|t: &str| df.get(t).copied().unwrap_or(1))), total)
}

/// The terms of `h`'s marks whose df isn't in `df`, each once, ascending.
fn unseen(h: &bitbm25::Highlights, df: &Dfs, total: usize) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for t in h.marks.iter().flat_map(|m| &m.terms).filter(|t| !df.of.contains_key(*t)) {
        if missing.is_empty() {
            reserve(&mut missing, h.marks.iter().map(|m| m.terms.len()).sum(), total);
        }
        missing.push(copy(t, total));
    }
    missing.sort_unstable();
    missing.dedup();
    missing
}

/// The fragments of `document` for the site's query: over the prefix the marks were read from;
/// and the call's heap by its budget's count (`Highlights::heap`).
fn fragments_of<'d>(site: &mut Site, document: &'d str, max: usize) -> (Vec<bitbm25::Fragment>, &'d str, u64) {
    let p = site.prepared.as_ref().expect("prepared");
    let h = highlights_of(p, bitbm25::TextValue::One(document), true, cost::snippet(), 0, Some(&mut site.df));
    let marks = scored(site, &h, document.len());
    // the highlight's own tokens: the document is analyzed once
    (engine(bitbm25::fragments(h.tokens.iter().map(|(_, r)| r.clone()), &marks, max), document.len()), &document[..h.read_bytes], h.heap)
}

/// Refused past `bitbm25.highlight_memory_limit` before the fragments `f` are rendered: each
/// fragment's text HTML-escaped (6 bytes a byte at most) and its marks' tags, grown, on top of
/// the call's heap so far (`heap`, which counted the fragments). A fragment can be longer than
/// `max_num_chars` (one mark longer than it), so this is known only once they are cut. What the
/// call site keeps (`df`) is let go where it doesn't fit beside them.
fn html_room(f: &[&bitbm25::Fragment], start: &str, end: &str, heap: u64, bytes: usize, df: &mut Dfs) {
    use std::num::Saturating as S;
    let n = |k: usize| S(k as u64);
    let need = f.iter().map(|f| S(3) * (S(6) * n(f.range.len()) + n(f.marks.len()) * (n(start.len()) + n(end.len()))) + S(24)).fold(S(0), |a, b| a + b).0;
    if heap.saturating_add(need) > memory_limit() {
        over_limit(bytes, heap, Some(("rendering its fragments", need)))
    }
    if heap.saturating_add(need).saturating_add(df.heap) > memory_limit() {
        *df = Dfs::default();
    }
    noted(heap.saturating_add(need));
}

/// NULL for text that is empty or only whitespace (pg_search's rule, R9).
fn visible(s: String) -> Option<String> {
    (!s.trim().is_empty()).then_some(s)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn snippet(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, start: Option<&str>, end: Option<&str>, max: Option<i32>, query: Option<&str>, bound_to: Option<Bound>) -> Option<String> {
    let (document, start, end) = (document?, start?, end?);
    let max = check_max(max.unwrap_or(150));
    let site = snippet_site(fcinfo, query, bound_to);
    let (f, text, heap) = fragments_of(site, document, max);
    let best = bitbm25::best_fragment(&f)?;
    html_room(&[best], start, end, heap, document.len(), &mut site.df);
    visible(engine(bitbm25::fragment_html(text, best, start, end), document.len()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn snippets(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, start: Option<&str>, end: Option<&str>, max: Option<i32>, limit: Option<i32>, offset: Option<i32>, sort_by: Option<&str>, query: Option<&str>, bound_to: Option<Bound>) -> Option<Vec<String>> {
    let (document, start, end) = (document?, start?, end?);
    let max = check_max(max.unwrap_or(150));
    let (limit, offset) = (check_count("limit", limit).unwrap_or(5), check_count("offset", offset).unwrap_or(0));
    let by_score = match sort_by.unwrap_or("score") {
        "score" => true,
        "position" => false,
        other => snippet_option(format!("sort_by is \"{other}\""), "sort_by is 'score' (best first) or 'position' (document order)."),
    };
    let site = snippet_site(fcinfo, query, bound_to);
    let (f, text, heap) = fragments_of(site, document, max);
    let top = engine(bitbm25::top_fragments(&f, limit, offset, by_score), document.len());
    html_room(&top, start, end, heap, document.len(), &mut site.df);
    let mut out = Vec::new();
    reserve(&mut out, top.len(), document.len());
    out.extend(top.into_iter().filter_map(|f| visible(engine(bitbm25::fragment_html(text, f, start, end), document.len()))));
    Some(out)
}

/// `snippet_positions`: every mark (overlapping ones merged, Tantivy's rule) as `{start, end}`
/// document byte offsets, in document order, after `offset` and `limit` (R37); NULL with none.
pub(crate) fn snippet_positions(fcinfo: pg_sys::FunctionCallInfo, document: Option<&str>, limit: Option<i32>, offset: Option<i32>, query: Option<&str>, bound_to: Option<Bound>) -> Option<pgrx::AnyArray> {
    let document = document?;
    let (limit, offset) = (check_count("limit", limit), check_count("offset", offset).unwrap_or(0));
    let site = snippet_site(fcinfo, query, bound_to);
    let h = marks_of(site.prepared.as_ref().expect("prepared"), bitbm25::TextValue::One(document), cost::positions());
    let mut picked: Vec<std::ops::Range<usize>> = Vec::new();
    reserve(&mut picked, h.marks.len(), document.len());
    for m in &h.marks {
        match picked.last_mut() {
            Some(last) if last.end > m.range.start => last.end = last.end.max(m.range.end),
            _ => picked.push(m.range.clone()),
        }
    }
    picked.drain(..offset.min(picked.len()));
    picked.truncate(limit.unwrap_or(usize::MAX));
    if picked.is_empty() {
        return None;
    }
    let mut elems: Vec<pg_sys::Datum> = Vec::new();
    reserve(&mut elems, 2 * picked.len(), document.len());
    elems.extend(picked.iter().flat_map(|r| [pg_sys::Datum::from(r.start as i32), pg_sys::Datum::from(r.end as i32)]));
    let (mut dims, mut lbs) = ([picked.len() as i32, 2], [1, 1]);
    // SAFETY: a two-dimensional int4 array of `elems`, palloc'd in the current context.
    unsafe {
        let a = pg_sys::construct_md_array(elems.as_mut_ptr(), std::ptr::null_mut(), 2, dims.as_mut_ptr(), lbs.as_mut_ptr(), pg_sys::INT4OID, 4, true, b'i' as std::ffi::c_char);
        pgrx::AnyArray::from_polymorphic_datum(pg_sys::Datum::from(a), false, pg_sys::INT4ARRAYOID)
    }
}

// ---- binding at planning: the support function (spec "Binding the statement's query") ----

use pg_sys::NodeTag as T;
use pgrx::PgList;

/// The functions bound to their statement's `==>`, and where each takes `query`.
const BINDABLE: [(&str, usize); 6] = [("highlight", 3), ("highlight_ansi", 2), ("highlight_info", 1), ("snippet", 4), ("snippets", 7), ("snippet_positions", 3)];

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Each binding decision of this backend's planning, for tests (ruling R29).
    pub(crate) static LAST_BINDINGS: std::cell::RefCell<Vec<serde_json::Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn record(_d: impl FnOnce() -> serde_json::Value) {
    #[cfg(any(test, feature = "pg_test"))]
    LAST_BINDINGS.with(|b| b.borrow_mut().push(_d()));
}

unsafe fn tag(n: *const pg_sys::Node) -> T {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

unsafe fn nodes(l: *mut pg_sys::List) -> Vec<*mut pg_sys::Node> {
    // SAFETY: a List of nodes (or NIL).
    unsafe { PgList::<pg_sys::Node>::from_pg(l).ptrs().collect() }
}

/// `bitbm25_highlight_support`: a highlight or snippet call becomes its `_bound` twin when its
/// document is an index field, with `query` given, or with `query` NULL and `==>`s of the
/// statement found on its document (steps 1-4). Anything else is left unchanged.
pub(crate) fn highlight_support(request: pgrx::Internal) -> pgrx::Internal {
    let unchanged = || pgrx::Internal::from(Some(pg_sys::Datum::from(0usize)));
    // SAFETY: the planner passes a support request node.
    unsafe {
        let Some(datum) = request.unwrap() else { return unchanged() };
        let node = datum.cast_mut_ptr::<pg_sys::Node>();
        if node.is_null() || tag(node) != T::T_SupportRequestSimplify {
            return unchanged();
        }
        let req = &*node.cast::<pg_sys::SupportRequestSimplify>();
        // (an expression planned by itself, as a cast in PL/pgSQL is, has a root without a query)
        if req.root.is_null() || req.fcall.is_null() || (*req.root).parse.is_null() {
            return unchanged();
        }
        match bind(req.root, req.fcall).or_else(|| bind_again(req.root, req.fcall)) {
            Some(n) => pgrx::Internal::from(Some(pg_sys::Datum::from(n))),
            None => unchanged(),
        }
    }
}

/// Where the index's constant in a twin that `bind` wrote says it stands: the level of the query that it was
/// bound for, and whether its queries are `==>`s that were found. (No constant that Postgres makes is there.)
fn mark(level: pg_sys::Index, found: bool) -> i32 {
    -(100 + 2 * level as i32 + found as i32)
}

/// What `mark` says; None for a call that someone else wrote.
fn marked(location: i32) -> Option<(pg_sys::Index, bool)> {
    let n = -location - 100;
    (n >= 0).then_some(((n / 2) as pg_sys::Index, n % 2 == 1))
}

/// A `_bound` twin that `bind` wrote under another query than its own, bound by its own. To try an
/// EXISTS as a hashed `= ANY`, Postgres simplifies its WHERE under the root of the query around it
/// (`convert_EXISTS_to_ANY`, which calls that technically wrong): the columns are numbered for the
/// EXISTS, so `bind` finds other tables by them, or none. Then it plans the EXISTS, which simplifies the
/// clause under its own root, and that is what counts: the twin of that index, or the call as it was. Only
/// a subquery planned while the query around it is still simplified is an expression's. One in FROM is
/// planned later, and a clause pushed down into it keeps what the query around it found. So does one that
/// its own query simplifies twice, by when an outer column is a parameter: its twin is of this level.
unsafe fn bind_again(root: *mut pg_sys::PlannerInfo, fcall: *mut pg_sys::FuncExpr) -> Option<*mut pg_sys::Node> {
    // SAFETY: the planner's roots and call; every node read by its tag.
    unsafe {
        let parent = (*root).parent_root;
        if parent.is_null() || !(*parent).simple_rel_array.is_null() || !(*root).simple_rel_array.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pg_sys::get_func_name((*fcall).funcid)).to_str().ok()?.strip_suffix("_bound")?;
        let &(_, qpos) = BINDABLE.iter().find(|(n, _)| *n == name)?;
        let mut args = nodes((*fcall).args);
        let index = *args.get(qpos + 1)?;
        if tag(index) != T::T_Const {
            return None;
        }
        let (level, found) = marked((*index.cast::<pg_sys::Const>()).location)?;
        if level >= (*root).query_level {
            return None;
        }
        let query = if found { pg_sys::makeNullConst(pg_sys::TEXTOID, -1, pg_sys::DEFAULT_COLLATION_OID).cast() } else { only_query(args[qpos])? };
        args.splice(qpos..qpos + 4, [query]);
        let types: Vec<pg_sys::Oid> = args.iter().map(|&a| pg_sys::exprType(a)).collect();
        let mut list = PgList::<pg_sys::Node>::new();
        for &a in &args {
            list.push(a);
        }
        let call = pg_sys::makeFuncExpr(own_function(name, &types)?, (*fcall).funcresulttype, list.into_pg(), (*fcall).funccollid, (*fcall).inputcollid, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL);
        (*call).location = (*fcall).location;
        Some(bind(root, call).unwrap_or(call.cast()))
    }
}

/// The one element of a twin's `queries` (`text_array`), which may be a constant by now.
unsafe fn only_query(queries: *mut pg_sys::Node) -> Option<*mut pg_sys::Node> {
    // SAFETY: a text[] expression that `text_array` made.
    unsafe {
        match tag(queries) {
            T::T_ArrayExpr => nodes((*queries.cast::<pg_sys::ArrayExpr>()).elements).first().copied(),
            T::T_Const => {
                let c = &*queries.cast::<pg_sys::Const>();
                let q = Vec::<Option<String>>::from_datum(c.constvalue, c.constisnull)?.into_iter().next()?;
                Some(match q {
                    Some(q) => pg_sys::makeConst(pg_sys::TEXTOID, -1, pg_sys::DEFAULT_COLLATION_OID, -1, q.into_datum()?, false, false).cast(),
                    None => pg_sys::makeNullConst(pg_sys::TEXTOID, -1, pg_sys::DEFAULT_COLLATION_OID).cast(),
                })
            }
            _ => None,
        }
    }
}

/// The function `fcall` calls, if it is one of `BINDABLE` in schema `bitbm25`: its name and
/// where its query argument is.
unsafe fn bindable(fcall: *mut pg_sys::FuncExpr) -> Option<(&'static str, usize)> {
    // SAFETY: catalog lookups.
    unsafe {
        let ns = pg_sys::get_func_namespace((*fcall).funcid);
        let nsname = pg_sys::get_namespace_name(ns);
        if nsname.is_null() || std::ffi::CStr::from_ptr(nsname) != c"bitbm25" {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pg_sys::get_func_name((*fcall).funcid)).to_str().ok()?;
        BINDABLE.iter().copied().find(|(n, _)| *n == name)
    }
}

unsafe fn bind(root: *mut pg_sys::PlannerInfo, fcall: *mut pg_sys::FuncExpr) -> Option<*mut pg_sys::Node> {
    // SAFETY: the planner's root and call; every node read by its tag.
    unsafe {
        let (name, qpos) = bindable(fcall)?;
        let args = nodes((*fcall).args);
        if args.len() <= qpos {
            return None;
        }
        let query = args[qpos];
        let explicit = !(tag(query) == T::T_Const && (*query.cast::<pg_sys::Const>()).constisnull);
        let columns = columns_of(args[0]);
        // the stand-in root for a function in a subquery that is pulled up is one level off, and has no join
        // domains; a LATERAL function is simplified again in the query that it goes to
        if (*root).join_domains.is_null() && columns.iter().any(|c| c.2 > 0) {
            return None;
        }
        let place = place_of(root, (*fcall).funcid, &columns);
        if place == Place::Exists && columns.iter().any(|c| c.2 == 0) {
            return None; // it stays in the EXISTS, whose own planning binds it
        }
        // one of a table around the EXISTS that it stands in is computed outside of it, a level up
        let outside = place == Place::Exists;
        let mut document = args[0];
        if outside {
            document = pg_sys::copyObjectImpl(document.cast()).cast();
            pg_sys::IncrementVarSublevelsUp(document, -1, 1);
        }
        let Some(doc) = Doc::of(root, document) else {
            record(|| serde_json::json!("unbound"));
            return None;
        };
        let queries: Vec<*mut pg_sys::Node> = if explicit { vec![pg_sys::copyObjectImpl(query.cast()).cast()] } else { doc.collect_queries(root) };
        if outside && !explicit {
            for &q in &queries {
                pg_sys::IncrementVarSublevelsUp(q, 1, 0);
            }
        }
        // a column of `root`'s query is none of an EXISTS's: Postgres would look it up there, before
        // `bind_again`, or read another in its place
        if place == Place::Unsure && !explicit && queries.iter().any(|&q| !columns_of(q).is_empty() || pg_sys::contain_subplans(q)) {
            return None;
        }
        if queries.is_empty() {
            record(|| serde_json::json!("unbound"));
            return None;
        }
        let Some((index, attno, path)) = doc.find_index() else {
            record(|| serde_json::json!("unbound"));
            return None;
        };
        record(|| serde_json::json!({"queries": queries.iter().map(|&q| describe(root, q)).collect::<Vec<_>>(), "index": rel_name(index), "attno": attno, "path": path}));
        // a plan holding the bound call is replanned when the index changes (R36)
        (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, index);
        let mut twin_args = PgList::<pg_sys::Node>::new();
        let mut types = Vec::new();
        for (i, &a) in args.iter().enumerate() {
            if i == qpos {
                twin_args.push(text_array(&queries));
                let index = pg_sys::makeConst(pg_sys::OIDOID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(index), false, true);
                (*index).location = mark((*root).query_level, !explicit);
                twin_args.push(index.cast());
                twin_args.push(pg_sys::makeConst(pg_sys::INT2OID, -1, pg_sys::InvalidOid, 2, pg_sys::Datum::from(attno), false, true).cast());
                twin_args.push(match &path {
                    Some(p) => pg_sys::makeConst(pg_sys::TEXTARRAYOID, -1, pg_sys::DEFAULT_COLLATION_OID, -1, p.clone().into_datum().unwrap(), false, false).cast(),
                    None => pg_sys::makeNullConst(pg_sys::TEXTARRAYOID, -1, pg_sys::DEFAULT_COLLATION_OID).cast(),
                });
                types.extend([pg_sys::TEXTARRAYOID, pg_sys::OIDOID, pg_sys::INT2OID, pg_sys::TEXTARRAYOID]);
            } else {
                twin_args.push(pg_sys::copyObjectImpl(a.cast()).cast());
                types.push(pg_sys::exprType(a));
            }
        }
        let twin = own_function(&format!("{name}_bound"), &types)?;
        let f = pg_sys::makeFuncExpr(twin, (*fcall).funcresulttype, twin_args.into_pg(), (*fcall).funccollid, (*fcall).inputcollid, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL);
        (*f).location = (*fcall).location;
        Some(f.cast())
    }
}

/// `bitbm25.<name>(types)`, if it exists.
unsafe fn own_function(name: &str, types: &[pg_sys::Oid]) -> Option<pg_sys::Oid> {
    // SAFETY: catalog lookup; the name strings are copied into the current context.
    unsafe {
        let mut names = PgList::<pg_sys::Node>::new();
        for n in ["bitbm25", name] {
            let c = std::ffi::CString::new(n).unwrap();
            names.push(pg_sys::makeString(pg_sys::pstrdup(c.as_ptr())).cast());
        }
        let oid = pg_sys::LookupFuncName(names.into_pg(), types.len() as i32, types.as_ptr(), true);
        (oid != pg_sys::InvalidOid).then_some(oid)
    }
}

/// `ARRAY[q1, q2, ..]` of text.
unsafe fn text_array(qs: &[*mut pg_sys::Node]) -> *mut pg_sys::Node {
    // SAFETY: a new ArrayExpr node of the given elements.
    unsafe {
        let a = pgrx::PgBox::<pg_sys::ArrayExpr>::alloc_node(T::T_ArrayExpr).into_pg();
        (*a).array_typeid = pg_sys::TEXTARRAYOID;
        (*a).array_collid = pg_sys::DEFAULT_COLLATION_OID;
        (*a).element_typeid = pg_sys::TEXTOID;
        let mut l = PgList::<pg_sys::Node>::new();
        for &q in qs {
            l.push(q);
        }
        (*a).elements = l.into_pg();
        (*a).multidims = false;
        (*a).location = -1;
        a.cast()
    }
}

/// A bound query as the tests' decisions print it: a constant's text, `$n`, `alias.column` (with
/// `^k` for an outer level), else `expr`.
unsafe fn describe(root: *mut pg_sys::PlannerInfo, q: *mut pg_sys::Node) -> String {
    // SAFETY: nodes read by tag; range tables of the root chain.
    unsafe {
        let q = pg_sys::strip_implicit_coercions(q);
        match tag(q) {
            T::T_Const => {
                // through the type's output function: a constant under a cast need not be text
                let c = q.cast::<pg_sys::Const>();
                if (*c).constisnull {
                    return "NULL".into();
                }
                let (mut out, mut varlena) = (pg_sys::InvalidOid, false);
                pg_sys::getTypeOutputInfo((*c).consttype, &mut out, &mut varlena);
                std::ffi::CStr::from_ptr(pg_sys::OidOutputFunctionCall(out, (*c).constvalue)).to_string_lossy().into_owned()
            }
            T::T_Param => format!("${}", (*q.cast::<pg_sys::Param>()).paramid),
            T::T_Var => {
                let v = &*q.cast::<pg_sys::Var>();
                let mut r = root;
                for _ in 0..v.varlevelsup {
                    r = (*r).parent_root;
                }
                let rte = pg_sys::list_nth((*(*r).parse).rtable, v.varno - 1).cast::<pg_sys::RangeTblEntry>();
                // (18) a grouped column as the expression its level groups by
                #[cfg(feature = "pg18")]
                if (*rte).rtekind == pg_sys::RTEKind::RTE_GROUP {
                    let e: *mut pg_sys::Node = pg_sys::copyObjectImpl(pg_sys::list_nth((*rte).groupexprs, v.varattno as i32 - 1)).cast();
                    pg_sys::IncrementVarSublevelsUp(e, v.varlevelsup as i32, 0);
                    return describe(root, e);
                }
                let eref = (*rte).eref;
                let alias = std::ffi::CStr::from_ptr((*eref).aliasname).to_string_lossy();
                let col = nodes((*eref).colnames).get(v.varattno as usize - 1).map_or(String::new(), |&n| std::ffi::CStr::from_ptr((*n.cast::<pg_sys::String>()).sval).to_string_lossy().into_owned());
                if v.varlevelsup > 0 { format!("{alias}.{col}^{}", v.varlevelsup) } else { format!("{alias}.{col}") }
            }
            _ => "expr".into(),
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn clear_nulling(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
    if node.is_null() {
        return false;
    }
    // SAFETY: a node of an expression tree we copied.
    unsafe {
        if tag(node) == T::T_Var {
            (*node.cast::<pg_sys::Var>()).varnullingrels = std::ptr::null_mut();
            return false;
        }
        pg_sys::expression_tree_walker(node, Some(clear_nulling), cx)
    }
}

/// `n` as compared (step 1): a copy, join alias Vars and (18) grouped Vars of `q` expanded,
/// implicit coercions and PlaceHolderVars stripped, nulling marks cleared.
unsafe fn normalize(q: *mut pg_sys::Query, n: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: copies of `q`'s expressions.
    unsafe {
        let mut n: *mut pg_sys::Node = pg_sys::copyObjectImpl(n.cast()).cast();
        n = pg_sys::flatten_join_alias_vars(std::ptr::null_mut(), q, n);
        #[cfg(feature = "pg18")]
        if (*q).hasGroupRTE {
            n = pg_sys::flatten_group_exprs(std::ptr::null_mut(), q, n);
        }
        loop {
            n = pg_sys::strip_implicit_coercions(n);
            if !n.is_null() && tag(n) == T::T_PlaceHolderVar {
                n = (*n.cast::<pg_sys::PlaceHolderVar>()).phexpr.cast();
                continue;
            }
            break;
        }
        clear_nulling(n, std::ptr::null_mut());
        n
    }
}

/// The Vars of an expression (varno, varattno, levelsup), and whether it holds a node no copy
/// can evaluate elsewhere (an aggregate, window function, SubLink, SubPlan, grouping function).
#[derive(Default)]
struct Vars {
    vars: Vec<(i32, i16, u32)>,
    unmovable: bool,
}

#[pg_guard]
unsafe extern "C-unwind" fn collect_vars(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
    if node.is_null() {
        return false;
    }
    // SAFETY: `cx` is a `Vars`; nodes read by tag.
    unsafe {
        let v = &mut *cx.cast::<Vars>();
        match tag(node) {
            T::T_Var => {
                let var = &*node.cast::<pg_sys::Var>();
                v.vars.push((var.varno, var.varattno, var.varlevelsup));
                false
            }
            T::T_Aggref | T::T_WindowFunc | T::T_SubLink | T::T_SubPlan | T::T_AlternativeSubPlan | T::T_GroupingFunc | T::T_PlaceHolderVar => {
                v.unmovable = true;
                false
            }
            _ => pg_sys::expression_tree_walker(node, Some(collect_vars), cx),
        }
    }
}

unsafe fn vars_of(n: *mut pg_sys::Node) -> Vars {
    let mut v = Vars::default();
    // SAFETY: a walk over an expression.
    unsafe { collect_vars(n, (&raw mut v).cast()) };
    v
}

/// Every column that `n` names outside of its subqueries: varno, varattno, levelsup, and where the
/// statement's text names it (-1: not known, as in a view).
type Column = (i32, i16, u32, i32);

unsafe fn columns_of(n: *mut pg_sys::Node) -> Vec<Column> {
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
        if node.is_null() {
            return false;
        }
        // SAFETY: `cx` is the list; nodes read by tag.
        unsafe {
            match tag(node) {
                T::T_Var => {
                    let var = &*node.cast::<pg_sys::Var>();
                    (*cx.cast::<Vec<Column>>()).push((var.varno, var.varattno, var.varlevelsup, var.location));
                    false
                }
                T::T_Query => false,
                _ => pg_sys::expression_tree_walker(node, Some(walk), cx),
            }
        }
    }
    let mut out: Vec<Column> = Vec::new();
    // SAFETY: a walk over an expression.
    unsafe { walk(n, (&raw mut out).cast()) };
    out
}

/// Whether Postgres may put the body of the function `f` in the place of a call: one in SQL.
unsafe fn in_sql(f: pg_sys::Oid) -> bool {
    // SAFETY: a catalog lookup.
    unsafe { crate::scan::elsewhere::language(f) == pg_sys::Oid::from(pg_sys::SQLlanguageId) }
}

/// The columns of each call of `funcid`, or of a function or operator in SQL that may hold one, in a
/// query's own level and in the WHERE of its EXISTS.
struct Calls {
    funcid: pg_sys::Oid,
    own: Vec<Vec<Column>>,
    exists: Vec<Vec<Column>>,
    inside: bool,
}

#[pg_guard]
unsafe extern "C-unwind" fn collect_calls(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
    if node.is_null() {
        return false;
    }
    // SAFETY: `cx` is a `Calls`, not borrowed across a walk; nodes read by tag.
    unsafe {
        let c = cx.cast::<Calls>();
        let call = match tag(node) {
            T::T_Query => return false,
            T::T_FuncExpr => (*node.cast::<pg_sys::FuncExpr>()).funcid == (*c).funcid || in_sql((*node.cast::<pg_sys::FuncExpr>()).funcid),
            T::T_OpExpr => in_sql(pg_sys::get_opcode((*node.cast::<pg_sys::OpExpr>()).opno)),
            T::T_SubLink if !(*c).inside && (*node.cast::<pg_sys::SubLink>()).subLinkType == pg_sys::SubLinkType::EXISTS_SUBLINK => {
                let sub = (*node.cast::<pg_sys::SubLink>()).subselect.cast::<pg_sys::Query>();
                if !(*sub).jointree.is_null() {
                    (*c).inside = true;
                    collect_calls((*(*sub).jointree).quals, cx);
                    (*c).inside = false;
                }
                return false;
            }
            _ => false,
        };
        if call {
            let columns = columns_of(node);
            let list = if (*c).inside { &mut (*c).exists } else { &mut (*c).own };
            list.push(columns);
        }
        pg_sys::expression_tree_walker(node, Some(collect_calls), cx)
    }
}

/// Which query a call simplified under a root is in: that root's own, or an EXISTS of it (`bind_again`).
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Own,
    Exists,
    /// It can't be told, or, for a call that stays in the EXISTS, need not be: it is bound again there.
    Unsure,
}

/// Whether a subquery of `root`'s query was planned already. An EXISTS is, before `convert_EXISTS_to_ANY`
/// simplifies its WHERE under `root`.
pub(crate) unsafe fn planned_a_subquery(root: *mut pg_sys::PlannerInfo) -> bool {
    // SAFETY: the planner's root and its list of the subqueries' roots.
    unsafe { nodes((*(*root).glob).subroots).into_iter().any(|r| (*r.cast::<pg_sys::PlannerInfo>()).parent_root == root) }
}

/// The place of a call of `funcid` whose document names `columns`. An EXISTS is still in `root`'s query then,
/// and was planned already as a subquery of it: before that, a call is the query's own. After it, the place in
/// the statement's text says which. Without one (a view), the numbers do where only the EXISTS's calls have
/// them: that decides for an outer table's call, which Postgres takes out of the EXISTS (`outer = inner`)
/// and doesn't simplify again.
unsafe fn place_of(root: *mut pg_sys::PlannerInfo, funcid: pg_sys::Oid, columns: &[Column]) -> Place {
    // SAFETY: the planner's roots, the parse tree and the list of parents and children, read only.
    unsafe {
        if !(*(*root).parse).hasSubLinks || columns.is_empty() || !planned_a_subquery(root) {
            return Place::Own;
        }
        let mut calls = Calls { funcid, own: Vec::new(), exists: Vec::new(), inside: false };
        let cx = (&raw mut calls).cast::<std::ffi::c_void>();
        pg_sys::query_tree_walker((*root).parse, Some(collect_calls), cx, 0);
        collect_calls((*root).append_rel_list.cast(), cx);
        let placed = |a: &Column, b: &Column| a.3 >= 0 && a.3 == b.3;
        // (a whole row's column is taken from it as an SQL function is inlined)
        let same = |a: &Column, b: &Column| (a.0, a.2) == (b.0, b.2) && (a.1 == b.1 || b.1 == 0);
        let either = |a: &Column, b: &Column| placed(a, b) || same(a, b);
        let holds = |calls: &[Vec<Column>], is: &dyn Fn(&Column, &Column) -> bool| calls.iter().any(|c| columns.iter().all(|a| c.iter().any(|b| is(a, b))));
        if !holds(&calls.exists, &either) {
            return Place::Own;
        }
        match (holds(&calls.exists, &placed), holds(&calls.own, &placed)) {
            (true, false) => Place::Exists,
            (false, true) => Place::Own,
            _ if !holds(&calls.own, &either) && columns.iter().all(|c| c.2 > 0) => Place::Exists,
            _ => Place::Unsure,
        }
    }
}

/// Whether `normalize` can look up each column that `n` names in its level's query in `queries` (the
/// innermost first; a level past them isn't looked up). One simplified under another query than its own
/// (`bind_again`) may name a relation that query lacks, or a column that a join there lacks or has lost (a
/// view's join has a NULL for a dropped column). A subquery in `n` is no document's, and isn't looked into.
unsafe fn in_range(n: *mut pg_sys::Node, queries: &[*mut pg_sys::Query]) -> bool {
    // SAFETY: parse trees; each list read within its length.
    unsafe {
        !pg_sys::contain_subplans(n) && columns_of(n).into_iter().all(|(varno, attno, up, _)| {
            let Some(&q) = queries.get(up as usize) else { return true };
            if varno < 1 || varno > pg_sys::list_length((*q).rtable) {
                return false;
            }
            let rte = pg_sys::list_nth((*q).rtable, varno - 1).cast::<pg_sys::RangeTblEntry>();
            match (*rte).rtekind {
                pg_sys::RTEKind::RTE_JOIN => {
                    let n = attno as i32;
                    n == 0 || (1..=pg_sys::list_length((*rte).joinaliasvars)).contains(&n) && !pg_sys::list_nth((*rte).joinaliasvars, n - 1).is_null()
                }
                #[cfg(feature = "pg18")]
                pg_sys::RTEKind::RTE_GROUP => (1..=pg_sys::list_length((*rte).groupexprs)).contains(&(attno as i32)),
                _ => true,
            }
        })
    }
}

/// Where a query sits relative to the call: `anc[0]` is the query, `anc[v]` the one `v` levels
/// above it (its parent through a subquery, CTE or SubLink); `lift[v]` is that query's level above
/// the call when it is the call's own query or an ancestor of it (so its Vars can be evaluated at
/// the call, `lift[v]` levels up), else None (a subquery, CTE or SubLink the call is not inside).
#[derive(Clone)]
struct Loc {
    anc: Vec<*mut pg_sys::Query>,
    lift: Vec<Option<u32>>,
}

impl Loc {
    /// The query `k` levels above the call (0: the call's own).
    fn root(roots: &[*mut pg_sys::PlannerInfo], k: usize) -> Loc {
        // SAFETY: planner roots of this planning.
        let anc = roots[k..].iter().map(|&r| unsafe { (*r).parse }).collect();
        Loc { anc, lift: (k..roots.len()).map(|i| Some(i as u32)).collect() }
    }

    /// A query nested in this one (a subquery, a SubLink's), or in the query `up` levels above it
    /// (a CTE of `ctelevelsup` = `up`).
    fn child(&self, up: usize, q: *mut pg_sys::Query) -> Option<Loc> {
        let (anc, lift) = (self.anc.get(up..)?, self.lift.get(up..)?);
        Some(Loc { anc: std::iter::once(q).chain(anc.iter().copied()).collect(), lift: std::iter::once(None).chain(lift.iter().copied()).collect() })
    }

    fn q(&self) -> *mut pg_sys::Query {
        self.anc[0]
    }
}

/// The document of a call (step 1): its expression relative to the query level where its
/// relation is (`home`), and the chain of subqueries and CTEs its column is translated through
/// down to a base table (`base`).
pub(crate) struct Doc {
    /// The call's root, then each parent to the top.
    roots: Vec<*mut pg_sys::PlannerInfo>,
    /// How many levels above the call the document's home is.
    pub(crate) up: usize,
    /// The document at its home level, Vars at level 0.
    home: *mut pg_sys::Node,
    /// Each (query's place, document in its terms) the search enters through the document's own
    /// range-table entry, ending at the base table's query.
    chain: Vec<(Loc, *mut pg_sys::Node)>,
    /// The base table: its query, its varno and oid, and the document over it.
    pub(crate) base: Option<(*mut pg_sys::Query, i32, pg_sys::Oid, *mut pg_sys::Node)>,
}

/// A bitbm25 index that holds a document: its oid, the key column (1-based) that does, the path of a
/// jsonb key, and the options it reads the document with.
pub(crate) struct Held {
    pub(crate) index: pg_sys::Oid,
    pub(crate) column: i16,
    path: Option<Vec<String>>,
    options: crate::options::FieldOptions,
}

impl Held {
    /// The attribute whose options these are: the key's, or 0, the index's own, for a jsonb path.
    pub(crate) fn attribute(&self) -> i16 {
        if self.path.is_some() { 0 } else { self.column }
    }
}

impl Doc {
    pub(crate) unsafe fn of(root: *mut pg_sys::PlannerInfo, document: *mut pg_sys::Node) -> Option<Doc> {
        // SAFETY: the planner's root chain and parse trees.
        unsafe {
            let mut roots = vec![root];
            while !(*roots[roots.len() - 1]).parent_root.is_null() {
                roots.push((*roots[roots.len() - 1]).parent_root);
            }
            if !in_range(document, &roots.iter().map(|&r| (*r).parse).collect::<Vec<_>>()) {
                return None;
            }
            let mut doc = normalize((*root).parse, document);
            let v = vars_of(doc);
            let up = v.vars.first()?.2 as usize;
            if v.unmovable || v.vars.iter().any(|x| x.2 as usize != up) {
                return None;
            }
            if up >= roots.len() {
                return None;
            }
            if up > 0 {
                pg_sys::IncrementVarSublevelsUp(doc, -(up as i32), 0);
                // a level expands its own grouped Vars: on 18 a call below a grouped level names
                // the level's columns through its grouping, before that level's planning expands them
                doc = normalize((*roots[up]).parse, doc);
            }
            let mut d = Doc { roots, up, home: doc, chain: Vec::new(), base: None };
            // follow the document's own range-table entries down to a base table
            let (mut loc, mut e) = (Loc::root(&d.roots, up), doc);
            for _ in 0..64 {
                let q = loc.q();
                let v = vars_of(e);
                let varno = v.vars.first()?.0;
                if v.unmovable || v.vars.iter().any(|x| x.0 != varno || x.2 != 0) {
                    return Some(d);
                }
                let rte = pg_sys::list_nth((*q).rtable, varno - 1).cast::<pg_sys::RangeTblEntry>();
                let (sub, sub_loc) = match (*rte).rtekind {
                    pg_sys::RTEKind::RTE_RELATION => {
                        d.base = Some((q, varno, (*rte).relid, e));
                        return Some(d);
                    }
                    pg_sys::RTEKind::RTE_SUBQUERY if tag(e) == T::T_Var => ((*rte).subquery, loc.child(0, (*rte).subquery)?),
                    pg_sys::RTEKind::RTE_CTE if tag(e) == T::T_Var => {
                        let up = (*rte).ctelevelsup as usize;
                        let owner = *loc.anc.get(up)?;
                        let name = std::ffi::CStr::from_ptr((*rte).ctename);
                        let cte = nodes((*owner).cteList).into_iter().map(|c| c.cast::<pg_sys::CommonTableExpr>()).find(|&c| std::ffi::CStr::from_ptr((*c).ctename) == name)?;
                        let sub = (*cte).ctequery.cast::<pg_sys::Query>();
                        (sub, loc.child(up, sub)?)
                    }
                    _ => return Some(d),
                };
                // only a plain SELECT's target list says what its columns are: a set operation's
                // names its leftmost input's, a data-modifying query's output is its RETURNING
                if sub.is_null() || !(*sub).setOperations.is_null() || (*sub).commandType != pg_sys::CmdType::CMD_SELECT {
                    return Some(d);
                }
                let attno = (*e.cast::<pg_sys::Var>()).varattno;
                let tle = nodes((*sub).targetList).into_iter().map(|t| t.cast::<pg_sys::TargetEntry>()).find(|&t| (*t).resno == attno && !(*t).resjunk)?;
                e = normalize(sub, (*tle).expr.cast());
                loc = sub_loc;
                d.chain.push((loc.clone(), e));
            }
            Some(d)
        }
    }

    /// Every positive `==>` on the document in the places of step 2, its right side lifted to
    /// the call's level (step 3; R17).
    unsafe fn collect_queries(&self, root: *mut pg_sys::PlannerInfo) -> Vec<*mut pg_sys::Node> {
        let _ = root;
        let Some(ops) = crate::scan::match_operators() else { return Vec::new() };
        let mut out = Vec::new();
        // SAFETY: parse trees of the root chain and of the chain's queries.
        unsafe {
            // each level from the call up to the document's home, the document relative to it
            for k in 0..=self.up {
                let d: *mut pg_sys::Node = pg_sys::copyObjectImpl(self.home.cast()).cast();
                if self.up - k > 0 {
                    pg_sys::IncrementVarSublevelsUp(d, (self.up - k) as i32, 0);
                }
                Search { at: Loc::root(&self.roots, k), doc: d, ops, out: &mut out }.query(true);
            }
            for (loc, d) in &self.chain {
                Search { at: loc.clone(), doc: *d, ops, out: &mut out }.query(true);
            }
        }
        // one copy of each right side
        let mut unique: Vec<*mut pg_sys::Node> = Vec::new();
        for q in out {
            // SAFETY: two expression trees.
            if !unique.iter().any(|&u| unsafe { pg_sys::equal(u.cast(), q.cast()) }) {
                unique.push(q);
            }
        }
        unique
    }

    /// The planner's root of the document's home.
    pub(crate) fn home_root(&self) -> *mut pg_sys::PlannerInfo {
        self.roots[self.up]
    }

    /// Whether the document is a column of a subquery or CTE, not of its level's own table.
    pub(crate) fn through_queries(&self) -> bool {
        !self.chain.is_empty()
    }

    /// The bitbm25 indexes of the document's base table that hold it: a plain column by attribute
    /// number, an expression by `equal()` at varno 1, a jsonb sub-field by its column or as an
    /// expression of its own (a text field); retired indexes skipped; a partial index only when the
    /// quals imply its predicate. `kind`: a table's indexes, or a partitioned table's, which hold no
    /// rows of their own (its partitions' do). `each` is told of every bitbm25 index of the table.
    pub(crate) unsafe fn held(&self, kind: u8, mut each: impl FnMut(pg_sys::Oid)) -> Vec<Held> {
        let Some((bq, varno, relid, expr)) = self.base else { return Vec::new() };
        // SAFETY: catalog reads of a table and its indexes, locked as the planner holds them.
        unsafe {
            let whole: *mut pg_sys::Node = pg_sys::copyObjectImpl(expr.cast()).cast();
            pg_sys::ChangeVarNodes(whole, varno, 1, 0);
            // (an index's expression is compared whole; it reads `old` and `new` alike)
            #[cfg(feature = "pg18")]
            for v in PgList::<pg_sys::Var>::from_pg(pg_sys::pull_vars_of_level(whole, 0)).ptrs() {
                (*v).varreturningtype = pg_sys::VarReturningType::VAR_RETURNING_DEFAULT;
            }
            let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
            let heap = pg_sys::table_open(relid, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            let indexes: Vec<pg_sys::Oid> = PgList::<pg_sys::Oid>::from_pg(pg_sys::RelationGetIndexList(heap)).iter_oid().collect();
            pg_sys::table_close(heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
            let mut clauses = None;
            let mut found = Vec::new();
            for oid in indexes {
                let rel = PgRelation::with_lock(oid, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
                let r = rel.as_ptr();
                if (*(*r).rd_rel).relam != am {
                    continue;
                }
                each(oid);
                let ix = &*(*r).rd_index;
                if (*(*r).rd_rel).relkind != kind as std::ffi::c_char || !ix.indisvalid || !ix.indisready || crate::options::is_retired(&rel) {
                    continue;
                }
                let keys = std::slice::from_raw_parts(ix.indkey.values.as_ptr(), ix.indnkeyatts as usize);
                let mut exprs = nodes(pg_sys::RelationGetIndexExpressions(r)).into_iter();
                let key_exprs: Vec<_> = keys.iter().map(|&key| if key == 0 { exprs.next() } else { None }).collect();
                // key k is n: its column, or its expression (at varno 1)
                let holds = |n: *mut pg_sys::Node, k: usize| {
                    let var = keys[k] != 0 && tag(n) == T::T_Var && (*n.cast::<pg_sys::Var>()).varattno == keys[k] && (*n.cast::<pg_sys::Var>()).varlevelsup == 0;
                    var || key_exprs[k].is_some_and(|e| pg_sys::equal(n.cast(), pg_sys::strip_implicit_coercions(e).cast()))
                };
                // the key the scan answers a `==>` on the document from (`bind_key`)
                let types = std::slice::from_raw_parts((*r).rd_opcintype, keys.len());
                let (k, path) = match crate::scan::pred::bind_key(types, holds, whole) {
                    Some(crate::scan::pred::KeyBind::Text(k)) => (k, None),
                    Some(crate::scan::pred::KeyBind::Path(k, p)) => (k, Some(p)),
                    None => continue,
                };
                let column = k as i16 + 1;
                let pred = pg_sys::RelationGetIndexPredicate(r);
                if !pred.is_null() {
                    pg_sys::ChangeVarNodes(pred.cast(), 1, varno, 0);
                    let c = *clauses.get_or_insert_with(|| restriction_clauses(bq, varno));
                    if !pg_sys::predicate_implied_by(pred, c, false) {
                        continue;
                    }
                }
                let options = crate::options::field_options(&rel, if path.is_some() { 0 } else { column });
                found.push(Held { index: oid, column, path, options });
            }
            found
        }
    }

    /// Step 4: the bitbm25 index of the document's base table holding it (as Lead's
    /// `find_matching_tin_index`), of `held`; two candidates with different settings raise
    /// `index-settings-conflict`.
    unsafe fn find_index(&self) -> Option<(pg_sys::Oid, i16, Option<Vec<String>>)> {
        // SAFETY: as `held`.
        let found = unsafe { self.held(pg_sys::RELKIND_INDEX, |_| ()) };
        let settings = |h: &Held| {
            let f = &h.options;
            (f.analyzer.to_string(), f.search_analyzer.as_ref().map(|a| a.to_string()).unwrap_or_default(), f.params.k1.to_bits(), f.params.b.to_bits(), f.positions, f.gaps)
        };
        let first = found.first()?;
        if let Some(other) = found.iter().find(|h| settings(h) != settings(first)) {
            let mut names = [rel_name(first.index), rel_name(other.index)];
            names.sort();
            Diag::new("index-settings-conflict", PgSqlErrorCode::ERRCODE_AMBIGUOUS_PARAMETER, format!("bitbm25 indexes {} and {} on {} have different settings for the highlighted document; drop one", names[0], names[1], rel_name(self.base?.2)))
                .hint(format!("Drop one, or take one out of planning: ALTER INDEX {} SET (retired = true).", names[1]))
                .raise()
        }
        Some((first.index, first.column, first.path.clone()))
    }
}

unsafe fn const_text(n: *mut pg_sys::Node) -> Option<String> {
    // SAFETY: a text Const.
    unsafe {
        let c = n.cast::<pg_sys::Const>();
        if tag(n) != T::T_Const || (*c).constisnull || !matches!((*c).consttype, pg_sys::TEXTOID | pg_sys::VARCHAROID | pg_sys::UNKNOWNOID) {
            return None;
        }
        String::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTOID)
    }
}

unsafe fn const_text_array(n: *mut pg_sys::Node) -> Option<Vec<String>> {
    // SAFETY: a text[] Const.
    unsafe {
        let c = n.cast::<pg_sys::Const>();
        if tag(n) != T::T_Const || (*c).constisnull || (*c).consttype != pg_sys::TEXTARRAYOID {
            return None;
        }
        let a = pgrx::Array::<&str>::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTARRAYOID)?;
        a.iter().map(|e| e.map(str::to_string)).collect()
    }
}

/// The quals restricting relation `varno` of `q` (Lead's `restriction_clauses`): WHERE and inner
/// join quals above it, an outer join's ON only on its nullable side, a semi-join's on its
/// preserved side; nulling removed, simplified as the planner would (no root: no support
/// function runs again), as an implicit-AND list.
pub(crate) unsafe fn restriction_clauses(q: *mut pg_sys::Query, varno: i32) -> *mut pg_sys::List {
    unsafe fn collect(node: *mut pg_sys::Node, varno: i32, out: &mut Vec<*mut pg_sys::Node>) -> bool {
        // SAFETY: a jointree.
        unsafe {
            if node.is_null() {
                return false;
            }
            match tag(node) {
                T::T_RangeTblRef => (*node.cast::<pg_sys::RangeTblRef>()).rtindex == varno,
                T::T_FromExpr => {
                    let f = node.cast::<pg_sys::FromExpr>();
                    let mut has = false;
                    for c in nodes((*f).fromlist) {
                        has |= collect(c, varno, out);
                    }
                    if has {
                        out.push((*f).quals);
                    }
                    has
                }
                T::T_JoinExpr => {
                    let j = node.cast::<pg_sys::JoinExpr>();
                    let (l, r) = (collect((*j).larg, varno, out), collect((*j).rarg, varno, out));
                    let restricted = match (*j).jointype {
                        pg_sys::JoinType::JOIN_INNER => l || r,
                        pg_sys::JoinType::JOIN_LEFT => r,
                        pg_sys::JoinType::JOIN_RIGHT | pg_sys::JoinType::JOIN_SEMI => l,
                        _ => false,
                    };
                    if restricted {
                        out.push((*j).quals);
                    }
                    l || r
                }
                _ => false,
            }
        }
    }
    // SAFETY: copies of `q`'s quals.
    unsafe {
        let mut quals = Vec::new();
        collect((*q).jointree.cast(), varno, &mut quals);
        let every = pg_sys::bms_add_range(std::ptr::null_mut(), 1, pg_sys::list_length((*q).rtable).max(1));
        let mut clauses = std::ptr::null_mut();
        for qual in quals.into_iter().filter(|q| !q.is_null()) {
            let mut qual: *mut pg_sys::Node = pg_sys::copyObjectImpl(qual.cast()).cast();
            if tag(qual) == T::T_List {
                qual = pg_sys::make_ands_explicit(qual.cast()).cast();
            }
            let qual = pg_sys::remove_nulling_relids(qual, every, std::ptr::null());
            let qual = pg_sys::eval_const_expressions(std::ptr::null_mut(), qual);
            let qual = pg_sys::canonicalize_qual(qual.cast(), false);
            clauses = pg_sys::list_concat(clauses, pg_sys::make_ands_implicit(qual));
        }
        clauses
    }
}

/// The walk of steps 2 and 3 over one query: `doc` is the document relative to it, `at` where it
/// sits relative to the call.
struct Search<'o> {
    at: Loc,
    doc: *mut pg_sys::Node,
    ops: crate::scan::MatchOps,
    out: &'o mut Vec<*mut pg_sys::Node>,
}

/// Which side of a join a relation is on.
unsafe fn rels_in(node: *mut pg_sys::Node, out: &mut Vec<i32>) {
    // SAFETY: a jointree.
    unsafe {
        if node.is_null() {
            return;
        }
        match tag(node) {
            T::T_RangeTblRef => out.push((*node.cast::<pg_sys::RangeTblRef>()).rtindex),
            T::T_FromExpr => nodes((*node.cast::<pg_sys::FromExpr>()).fromlist).into_iter().for_each(|c| rels_in(c, out)),
            T::T_JoinExpr => {
                let j = node.cast::<pg_sys::JoinExpr>();
                out.push((*j).rtindex);
                rels_in((*j).larg, out);
                rels_in((*j).rarg, out);
            }
            _ => {}
        }
    }
}

impl Search<'_> {
    /// The document's relation at this level, if it is of this level.
    unsafe fn doc_rel(&self) -> Option<i32> {
        // SAFETY: an expression.
        let v = unsafe { vars_of(self.doc) };
        v.vars.first().filter(|f| f.2 == 0 && v.vars.iter().all(|x| x.0 == f.0 && x.2 == 0)).map(|f| f.0)
    }

    unsafe fn query(&mut self, positive: bool) {
        // SAFETY: the query's own nodes.
        unsafe {
            let q = self.at.q();
            self.jointree((*q).jointree.cast(), positive);
            self.expr((*q).havingQual, positive);
            for a in nodes((*q).mergeActionList) {
                self.expr((*a.cast::<pg_sys::MergeAction>()).qual, positive);
            }
            self.expr((*q).mergeJoinCondition, positive);
            if !(*q).onConflict.is_null() {
                self.expr((*(*q).onConflict).onConflictWhere, positive);
            }
        }
    }

    unsafe fn jointree(&mut self, node: *mut pg_sys::Node, positive: bool) {
        // SAFETY: a jointree.
        unsafe {
            if node.is_null() {
                return;
            }
            match tag(node) {
                T::T_FromExpr => {
                    let f = node.cast::<pg_sys::FromExpr>();
                    self.expr((*f).quals, positive);
                    for c in nodes((*f).fromlist) {
                        self.jointree(c, positive);
                    }
                }
                T::T_JoinExpr => {
                    let j = node.cast::<pg_sys::JoinExpr>();
                    let side = |n: *mut pg_sys::Node| {
                        let mut r = Vec::new();
                        rels_in(n, &mut r);
                        self.doc_rel().is_some_and(|d| r.contains(&d))
                    };
                    let (in_l, in_r) = (side((*j).larg), side((*j).rarg));
                    let outer_ref = self.doc_rel().is_none();
                    let counts = match (*j).jointype {
                        pg_sys::JoinType::JOIN_INNER => Some(positive),
                        pg_sys::JoinType::JOIN_LEFT => (in_r && !outer_ref).then_some(positive),
                        pg_sys::JoinType::JOIN_RIGHT => (in_l && !outer_ref).then_some(positive),
                        pg_sys::JoinType::JOIN_SEMI => (!in_r).then_some(positive),
                        pg_sys::JoinType::JOIN_ANTI => Some(!positive),
                        _ => None,
                    };
                    if let Some(p) = counts {
                        self.expr((*j).quals, p);
                    }
                    self.jointree((*j).larg, positive);
                    let inner = if (*j).jointype == pg_sys::JoinType::JOIN_ANTI { !positive } else { positive };
                    self.jointree((*j).rarg, inner);
                }
                _ => {}
            }
        }
    }

    unsafe fn expr(&mut self, node: *mut pg_sys::Node, positive: bool) {
        // SAFETY: an expression tree read by tags.
        unsafe {
            if node.is_null() {
                return;
            }
            match tag(node) {
                T::T_List => nodes(node.cast()).into_iter().for_each(|n| self.expr(n, positive)),
                T::T_RestrictInfo => self.expr((*node.cast::<pg_sys::RestrictInfo>()).clause.cast(), positive),
                T::T_BoolExpr => {
                    let b = node.cast::<pg_sys::BoolExpr>();
                    let p = if (*b).boolop == pg_sys::BoolExprType::NOT_EXPR { !positive } else { positive };
                    nodes((*b).args).into_iter().for_each(|n| self.expr(n, p));
                }
                T::T_BooleanTest => {
                    let t = node.cast::<pg_sys::BooleanTest>();
                    use pg_sys::BoolTestType::*;
                    match (*t).booltesttype {
                        IS_TRUE | IS_NOT_FALSE => self.expr((*t).arg.cast(), positive),
                        IS_FALSE | IS_NOT_TRUE => self.expr((*t).arg.cast(), !positive),
                        _ => {}
                    }
                }
                T::T_OpExpr if positive => {
                    let o = node.cast::<pg_sys::OpExpr>();
                    let a = nodes((*o).args);
                    if self.ops.has((*o).opno) && a.len() == 2 && self.same_doc(a[0]) {
                        self.take(a[1]);
                    }
                }
                T::T_ScalarArrayOpExpr if positive => {
                    let o = node.cast::<pg_sys::ScalarArrayOpExpr>();
                    let a = nodes((*o).args);
                    if (*o).useOr && self.ops.has((*o).opno) && a.len() == 2 && self.same_doc(a[0]) {
                        let arr = pg_sys::strip_implicit_coercions(a[1]);
                        if tag(arr) == T::T_ArrayExpr {
                            nodes((*arr.cast::<pg_sys::ArrayExpr>()).elements).into_iter().for_each(|e| self.take(e));
                        } else if let Some(items) = const_text_array(arr) {
                            for t in items {
                                let c = pg_sys::makeConst(pg_sys::TEXTOID, -1, pg_sys::DEFAULT_COLLATION_OID, -1, t.into_datum().unwrap(), false, false);
                                self.out.push(c.cast());
                            }
                        }
                    }
                }
                T::T_FuncExpr => {
                    // (a `==>` on a subquery's output, once the planner has simplified the clause)
                    if let Some((doc, query)) = crate::scan::elsewhere::written(node.cast()) {
                        if positive && self.same_doc(doc) {
                            self.take(query);
                        }
                        return;
                    }
                    // Query shape's `bitbm25.disjunction_max(boolean[], real)`: its alternatives
                    let f = node.cast::<pg_sys::FuncExpr>();
                    let name = std::ffi::CStr::from_ptr(pg_sys::get_func_name((*f).funcid));
                    let ns = pg_sys::get_namespace_name(pg_sys::get_func_namespace((*f).funcid));
                    if name == c"disjunction_max" && !ns.is_null() && std::ffi::CStr::from_ptr(ns) == c"bitbm25" {
                        if let Some(&arr) = nodes((*f).args).first() {
                            if tag(arr) == T::T_ArrayExpr {
                                nodes((*arr.cast::<pg_sys::ArrayExpr>()).elements).into_iter().for_each(|e| self.expr(e, positive));
                            }
                        }
                    }
                }
                T::T_SubLink => {
                    let sub = (*node.cast::<pg_sys::SubLink>()).subselect.cast::<pg_sys::Query>();
                    if !sub.is_null() && tag(sub.cast()) == T::T_Query {
                        let d: *mut pg_sys::Node = pg_sys::copyObjectImpl(self.doc.cast()).cast();
                        pg_sys::IncrementVarSublevelsUp(d, 1, 0);
                        let at = self.at.child(0, sub).expect("a child of this level");
                        Search { at, doc: d, ops: self.ops, out: self.out }.query(positive);
                    }
                }
                _ => {}
            }
        }
    }

    unsafe fn same_doc(&self, left: *mut pg_sys::Node) -> bool {
        // SAFETY: expressions of this level.
        unsafe { pg_sys::equal(normalize(self.at.q(), left).cast(), self.doc.cast()) }
    }

    /// A right side, lifted to the call's level when each of its Vars is available there (R17).
    /// Its implicit casts stay (a `name` behind its cast to text is no text); only join alias and
    /// grouped Vars are expanded and nulling marks cleared.
    unsafe fn take(&mut self, right: *mut pg_sys::Node) {
        // SAFETY: an expression of this level and its query's jointree and grouping.
        unsafe {
            let q = self.at.q();
            let mut r: *mut pg_sys::Node = pg_sys::copyObjectImpl(right.cast()).cast();
            r = pg_sys::flatten_join_alias_vars(std::ptr::null_mut(), q, r);
            #[cfg(feature = "pg18")]
            if (*q).hasGroupRTE {
                r = pg_sys::flatten_group_exprs(std::ptr::null_mut(), q, r);
            }
            clear_nulling(r, std::ptr::null_mut());
            if pg_sys::exprType(r) != pg_sys::TEXTOID {
                r = pg_sys::coerce_to_target_type(std::ptr::null_mut(), r, pg_sys::exprType(r), pg_sys::TEXTOID, -1, pg_sys::CoercionContext::COERCION_IMPLICIT, pg_sys::CoercionForm::COERCE_IMPLICIT_CAST, -1);
                if r.is_null() {
                    return;
                }
            }
            let v = vars_of(r);
            if v.unmovable {
                return;
            }
            // each Var's level, from this query's, to the call's: one shift for all (levels above
            // the call stand in one line)
            let mut shift = None;
            // the first level up from here that holds the call: a Var of it moves to the call from
            // another place in that query (its WHERE, a SubLink, a FROM subquery), so R17 asks
            // whether it is available where the call is; a Var of a level above that one is a
            // correlated reference, the same value anywhere inside the level below it, the call
            // included
            let junction = self.at.lift.iter().position(Option::is_some);
            for &(varno, attno, up) in &v.vars {
                // a Var of a query the call is not inside can't be evaluated at the call
                let Some(Some(at)) = self.at.lift.get(up as usize) else { return };
                if junction == Some(up as usize) && !self.available(up as usize, varno, attno) {
                    return;
                }
                let d = *at as i32 - up as i32;
                if shift.is_some_and(|s| s != d) {
                    return;
                }
                shift = Some(d);
            }
            if let Some(d) = shift.filter(|&d| d != 0) {
                pg_sys::IncrementVarSublevelsUp(r, d, 0);
            }
            self.out.push(r);
        }
    }

    /// R17 (a)-(c) for a Var of the level `up` above this one, in that level's query: outside every
    /// semi- or anti-join's inner side, not on an outer join's nullable side, and, when the level
    /// groups, a grouping expression.
    unsafe fn available(&self, up: usize, varno: i32, attno: i16) -> bool {
        // SAFETY: that level's jointree, grouping clauses and target list.
        unsafe {
            let q = self.at.anc[up];
            let mut hidden = Vec::new();
            hidden_rels((*q).jointree.cast(), &mut hidden);
            if hidden.contains(&varno) {
                return false;
            }
            let groups = !(*q).groupClause.is_null() || (*q).hasAggs || !(*q).groupingSets.is_null();
            if !groups {
                return true;
            }
            if !(*q).groupingSets.is_null() {
                return false;
            }
            let exprs = nodes(pg_sys::get_sortgrouplist_exprs((*q).groupClause, (*q).targetList));
            exprs.into_iter().any(|e| {
                let e = normalize(q, e);
                tag(e) == T::T_Var && (*e.cast::<pg_sys::Var>()).varno == varno && (*e.cast::<pg_sys::Var>()).varattno == attno && (*e.cast::<pg_sys::Var>()).varlevelsup == 0
            })
        }
    }
}

/// The relations whose columns don't exist (or may be NULL-extended) above their join: the
/// inner sides of semi- and anti-joins, and the nullable sides of outer joins.
unsafe fn hidden_rels(node: *mut pg_sys::Node, out: &mut Vec<i32>) {
    // SAFETY: a jointree.
    unsafe {
        if node.is_null() {
            return;
        }
        match tag(node) {
            T::T_FromExpr => nodes((*node.cast::<pg_sys::FromExpr>()).fromlist).into_iter().for_each(|c| hidden_rels(c, out)),
            T::T_JoinExpr => {
                let j = node.cast::<pg_sys::JoinExpr>();
                match (*j).jointype {
                    pg_sys::JoinType::JOIN_LEFT | pg_sys::JoinType::JOIN_SEMI | pg_sys::JoinType::JOIN_ANTI => rels_in((*j).rarg, out),
                    pg_sys::JoinType::JOIN_RIGHT => rels_in((*j).larg, out),
                    pg_sys::JoinType::JOIN_FULL => {
                        rels_in((*j).larg, out);
                        rels_in((*j).rarg, out);
                    }
                    _ => {}
                }
                hidden_rels((*j).larg, out);
                hidden_rels((*j).rarg, out);
            }
            _ => {}
        }
    }
}

/// Plans `sql` (its `$n` of `types`) in an internal subtransaction, rolled back on an error as
/// plpgsql's exception blocks do, and returns the binding decisions planning made and the
/// error's message if one stopped it (ruling R29).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn plan_recording(sql: &str, types: &[pg_sys::Oid]) -> (Vec<serde_json::Value>, Option<String>) {
    LAST_BINDINGS.with(|b| b.borrow_mut().clear());
    let c = std::ffi::CString::new(sql).unwrap();
    // SAFETY: Postgres's parse, analyze and plan entry points inside a subtransaction, the
    // memory context and resource owner restored either way.
    let error = unsafe {
        let cxt = pg_sys::CurrentMemoryContext;
        let owner = pg_sys::CurrentResourceOwner;
        pg_sys::BeginInternalSubTransaction(std::ptr::null());
        pg_sys::MemoryContextSwitchTo(cxt);
        let types = types.to_vec();
        PgTryBuilder::new(move || {
            for raw in PgList::<pg_sys::RawStmt>::from_pg(pg_sys::pg_parse_query(c.as_ptr())).ptrs() {
                let qs = pg_sys::pg_analyze_and_rewrite_fixedparams(raw, c.as_ptr(), types.as_ptr(), types.len() as i32, std::ptr::null_mut());
                for q in PgList::<pg_sys::Query>::from_pg(qs).ptrs() {
                    if (*q).commandType != pg_sys::CmdType::CMD_UTILITY {
                        pg_sys::pg_plan_query(q, c.as_ptr(), pg_sys::CURSOR_OPT_PARALLEL_OK as i32, std::ptr::null_mut());
                    }
                }
            }
            pg_sys::ReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(cxt);
            pg_sys::CurrentResourceOwner = owner;
            None
        })
        .catch_others(move |e| {
            pg_sys::MemoryContextSwitchTo(cxt);
            pg_sys::RollbackAndReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(cxt);
            pg_sys::CurrentResourceOwner = owner;
            Some(match e {
                pg_sys::panic::CaughtError::PostgresError(r) | pg_sys::panic::CaughtError::ErrorReport(r) => r.message().to_string(),
                pg_sys::panic::CaughtError::RustPanic { ereport, .. } => ereport.message().to_string(),
            })
        })
        .execute()
    };
    (LAST_BINDINGS.with(|b| std::mem::take(&mut *b.borrow_mut())), error)
}

// ---- the truncation NOTICE (ruling R10) ----

/// Per backend: whether this top-level statement has raised `highlight-truncated`, whether the
/// hooks are in, and the executor nesting level (`pg_stat_statements`' count).
static mut RAISED: bool = false;
static mut HOOKED: bool = false;
static mut NESTING: u32 = 0;
static mut PREV_START: pg_sys::ExecutorStart_hook_type = None;
static mut PREV_RUN: pg_sys::ExecutorRun_hook_type = None;
static mut PREV_FINISH: pg_sys::ExecutorFinish_hook_type = None;
static mut PREV_UTILITY: pg_sys::ProcessUtility_hook_type = None;

/// Raises `highlight-truncated` once per top-level statement: only the first `read_bytes` of
/// `document_bytes` were `done` (highlighted, tokenized) because the analyzer stacks tokens.
/// The hooks that clear the statement's flag go in on the first truncation of a backend, never
/// before, so backends that never truncate pay nothing.
pub(crate) fn notice_truncated(read_bytes: usize, document_bytes: usize, done: &str) {
    // SAFETY: backend-local state, on the backend's one thread.
    unsafe {
        if !HOOKED {
            install_hooks();
        }
        if RAISED {
            return;
        }
        RAISED = true;
    }
    Diag::new("highlight-truncated", PgSqlErrorCode::ERRCODE_WARNING, format!("a document was {done} only in part"))
        .detail(format!("only the first {read_bytes} of {document_bytes} bytes of a document were {done} (the field's analyzer stacks tokens)"))
        .hint("use bitbm25.highlight_info to see where; highlight an expression column with a non-stacking analysis, e.g. bitbm25.alias(body, 'plain')")
        .notice()
}

/// Whether the truncation NOTICE's hooks are installed in this backend (for tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn hooks_installed() -> bool {
    // SAFETY: backend-local state.
    unsafe { HOOKED }
}

unsafe fn install_hooks() {
    // SAFETY: the backend's hook chain, each hook calling the one installed before it.
    unsafe {
        PREV_START = pg_sys::ExecutorStart_hook;
        pg_sys::ExecutorStart_hook = Some(executor_start);
        PREV_RUN = pg_sys::ExecutorRun_hook;
        pg_sys::ExecutorRun_hook = Some(executor_run);
        PREV_FINISH = pg_sys::ExecutorFinish_hook;
        pg_sys::ExecutorFinish_hook = Some(executor_finish);
        PREV_UTILITY = pg_sys::ProcessUtility_hook;
        pg_sys::ProcessUtility_hook = Some(process_utility);
        HOOKED = true;
    }
}

/// Runs `f` one nesting level down, the level restored however it ends.
fn nested(f: impl FnOnce()) {
    // SAFETY: backend-local state.
    unsafe { NESTING += 1 };
    PgTryBuilder::new(std::panic::AssertUnwindSafe(f)).finally(|| unsafe { NESTING -= 1 }).execute()
}

/// A top-level statement starts: its NOTICE is still to come (cleared on entry, as a statement
/// that fails never reaches ExecutorEnd).
#[pg_guard]
unsafe extern "C-unwind" fn executor_start(qd: *mut pg_sys::QueryDesc, eflags: std::ffi::c_int) {
    // SAFETY: Postgres's arguments, passed on.
    unsafe {
        if NESTING == 0 {
            RAISED = false;
        }
        match PREV_START {
            Some(prev) => pg_sys::ffi::pg_guard_ffi_boundary(|| prev(qd, eflags)),
            None => pg_sys::standard_ExecutorStart(qd, eflags),
        }
    }
}

#[cfg(feature = "pg17")]
#[pg_guard]
unsafe extern "C-unwind" fn executor_run(qd: *mut pg_sys::QueryDesc, dir: pg_sys::ScanDirection::Type, count: u64, once: bool) {
    // SAFETY: as above.
    nested(|| unsafe {
        match PREV_RUN {
            Some(prev) => pg_sys::ffi::pg_guard_ffi_boundary(|| prev(qd, dir, count, once)),
            None => pg_sys::standard_ExecutorRun(qd, dir, count, once),
        }
    })
}

#[cfg(feature = "pg18")]
#[pg_guard]
unsafe extern "C-unwind" fn executor_run(qd: *mut pg_sys::QueryDesc, dir: pg_sys::ScanDirection::Type, count: u64) {
    // SAFETY: as above.
    nested(|| unsafe {
        match PREV_RUN {
            Some(prev) => pg_sys::ffi::pg_guard_ffi_boundary(|| prev(qd, dir, count)),
            None => pg_sys::standard_ExecutorRun(qd, dir, count),
        }
    })
}

#[pg_guard]
unsafe extern "C-unwind" fn executor_finish(qd: *mut pg_sys::QueryDesc) {
    // SAFETY: as above.
    nested(|| unsafe {
        match PREV_FINISH {
            Some(prev) => pg_sys::ffi::pg_guard_ffi_boundary(|| prev(qd)),
            None => pg_sys::standard_ExecutorFinish(qd),
        }
    })
}

#[pg_guard]
#[allow(clippy::too_many_arguments)]
unsafe extern "C-unwind" fn process_utility(
    pstmt: *mut pg_sys::PlannedStmt,
    query: *const std::ffi::c_char,
    read_only: bool,
    context: pg_sys::ProcessUtilityContext::Type,
    params: pg_sys::ParamListInfo,
    env: *mut pg_sys::QueryEnvironment,
    dest: *mut pg_sys::DestReceiver,
    qc: *mut pg_sys::QueryCompletion,
) {
    // SAFETY: as above.
    unsafe {
        if NESTING == 0 {
            RAISED = false;
        }
    }
    nested(|| unsafe {
        match PREV_UTILITY {
            Some(prev) => pg_sys::ffi::pg_guard_ffi_boundary(|| prev(pstmt, query, read_only, context, params, env, dest, qc)),
            None => pg_sys::standard_ProcessUtility(pstmt, query, read_only, context, params, env, dest, qc),
        }
    })
}

/// `bitbm25.score_inspect` (spec): the terms a `score` call with this policy would score for
/// `query` on the field, and their weights (`Rescore::weights`: `positive_weighted`'s, minus stop
/// words and dense unpinned terms when `dense_ratio` is given, then the term edits), in term
/// order, without scanning. NULL elements of `term_add`/`term_replace` are skipped, as `score`'s.
/// Under row-level security nothing derived from the rows is shown (R38): the policy runs over no
/// parts, so no pattern can expand (TINQL patterns score nothing anyway) and a term its density
/// would decide (`dense_ratio` given, not pinned or added) lists without a weight, marked `hidden`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn score_inspect(
    index: PgRelation,
    query: &str,
    dense_ratio: Option<f32>,
    term_add: Option<pgrx::Array<&str>>,
    term_replace: Option<pgrx::Array<&str>>,
    field: Option<&str>,
    path: Option<pgrx::Array<&str>>,
) -> Vec<(String, Option<f32>, Option<String>)> {
    let path = path.map(|p| text_elements(&p, "path"));
    let b = resolve_field(index.oid(), field, path.as_deref());
    if let Some(d) = dense_ratio {
        crate::scan::variants::check_domain("dense_ratio", d);
    }
    let elements = |a: Option<pgrx::Array<&str>>| a.map(|a| a.iter().flatten().map(str::to_string).collect::<Vec<_>>());
    let edit = match (elements(term_add), elements(term_replace)) {
        (Some(_), Some(_)) => crate::scan::variants::conflict(true),
        (Some(a), None) => Some(bitbm25::TermEdit::Add(a)),
        (None, Some(r)) => Some(bitbm25::TermEdit::Replace(r)),
        (None, None) => None,
    };
    let at = || crate::diag::EngineAt::Query { text: query, cursor: 0, relation: Some((b.heap, b.index)), column: None };
    let (q, weight) = crate::tinql::parse(&b.spec, query).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
    let rel = crate::am::open_bitbm25_index(b.index);
    let stop_words = if dense_ratio.is_some() { crate::options::score_stop_words(&rel) } else { Vec::new() };
    let policy = bitbm25::Policy { dense_ratio: dense_ratio.map(f64::from), stop_words, edit };
    let pinned = vec![q.pinned_terms().into_iter().map(str::to_string).collect::<std::collections::HashSet<String>>()];
    let view = crate::view::open_view(&rel);
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    // under row-level security, no parts: no pattern expands and no term occurs, so every term
    // `dense_ratio` could elide is elided, whatever the hidden rows hold
    let hidden = rls_applies(&index);
    let parts = if hidden { Vec::new() } else { view.all_parts() };
    let stop = |t: &str| dense_ratio.is_some() && policy.stop_words.iter().any(|s| s == t);
    let rescore = bitbm25::Search::in_schema(schema.clone(), parts, bitbm25::Pred::Leaf { field: b.field, query: q.clone(), weight })
        .and_then(|s| bitbm25::Rescore::new(&s, &schema, &policy, &pinned))
        .unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
    let weights = rescore.weights();
    if !hidden {
        return weights.into_iter().map(|(_, t, w)| (t.to_string(), Some(w as f32), None)).collect();
    }
    let why = || Some("row-level security".to_string());
    let mut out: Vec<(String, Option<f32>, Option<String>)> = Vec::new();
    // the query's own terms in order: a dense candidate hidden, the rest with their weights
    for (t, _) in q.positive_weighted() {
        if rescore.elided(b.field, t) && !stop(t) {
            out.push((t.to_string(), None, why()));
        } else if let Some(&(_, _, w)) = weights.iter().find(|x| x.1 == t) {
            out.push((t.to_string(), Some(w as f32), None));
        }
    }
    // then the edits' terms (weight 1)
    for (_, t, w) in weights {
        if !out.iter().any(|o| o.0 == t) {
            out.push((t.to_string(), Some(w as f32), None));
        }
    }
    out
}

/// How many selected terms the last `more_like_this` dropped, and its DETAIL (tests only: a
/// NOTICE doesn't reach SPI).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static MLT_NOTICES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    pub(crate) static MLT_LAST_DETAIL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// `more_like_this`'s options (spec "More like this"; ParadeDB's defaults where NULL).
pub(crate) struct MltOptions {
    pub(crate) min_term_frequency: Option<i32>,
    pub(crate) min_doc_frequency: Option<i32>,
    pub(crate) max_doc_frequency: Option<i32>,
    pub(crate) max_query_terms: Option<i32>,
    pub(crate) min_word_length: Option<i32>,
    pub(crate) max_word_length: Option<i32>,
    pub(crate) boost_factor: Option<f32>,
    pub(crate) stopwords: Option<Vec<String>>,
}

/// `MltOptions` checked: counts as bounds, NULLs as the defaults.
struct Mlt {
    min_tf: u64,
    df: (u64, u64),
    max_terms: usize,
    len: (usize, usize),
    boost: Option<f32>,
    stop: Vec<String>,
}

fn mlt_invalid(msg: String, detail: String) -> ! {
    Diag::new("mlt-option-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, msg).detail(detail).hint("Pass the values the detail allows.").raise()
}

impl MltOptions {
    fn checked(self) -> Mlt {
        let counts = [
            ("min_term_frequency", self.min_term_frequency),
            ("min_doc_frequency", self.min_doc_frequency),
            ("max_doc_frequency", self.max_doc_frequency),
            ("max_query_terms", self.max_query_terms),
            ("min_word_length", self.min_word_length),
            ("max_word_length", self.max_word_length),
        ];
        for (name, v) in counts {
            if let Some(v) = v.filter(|v| *v < 0) {
                mlt_invalid(format!("more_like_this's {name} is {v}"), format!("{name} is a count: 0 or more."));
            }
        }
        for (lo, hi) in [(counts[1], counts[2]), (counts[4], counts[5])] {
            if let (Some(a), Some(b)) = (lo.1, hi.1) {
                if a > b {
                    mlt_invalid(format!("more_like_this's {} is above {}", lo.0, hi.0), format!("{} is {a}, {} {b}.", lo.0, hi.0));
                }
            }
        }
        // the best boost is written as TINQL's `^`, whose range is 0 to 10000
        if let Some(b) = self.boost_factor.filter(|b| !(0.0..=10_000.0).contains(b)) {
            mlt_invalid(format!("more_like_this's boost_factor is {b}"), "boost_factor is between 0 and 10000 (NULL: no boosts).".into());
        }
        let count = |v: Option<i32>, default: u64| v.map_or(default, |v| v as u64);
        Mlt {
            min_tf: count(self.min_term_frequency, 1),
            df: (count(self.min_doc_frequency, 1), count(self.max_doc_frequency, u64::MAX)),
            max_terms: count(self.max_query_terms, 25) as usize,
            len: (count(self.min_word_length, 0) as usize, count(self.max_word_length, u64::MAX) as usize),
            boost: self.boost_factor,
            stop: self.stopwords.unwrap_or_default(),
        }
    }
}

/// `more_like_this` over `docs` (each a field of `index` and its text), selected together: for
/// each doc that kept a written term, its TINQL list (spec "More like this").
fn more_like(index: &PgRelation, docs: &[(BoundField, &str)], o: Mlt) -> Vec<Option<String>> {
    if rls_applies(index) {
        let table = rel_name(heap_of(index));
        Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("row-level security hides rows of table \"{table}\" from you, and more_like_this selects terms by their frequency over every row"))
            .hint("Call it as a role row-level security doesn't restrict.")
            .relation(heap_of(index), index.oid())
            .raise()
    }
    let rel = crate::am::open_bitbm25_index(index.oid());
    let view = crate::view::open_view(&rel);
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    // (doc, term, tf × idf, the first word that produced it)
    let mut picked: Vec<(usize, String, f32, std::ops::Range<usize>)> = Vec::new();
    for (i, (b, text)) in docs.iter().enumerate() {
        let mut tf: std::collections::BTreeMap<String, (u64, std::ops::Range<usize>)> = std::collections::BTreeMap::new();
        b.spec.analyzer.for_each_token(text, |t, span, _| tf.entry(t.to_string()).or_insert((0, span)).0 += 1);
        tf.retain(|t, (n, _)| *n >= o.min_tf && (o.len.0..=o.len.1).contains(&t.len()) && !o.stop.iter().any(|s| s == t));
        if tf.is_empty() {
            continue;
        }
        let q = bitbm25::Query::Or(tf.keys().cloned().map(bitbm25::Query::Term).collect());
        let st = bitbm25::Search::in_schema(schema.clone(), view.all_parts(), bitbm25::Pred::Leaf { field: b.field, query: q, weight: bitbm25::Weighting::Bm25 })
            .and_then(|s| s.stats())
            .unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let fs = st.fields.get(&b.field).cloned().unwrap_or_default();
        for (t, (n, span)) in tf {
            let df = fs.df.get(&t).copied().unwrap_or(0);
            if df == 0 || !(o.df.0..=o.df.1).contains(&df) {
                continue;
            }
            // BM25's idf (Tantivy's `idf`, which its `MoreLikeThis` uses)
            let idf = (1.0 + (fs.rows as f64 - df as f64 + 0.5) / (df as f64 + 0.5)).ln() as f32;
            picked.push((i, t, n as f32 * idf, span));
        }
    }
    picked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)).then_with(|| a.0.cmp(&b.0)));
    picked.truncate(o.max_terms);
    // written: the first source word, if the field's search analyzer turns it back into the term
    let selected = picked.len();
    picked.retain(|(i, t, _, span)| {
        let (b, text) = &docs[*i];
        crate::tinql::search_analyzer(&b.spec).terms(&text[span.clone()]) == [t.as_str()]
    });
    let dropped = selected - picked.len();
    if dropped > 0 {
        let detail = format!("{dropped} of {selected} selected terms have no word in the document that the field's search analyzer turns back into that term.");
        #[cfg(any(test, feature = "pg_test"))]
        {
            MLT_NOTICES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            MLT_LAST_DETAIL.with(|d| *d.borrow_mut() = detail.clone());
        }
        Diag::new("mlt-terms-dropped", PgSqlErrorCode::ERRCODE_WARNING, format!("more_like_this dropped {dropped} of its selected terms"))
            .detail(detail)
            .hint("Use a field whose index and search analyzers agree, or raise max_query_terms.")
            .notice();
    }
    // boosts normalized over the written terms (Tantivy's `create_query`)
    let best = picked.first().map_or(1.0, |p| p.2);
    let mut out: Vec<Vec<String>> = vec![Vec::new(); docs.len()];
    for (i, _, s, span) in picked {
        let word = bitbm25::quote_term(&docs[i].1[span]);
        out[i].push(match o.boost {
            Some(bf) => format!("{word}^{}", s / best * bf),
            None => word,
        });
    }
    out.into_iter().map(|w| (!w.is_empty()).then(|| format!("[{}]", w.join(" ")))).collect()
}

/// `bitbm25.more_like_this` (text): the TINQL list of `document`'s most characteristic terms on
/// the field; `''` when none is written.
pub(crate) fn more_like_this(index: PgRelation, document: &str, field: Option<&str>, path: Option<pgrx::Array<&str>>, o: MltOptions) -> String {
    let path = path.map(|p| text_elements(&p, "path"));
    let o = o.checked();
    let b = resolve_field(index.oid(), field, path.as_deref());
    more_like(&index, &[(b, document)], o).pop().flatten().unwrap_or_default()
}

/// `bitbm25.more_like_this` (jsonb): `{"field": "text", ..}` selected together; the fields that
/// kept a term, each with its TINQL list.
pub(crate) fn more_like_this_json(index: PgRelation, document: serde_json::Value, field: Option<&str>, path: Option<pgrx::Array<&str>>, o: MltOptions) -> serde_json::Value {
    if field.is_some() || path.is_some() {
        mlt_invalid("more_like_this's jsonb form takes no field or path".into(), "The document's keys name the fields.".into());
    }
    let o = o.checked();
    let serde_json::Value::Object(m) = document else {
        mlt_invalid("more_like_this's jsonb document is not an object".into(), "The document is {\"field\": \"text\", ..}.".into())
    };
    let mut docs: Vec<(BoundField, &str)> = Vec::new();
    let mut keys = Vec::new();
    for (k, v) in &m {
        let Some(text) = v.as_str() else {
            mlt_invalid(format!("more_like_this's document field \"{k}\" is not a string"), format!("\"{k}\" is {v}; each field's value is its text."))
        };
        // jsonb keys are distinct and a name resolves to one field, so no field comes twice
        docs.push((resolve_field(index.oid(), Some(k), None), text));
        keys.push(k.clone());
    }
    let lists = more_like(&index, &docs, o);
    serde_json::Value::Object(keys.into_iter().zip(lists).filter_map(|(k, l)| Some((k, serde_json::Value::String(l?)))).collect())
}
