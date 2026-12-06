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

/// `SELECT` on the index's table, or on each of `columns` (index column numbers mapped to the
/// table's; an expression column needs the table), else `permission-denied` (ruling R13).
pub(crate) fn require_select(index: &PgRelation, columns: &[i16]) {
    let heap = heap_of(index);
    // SAFETY: an open index's pg_index row; catalog lookups for the current user.
    let ok = unsafe {
        let user = pg_sys::GetUserId();
        let ix = (*index.as_ptr()).rd_index;
        let keys = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnkeyatts as usize);
        pg_sys::pg_class_aclcheck(heap, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
            || columns.iter().all(|&c| {
                let attnum = keys.get(c as usize - 1).copied().unwrap_or(0);
                attnum != 0 && pg_sys::pg_attribute_aclcheck(heap, attnum, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
            })
    };
    if !ok {
        let table = rel_name(heap);
        Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("permission denied for table {table}"))
            .detail(format!("Reading index \"{}\" needs SELECT on table \"{table}\", or on each column the call reads.", index.name()))
            .hint(format!("GRANT SELECT ON {table} TO <role>, or SELECT on the columns the call reads, as the table's owner"))
            .relation(heap, index.oid())
            .raise()
    }
}

/// The index's text fields as functions name them (Analysis's `field_names`: `body`, `expr`,
/// `meta #>> '{k}'`); under row-level security each jsonb column is one hidden entry.
fn listed(index: &PgRelation, d: &crate::descriptor::Descriptor, rls: bool) -> Vec<String> {
    if !rls {
        return crate::synonyms::field_names(index, d);
    }
    let mut names: Vec<String> = d.base.fields.iter().map(|f| column_name(index, f.column)).collect();
    names.extend(d.base.json_columns.iter().map(|&c| format!("{} #>> '{{…}}' (hidden: row-level security)", column_name(index, c))));
    names
}

/// `field`/`path` as one text field of bitbm25 index `index` (after `SELECT` is checked on its
/// column): an index column's name (`expr` for an expression), a jsonb column with `path` (or
/// `path` alone when the index has one jsonb column), or a discovered path's full name. No
/// `field` with several text fields is `field-ambiguous` (DETAIL lists them); a name that is no
/// text field, `field-unknown` (HINT lists them). Under row-level security, naming a jsonb path is
/// `permission-denied` (R38).
pub(crate) fn resolve_field(index: pg_sys::Oid, field: Option<&str>, path: Option<&[String]>) -> BoundField {
    let rel = crate::am::open_bitbm25_index(index);
    let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    let rls = rls_applies(&rel);
    let names = listed(&rel, &d, rls);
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
        if rls {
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
            match (rls, names.iter().position(|n| n == name)) {
                (false, Some(i)) if i >= base.len() => {
                    let p = &d.paths[i - base.len()];
                    bound(p.column, Some(p.path.clone()), d.path_field(i - base.len()))
                }
                _ => unknown(format!("\"{name}\" is not a text field of index \"{}\"", rel.name())),
            }
        }
        None => {
            // under row-level security a jsonb column counts as a field whatever it holds, so the
            // answer says nothing of its paths
            let others = if rls { json_cols.len() } else { d.paths.len() };
            match (base.len(), others) {
                (1, 0) => bound(d.base.fields[0].column, None, 0),
                (0, 1) if !rls => {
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
    bitbm25::placed_tokens(&analyzer, gaps, bitbm25::TextValue::One(document), |t, pos, _, r| out.push((t.to_string(), pos as i32, r.start as i32, r.end as i32)));
    out
}
