//! The SQL surface: the `==>` operator and the default operator class for text.

use pgrx::prelude::*;

#[allow(unused_imports)] // named in `requires` below
use crate::am::bitbm25_handler;

/// What the operator raises when a row reaches it: the planner found no index that says how to
/// analyze its left side (one that did is a scan's leaf or a `bitbm25.match_bound` call by then).
fn no_index() -> ! {
    crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "==> has no bitbm25 index to read its left side with")
        .hint("The left side must be a column or expression that a bitbm25 index of its own table holds: CREATE INDEX ON <table> USING bitbm25 (<column>). A partial index counts only if WHERE implies its predicate, and two indexes that read the column differently count only once one is dropped or retired. Over what a subquery computes, write the ==> inside it; in a UNION ALL, in each arm's WHERE.")
        .raise()
}

/// `text ==> text`: whether the text matches the query, as the bitbm25 index of its left side
/// analyzes both. The planner's hooks answer it: in WHERE and ON by an index scan, elsewhere by
/// `bitbm25.match_bound` on each row. The function itself runs only where no index was found.
#[pg_operator(stable, parallel_safe)]
#[opname(==>)]
fn bitbm25_match(_document: &str, _query: &str) -> bool {
    no_index()
}

/// `text[] ==> text`: an array of texts as one field (elements separated as the field's
/// `position_gaps` says), answered as `text ==> text`.
#[pg_operator(stable, parallel_safe)]
#[opname(==>)]
fn bitbm25_match_array(_document: pgrx::Array<&str>, _query: &str) -> bool {
    no_index()
}

// What the planner asks about a `==>` whose document no scan of its query level returns: the one of
// Postgres's hooks for it that every such `==>` passes (`scan::elsewhere`).
extension_sql!(
    "CREATE FUNCTION bitbm25.match_support(internal) RETURNS internal IMMUTABLE STRICT PARALLEL SAFE LANGUAGE c AS 'MODULE_PATHNAME', 'bitbm25_match_support';
ALTER FUNCTION bitbm25_match(text, text) SUPPORT bitbm25.match_support;
ALTER FUNCTION bitbm25_match_array(text[], text) SUPPORT bitbm25.match_support;",
    name = "match_support",
    requires = [bitbm25_match, bitbm25_match_array]
);

/// The opclass parameters of a text field (opclass support function 1).
#[pg_extern(immutable, parallel_safe)]
fn bitbm25_text_options(relopts: pgrx::Internal) {
    if let Some(d) = relopts.unwrap() {
        // SAFETY: Postgres passes the local_relopts it is building.
        unsafe { crate::options::text_field_options(d.cast_mut_ptr()) }
    }
}

/// Keyword, typed and jsonb columns take no opclass parameters (opclass support function 1).
#[pg_extern(immutable, parallel_safe)]
fn bitbm25_column_options(relopts: pgrx::Internal) {
    if let Some(d) = relopts.unwrap() {
        // SAFETY: as above.
        unsafe { crate::options::column_options(d.cast_mut_ptr()) }
    }
}

// One opclass per kind (spec "The index shape"). Keyword and typed columns are declared for any
// type and checked at build; `varchar` and `citext` resolve to the text opclass, being
// binary-coercible to text.
extension_sql!(
    "CREATE OPERATOR CLASS bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS
         OPERATOR 1 ==> (text, text), FUNCTION 1 bitbm25_text_options(internal);
     CREATE OPERATOR CLASS bitbm25_text_array_ops DEFAULT FOR TYPE text[] USING bitbm25 AS
         OPERATOR 1 ==> (text[], text), FUNCTION 1 bitbm25_text_options(internal);
     CREATE OPERATOR CLASS bitbm25_keyword_ops FOR TYPE anyelement USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);
     CREATE OPERATOR CLASS bitbm25_column_ops DEFAULT FOR TYPE anyelement USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);
     CREATE OPERATOR CLASS bitbm25_json_ops DEFAULT FOR TYPE jsonb USING bitbm25 AS
         FUNCTION 1 bitbm25_column_options(internal);",
    name = "bitbm25_text_ops",
    requires = [bitbm25_handler, bitbm25_match, bitbm25_match_array, bitbm25_text_options, bitbm25_column_options]
);

// Everyone may call bitbm25.score (and the planner looks it up as the querying role); verify reads
// every page of an index, so like amcheck's checks it is the superuser's to grant; cache_bytes and
// prewarm too.
/// `==>`'s restriction selectivity (the operators' RESTRICT): from the index's document
/// frequencies when the query is known at planning, else `DEFAULT_MATCH_SEL`.
#[pg_extern(stable, parallel_safe)]
fn bitbm25_match_sel(root: pgrx::Internal, _op: pg_sys::Oid, args: pgrx::Internal, var_relid: i32) -> f64 {
    // SAFETY: the planner calls a restriction estimator with its PlannerInfo and the clause's
    // argument list.
    unsafe {
        let (Some(root), Some(args)) = (root.unwrap(), args.unwrap()) else { return crate::scan::cost::DEFAULT_MATCH_SEL };
        crate::scan::cost::match_sel(root.cast_mut_ptr(), args.cast_mut_ptr(), var_relid)
    }
}

extension_sql!(
    "ALTER OPERATOR ==> (text, text) SET (RESTRICT = bitbm25_match_sel);\nALTER OPERATOR ==> (text[], text) SET (RESTRICT = bitbm25_match_sel);\nGRANT USAGE ON SCHEMA bitbm25 TO PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.verify(regclass, boolean) FROM PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.cache_bytes(regclass) FROM PUBLIC;\nREVOKE EXECUTE ON FUNCTION bitbm25.prewarm(regclass, text) FROM PUBLIC;
DO $$ DECLARE f regprocedure; BEGIN
  FOR f IN SELECT p.oid::regprocedure FROM pg_proc p
           WHERE p.pronamespace = 'bitbm25'::regnamespace
             AND regexp_replace(p.proname, '_bound$', '') IN ('highlight', 'highlight_ansi', 'highlight_info', 'snippet', 'snippets', 'snippet_positions')
  LOOP EXECUTE format('ALTER FUNCTION %s SUPPORT bitbm25_highlight_support', f); END LOOP;
END $$;",
    name = "bitbm25_privileges",
    finalize
);

/// The planner support function of the highlight and snippet functions (`SupportRequestSimplify`):
/// binds a call to its statement's `==>` (piece 4, "Binding the statement's query"). Never
/// called at execution.
#[pg_extern(immutable, parallel_unsafe)]
fn bitbm25_highlight_support(request: pgrx::Internal) -> pgrx::Internal {
    crate::functions::highlight_support(request)
}

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;

    /// Checks every chain of the index: stamps, the engine's checksums of each segment (`deep`:
    /// every term re-encoded, about a tenth of a build), the CRC of each segment's and exclusion's
    /// bytes. Raises `index-corrupted` naming the first bad chain.
    #[pg_extern(volatile, parallel_unsafe)]
    fn verify(index: pgrx::PgRelation, deep: default!(bool, true)) {
        crate::inspect::verify(index, deep)
    }

    /// Bytes of the index's cache files (its segments mapped from the data directory), what the
    /// index takes on disk beside `pg_relation_size`; 0 before any backend has mapped it.
    #[pg_extern(volatile, parallel_unsafe)]
    fn cache_bytes(index: pgrx::PgRelation) -> i64 {
        crate::inspect::cache_bytes(index)
    }

    /// Makes the index's cache files ready and reads them through (`'all'`: its pages into shared
    /// buffers too), so a first query after a restart builds and reads nothing; the bytes read.
    #[pg_extern(volatile, parallel_unsafe)]
    fn prewarm(index: pgrx::PgRelation, mode: default!(&str, "'cache'")) -> i64 {
        crate::scale::prewarm(index, mode)
    }

    /// The pending-list flushes this backend has published since it started (an INSERT past a
    /// threshold, or a VACUUM run in this session). Read in the same transaction as an INSERT, it
    /// tells exactly whether that INSERT flushed; it reads one counter in this backend's memory and
    /// no index.
    #[pg_extern(volatile, parallel_restricted)]
    fn backend_flushes() -> i64 {
        crate::pending::FLUSHES.load(std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// This backend's inserter merges since it started (`merge_on_insert`): attempts, each
    /// outcome, the runs planning left by reason, planning's work, and the time spent waiting and
    /// planning; then its flushes' segments and bytes, its polling waits for the structure lock,
    /// and of those its merges' waits to publish (their time is in `measure_waits`: pgrx returns at
    /// most 32 columns). `attempts` is the sum of the nine outcomes. Like `backend_flushes`, it
    /// reads this backend's memory and no index.
    #[pg_extern(volatile, parallel_restricted)]
    #[allow(clippy::type_complexity)]
    fn backend_merges() -> TableIterator<
        'static,
        (
            name!(attempts, i64),
            name!(merges, i64),
            name!(no_run, i64),
            name!(deferred_planning, i64),
            name!(skipped_busy, i64),
            name!(output_over_cap, i64),
            name!(interrupted, i64),
            name!(publish_busy, i64),
            name!(refused, i64),
            name!(errored, i64),
            name!(left_over_cap, i64),
            name!(left_excluded, i64),
            name!(left_barrier, i64),
            name!(left_under_target, i64),
            name!(left_singleton, i64),
            name!(left_not_cached, i64),
            name!(left_damaged, i64),
            name!(left_over_budget, i64),
            name!(release_deferred, i64),
            name!(probes, i64),
            name!(maps, i64),
            name!(prepares, i64),
            name!(examined_bytes, i64),
            name!(extended_blocks, i64),
            name!(publish_wait_ms, f64),
            name!(plan_ms, f64),
            name!(merge_lock_wait_ms, f64),
            name!(flushed_segments, i64),
            name!(flushed_bytes, i64),
            name!(structure_waits, i64),
            name!(structure_wait_ms, f64),
            name!(publication_waits, i64),
        ),
    > {
        use std::sync::atomic::Ordering::Relaxed;
        let c = crate::insert_merge::counters();
        let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let ms = |us: u64| us as f64 / 1000.0;
        TableIterator::once((
            n(c.attempts),
            n(c.merges),
            n(c.no_run),
            n(c.deferred_planning),
            n(c.skipped_busy),
            n(c.output_over_cap),
            n(c.interrupted),
            n(c.publish_busy),
            n(c.refused),
            n(c.errored),
            n(c.left_over_cap),
            n(c.left_excluded),
            n(c.left_barrier),
            n(c.left_under_target),
            n(c.left_singleton),
            n(c.left_not_cached),
            n(c.left_damaged),
            n(c.left_over_budget),
            n(c.release_deferred),
            n(c.probes),
            n(c.maps),
            n(c.prepares),
            n(c.examined_bytes),
            n(c.extended_blocks),
            ms(c.publish_wait_us),
            ms(c.plan_us),
            ms(crate::merge::MERGE_LOCK_WAIT_US.load(Relaxed)),
            n(crate::pending::FLUSHED_SEGMENTS.load(Relaxed)),
            n(crate::pending::FLUSHED_BYTES.load(Relaxed)),
            n(crate::pending::STRUCTURE_WAITS.load(Relaxed)),
            ms(crate::pending::STRUCTURE_WAIT_US.load(Relaxed)),
            n(crate::pending::PUBLICATION_WAITS.load(Relaxed)),
        ))
    }

    /// The segments the index's manifest lists now. Needs SELECT on the index's table and its
    /// covered columns, as `index_info` does.
    #[pg_extern(stable, parallel_safe)]
    fn segment_count(index: pgrx::PgRelation) -> i64 {
        crate::inspect::segment_count(index)
    }

    /// What the index is and holds: options as stored and built, fields, columns, jsonb paths,
    /// generation, segments, pending list, merge debt, metapage claims, cache files.
    #[pg_extern(stable, parallel_restricted)]
    fn index_info(index: pgrx::PgRelation) -> pgrx::JsonB {
        crate::inspect::index_info(index)
    }

    /// The row's exact BM25 score for the `==>` on its table; only valid in a bitbm25 scan, and NULL
    /// for a row rechecked after a concurrent update.
    #[pg_extern(stable, parallel_safe)]
    fn score(tid: pg_sys::ItemPointerData) -> Option<f32> {
        crate::scan::exec::score(tid)
    }

    /// The row's score under another policy (TIN's options): dense terms elided, other `k1`/`b`,
    /// terms added or replaced. `dense_ratio` has no default, so a plain `score(ctid)` resolves to
    /// the one-argument form alone and its planning never expands five defaults (Lead decision 2:
    /// the defaults cost +11% of a top 10's planning instructions).
    #[pg_extern(name = "score", stable, parallel_safe)]
    fn score_options(
        tid: Option<pg_sys::ItemPointerData>,
        dense_ratio: Option<f32>,
        k1: default!(Option<f32>, "NULL"),
        b: default!(Option<f32>, "NULL"),
        term_add: default!(Option<pgrx::Array<&str>>, "NULL"),
        term_replace: default!(Option<pgrx::Array<&str>>, "NULL"),
    ) -> Option<f32> {
        let _ = (dense_ratio, k1, b, term_add, term_replace); // bound by the planner, never read here
        // a NULL tid is NULL, as the STRICT one-argument score's (ruling B4)
        tid?;
        crate::scan::exec::unbound_call("bitbm25.score")
    }

    /// `bitbm25.score(t.ctid)` bound by the planner to the scan of `t` (key `k`): internal; the
    /// planner writes it in place of `score`, and EXPLAIN VERBOSE shows it.
    #[pg_extern(stable, parallel_safe)]
    fn score_bound(tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
        crate::scan::exec::score_bound(tid, k)
    }

    /// `bitbm25.score(t.ctid, <options>)` bound to the scan of `t` (key `k`), its options the
    /// scan's variant `v`: internal.
    #[pg_extern(stable, parallel_safe)]
    fn score_variant_bound(tid: pg_sys::ItemPointerData, k: i64, v: i32) -> Option<f32> {
        crate::scan::exec::score_variant_bound(tid, k, v)
    }

    /// The highest score of the relation's scoring policy among the rows its `==>` matches.
    #[pg_extern(stable, parallel_safe)]
    fn max_score(tid: pg_sys::ItemPointerData) -> Option<f32> {
        let _ = tid;
        crate::scan::exec::unbound_call("bitbm25.max_score")
    }

    /// `bitbm25.max_score(t.ctid)` bound to the scan of `t` (key `k`): internal.
    #[pg_extern(stable, parallel_safe)]
    fn max_score_bound(tid: pg_sys::ItemPointerData, k: i64) -> Option<f32> {
        crate::scan::exec::max_score_bound(tid, k)
    }

    /// How the row's score adds up: each leaf's terms with their BM25 inputs and contributions.
    #[pg_extern(stable, parallel_safe)]
    fn explain_score(tid: pg_sys::ItemPointerData) -> Option<pgrx::JsonB> {
        let _ = tid;
        crate::scan::exec::unbound_call("bitbm25.explain_score")
    }

    /// `bitbm25.explain_score(t.ctid)` bound to the scan of `t` (key `k`), the policy of variant
    /// `v` (-1: the default policy): internal.
    #[pg_extern(stable, parallel_safe)]
    fn explain_score_bound(tid: pg_sys::ItemPointerData, k: i64, v: i32) -> Option<pgrx::JsonB> {
        crate::scan::exec::explain_score_bound(tid, k, v)
    }

    /// `bitbm25.score(t.ctid)` over a partitioned table or an inheritance parent, bound by the
    /// planner to the partitions' scans of key `k`: the one whose table is `rel` (the row's
    /// `tableoid`), so two partitions' equal ctids never mix. Internal.
    #[pg_extern(stable, parallel_safe)]
    fn score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64) -> Option<f32> {
        crate::scan::exec::score_bound_part(tid, rel, k)
    }

    /// `bitbm25.score(t.ctid, <options>)` over partitions, as `score_bound_part`, with the scans'
    /// variant `v`: internal.
    #[pg_extern(stable, parallel_safe)]
    fn score_variant_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> Option<f32> {
        crate::scan::exec::score_variant_bound_part(tid, rel, k, v)
    }

    /// `bitbm25.explain_score(t.ctid)` over partitions, as `score_bound_part`, the policy of
    /// variant `v` (-1: the default policy): internal.
    #[pg_extern(stable, parallel_safe)]
    fn explain_score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> Option<pgrx::JsonB> {
        crate::scan::exec::explain_score_bound_part(tid, rel, k, v)
    }

    /// The terms a `score` call with these options would score for `query` on the field, and their
    /// weights, without scanning; under row-level security what the rows decide is marked `hidden`.
    /// A NULL index or query: no rows (as a STRICT set-returning function's).
    #[pg_extern(stable, parallel_safe)]
    fn score_inspect(
        index: Option<pgrx::PgRelation>,
        query: Option<&str>,
        dense_ratio: default!(Option<f32>, "NULL"),
        term_add: default!(Option<pgrx::Array<&str>>, "NULL"),
        term_replace: default!(Option<pgrx::Array<&str>>, "NULL"),
        field: default!(Option<&str>, "NULL"),
        path: default!(Option<pgrx::Array<&str>>, "NULL"),
    ) -> TableIterator<'static, (name!(term, String), name!(weight, Option<f32>), name!(hidden, Option<String>))> {
        let (Some(index), Some(query)) = (index, query) else { return TableIterator::empty() };
        TableIterator::new(crate::functions::score_inspect(index, query, dense_ratio, term_add, term_replace, field, path))
    }

    /// A TINQL query of the document's most characteristic terms (ParadeDB's `more_like_this`).
    /// A NULL index or document is NULL.
    #[pg_extern(stable, parallel_safe, name = "more_like_this")]
    #[allow(clippy::too_many_arguments)]
    fn more_like_this_text(
        index: Option<pgrx::PgRelation>,
        document: Option<&str>,
        field: default!(Option<&str>, "NULL"),
        path: default!(Option<pgrx::Array<&str>>, "NULL"),
        min_term_frequency: default!(Option<i32>, 1),
        min_doc_frequency: default!(Option<i32>, 1),
        max_doc_frequency: default!(Option<i32>, "NULL"),
        max_query_terms: default!(Option<i32>, 25),
        min_word_length: default!(Option<i32>, 0),
        max_word_length: default!(Option<i32>, "NULL"),
        boost_factor: default!(Option<f32>, 1.0),
        stopwords: default!(Option<pgrx::Array<&str>>, "NULL"),
    ) -> Option<String> {
        let o = crate::functions::MltOptions { min_term_frequency, min_doc_frequency, max_doc_frequency, max_query_terms, min_word_length, max_word_length, boost_factor, stopwords: stopwords.map(|s| s.iter().flatten().map(str::to_string).collect()) };
        Some(crate::functions::more_like_this(index?, document?, field, path, o))
    }

    /// `more_like_this` over several fields: `{"field": "text", ..}` in, `{"field": "<tinql>", ..}`
    /// out, the terms selected together.
    #[pg_extern(stable, parallel_safe, name = "more_like_this")]
    #[allow(clippy::too_many_arguments)]
    fn more_like_this_jsonb(
        index: Option<pgrx::PgRelation>,
        document: Option<pgrx::JsonB>,
        field: default!(Option<&str>, "NULL"),
        path: default!(Option<pgrx::Array<&str>>, "NULL"),
        min_term_frequency: default!(Option<i32>, 1),
        min_doc_frequency: default!(Option<i32>, 1),
        max_doc_frequency: default!(Option<i32>, "NULL"),
        max_query_terms: default!(Option<i32>, 25),
        min_word_length: default!(Option<i32>, 0),
        max_word_length: default!(Option<i32>, "NULL"),
        boost_factor: default!(Option<f32>, 1.0),
        stopwords: default!(Option<pgrx::Array<&str>>, "NULL"),
    ) -> Option<pgrx::JsonB> {
        let o = crate::functions::MltOptions { min_term_frequency, min_doc_frequency, max_doc_frequency, max_query_terms, min_word_length, max_word_length, boost_factor, stopwords: stopwords.map(|s| s.iter().flatten().map(str::to_string).collect()) };
        Some(pgrx::JsonB(crate::functions::more_like_this_json(index?, document?.0, field, path, o)))
    }

    /// A `==>`'s value for the current row of the scan with key `s` (leaf `i`): internal; the
    /// planner writes it in place of a `==>` the scan doesn't imply (ruling R1). NULL is UNKNOWN.
    #[pg_extern(stable, parallel_safe)]
    fn leaf(s: i64, i: i32) -> Option<bool> {
        crate::scan::exec::leaf(s, i)
    }

    // ---- piece 4: functions over text (bodies in `functions.rs`) ----

    /// The tokens of `document` (TIN's `tin.tokenize`, with positions and byte ranges): through
    /// the field `index`, `field` and `path` name (its search analyzer with `search`), or through
    /// the analysis options without an index (TIN's defaults where NULL).
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn tokenize(
        document: Option<&str>,
        index: default!(Option<pgrx::PgRelation>, "NULL"),
        field: default!(Option<&str>, "NULL"),
        path: default!(Option<pgrx::Array<&str>>, "NULL"),
        search: default!(Option<bool>, false),
        tokenizer: default!(Option<&str>, "NULL"),
        case_folding: default!(Option<&str>, "NULL"),
        accent_folding: default!(Option<&str>, "NULL"),
        long_tokens: default!(Option<&str>, "NULL"),
        max_token_bytes: default!(Option<i32>, "NULL"),
        graphemes: default!(Option<&str>, "NULL"),
        position_gaps: default!(Option<&str>, "NULL"),
        stemmer: default!(Option<&str>, "NULL"),
        regex_pattern: default!(Option<&str>, "NULL"),
        ngram_min: default!(Option<i32>, "NULL"),
        ngram_max: default!(Option<i32>, "NULL"),
        ngram_prefix_only: default!(Option<bool>, "NULL"),
        token_chars: default!(Option<&str>, "NULL"),
        jieba_search_mode: default!(Option<bool>, "NULL"),
        chinese_convert: default!(Option<&str>, "NULL"),
        lindera_nfkc: default!(Option<bool>, "NULL"),
        lindera_reading_form: default!(Option<bool>, "NULL"),
        lindera_keep_whitespace: default!(Option<bool>, "NULL"),
        stopwords: default!(Option<&str>, "NULL"),
        stopword_list: default!(Option<&str>, "NULL"),
        min_token_bytes: default!(Option<i32>, "NULL"),
        alpha_num_only: default!(Option<bool>, "NULL"),
        trim: default!(Option<bool>, "NULL"),
    ) -> TableIterator<'static, (name!(token, String), name!(position, i32), name!(start_byte, i32), name!(end_byte, i32))> {
        let args = crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]);
        TableIterator::new(crate::functions::tokenize(document, index, field, path, search, args))
    }

    /// `document` with `begin_tag` and `end_tag` around the text that produced the match (TIN's
    /// `tin.highlight`): of `query`, or, when NULL, of the statement's `==>` on this document
    /// (bound at planning by `bitbm25_highlight_support`).
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight(
        document: Option<&str>,
        begin_tag: default!(Option<&str>, "'<b>'"),
        end_tag: default!(Option<&str>, "'</b>'"),
        query: default!(Option<&str>, "NULL"),
        tokenizer: default!(Option<&str>, "NULL"),
        case_folding: default!(Option<&str>, "NULL"),
        accent_folding: default!(Option<&str>, "NULL"),
        long_tokens: default!(Option<&str>, "NULL"),
        max_token_bytes: default!(Option<i32>, "NULL"),
        graphemes: default!(Option<&str>, "NULL"),
        position_gaps: default!(Option<&str>, "NULL"),
        stemmer: default!(Option<&str>, "NULL"),
        regex_pattern: default!(Option<&str>, "NULL"),
        ngram_min: default!(Option<i32>, "NULL"),
        ngram_max: default!(Option<i32>, "NULL"),
        ngram_prefix_only: default!(Option<bool>, "NULL"),
        token_chars: default!(Option<&str>, "NULL"),
        jieba_search_mode: default!(Option<bool>, "NULL"),
        chinese_convert: default!(Option<&str>, "NULL"),
        lindera_nfkc: default!(Option<bool>, "NULL"),
        lindera_reading_form: default!(Option<bool>, "NULL"),
        lindera_keep_whitespace: default!(Option<bool>, "NULL"),
        stopwords: default!(Option<&str>, "NULL"),
        stopword_list: default!(Option<&str>, "NULL"),
        min_token_bytes: default!(Option<i32>, "NULL"),
        alpha_num_only: default!(Option<bool>, "NULL"),
        trim: default!(Option<bool>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<String> {
        crate::functions::highlight(fcinfo, document, begin_tag, end_tag, query, crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    /// `highlight` of each element of an array (one field, elements placed as the index places
    /// them); NULL elements stay NULL.
    #[pg_extern(stable, parallel_safe, name = "highlight")]
    #[allow(clippy::too_many_arguments)]
    fn highlight_elements(
        document: Option<pgrx::Array<&str>>,
        begin_tag: default!(Option<&str>, "'<b>'"),
        end_tag: default!(Option<&str>, "'</b>'"),
        query: default!(Option<&str>, "NULL"),
        tokenizer: default!(Option<&str>, "NULL"),
        case_folding: default!(Option<&str>, "NULL"),
        accent_folding: default!(Option<&str>, "NULL"),
        long_tokens: default!(Option<&str>, "NULL"),
        max_token_bytes: default!(Option<i32>, "NULL"),
        graphemes: default!(Option<&str>, "NULL"),
        position_gaps: default!(Option<&str>, "NULL"),
        stemmer: default!(Option<&str>, "NULL"),
        regex_pattern: default!(Option<&str>, "NULL"),
        ngram_min: default!(Option<i32>, "NULL"),
        ngram_max: default!(Option<i32>, "NULL"),
        ngram_prefix_only: default!(Option<bool>, "NULL"),
        token_chars: default!(Option<&str>, "NULL"),
        jieba_search_mode: default!(Option<bool>, "NULL"),
        chinese_convert: default!(Option<&str>, "NULL"),
        lindera_nfkc: default!(Option<bool>, "NULL"),
        lindera_reading_form: default!(Option<bool>, "NULL"),
        lindera_keep_whitespace: default!(Option<bool>, "NULL"),
        stopwords: default!(Option<&str>, "NULL"),
        stopword_list: default!(Option<&str>, "NULL"),
        min_token_bytes: default!(Option<i32>, "NULL"),
        alpha_num_only: default!(Option<bool>, "NULL"),
        trim: default!(Option<bool>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<Vec<Option<String>>> {
        crate::functions::highlight_array(fcinfo, document, begin_tag, end_tag, query, crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    /// `highlight` for a terminal: marks in bold (ESC[1m .. ESC[22m), the text rewrapped at
    /// whitespace to `wrap_to` characters first, marks never split (TIN's `tin.highlight_ansi`).
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight_ansi(
        document: Option<&str>,
        wrap_to: default!(Option<i32>, "NULL"),
        query: default!(Option<&str>, "NULL"),
        tokenizer: default!(Option<&str>, "NULL"),
        case_folding: default!(Option<&str>, "NULL"),
        accent_folding: default!(Option<&str>, "NULL"),
        long_tokens: default!(Option<&str>, "NULL"),
        max_token_bytes: default!(Option<i32>, "NULL"),
        graphemes: default!(Option<&str>, "NULL"),
        position_gaps: default!(Option<&str>, "NULL"),
        stemmer: default!(Option<&str>, "NULL"),
        regex_pattern: default!(Option<&str>, "NULL"),
        ngram_min: default!(Option<i32>, "NULL"),
        ngram_max: default!(Option<i32>, "NULL"),
        ngram_prefix_only: default!(Option<bool>, "NULL"),
        token_chars: default!(Option<&str>, "NULL"),
        jieba_search_mode: default!(Option<bool>, "NULL"),
        chinese_convert: default!(Option<&str>, "NULL"),
        lindera_nfkc: default!(Option<bool>, "NULL"),
        lindera_reading_form: default!(Option<bool>, "NULL"),
        lindera_keep_whitespace: default!(Option<bool>, "NULL"),
        stopwords: default!(Option<&str>, "NULL"),
        stopword_list: default!(Option<&str>, "NULL"),
        min_token_bytes: default!(Option<i32>, "NULL"),
        alpha_num_only: default!(Option<bool>, "NULL"),
        trim: default!(Option<bool>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<String> {
        crate::functions::highlight_ansi(fcinfo, document, wrap_to, query, crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    /// What `highlight` marks, as data: `{"marks": [[start, end, [part, ..]], ..], "parts": [..],
    /// "truncated": bool, "read_bytes": n, "document_bytes": n}`, byte offsets, half-open.
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight_info(
        document: Option<&str>,
        query: default!(Option<&str>, "NULL"),
        tokenizer: default!(Option<&str>, "NULL"),
        case_folding: default!(Option<&str>, "NULL"),
        accent_folding: default!(Option<&str>, "NULL"),
        long_tokens: default!(Option<&str>, "NULL"),
        max_token_bytes: default!(Option<i32>, "NULL"),
        graphemes: default!(Option<&str>, "NULL"),
        position_gaps: default!(Option<&str>, "NULL"),
        stemmer: default!(Option<&str>, "NULL"),
        regex_pattern: default!(Option<&str>, "NULL"),
        ngram_min: default!(Option<i32>, "NULL"),
        ngram_max: default!(Option<i32>, "NULL"),
        ngram_prefix_only: default!(Option<bool>, "NULL"),
        token_chars: default!(Option<&str>, "NULL"),
        jieba_search_mode: default!(Option<bool>, "NULL"),
        chinese_convert: default!(Option<&str>, "NULL"),
        lindera_nfkc: default!(Option<bool>, "NULL"),
        lindera_reading_form: default!(Option<bool>, "NULL"),
        lindera_keep_whitespace: default!(Option<bool>, "NULL"),
        stopwords: default!(Option<&str>, "NULL"),
        stopword_list: default!(Option<&str>, "NULL"),
        min_token_bytes: default!(Option<i32>, "NULL"),
        alpha_num_only: default!(Option<bool>, "NULL"),
        trim: default!(Option<bool>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<pgrx::JsonB> {
        crate::functions::highlight_info(fcinfo, document, query, crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    /// `highlight` bound by the planner to the statement's `==>` (internal; ruling R16): the
    /// queries, the index and its column (and jsonb path) the document is.
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight_bound(
        document: Option<&str>,
        begin_tag: Option<&str>,
        end_tag: Option<&str>,
        queries: Option<pgrx::Array<&str>>,
        index: Option<pg_sys::Oid>,
        attno: Option<i16>,
        path: Option<pgrx::Array<&str>>,
        tokenizer: Option<&str>,
        case_folding: Option<&str>,
        accent_folding: Option<&str>,
        long_tokens: Option<&str>,
        max_token_bytes: Option<i32>,
        graphemes: Option<&str>,
        position_gaps: Option<&str>,
        stemmer: Option<&str>,
        regex_pattern: Option<&str>,
        ngram_min: Option<i32>,
        ngram_max: Option<i32>,
        ngram_prefix_only: Option<bool>,
        token_chars: Option<&str>,
        jieba_search_mode: Option<bool>,
        chinese_convert: Option<&str>,
        lindera_nfkc: Option<bool>,
        lindera_reading_form: Option<bool>,
        lindera_keep_whitespace: Option<bool>,
        stopwords: Option<&str>,
        stopword_list: Option<&str>,
        min_token_bytes: Option<i32>,
        alpha_num_only: Option<bool>,
        trim: Option<bool>,
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<String> {
        crate::functions::highlight_bound(fcinfo, document, begin_tag, end_tag, crate::functions::Bound::of(queries, index, attno, path), crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    #[pg_extern(stable, parallel_safe, name = "highlight_bound")]
    #[allow(clippy::too_many_arguments)]
    fn highlight_bound_elements(
        document: Option<pgrx::Array<&str>>,
        begin_tag: Option<&str>,
        end_tag: Option<&str>,
        queries: Option<pgrx::Array<&str>>,
        index: Option<pg_sys::Oid>,
        attno: Option<i16>,
        path: Option<pgrx::Array<&str>>,
        tokenizer: Option<&str>,
        case_folding: Option<&str>,
        accent_folding: Option<&str>,
        long_tokens: Option<&str>,
        max_token_bytes: Option<i32>,
        graphemes: Option<&str>,
        position_gaps: Option<&str>,
        stemmer: Option<&str>,
        regex_pattern: Option<&str>,
        ngram_min: Option<i32>,
        ngram_max: Option<i32>,
        ngram_prefix_only: Option<bool>,
        token_chars: Option<&str>,
        jieba_search_mode: Option<bool>,
        chinese_convert: Option<&str>,
        lindera_nfkc: Option<bool>,
        lindera_reading_form: Option<bool>,
        lindera_keep_whitespace: Option<bool>,
        stopwords: Option<&str>,
        stopword_list: Option<&str>,
        min_token_bytes: Option<i32>,
        alpha_num_only: Option<bool>,
        trim: Option<bool>,
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<Vec<Option<String>>> {
        crate::functions::highlight_bound_array(fcinfo, document, begin_tag, end_tag, crate::functions::Bound::of(queries, index, attno, path), crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight_ansi_bound(
        document: Option<&str>,
        wrap_to: Option<i32>,
        queries: Option<pgrx::Array<&str>>,
        index: Option<pg_sys::Oid>,
        attno: Option<i16>,
        path: Option<pgrx::Array<&str>>,
        tokenizer: Option<&str>,
        case_folding: Option<&str>,
        accent_folding: Option<&str>,
        long_tokens: Option<&str>,
        max_token_bytes: Option<i32>,
        graphemes: Option<&str>,
        position_gaps: Option<&str>,
        stemmer: Option<&str>,
        regex_pattern: Option<&str>,
        ngram_min: Option<i32>,
        ngram_max: Option<i32>,
        ngram_prefix_only: Option<bool>,
        token_chars: Option<&str>,
        jieba_search_mode: Option<bool>,
        chinese_convert: Option<&str>,
        lindera_nfkc: Option<bool>,
        lindera_reading_form: Option<bool>,
        lindera_keep_whitespace: Option<bool>,
        stopwords: Option<&str>,
        stopword_list: Option<&str>,
        min_token_bytes: Option<i32>,
        alpha_num_only: Option<bool>,
        trim: Option<bool>,
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<String> {
        crate::functions::highlight_ansi_bound(fcinfo, document, wrap_to, crate::functions::Bound::of(queries, index, attno, path), crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn highlight_info_bound(
        document: Option<&str>,
        queries: Option<pgrx::Array<&str>>,
        index: Option<pg_sys::Oid>,
        attno: Option<i16>,
        path: Option<pgrx::Array<&str>>,
        tokenizer: Option<&str>,
        case_folding: Option<&str>,
        accent_folding: Option<&str>,
        long_tokens: Option<&str>,
        max_token_bytes: Option<i32>,
        graphemes: Option<&str>,
        position_gaps: Option<&str>,
        stemmer: Option<&str>,
        regex_pattern: Option<&str>,
        ngram_min: Option<i32>,
        ngram_max: Option<i32>,
        ngram_prefix_only: Option<bool>,
        token_chars: Option<&str>,
        jieba_search_mode: Option<bool>,
        chinese_convert: Option<&str>,
        lindera_nfkc: Option<bool>,
        lindera_reading_form: Option<bool>,
        lindera_keep_whitespace: Option<bool>,
        stopwords: Option<&str>,
        stopword_list: Option<&str>,
        min_token_bytes: Option<i32>,
        alpha_num_only: Option<bool>,
        trim: Option<bool>,
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<pgrx::JsonB> {
        crate::functions::highlight_info_bound(fcinfo, document, crate::functions::Bound::of(queries, index, attno, path), crate::functions::AnalysisArgs([tokenizer.map(|v| v.to_string()), case_folding.map(|v| v.to_string()), accent_folding.map(|v| v.to_string()), long_tokens.map(|v| v.to_string()), max_token_bytes.map(|v| v.to_string()), graphemes.map(|v| v.to_string()), position_gaps.map(|v| v.to_string()), stemmer.map(|v| v.to_string()), regex_pattern.map(|v| v.to_string()), ngram_min.map(|v| v.to_string()), ngram_max.map(|v| v.to_string()), ngram_prefix_only.map(|v| v.to_string()), token_chars.map(|v| v.to_string()), jieba_search_mode.map(|v| v.to_string()), chinese_convert.map(|v| v.to_string()), lindera_nfkc.map(|v| v.to_string()), lindera_reading_form.map(|v| v.to_string()), lindera_keep_whitespace.map(|v| v.to_string()), stopwords.map(|v| v.to_string()), stopword_list.map(|v| v.to_string()), min_token_bytes.map(|v| v.to_string()), alpha_num_only.map(|v| v.to_string()), trim.map(|v| v.to_string())]))
    }

    /// The best fragment of `document` with `start_tag`/`end_tag` around its marks, HTML-escaped
    /// as pg_search's `pdb.snippet` (Tantivy's fragments, `max_num_chars` in bytes); NULL when
    /// nothing matches.
    #[pg_extern(stable, parallel_safe)]
    fn snippet(
        document: Option<&str>,
        start_tag: default!(Option<&str>, "'<b>'"),
        end_tag: default!(Option<&str>, "'</b>'"),
        max_num_chars: default!(Option<i32>, 150),
        query: default!(Option<&str>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<String> {
        crate::functions::snippet(fcinfo, document, start_tag, end_tag, max_num_chars, query, None)
    }

    /// `snippet`'s fragments, best first (`sort_by => 'score'`) or in document order
    /// (`'position'`), then `offset` and `limit` (`limit => 0`: all), as `pdb.snippets`.
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn snippets(
        document: Option<&str>,
        start_tag: default!(Option<&str>, "'<b>'"),
        end_tag: default!(Option<&str>, "'</b>'"),
        max_num_chars: default!(Option<i32>, 150),
        limit: default!(Option<i32>, 5),
        offset: default!(Option<i32>, 0),
        sort_by: default!(Option<&str>, "'score'"),
        query: default!(Option<&str>, "NULL"),
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<Vec<String>> {
        crate::functions::snippets(fcinfo, document, start_tag, end_tag, max_num_chars, limit, offset, sort_by, query, None)
    }

    /// Every mark of `document` as `{{start, end}, ..}` byte offsets (half-open), after `offset`
    /// and `limit`; NULL with none.
    #[pg_extern(sql = "CREATE FUNCTION bitbm25.snippet_positions(document text, \"limit\" int DEFAULT NULL, \"offset\" int DEFAULT NULL, query text DEFAULT NULL) RETURNS int[] STABLE PARALLEL SAFE LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';")]
    fn snippet_positions(document: Option<&str>, limit: Option<i32>, offset: Option<i32>, query: Option<&str>, fcinfo: pg_sys::FunctionCallInfo) -> Option<pgrx::AnyArray> {
        crate::functions::snippet_positions(fcinfo, document, limit, offset, query, None)
    }

    /// `snippet` bound to the statement's `==>` (internal).
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn snippet_bound(document: Option<&str>, start_tag: Option<&str>, end_tag: Option<&str>, max_num_chars: Option<i32>, queries: Option<pgrx::Array<&str>>, index: Option<pg_sys::Oid>, attno: Option<i16>, path: Option<pgrx::Array<&str>>, fcinfo: pg_sys::FunctionCallInfo) -> Option<String> {
        crate::functions::snippet(fcinfo, document, start_tag, end_tag, max_num_chars, None, Some(crate::functions::Bound::of(queries, index, attno, path)))
    }

    /// `snippets` bound to the statement's `==>` (internal).
    #[pg_extern(stable, parallel_safe)]
    #[allow(clippy::too_many_arguments)]
    fn snippets_bound(
        document: Option<&str>,
        start_tag: Option<&str>,
        end_tag: Option<&str>,
        max_num_chars: Option<i32>,
        limit: Option<i32>,
        offset: Option<i32>,
        sort_by: Option<&str>,
        queries: Option<pgrx::Array<&str>>,
        index: Option<pg_sys::Oid>,
        attno: Option<i16>,
        path: Option<pgrx::Array<&str>>,
        fcinfo: pg_sys::FunctionCallInfo,
    ) -> Option<Vec<String>> {
        crate::functions::snippets(fcinfo, document, start_tag, end_tag, max_num_chars, limit, offset, sort_by, None, Some(crate::functions::Bound::of(queries, index, attno, path)))
    }

    /// `snippet_positions` bound to the statement's `==>` (internal).
    #[pg_extern(sql = "CREATE FUNCTION bitbm25.snippet_positions_bound(document text, \"limit\" int, \"offset\" int, queries text[], index oid, attno int2, path text[]) RETURNS int[] STABLE PARALLEL SAFE LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';")]
    #[allow(clippy::too_many_arguments)]
    fn snippet_positions_bound(document: Option<&str>, limit: Option<i32>, offset: Option<i32>, queries: Option<pgrx::Array<&str>>, index: Option<pg_sys::Oid>, attno: Option<i16>, path: Option<pgrx::Array<&str>>, fcinfo: pg_sys::FunctionCallInfo) -> Option<pgrx::AnyArray> {
        crate::functions::snippet_positions(fcinfo, document, limit, offset, None, Some(crate::functions::Bound::of(queries, index, attno, path)))
    }

    /// What the scan does with `query` on one field of `index`: the analysis, the lowered TINQL
    /// tree, expansions, each term's `df` and weight, statistics; a parse failure as data.
    #[pg_extern(stable, parallel_safe)]
    fn explain_query(index: pgrx::PgRelation, query: &str, field: default!(Option<&str>, "NULL"), path: default!(Option<pgrx::Array<&str>>, "NULL")) -> pgrx::JsonB {
        crate::inspect::explain_query(index, query, field, path)
    }

    /// The docs page of error `id` (as installed); for an unknown id, every id.
    #[pg_extern(stable, parallel_safe, strict)]
    fn explain_error(id: &str) -> String {
        crate::inspect::explain_error(id)
    }

    /// `term` as TINQL: unchanged when it reads as one plain term, else quoted (TIN's
    /// `tin.maybe_quote`).
    #[pg_extern(immutable, parallel_safe, strict)]
    fn maybe_quote(term: &str) -> String {
        bitbm25::quote_term(term)
    }

    /// Window aggregate `slot` of a bitbm25 count scan beside a top-k (`typ`: a NULL of its type):
    /// internal; the planner writes it in place of the `WindowFunc` in the scan's output, which the
    /// scan fills, so it is never evaluated.
    #[pg_extern(stable, parallel_unsafe)]
    fn window_value(slot: i32, typ: Option<pgrx::AnyElement>) -> Option<pgrx::AnyElement> {
        let _ = typ;
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25.window_value({slot}) was evaluated"))
            .hint("bitbm25.window_value is written by the planner into a bitbm25 count scan's output; it isn't called directly.")
            .raise()
    }
}

// `explain_query`'s twin for people: the same content as indented text (ruling R27).
extension_sql!(
    "CREATE FUNCTION bitbm25.explain_query_text(index regclass, query text, field text DEFAULT NULL, path text[] DEFAULT NULL)
       RETURNS text STABLE PARALLEL SAFE LANGUAGE sql
       AS 'SELECT jsonb_pretty(bitbm25.explain_query($1, $2, $3, $4))';",
    name = "explain_query_text",
    requires = [explain_query]
);

// `index_info`'s twin for people (ruling R27).
extension_sql!(
    "CREATE FUNCTION bitbm25.index_info_text(index regclass)
       RETURNS text STABLE PARALLEL RESTRICTED LANGUAGE sql
       AS 'SELECT jsonb_pretty(bitbm25.index_info($1))';",
    name = "index_info_text",
    requires = [index_info]
);
