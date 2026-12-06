//! Piece 4's inspection functions (the foundation's "Diagnostics"): `explain_query`,
//! `explain_error`, and (Task A12) `index_info`, `verify` and `cache_bytes` on `regclass`.

use pgrx::prelude::*;
use pgrx::PgRelation;
use serde_json::{json, Value};

/// Every error page, compiled in, so `explain_error` matches the installed version (rustc's
/// `--explain`). `explain_error_pages` checks it lists exactly `docs/errors`.
pub(crate) const ERROR_PAGES: &[(&str, &str)] = &[
    ("agg-memory-exceeded", include_str!("../docs/errors/agg-memory-exceeded.md")),
    ("analyzer-not-built", include_str!("../docs/errors/analyzer-not-built.md")),
    ("array-shape-unsupported", include_str!("../docs/errors/array-shape-unsupported.md")),
    ("builder-limit", include_str!("../docs/errors/builder-limit.md")),
    ("column-type-not-yet-supported", include_str!("../docs/errors/column-type-not-yet-supported.md")),
    ("column-type-unsupported", include_str!("../docs/errors/column-type-unsupported.md")),
    ("dismax-tie-breaker-out-of-range", include_str!("../docs/errors/dismax-tie-breaker-out-of-range.md")),
    ("facet-top-invalid", include_str!("../docs/errors/facet-top-invalid.md")),
    ("facet-type-unsupported", include_str!("../docs/errors/facet-type-unsupported.md")),
    ("field-ambiguous", include_str!("../docs/errors/field-ambiguous.md")),
    ("field-unknown", include_str!("../docs/errors/field-unknown.md")),
    ("highlight-no-query", include_str!("../docs/errors/highlight-no-query.md")),
    ("highlight-options-conflict", include_str!("../docs/errors/highlight-options-conflict.md")),
    ("highlight-truncated", include_str!("../docs/errors/highlight-truncated.md")),
    ("index-corrupted", include_str!("../docs/errors/index-corrupted.md")),
    ("index-not-found", include_str!("../docs/errors/index-not-found.md")),
    ("index-settings-conflict", include_str!("../docs/errors/index-settings-conflict.md")),
    ("internal", include_str!("../docs/errors/internal.md")),
    ("invalid-input", include_str!("../docs/errors/invalid-input.md")),
    ("io-error", include_str!("../docs/errors/io-error.md")),
    ("json-path-not-indexed", include_str!("../docs/errors/json-path-not-indexed.md")),
    ("keyword-citext", include_str!("../docs/errors/keyword-citext.md")),
    ("leaf-unbound", include_str!("../docs/errors/leaf-unbound.md")),
    ("leaves-on-several-indexes", include_str!("../docs/errors/leaves-on-several-indexes.md")),
    ("matcher-scan-disabled", include_str!("../docs/errors/matcher-scan-disabled.md")),
    ("merge-memory-budget", include_str!("../docs/errors/merge-memory-budget.md")),
    ("metapage-full", include_str!("../docs/errors/metapage-full.md")),
    ("mlt-option-invalid", include_str!("../docs/errors/mlt-option-invalid.md")),
    ("mlt-terms-dropped", include_str!("../docs/errors/mlt-terms-dropped.md")),
    ("not-a-bitbm25-index", include_str!("../docs/errors/not-a-bitbm25-index.md")),
    ("not-supported-yet", include_str!("../docs/errors/not-supported-yet.md")),
    ("numeric-needs-typmod", include_str!("../docs/errors/numeric-needs-typmod.md")),
    ("numeric-too-wide", include_str!("../docs/errors/numeric-too-wide.md")),
    ("numrange-too-wide", include_str!("../docs/errors/numrange-too-wide.md")),
    ("numrange-unsupported", include_str!("../docs/errors/numrange-unsupported.md")),
    ("operator-without-index", include_str!("../docs/errors/operator-without-index.md")),
    ("option-invalid", include_str!("../docs/errors/option-invalid.md")),
    ("option-unsupported", include_str!("../docs/errors/option-unsupported.md")),
    ("permission-denied", include_str!("../docs/errors/permission-denied.md")),
    ("phrase-needs-positions", include_str!("../docs/errors/phrase-needs-positions.md")),
    ("pushed-expression-error", include_str!("../docs/errors/pushed-expression-error.md")),
    ("query-array-form-unsupported", include_str!("../docs/errors/query-array-form-unsupported.md")),
    ("query-canceled", include_str!("../docs/errors/query-canceled.md")),
    ("query-syntax", include_str!("../docs/errors/query-syntax.md")),
    ("query-too-deep", include_str!("../docs/errors/query-too-deep.md")),
    ("query-too-many-leaves", include_str!("../docs/errors/query-too-many-leaves.md")),
    ("query-too-many-patterns", include_str!("../docs/errors/query-too-many-patterns.md")),
    ("query-too-many-terms", include_str!("../docs/errors/query-too-many-terms.md")),
    ("query-unsupported", include_str!("../docs/errors/query-unsupported.md")),
    ("reindex-required", include_str!("../docs/errors/reindex-required.md")),
    ("replica-page-reused", include_str!("../docs/errors/replica-page-reused.md")),
    ("score-option-conflict", include_str!("../docs/errors/score-option-conflict.md")),
    ("score-option-not-constant", include_str!("../docs/errors/score-option-not-constant.md")),
    ("score-option-out-of-range", include_str!("../docs/errors/score-option-out-of-range.md")),
    ("score-options-differ", include_str!("../docs/errors/score-options-differ.md")),
    ("score-unbound", include_str!("../docs/errors/score-unbound.md")),
    ("score-without-search", include_str!("../docs/errors/score-without-search.md")),
    ("snippet-option-invalid", include_str!("../docs/errors/snippet-option-invalid.md")),
    ("synonym-argument-invalid", include_str!("../docs/errors/synonym-argument-invalid.md")),
    ("synonym-rule-invalid", include_str!("../docs/errors/synonym-rule-invalid.md")),
    ("synonym-too-many-alternatives", include_str!("../docs/errors/synonym-too-many-alternatives.md")),
    ("table-access-method", include_str!("../docs/errors/table-access-method.md")),
    ("tinql-at-least-too-wide", include_str!("../docs/errors/tinql-at-least-too-wide.md")),
    ("tinql-bad-range-bound", include_str!("../docs/errors/tinql-bad-range-bound.md")),
    ("tinql-bad-regex", include_str!("../docs/errors/tinql-bad-regex.md")),
    ("tinql-boost-out-of-range", include_str!("../docs/errors/tinql-boost-out-of-range.md")),
    ("tinql-constant-not-whole-query", include_str!("../docs/errors/tinql-constant-not-whole-query.md")),
    ("tinql-empty", include_str!("../docs/errors/tinql-empty.md")),
    ("tinql-literal-split", include_str!("../docs/errors/tinql-literal-split.md")),
    ("tinql-match-all-in-span", include_str!("../docs/errors/tinql-match-all-in-span.md")),
    ("tinql-number-out-of-range", include_str!("../docs/errors/tinql-number-out-of-range.md")),
    ("tinql-unsupported-construct", include_str!("../docs/errors/tinql-unsupported-construct.md")),
    ("tinql-wildcard-in-range", include_str!("../docs/errors/tinql-wildcard-in-range.md")),
    ("tokenize-options-with-index", include_str!("../docs/errors/tokenize-options-with-index.md")),
    ("value-out-of-range", include_str!("../docs/errors/value-out-of-range.md")),
    ("weight-out-of-range", include_str!("../docs/errors/weight-out-of-range.md")),
];

/// `bitbm25.explain_error`: the page of error `id`; for an unknown id, every id, one per line,
/// sorted.
pub(crate) fn explain_error(id: &str) -> String {
    match ERROR_PAGES.iter().find(|(i, _)| *i == id) {
        Some((_, page)) => page.to_string(),
        None => {
            let mut ids: Vec<&str> = ERROR_PAGES.iter().map(|(i, _)| *i).collect();
            ids.sort_unstable();
            ids.join("\n")
        }
    }
}

/// `bitbm25.explain_query`: what the scan does with `query` on one field of `index` (spec
/// "Inspection"): the analysis in force, the lowered tree, each pattern's expansion, each scored
/// term's `df` and weight, and the field's statistics. A query that doesn't parse is returned as
/// `{"error": {"id", "span", "message", "hint"}}`. Under row-level security the data derived from
/// every row (expansions' terms, `df`, statistics) is `null`, with `"hidden"` saying why (R38).
pub(crate) fn explain_query(index: PgRelation, query: &str, field: Option<&str>, path: Option<pgrx::Array<&str>>) -> pgrx::JsonB {
    let path = path.map(|p| crate::functions::text_elements(&p, "path"));
    let b = crate::functions::resolve_field(index.oid(), field, path.as_deref());
    let rel = crate::am::open_bitbm25_index(b.index);
    let hidden = crate::functions::rls_applies(&rel);
    let s = &b.spec;
    let names = crate::synonyms::field_names(&rel, &crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel)));
    let field_name = names.get(b.field as usize).cloned().unwrap_or_default();
    let analysis = json!({
        "index_analyzer": s.analyzer.to_string(),
        "search_analyzer": crate::tinql::search_analyzer(s).to_string(),
        "positions": s.positions,
        "position_gaps": format!("{:?}", s.gaps).to_lowercase(),
        "k1": s.params.k1,
        "b": s.params.b,
    });
    let mut out = json!({"index": rel.name(), "field": field_name, "analysis": analysis, "query": query});
    let (q, weight) = match crate::tinql::parse(s, query) {
        Ok(parsed) => parsed,
        Err(e) => {
            out["error"] = parse_error(&e);
            return pgrx::JsonB(out);
        }
    };
    // `(q)^=c`: every matching row scores c, whatever its terms (query-shape ruling 25)
    if let bitbm25::Weighting::Constant(c) = weight {
        out["constant"] = json!(c);
    }
    let view = crate::view::open_view(&rel);
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    let ex = bitbm25::explain(schema, view.all_parts(), b.field, &q)
        .unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: Some((b.heap, b.index)), column: None }));
    out["tree"] = node(&ex.tree);
    // the written query: its syntax tree and each word's fate (the parse above succeeded, so this
    // one does)
    let o = bitbm25::outline(crate::tinql::search_analyzer(s), s.gaps, query, &crate::tinql::options(s))
        .unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: Some((b.heap, b.index)), column: None }));
    out["syntax"] = syntax(&o.tree);
    out["words"] = o.words.iter().map(|w| json!({"text": w.text, "span": [w.span.start, w.span.end], "tokens": w.tokens, "became": w.became, "reason": w.reason})).collect();
    // under row-level security even how many terms a pattern matches says which hidden rows'
    // terms exist
    out["expansions"] = ex.expansions.iter().map(|x| json!({"node": x.node, "first": if hidden { Value::Null } else { json!(x.first) }, "count": if hidden { Value::Null } else { json!(x.count) }})).collect();
    out["terms"] = ex.terms.iter().map(|t| json!({"term": t.term, "df": if hidden { Value::Null } else { json!(t.df) }, "weight": t.weight, "pinned": t.pinned})).collect();
    out["stats"] = if hidden { Value::Null } else { json!({"rows": ex.rows, "avglen": ex.avglen}) };
    if hidden {
        out["hidden"] = json!("row-level security");
    }
    pgrx::JsonB(out)
}

/// A parse failure as data: our id (the engine id mapped as the scan maps it), the span of the
/// query text it is about, the message and the HINT.
fn parse_error(e: &std::io::Error) -> Value {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, construct, span, .. }) => {
            let (_, ours, hint) = crate::diag::engine_mapping(id, true);
            json!({"id": ours, "span": span.as_ref().map(|r| json!([r.start, r.end])), "message": construct, "hint": hint})
        }
        _ => json!({"id": "query-syntax", "span": null, "message": e.to_string(), "hint": "Fix the query text."}),
    }
}

fn syntax(n: &bitbm25::OutlineNode) -> Value {
    json!({"kind": n.kind, "span": [n.span.start, n.span.end], "kids": n.kids.iter().map(syntax).collect::<Vec<_>>()})
}

fn node(n: &bitbm25::ExplainNode) -> Value {
    json!({"kind": n.kind, "tinql": n.tinql, "span": n.span.as_ref().map(|r| json!([r.start, r.end])), "kids": n.kids.iter().map(node).collect::<Vec<_>>()})
}

/// The first segments `index_info` lists one by one (totals cover them all).
const SEGMENTS_LISTED: usize = 64;
/// The most jsonb paths `index_info` lists (piece 7's discovery limits bound them anyway).
const PATHS_LISTED: usize = 1000;

/// A text[] catalog column of `relation`'s row, by SQL.
fn text_list(sql: &str) -> Vec<String> {
    Spi::get_one::<Vec<Option<String>>>(sql).ok().flatten().unwrap_or_default().into_iter().flatten().collect()
}

/// `bitbm25.index_info`: what the index is and holds (spec "Inspection"): its options as stored
/// and as built, fields and columns, discovered jsonb paths (hidden under row-level security,
/// R38), generation, segments, pending list, merge debt, metapage claims and cache files.
pub(crate) fn index_info(index: PgRelation) -> pgrx::JsonB {
    let rel = crate::am::open_bitbm25_index(index.oid());
    // SAFETY: an open index's pg_index row.
    let (heap, nkeys) = unsafe { ((*(*rel.as_ptr()).rd_index).indrelid, (*(*rel.as_ptr()).rd_index).indnkeyatts) };
    crate::functions::require_select(&rel, &(1..=nkeys).collect::<Vec<i16>>());
    let hidden = crate::functions::rls_applies(&rel);
    let meta = crate::page::meta::read_meta(&rel);
    let m = crate::page::manifest::read_manifest(&rel, &meta);
    let d = crate::descriptor::read_descriptor(&rel, &meta);
    let o = crate::options::from_relation(&rel);
    let names = crate::synonyms::field_names(&rel, &d);
    // SAFETY: an open index's tuple descriptor.
    let att = unsafe { pgrx::PgTupleDesc::from_pg_unchecked((*rel.as_ptr()).rd_att) };
    let column = |c: i16| att.get(c as usize - 1).map_or_else(String::new, |a| a.name().to_string());
    let field = |name: String, c: i16, f: &crate::descriptor::FieldDesc| {
        json!({"name": name, "column": column(c), "analyzer": f.analyzer, "search_analyzer": if f.search_analyzer.is_empty() { &f.analyzer } else { &f.search_analyzer },
               "k1": f.k1, "b": f.b, "positions": f.positions, "position_gaps": format!("{:?}", f.gaps).to_lowercase()})
    };
    let mut fields: Vec<Value> = d.base.fields.iter().enumerate().map(|(i, f)| field(names[i].clone(), f.column, f)).collect();
    if let Some(j) = &d.base.json {
        if hidden {
            fields.extend(d.base.json_columns.iter().map(|&c| field(format!("{} #>> '{{…}}' (hidden: row-level security)", column(c)), c, j)));
        } else {
            fields.extend(d.paths.iter().enumerate().map(|(i, p)| field(names[d.base.fields.len() + i].clone(), p.column, j)));
        }
    }
    let columns: Vec<Value> = d.base.columns.iter().map(|c| {
        // SAFETY: catalog lookups returning palloc'd names (NULL for no collation).
        let (ty, coll) = unsafe {
            let ty = std::ffi::CStr::from_ptr(pg_sys::format_type_with_typemod(c.pg_type, c.typmod)).to_string_lossy().into_owned();
            let n = pg_sys::get_collation_name(c.collation);
            (ty, if n.is_null() { Value::Null } else { json!(std::ffi::CStr::from_ptr(n).to_string_lossy()) })
        };
        json!({"name": column(c.column), "kind": format!("{:?}", c.kind), "type": ty, "typmod": c.typmod, "collation": coll, "array": c.multi})
    }).collect();
    let paths: Vec<String> = d.paths.iter().enumerate().map(|(i, _)| names[d.base.fields.len() + i].clone()).collect();
    let json_paths = if hidden {
        json!({"count": paths.len(), "first": null, "hidden": "row-level security"})
    } else {
        json!({"count": paths.len(), "first": paths.iter().take(PATHS_LISTED).collect::<Vec<_>>()})
    };
    let (rows, excluded, bytes) = m.segments.iter().fold((0u64, 0u64, 0u64), |(r, x, b), e| (r + e.rows, x + e.excluded, b + e.chain.bytes));
    let first: Vec<Value> = m.segments.iter().take(SEGMENTS_LISTED).map(|e| {
        let schema = crate::cache::ensure(&rel, meta.incarnation, e).info().schema;
        json!({"rows": e.rows, "excluded": e.excluded, "bytes": e.chain.bytes, "schema": {"base": format!("{:016x}", schema.base), "paths": schema.paths}})
    }).collect();
    let dir = crate::cache::index_dir(&rel, meta.incarnation);
    let files: Vec<u64> = std::fs::read_dir(&dir).map(|es| es.filter_map(|e| e.ok()?.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).collect()).unwrap_or_default();
    let stored_columns: serde_json::Map<String, Value> = (1..=nkeys)
        .filter_map(|c| {
            let opts = text_list(&format!("SELECT attoptions FROM pg_attribute WHERE attrelid = {} AND attnum = {c}", rel.oid().to_u32()));
            (!opts.is_empty()).then(|| (column(c), json!(opts)))
        })
        .collect();
    let order_field = d.order_field.and_then(|f| names.get(f as usize).cloned());
    pgrx::JsonB(json!({
        "index": rel.name(),
        "table": crate::functions::table_name(heap),
        "extension_version": env!("CARGO_PKG_VERSION"),
        "formats": {"layout": meta.layout_version, "descriptor": crate::descriptor::VERSION, "segment": m.segments.iter().map(|e| e.format_version).max()},
        "retired": crate::options::is_retired(&rel),
        "options": {
            "stored": {"index": text_list(&format!("SELECT reloptions FROM pg_class WHERE oid = {}", rel.oid().to_u32())), "columns": stored_columns},
            "built": {"tuning": d.base.tuning, "indexes_every_row": d.base.indexes_every_row, "order_option": d.base.order_option.map(column)},
        },
        "fields": fields,
        "columns": columns,
        "order_field": order_field,
        "json_paths": json_paths,
        "generation": meta.generation,
        "segments": {"count": m.segments.len(), "rows": rows, "excluded": excluded, "bytes": bytes, "first": first},
        "pending": {"rows": meta.pending.rows, "bytes": meta.pending.bytes, "max_mutable_segment_size": o.max_mutable_segment_size},
        "merge_debt": {"excluded_fraction": if rows == 0 { 0.0 } else { excluded as f64 / rows as f64 }, "dead_percent_threshold": o.dead_percent_threshold},
        "metapage": {"claims": meta.in_flight.len(), "bytes": crate::page::meta::encoded_len(&meta), "capacity": crate::page::CAPACITY},
        "cache": {"files": files.len(), "bytes": files.iter().sum::<u64>()},
    }))
}

/// `bitbm25.verify`: 0b's checks of every chain (`deep`: every term re-encoded; else checksums
/// and layout), after the caller's `SELECT` is checked.
pub(crate) fn verify(index: PgRelation, deep: bool) {
    let rel = crate::am::open_bitbm25_index(index.oid());
    // SAFETY: an open index's pg_index row.
    let nkeys = unsafe { (*(*rel.as_ptr()).rd_index).indnkeyatts };
    crate::functions::require_select(&rel, &(1..=nkeys).collect::<Vec<i16>>());
    crate::verify::verify(rel.oid(), deep)
}

/// `bitbm25.cache_bytes`: the bytes of the index's cache files; 0 before any backend has mapped
/// it.
pub(crate) fn cache_bytes(index: PgRelation) -> i64 {
    let rel = crate::am::open_bitbm25_index(index.oid());
    // SAFETY: an open index's pg_index row.
    let nkeys = unsafe { (*(*rel.as_ptr()).rd_index).indnkeyatts };
    crate::functions::require_select(&rel, &(1..=nkeys).collect::<Vec<i16>>());
    let dir = crate::cache::index_dir(&rel, crate::page::meta::read_meta(&rel).incarnation);
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    entries.filter_map(|e| e.ok()?.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len() as i64).sum()
}
