//! Piece 4's inspection functions (the foundation's "Diagnostics"): `explain_query`,
//! `explain_error`, and (Task A12) `index_info`, `verify` and `cache_bytes` on `regclass`.

use pgrx::prelude::*;
use pgrx::PgRelation;
use serde_json::{json, Value};

/// Every error page, compiled in, so `explain_error` matches the installed version (rustc's
/// `--explain`). `explain_error_pages` checks it lists exactly `docs/errors`.
pub(crate) const ERROR_PAGES: &[(&str, &str)] = &[
    ("analyzer-not-built", include_str!("../docs/errors/analyzer-not-built.md")),
    ("builder-limit", include_str!("../docs/errors/builder-limit.md")),
    ("column-type-not-yet-supported", include_str!("../docs/errors/column-type-not-yet-supported.md")),
    ("column-type-unsupported", include_str!("../docs/errors/column-type-unsupported.md")),
    ("field-ambiguous", include_str!("../docs/errors/field-ambiguous.md")),
    ("field-unknown", include_str!("../docs/errors/field-unknown.md")),
    ("highlight-no-query", include_str!("../docs/errors/highlight-no-query.md")),
    ("highlight-options-conflict", include_str!("../docs/errors/highlight-options-conflict.md")),
    ("highlight-truncated", include_str!("../docs/errors/highlight-truncated.md")),
    ("index-corrupted", include_str!("../docs/errors/index-corrupted.md")),
    ("index-settings-conflict", include_str!("../docs/errors/index-settings-conflict.md")),
    ("internal", include_str!("../docs/errors/internal.md")),
    ("invalid-input", include_str!("../docs/errors/invalid-input.md")),
    ("io-error", include_str!("../docs/errors/io-error.md")),
    ("keyword-citext", include_str!("../docs/errors/keyword-citext.md")),
    ("leaf-unbound", include_str!("../docs/errors/leaf-unbound.md")),
    ("leaves-on-several-indexes", include_str!("../docs/errors/leaves-on-several-indexes.md")),
    ("matcher-scan-disabled", include_str!("../docs/errors/matcher-scan-disabled.md")),
    ("merge-memory-budget", include_str!("../docs/errors/merge-memory-budget.md")),
    ("metapage-full", include_str!("../docs/errors/metapage-full.md")),
    ("not-a-bitbm25-index", include_str!("../docs/errors/not-a-bitbm25-index.md")),
    ("not-supported-yet", include_str!("../docs/errors/not-supported-yet.md")),
    ("numeric-needs-typmod", include_str!("../docs/errors/numeric-needs-typmod.md")),
    ("numeric-too-wide", include_str!("../docs/errors/numeric-too-wide.md")),
    ("numrange-unsupported", include_str!("../docs/errors/numrange-unsupported.md")),
    ("operator-without-index", include_str!("../docs/errors/operator-without-index.md")),
    ("option-invalid", include_str!("../docs/errors/option-invalid.md")),
    ("option-unsupported", include_str!("../docs/errors/option-unsupported.md")),
    ("permission-denied", include_str!("../docs/errors/permission-denied.md")),
    ("phrase-needs-positions", include_str!("../docs/errors/phrase-needs-positions.md")),
    ("query-canceled", include_str!("../docs/errors/query-canceled.md")),
    ("query-syntax", include_str!("../docs/errors/query-syntax.md")),
    ("query-too-deep", include_str!("../docs/errors/query-too-deep.md")),
    ("query-too-many-patterns", include_str!("../docs/errors/query-too-many-patterns.md")),
    ("query-too-many-terms", include_str!("../docs/errors/query-too-many-terms.md")),
    ("query-unsupported", include_str!("../docs/errors/query-unsupported.md")),
    ("reindex-required", include_str!("../docs/errors/reindex-required.md")),
    ("replica-page-reused", include_str!("../docs/errors/replica-page-reused.md")),
    ("score-unbound", include_str!("../docs/errors/score-unbound.md")),
    ("score-without-search", include_str!("../docs/errors/score-without-search.md")),
    ("snippet-option-invalid", include_str!("../docs/errors/snippet-option-invalid.md")),
    ("synonym-argument-invalid", include_str!("../docs/errors/synonym-argument-invalid.md")),
    ("synonym-rule-invalid", include_str!("../docs/errors/synonym-rule-invalid.md")),
    ("synonym-too-many-alternatives", include_str!("../docs/errors/synonym-too-many-alternatives.md")),
    ("table-access-method", include_str!("../docs/errors/table-access-method.md")),
    ("tinql-bad-range-bound", include_str!("../docs/errors/tinql-bad-range-bound.md")),
    ("tinql-bad-regex", include_str!("../docs/errors/tinql-bad-regex.md")),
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
    let q = match crate::tinql::parse(s, query) {
        Ok(q) => q,
        Err(e) => {
            out["error"] = parse_error(&e);
            return pgrx::JsonB(out);
        }
    };
    let view = crate::view::open_view(&rel);
    let schema = crate::descriptor::engine_schema_of(&view.desc);
    let ex = bitbm25::explain(schema, view.all_parts(), b.field, &q)
        .unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: Some((b.heap, b.index)), column: None }));
    out["tree"] = node(&ex.tree);
    out["expansions"] = ex.expansions.iter().map(|x| json!({"node": x.node, "first": if hidden { Value::Null } else { json!(x.first) }, "count": x.count})).collect();
    out["terms"] = ex.terms.iter().map(|t| json!({"term": t.term, "df": if hidden { Value::Null } else { json!(t.df) }, "weight": t.weight})).collect();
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

fn node(n: &bitbm25::ExplainNode) -> Value {
    json!({"kind": n.kind, "tinql": n.tinql, "span": n.span.as_ref().map(|r| json!([r.start, r.end])), "kids": n.kids.iter().map(node).collect::<Vec<_>>()})
}
