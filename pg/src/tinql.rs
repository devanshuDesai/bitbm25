//! TINQL for one field of an index (query-language spec, "Parsing and matching per field"): the
//! field's search analyzer, its position gaps, its index analyzer's longest term and its positions
//! flag, and the session's fuzzy transposition cost.

/// `bitbm25.fuzzy_transposition_cost`: 2 (TIN's, a swap of neighbours is two edits) or 1
/// (ParadeDB's `transposition_cost_one`). It changes which rows a fuzzy term matches.
pub(crate) static FUZZY_TRANSPOSITION_COST: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(2);

/// Registers the query language's settings, in `_PG_init`.
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.fuzzy_transposition_cost",
        c"What a swap of two neighbouring characters costs in a fuzzy term (t~N): 2, as TIN, or 1, as ParadeDB's transposition_cost_one.",
        c"It changes which rows a fuzzy term matches.",
        &FUZZY_TRANSPOSITION_COST,
        1,
        2,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

/// The analyzer `field`'s query text is read with: its search analyzer (resolved from the
/// `search_<option>` settings when the index was built, `options::field_options`), else its
/// analyzer. TINQL and `bitbm25.expand_synonyms` both read words through it.
pub(crate) fn search_analyzer(field: &bitbm25::FieldSpec) -> &bitbm25::Analyzer {
    field.search_analyzer.as_ref().unwrap_or(&field.analyzer)
}

pub(crate) fn options(field: &bitbm25::FieldSpec) -> bitbm25::TinqlOptions {
    let mut o = bitbm25::TinqlOptions::for_field(field);
    o.fuzzy_transpositions = FUZZY_TRANSPOSITION_COST.get() == 1;
    o
}

/// Parses `text` as TINQL for `field` (the engine's spec of it, from the index's descriptor): the
/// query and how its leaf scores (`(q)^=c` around the whole text is a constant score). Every
/// parse site takes the weighting; one that only matches or estimates drops it, so a text is
/// accepted alike on every path (query-shape ruling 25).
pub(crate) fn parse(field: &bitbm25::FieldSpec, text: &str) -> std::io::Result<(bitbm25::Query, bitbm25::Weighting)> {
    bitbm25::Query::parse_tin_leaf(search_analyzer(field), field.gaps, text, &options(field))
}

/// The matcher a row-by-row `==>` evaluates `q` with. A positional query on a field without
/// positions is refused (`phrase-needs-positions`) as the index scan refuses it, so a statement
/// doesn't answer by plan.
pub(crate) fn matcher(field: &bitbm25::FieldSpec, q: bitbm25::Query) -> std::io::Result<bitbm25::Matcher> {
    if !field.positions && q.is_positional() {
        let refused = bitbm25::Diagnostic::Refused { id: "phrase-needs-positions", construct: "phrase queries need segments that store positions".into(), span: None, values: Vec::new() };
        return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, refused));
    }
    q.matcher()
}

/// One `==> ANY` element: a query with no weighting of its own (the leaf has one), so `^=c` is
/// refused (`tinql-constant-not-whole-query`).
pub(crate) fn parse_element(field: &bitbm25::FieldSpec, text: &str) -> std::io::Result<bitbm25::Query> {
    bitbm25::Query::parse_tin_field(search_analyzer(field), field.gaps, text, &options(field))
}
