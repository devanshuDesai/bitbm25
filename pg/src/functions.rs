//! Piece 4's SQL functions over a row's text (`docs/superpowers/specs/2026-12-04-functions-design.md`):
//! `tokenize`, `maybe_quote`, the highlight and snippet functions, and the planner support
//! function that binds a highlight to its statement's `==>`. The declarations are in `sql.rs`.

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::Diag;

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

/// Index column `c`'s name (1-based; an expression column's is `expr`, as Postgres names it).
fn column_name(index: &PgRelation, c: i16) -> String {
    // SAFETY: an open index's tuple descriptor.
    let att = unsafe { pgrx::PgTupleDesc::from_pg_unchecked((*index.as_ptr()).rd_att) };
    att.get(c as usize - 1).map_or_else(String::new, |a| a.name().to_string())
}

fn heap_of(index: &PgRelation) -> pg_sys::Oid {
    // SAFETY: an open index's pg_index row.
    unsafe { (*(*index.as_ptr()).rd_index).indrelid }
}

fn rel_name(oid: pg_sys::Oid) -> String {
    // SAFETY: a catalog lookup; NULL for a relation that is gone.
    unsafe {
        let n = pg_sys::get_rel_name(oid);
        if n.is_null() { format!("{}", oid.to_u32()) } else { std::ffi::CStr::from_ptr(n).to_string_lossy().into_owned() }
    }
}

/// Whether row-level security restricts what the caller sees of the index's table
/// (`check_enable_rls`), so data derived from every row (jsonb paths, `df`) is hidden from it, as
/// `pg_stats` hides a table's statistics (ruling R38).
pub(crate) fn rls_applies(index: &PgRelation) -> bool {
    // SAFETY: a catalog check for the current user.
    unsafe { pg_sys::check_enable_rls(heap_of(index), pg_sys::InvalidOid, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 }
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

/// The index's text fields as functions name them (Analysis's `field_names`: `body`, `expr`,
/// `meta #>> '{k}'`); with its paths hidden, each jsonb column is one entry saying why.
fn listed(index: &PgRelation, d: &crate::descriptor::Descriptor, hidden: Hidden) -> Vec<String> {
    let why = match hidden {
        Hidden::No => return crate::synonyms::field_names(index, d),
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

/// `bitbm25.tokenize`: `document`'s tokens with their positions (`field_tokens`: 0 increments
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
    });
    if truncated {
        notice_truncated(read, document.len(), "tokenized");
    }
    out
}

// ---- highlights (spec "Highlighting") ----

/// What a call site prepares once for its query texts (ruling R31): the field it analyzes with,
/// the highlighter of its queries, and for a bound call the index field it reads statistics of.
pub(crate) struct Prepared {
    pub(crate) field: bitbm25::FieldSpec,
    pub(crate) hl: bitbm25::Highlighter,
    pub(crate) bound: Option<BoundField>,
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
    /// For snippets: each term's `df` in the bound field, looked up once (R31).
    pub(crate) df: std::collections::HashMap<String, u64>,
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
        site.df.clear();
        site.prepared = Some(make());
        site.key = Some(key);
    }
    site
}

/// `text` parsed for `field`, its errors raised as the scan raises them (R21).
pub(crate) fn parse_or_raise(field: &bitbm25::FieldSpec, text: &str, relation: Option<(pg_sys::Oid, pg_sys::Oid)>) -> bitbm25::Query {
    crate::tinql::parse(field, text).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text, cursor: 0, relation, column: None }))
}

/// A standalone call's preparation: `query` through the option arguments over TIN's defaults.
fn standalone(fcinfo: pg_sys::FunctionCallInfo, query: &str, args: AnalysisArgs) -> &'static Prepared {
    let key = Key::Standalone(query.to_string(), args.clone());
    let site = site(fcinfo, key, || {
        let field = standalone_field(&args);
        let q = parse_or_raise(&field, query, None);
        let hl = bitbm25::Highlighter::new(&[q]).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        Prepared { field, hl, bound: None }
    });
    site.prepared.as_ref().expect("prepared")
}

/// `highlight-no-query`: a call with no `query` that the planner bound to no `==>`.
pub(crate) fn no_query() -> ! {
    Diag::new("highlight-no-query", PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, "no query to highlight: query is NULL and no ==> of the statement searches this document")
        .hint("pass query => '<tinql>', or call it on the column the ==> searches")
        .raise()
}

/// The marks of one value, the NOTICE raised when they stopped early.
pub(crate) fn marks_of(p: &Prepared, value: bitbm25::TextValue) -> bitbm25::Highlights {
    let total = match value {
        bitbm25::TextValue::One(t) => t.len(),
        bitbm25::TextValue::Many(ts) => ts.iter().map(|t| t.len()).sum(),
    };
    let h = p.hl.highlights(&p.field.analyzer, p.field.gaps, value);
    if h.truncated {
        notice_truncated(h.read_bytes, total, "highlighted");
    }
    h
}

/// `document` with TIN's tags around its merged marks.
pub(crate) fn tagged(p: &Prepared, document: &str, begin: &str, end: &str) -> String {
    let h = marks_of(p, bitbm25::TextValue::One(document));
    bitbm25::render_tags(document, &bitbm25::merge_touching(&h.marks), &h.parts, begin, end)
}

/// Each element tagged (NULL ones stay NULL), the elements placed as the field places an array.
pub(crate) fn tagged_array(p: &Prepared, document: &[Option<String>], begin: &str, end: &str) -> Vec<Option<String>> {
    let present: Vec<&str> = document.iter().flatten().map(String::as_str).collect();
    let h = marks_of(p, bitbm25::TextValue::Many(&present));
    let merged = bitbm25::merge_touching(&h.marks);
    let mut k = 0;
    document
        .iter()
        .map(|e| {
            e.as_ref().map(|t| {
                let mine: Vec<bitbm25::Mark> = merged.iter().filter(|m| m.element == k).cloned().collect();
                k += 1;
                bitbm25::render_tags(t, &mine, &h.parts, begin, end)
            })
        })
        .collect()
}

/// `document` with marks in bold (`ESC[1m`, `ESC[22m`), rewrapped first, with `wrap_to > 0`, at
/// whitespace to lines of at most that many characters where words allow; a mark is never split.
pub(crate) fn ansi(p: &Prepared, document: &str, wrap_to: Option<i32>) -> String {
    let h = marks_of(p, bitbm25::TextValue::One(document));
    let marks: Vec<std::ops::Range<usize>> = bitbm25::merge_touching(&h.marks).into_iter().map(|m| m.range).collect();
    // the whitespace runs that become line breaks
    let mut breaks: Vec<std::ops::Range<usize>> = Vec::new();
    if let Some(width) = wrap_to.filter(|&w| w > 0).map(|w| w as usize) {
        // units: maximal non-whitespace runs, those a mark joins counted as one
        let mut units: Vec<std::ops::Range<usize>> = Vec::new();
        let mut at = None;
        for (i, c) in document.char_indices().chain([(document.len(), ' ')]) {
            match (c.is_whitespace(), at) {
                (false, None) => at = Some(i),
                (true, Some(s)) => {
                    units.push(s..i);
                    at = None;
                }
                _ => {}
            }
        }
        let mut joined: Vec<std::ops::Range<usize>> = Vec::new();
        for u in units {
            match joined.last_mut() {
                Some(last) if marks.iter().any(|m| m.start < last.end && m.end > u.start) => last.end = u.end,
                _ => joined.push(u),
            }
        }
        let chars = |r: std::ops::Range<usize>| document[r].chars().count();
        let mut line = 0usize;
        let mut prev_end = 0usize;
        for (n, u) in joined.iter().enumerate() {
            let gap = prev_end..u.start;
            let gap_text = &document[gap.clone()];
            let w = chars(u.clone());
            if let Some(nl) = gap_text.rfind('\n') {
                line = chars(gap.start + nl + 1..gap.end) + w;
            } else if n > 0 && line + chars(gap.clone()) + w > width && line > 0 {
                breaks.push(gap);
                line = w;
            } else {
                line += chars(gap) + w;
            }
            prev_end = u.end;
        }
    }
    let mut out = String::with_capacity(document.len() + marks.len() * 9);
    let mut at = 0;
    let mut events: Vec<(usize, u8, usize)> = marks.iter().flat_map(|m| [(m.start, 1, m.start), (m.end, 0, m.end)]).collect();
    events.extend(breaks.iter().map(|b| (b.start, 2, b.end)));
    events.sort();
    for (pos, kind, to) in events {
        out.push_str(&document[at..pos]);
        match kind {
            1 => out.push_str("\x1b[1m"),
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
    let h = marks_of(p, bitbm25::TextValue::One(document));
    let marks: Vec<serde_json::Value> = bitbm25::merge_touching(&h.marks)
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
    let elements: Vec<Option<String>> = document.iter().map(|e| e.map(str::to_string)).collect();
    Some(tagged_array(p, &elements, begin, end))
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
            Some(prev) => prev(qd, eflags),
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
            Some(prev) => prev(qd, dir, count, once),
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
            Some(prev) => prev(qd, dir, count),
            None => pg_sys::standard_ExecutorRun(qd, dir, count),
        }
    })
}

#[pg_guard]
unsafe extern "C-unwind" fn executor_finish(qd: *mut pg_sys::QueryDesc) {
    // SAFETY: as above.
    nested(|| unsafe {
        match PREV_FINISH {
            Some(prev) => prev(qd),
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
            Some(prev) => prev(pstmt, query, read_only, context, params, env, dest, qc),
            None => pg_sys::standard_ProcessUtility(pstmt, query, read_only, context, params, env, dest, qc),
        }
    })
}
