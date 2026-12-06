# SDD ledger — plan: /Volumes/ExternalData/repos/bitbm25-fn/docs/superpowers/plans/2026-12-04-functions.md

Branch piece-functions from wave2 6dd8b3c (W2 = foundation 348c6ff + query language + analysis; Covering NOT yet in).
Bench branch fn-bench (open-search-bench-fn) from wave2-bench 631db74.
Spec: docs/superpowers/specs/2026-12-04-functions-design.md (rev 6). Lead decisions (plan end) bind: R37 stands; B4 fallback; A0 re-checks round-5 fixes.

## A0: wave-2 interfaces (checked at 6dd8b3c with grep)
- Query::{Span(Box<Span>), Unscored{inner,src}, Range{lower,upper}, AnyTerm}: found (query.rs:42-84).
- span::{Span, PosFilter} pub (lib.rs:62): found. Span is #[non_exhaustive] (no effect inside the crate).
- Span::compile(&self, &mut dyn FnMut(&Query)->usize) -> io::Result<Prog>, Prog::intervals(&self,&mut Scratch,pos,len,extent,out), Scratch: Default, all pub(crate): found (span.rs:219,401,515).
- Lowering: fuzzy t~N -> Span::Slot(Or[Term, Unscored(Fuzzy)]) inside spans, and plain() (tin.rs:941) unwraps a lone slot to Or[Term(t), Unscored{Fuzzy}] at top level: found as the plan says. Wildcard regex "(?s)…" (tin.rs:1189): found. NOT only before ENCLOSES/ENCLOSED/OVERLAPPING (tin.rs:711): found. Span::Empty lowers to Or[] (match nothing).
- span::brute #[cfg(test)] (span.rs:660): found.
- Query::matcher, Matcher::matches_value(&Analyzer, PositionGaps, TextValue): found. Matcher has no entry over pre-placed tokens (matches_row/Row private to query.rs).
- Query::parse_tin_field, TinqlOptions::for_field: found. Query::pattern / Pattern::matches pub(crate): found. Query::matches pub(crate): found. Query::positions (slot positions) exists but is private to query.rs.
- bitbm25::diagnostic, Diagnostic::Refused{id,construct,span,values}: found.
- pg tinql::parse(field, text): found; wave2 added tinql::search_analyzer(field) (tinql.rs:26), used here for every search-side analysis. ENGINE_IDS maps tinql-syntax-error -> query-syntax: found.
- Analyzer::for_each_token, stacks() pub, stack_width() pub(crate), field_tokens, STACKED_TOKENS (1<<20), prefix(): found.
- options::resolve(&Picked,&Clause), Picked(pub [..;N]), Clause{column}: found; Picked::over private; no analysis_from_args (R14 applies). ANALYSIS has 22 options; R24's 23 = these + position_gaps (a field option, handled apart).
- synonyms::field_names(index, desc): found. synonyms::check_select: DIFFERENT, private (fn), and its RLS refusal uses id synonym-argument-invalid with 42501.
- Covering: ColumnKind range/numeric kinds and row::MAX_JSON_PATHS: NOT in W2 (Covering unmerged) -> deferred (see Deferred).
- Foundation: query-unsupported (plan.rs:171), operator-without-index (plan.rs:278, sql.rs:10-16), Diag errors only, LAST_TREE (plan.rs:913), NEXT_KEY binding counter (plan.rs:222): found (line numbers moved).
- Query shape (alias, match_bound, disjunction_max, AtLeast): not in W2, as expected (part B / merge).
- bench/gate.py --instr (piece 5): absent. Query shape's bench/det STDIN= procedure: not yet on piece-query-shape (cherry-pick at A15).
- Round-5 fixes re-checked: R38 consistent with Analysis's check_select (refuses jsonb readers under RLS, pg_stats convention). k1/b separate options (B2) and golden default_score_unchanged (B5): part B; engine Params{k1,b} separate and oracle::search / check_ranking_mass exist (oracle.rs:494,52), so both fixes are implementable as written.

## Rulings
- A0: Ruling: PGRX_HOME is pgrx-an (ports 29200/33200: PGPORT 29218/29217), not a new pgrx-fn clone — the dispatcher's instruction; nobody else uses pgrx-an — none if wrong.
- A0: Ruling: an interface found different does not stop the task (dispatcher: rule, ledger, continue).
- A0: Ruling: require_select/rls_applies are this piece's own in functions.rs (check_select is private to synonyms.rs and raises synonym-argument-invalid); R13's permission-denied id is used — two ids for one cause across pieces until a later alignment.
- A0: Ruling: target dirs seeded by APFS clone of bitbm25-w2's debug targets (no download, deps reused) — none.

## Deferred for Covering (until wave2 includes piece-covering)
- index_info_caps_lists' jsonb half (MAX_JSON_PATHS = 1000), index_info columns' kinds beyond W2's, and any covering-column reporting in index_info/verify.

## A0 baseline at W2 (6dd8b3c + docs)
- Engine `cargo test`: 322 passed, 0 failed (fn-logs/a0-engine.log).
- `cargo pgrx test pg18` (pgrx-an): 329 passed, 0 failed (fn-logs/a0-pg18.log; built with A1's additive engine code in the tree, which pg does not call).
Task A0: complete (ledger only; no code)
Task A1: Ruling: added `Highlighter` (queries + one Matcher each, prepared once) beside the plan's `highlights()` — R31 caches the Matcher per call site, which `highlights(.., &[Query])` alone can't — none if wrong (highlights() is a wrapper).
Task A1: Ruling: the row's match is `Matcher::matches_value` over the read prefix (analysis runs twice per row: once in place(), once in the matcher) — Row/matches_row are private to query.rs, which part A doesn't own — costs one extra analysis per highlighted row; upgrade: a crate-private matches over placed tokens in query.rs.
Task A1: Ruling: parts are interned by text (two nodes rendering alike share one part) and numbered for every positive node the walk reaches, matched row or not — Lead dedups matches by part text — none.
Task A1: Ruling: merge_touching unites terms as a multiset max (a term as often as the mark holding it most has it), since public Marks carry no token ids; highlights() unites equal-range marks exactly by token — affects only merged marks' terms, which nothing scores.
Task A1: Ruling: marks with an empty byte range (maxtoken's split-off pieces) are dropped — they wrap nothing — none.
Task A1/A2: TDD note: implementation was written while the pg baseline held the build slot, so the first run was green; RED verified by mutation instead (witness span replaced by the participating span: before_marks_satisfying_side FAILED). The R28 start-rule mutation is not observable on n-grams (grams at one position share their start); the end rule is pinned by stacked_marks_matched_grams.
Task A2: Ruling: A1's walk has the Phrase/Span arms (no wildcard arm allowed), so A2's code landed in A1's commit; tests in the same commit — none.
Task A1: complete (commits a1a122c..13e73be, tests: cargo test --test functions → test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s)
Task A2: complete (commits a1a122c..13e73be, tests: cargo test --lib highlight:: → test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 144 filtered out; finished in 1.63s)
Task A3: Ruling: the reference is `brute_marks` (0a's tests module already has a `brute`) — none.
Task A3: Ruling: random TINQL draws from t0..t4 and rows from t0..t5 (4,000 whitespace cases + 300 ngram 2..3; thresholds 3,500 checked / 1,000 marked) instead of t0..t9 and 2,000+300 — with ten words relations rarely held, and a mutation (ENCLOSED BY's big side marked under the participating span) passed 2,300 cases; with five it fails at once — none (stronger than the plan).
Task A3: complete (commits 13e73be..dc62ee1, tests: cargo test --lib highlight:: → test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 144 filtered out; finished in 2.00s)
Task A4: Ruling: a Term part's text is the raw term (Lead's `term.clone()`), while render() of a term inside a larger query escapes `*`/`?` (Lead's fmt_expr) — labels equal Lead's — none.
Task A4: Ruling: placeholders are filled in `begin` only (the spec names begin_tag) — an end tag shows `$QUERY_PART` literally — low.
Task A4: Ruling: render's lossy spellings (stated in its doc): a slop phrase's gaps after its first word, AND inside a span as ALL OF, stacked AllAt as ALL OF [..], a bare Ordered as THEN/4294967295 — QL's lowering keeps no surface form; labels and explain's `tinql` show meaning — cosmetic.
Task A4: complete (commits dc62ee1..d94c7f9, tests: cargo test --test functions → test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s)
Task A5: note: Tantivy (bac3b26) merges only true overlaps in to_html despite its doc comment ("adjacent, merged"); touching marks stay two, as the plan says.
Task A5: Ruling: a mark's score sums 1/(1+df) in f32 per term (Tantivy's Score), and a df of 0 scores 1 (Tantivy leaves a df-0 term unhighlighted; here a marked term is in the row, so df 0 only comes from stale statistics) — low.
Task A5: complete (commits d94c7f9..75ae3b9, tests: cargo test --test functions → test result: ok. 31 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.09s)
Task A6: Ruling: each pattern node is expanded alone through expand_in (a fuzzy literal's Fuzzy once); `terms` lists positive_weighted's terms with the leaf's Search::stats df (0 when stats reports none) — explain reports per node, the scan expands per Or — counts equal for a node's own expansion — none.
Task A6: Ruling: the test index adds one row of every t0..t299 to oracle::corpus(1000) so `t1*` has exactly 111 terms (corpus alone may miss rare ones) — none.
Task A6: complete (commits 75ae3b9..6485946, tests: cargo test --test functions → test result: ok. 35 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s)
Task A7: Ruling: engine gains `placed_tokens` (highlight.rs; pub use) — tokenize needs field_tokens' positions with byte ranges and no stacking cap; place() shares its loop — none.
Task A7: Ruling: R14's analysis_from_args takes (&str, Option<String>) pairs; option errors keep CREATE INDEX's wording ("index option \"stemmer\"", HINT naming an opclass clause) — one resolution path, as R14 wants — cosmetic for function calls.
Task A7: Ruling: a jsonb path no row has had yet is field-unknown (the descriptor has no field for it) — its analysis would be the jsonb columns' shared one; refusing says what is true of the index — low.
Task A7: Ruling: `path` without `field` resolves on the index's only jsonb column (field-ambiguous with several); a path's full name (`meta #>> '{k}'`, Analysis's naming) is accepted as `field` — convenience, both exact.
Task A7: Ruling: under RLS a jsonb column counts as one field candidate whatever its paths (the ambiguity answer says nothing of paths) and paths can't be picked without naming, which is refused — R38.
Task A7: Ruling: require_select maps an expression column to table-level SELECT (no column privilege names it) — Analysis's check_select does the same — none.
Task A7: Ruling: field/path given to tokenize without an index raises field-unknown — no silent ignore — none.
Task A7: Ruling: NULL document gives no rows; `search` NULL is false; a NULL path element is refused (field-unknown) — none.
Task A7: note: diag_tests' `fields()` helper can't be called by two roles in one test (pg_temp.diag is the first caller's); functions_tests has `fields_as(role, sql)`.
Task A7: complete (commits 6485946..bb05743, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 329 filtered out; finished in 4.76s)
Security review (coordinator, after A7), both Important, fixed test-first:
- Fix 1: resolve_field built the field list (naming discovered jsonb paths) before any privilege check. Now `paths_hidden` decides first (RLS, or no SELECT on the jsonb columns), `listed` shows each jsonb column as one hidden entry ("hidden: row-level security" / "hidden: needs SELECT on the column"), and naming a path without SELECT on its column is permission-denied before any lookup — field_errors_hide_paths_without_select RED→GREEN.
- Fix 2: tokenize collected every token unbounded. `placed_tokens` now reads the prefix highlights read (STACKED_TOKENS / stack_width for a stacking analyzer), tokenize raises highlight-truncated (DETAIL "...were tokenized") once per statement when cut, and checks for interrupts every 4,096 tokens — tokenize_stacked_is_capped RED→GREEN. Rows are still collected in a Vec (bounded: ~2^20 for stacking analyzers, the document's tokens otherwise); streaming would need an iterator API over the analyzer's callback.
Ruling: this brings A8's NOTICE machinery (Diag::notice R30, hooks R10) forward into the fix commit; A8 tests it — none.
Ruling: tokenize past the cap returns the prefix's tokens with a NOTICE (the highlighters' behaviour), not an error — a caller sees what was read and why — low.
Task A8: Ruling: the NOTICE's message is "a document was highlighted only in part" (tokenize: "tokenized"), SQLSTATE 01000; the spec gives DETAIL and HINT only — cosmetic.
Task A8: Ruling: highlight_ansi wraps greedily at whitespace runs (a run at a break becomes one "\n"; a run holding a newline resets the line; a mark joins the words it spans into one unit; a unit longer than wrap_to stands on its own line) — the spec leaves the algorithm to the builder — cosmetic.
Task A8: Ruling: highlight(text[]) skips NULL elements when placing (as the index does) and returns them NULL — none.
Task A8: Ruling: the SQL `highlight(text[])` is the Rust fn `highlight_elements` (pgrx's `<fn>_wrapper` symbol of `highlight_array` collided with the pg_test of that name) — none.
Task A8: TAP t/034 (pg18, installed with injection_points): 8/8 ok. pg17 functions_tests 21/21.
Task A8: complete (commits 770fee8..a6770a4, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 329 filtered out; finished in 10.42s)
Task A9: Ruling: the support function is a pgrx `#[pg_extern] fn bitbm25_highlight_support(internal) -> internal` (as Lead's score_support), attached by a DO loop over pg_proc in the existing `bitbm25_privileges` finalize block (pgrx allows one finalize) — none.
Task A9: Ruling: `test_fn_bindings(sql, types text[])` takes type names (resolved with ::regtype) instead of regtype[] — pgrx maps no regtype — none.
Task A9: Ruling: decisions print right sides as text constants, `$n`, `alias.column` (`^k` for an outer level) — R29's "deparsed" — none.
Task A9: Ruling: a document that is an expression over a subquery's or CTE's columns (not one column) stays unbound; only plain columns translate through target lists — needs `query =>` there — low.
Task A9: Ruling: for a document that is an outer reference inside a subquery, outer-join quals there don't count (only WHERE, inner and semi joins) — conservative: unbound rather than a wrong mark — low.
Task A9: Ruling: right sides holding aggregates, window functions, SubLinks, SubPlans, grouping functions or PlaceHolderVars are skipped (can't be copied to the call) — low.
Task A9: Ruling: two bound right sides equal by `equal()` are one query — none.
Task A9: Ruling: a bound jsonb path no row has had at execution uses the jsonb sub-fields' shared settings; a field gone from the index (dropped and recreated with the same oid is impossible; altered layout) raises field-unknown asking to rerun — none.
Task A9: all "run" places of the plan ran under 0b (plain, GROUP BY, HAVING, inner JOIN ON, nullable side, FROM subquery, MATERIALIZED CTE, UPDATE RETURNING, EXISTS semi-join, $1, outer Var at the call level); none became decision-only. The outer-Var run case adds author (2, 'apple') — 'apple grower' as TINQL needs both words.
Task A9: plain_plan_unchanged golden captured on this branch (part A changes nothing on that path; checked against W2 at A15).
Task A9: complete (commits a6770a4..4e4c965, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 33 passed; 0 failed; 0 ignored; 0 measured; 329 filtered out; finished in 8.97s)
Task A10: Ruling: snippet_positions (and its twin) are declared with hand-written SQL returning int[] (a two-dimensional int4 array built with construct_md_array, returned through pgrx's AnyArray) — pgrx has no Vec<Vec<i32>> return — none.
Task A10: Ruling: the bound df cache lives in the call site (fn_extra, per execution), so each statement reads df afresh; df comes from Search::in_schema over open_view's parts (pending included) for terms not yet cached — R31's generation key is implied by the per-execution site — none.
Task A10: Ruling: snippet_positions merges overlapping raw marks (Tantivy's rule) before offset/limit — the spec's "the marks' byte ranges" of snippets' marks — low.
Task A10: Ruling: `_bound` twins now take one owned `Bound` (queries, index, attno, path) — pgrx Array's invariance over its lifetime blocked passing borrowed arrays through a tuple — none.
Task A10: TDD note: implementation preceded the first test run (green at once); RED verified by mutation (bound df ignored: snippet_bound_uses_df FAILED). pg17 functions_tests green.
Task A10: complete (commits 4e4c965..4295dd8, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 40 passed; 0 failed; 0 ignored; 0 measured; 329 filtered out; finished in 10.77s)
Task A11: Ruling: explain_query_text is an extension_sql! LANGUAGE sql function (`requires = [explain_query]`), as R27 says — none.
Task A11: Ruling: explain_query's `field` key is Analysis's field name (`body`, `meta #>> '{k}'`); `position_gaps` printed lower-case — cosmetic.
Task A11: Ruling: ERROR_PAGES is a generated `include_str!` table in inspect.rs; `explain_error_pages` (a plain #[test]) fails when a page is added without a row — none.
Task A11: TDD note: implementation preceded the first run; all seven A11 tests and rls_hides_explain_query_statistics green at once (the RLS half of rls_hides_paths_and_terms is its own test here).
Security review 2 (coordinator, during A11), Important, fixed test-first: bound snippets scored fragments with the index's df, which counts rows row-level security hides, so the fragment chosen could reveal hidden rows' df. Ruling (the dispatcher's): a bound site whose caller RLS restricts scores as standalone (df = 1 per term), decided once when the site is prepared (`Prepared::uses_df`) — snippet_rls_scores_without_df RED→GREEN. Other df paths in part A: highlights and tokenize read no df; explain_query hides df under RLS (R38); index_info (A12) hides jsonb paths.
Ruling (the dispatcher's): score() and ==> ranking keep whole-index statistics (df, avglen) that include RLS-hidden rows, as other Postgres search indexes do — documented in pg/README.md's notes, not changed.
Task A11: complete (commits 4295dd8..b720440, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 48 passed; 0 failed; 0 ignored; 0 measured; 329 filtered out; finished in 7.49s)
Task A12: Ruling: verify and cache_bytes on regclass also require SELECT (the spec's "All take regclass .. require SELECT"); EXECUTE stays revoked from PUBLIC; cache_bytes is VOLATILE PARALLEL UNSAFE (the spec's table; 0b had parallel_safe) — none.
Task A12: Ruling: index_info's `metapage` reports claims, the bytes used and the page's capacity (bytes; claims have no fixed count); `formats.segment` is the highest format among segments; `options.stored` is pg_class.reloptions plus each column's attoptions; `options.built` the descriptor's tuning/indexes_every_row/order option — cosmetic.
Task A12: Ruling: index_info's counts (segments' rows, excluded, pending rows) stay visible under RLS (like pg_class.reltuples); only jsonb paths are hidden (R38) — low.
Task A12: Ruling: index_info maps the first 64 segments' cache files to read their schema identity (SegmentEntry doesn't hold it) — an inspection call may map files — low.
Task A12: Ruling: index_info_matches_counters runs VACUUM's index side through `vacuum::bulk_delete` (as vacuum_tests do: a pg_test is one transaction); index_info_caps_segments makes >64 segments with 16,000 rows at max_mutable_segment_size 131072 — none.
Task A12: DEFERRED for Covering: index_info_caps_lists' jsonb half (MAX_JSON_PATHS = 1000) and column kinds beyond W2's.
Task A12: verify_regclass flips the segment's own cache file (segment_path), not the first file of the directory (a rolled-back test's index can leave files under a reused relfilenode).
Task A12: full `cargo pgrx test pg18` 385/385 after the fix; isolation 8/8 and TAP (t/001-034, 030 skipped without LEAD_PORT) PASS on pg18.
Task A12: complete (commits b720440..1f62f3c, tests: true → (no output))
Task A12/A13/A14: note: commit 1f62f3c (A12) also carries A13's pages, llms.txt, SKILL.md and the README "Functions" section, and A14's t/033 (staged together by `git add pg`); A13's test lands next.
Task A13: Ruling: pg/README.md gains a "## Functions" section and verify's new signature (needed by llms.txt's README listing and the coordinator's security note) — the plan's A13 file list doesn't name README — none.
Task A13: Ruling: internal functions (`*_bound`, `score_bound`, `leaf`, `test_*`) are named on internal.md (test_* as a pattern); `llms.txt` lists README sections by heading, every function page, every error page (summaries from docs/errors/README.md) and SKILL.md — none.
Task A13: RED by mutation: a function page dropped from llms.txt fails every_function_has_page ("llms.txt doesn't list snippets").
Task A13: complete (commits 1f62f3c..860876f, tests: sh -c 'cd pg && cargo pgrx test pg18 every_function_has_page' → test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 385 filtered out; finished in 5.36s)
Task A14: t/033_lead_functions.pl written (in 1f62f3c; perl -c clean; skips without LEAD_PORT, as 030 does). NOT RUN: Lead runs in Docker (scripts/lead-fixtures.sh, planetscale/lead:1.0.6-pg18) and the Docker daemon is down on this machine; starting Docker Desktop (an 8 GB VM) is left to the user (memory: the laptop goes down under swap). So "fix our side toward Lead" is open: labels, rendering, tokenize and maybe_quote equality against Lead are unverified.
Task A14: Ruling: the Lead tables use position_gaps 'preserve' (R34: TIN's standalone default, so bound and Lead's highlights place alike); highlights compare the first 200 matches per query and table, with default tags and with both placeholders; tokenize compares 12 option sets over 500 texts; maybe_quote ~200 words without the empty one (R33) — none.
Task A14: complete (test written; run deferred to a session with LEAD_PORT)

## Merge notes (for the agent merging part A with Query shape; A16 step 3)
- Query::AtLeast arms to add (no wildcard arms in these matches): src/highlight.rs `Walk::query` (mark every kid, as Or), `Row::slot_tokens` (not a slot query: no positions), and in its tests `brute_marks`' `walk` (as Or); src/explain.rs `prec` (PRIMARY: renders `AT LEAST n OF [..]`), `query` (render), `node` (kind "at_least", kids), `patterns` and `expansion_terms` (recurse kids).
- tinql::parse's signature change (ruling 25: returns the weighting): call sites pg/src/functions.rs `parse_or_raise`, pg/src/inspect.rs `explain_query`, pg/src/functions_tests.rs `explain_query_syntax_error_is_data`.
- Pages for Query shape's functions and GUCs (`alias`, `match_bound`, `disjunction_max`, ...) in pg/docs/functions/ and lines in pg/docs/llms.txt (every_function_has_page fails otherwise; match_bound may go on internal.md, which then must name it).
- Its error pages: a row each in pg/src/inspect.rs `ERROR_PAGES` (explain_error_pages) and in llms.txt (every_function_has_page checks every page is listed).
- plain_plan_unchanged's golden (pg/src/functions_tests.rs PLAIN_PLAN) re-pinned if Query shape changes the plain plan's EXPLAIN text.
- The support function already reads `bitbm25.disjunction_max(boolean[], real)` by name and `==> ANY (array)` (ScalarArrayOpExpr useOr); resolve_field doesn't know `bitbm25.alias` names yet (B0's highlight_alias_field).
- Query shape's ruling 26 binds `==>` to match_bound in set_rel_pathlist, after expression preprocessing, so the support function never meets match_bound (R17); if that order changes, `Search::expr` needs a match_bound arm.

## Final review (fresh Opus reviewer, read-only, base 6dd8b3c..3461ab2): NOT READY, 2 Critical, 4 Important, 11 Minor
Before the review the suites were green: engine `cargo test` 360, `--features oracle` 360, pg18 386, pg17 385, isolation 8/8 + TAP PASS on 17 (and on 18 at A12).
Final: fixed C1 (bound right sides lost their implicit casts: a `name` Const went into the text[] array; a bus error that restarts the server, from `body ==> 'postgres'::name`) — right sides now keep their casts (join aliases/group Vars expanded, nulling cleared, coerced to text if not text); the test-only `describe` prints Consts through their type's output function — review_bound_right_side_keeps_casts RED (bus error)→GREEN.
Final: fixed C2 (translation through a set operation's or a data-modifying CTE's target list bound the document to another column's field and query) — a non-SELECT or setop query stops the translation (unbound) — review_setops_and_dml_ctes_unbound RED→GREEN.
Final: fixed I1 (CTE levels: a CTE referenced from an unflattened subquery panicked on `roots[1]`; a CTE chain was left unbound) — query places are now `Loc { anc, lift }`: each query's ancestors and, per ancestor, its level above the call when the call is inside it; CTE owners by `ctelevelsup` along ancestors; right-side Vars lifted only to queries the call is inside — review_cte_levels RED (panic / unbound)→GREEN.
Final: fixed I2 (previous executor/utility hooks were called as raw pointers: an ERROR longjmped over `nested()`'s finally, leaving the nesting level up, so the NOTICE stopped after the first failing utility statement) — every prev hook call goes through `pg_guard_ffi_boundary` — t/034 "and so does the one after it" RED (not ok 11)→GREEN.
Final: fixed I3 (bound twins checked SELECT as the session user: reading through a view failed with permission-denied) — highlight twins check nothing (they read only the analysis; the executor checked the statement's tables, through a view as its owner); snippets score with df only when the caller may SELECT the field and RLS doesn't restrict it — review_bound_through_view RED (permission denied for table docs)→GREEN.
Final: fixed I4 (explain_query's expansion counts under RLS reveal hidden rows' terms) — `count` is null under RLS — rls_hides_explain_query_statistics extended, RED→GREEN.
Final: fixed M4, re-graded Important (a partitioned table's bitbm25 index is relkind 'I': every highlight on a partitioned table, explicit query too, bound to it and failed with not-a-bitbm25-index) — find_index skips non-RELKIND_INDEX indexes; an explicit query stays standalone, a NULL one is highlight-no-query — review_partitioned_index_skipped RED→GREEN.
Final: found in 0b (foundation), not this piece's: `SELECT body FROM <view over a bitbm25-indexed table> WHERE id = 1` fails planning with "bogus varno: 2" (pred.rs `deparse` uses deparse_context_for, a one-relation context, for a rel whose relid isn't 1). Reported; the view test avoids a WHERE.
Final: minor (deferred): M1 R17 availability is checked only for Vars of the `==>`'s own level; a SubLink's Var lifted to the call from a nullable/semi-inner relation can make setrefs raise a planner ERROR.
Final: minor (deferred): M2 SubLink polarity ignores subLinkType (`<> ALL (... ==> q)` counts as positive; rows that don't match q get no marks anyway).
Final: minor (deferred): M3 a jsonb sub-field document never matches an expression index on ((meta->>'k')): unbound, highlight-no-query.
Final: minor (deferred): M5 the index-settings key omits position_gaps and the first index by oid wins, not the scan's choice: two indexes on one column differing only in gaps could leave a returned row unmarked.
Final: minor (deferred): M6 highlight_ansi's wrap is O(units x marks) with no interrupt check.
Final: minor (deferred): M7 Rust-heap memory per highlighted/tokenized document is ~15-25x its bytes outside palloc accounting (as 0a's `words`).
Final: minor (deferred): M8 tests: no named raw-mark tests for the ENCLOSED BY / OVERLAPPING witnesses; Mark.parts/terms not property-checked against brute.
Final: minor (deferred): M9 an explicit `query => $1` that is NULL at run: bound, the document comes back unmarked (R20); unbound, highlight-no-query.
Final: minor (deferred): M10 Hidden::Privilege needs SELECT on every jsonb column to name any path.
Final: minor (deferred): M11 highlight_info also raises the NOTICE (R36 says it reports truncation in its data instead).
Final: Ruling: Lead equality unjudged (t/033 never ran) — stands as ledgered at A14: needs Docker/LEAD_PORT — labels/tokenize/maybe_quote could differ from Lead until run.
Final: Ruling: RETURNING/MERGE/ON CONFLICT places bound as spec step 2 mandates — the spec's places — none.
Final: Ruling: OR'd `==>`s and parts that mark without matching alone — spec ("combined with OR", every positive part marks) — none.
Final: Ruling: a witness span that fails to compile marks nothing — Lead's behaviour — low.
Final: Ruling: R28 (matched tokens at interval ends) over the spec's "all tokens at the position" — the plan's reasoned ruling (anti-goal 1) — low.
Final: Ruling: snippet events (a span interval one event; phrase words marked only inside intervals, where pg_search marks every term) — spec "Marks" and R7 — snippets can differ from pg_search on phrase queries.
Final: Ruling: score()/==> statistics include RLS-hidden rows; index_info counts visible under RLS — dispatcher's ruling and A12's — documented in the README.
Final: Ruling: index_info maps segment cache files — A12's ruling — low.
Final: Ruling: index-settings-conflict raised at planning for explicit-query calls — spec step 4 — none.
Final: Ruling: decision-only places 0b can't execute at W2 — R29 (all plan "run" places did run) — none.
Final: Ruling: double negation inside anti-join quals counts as positive — R17's polarity rules — low.
Final: Ruling: the gate (A15) not yet run — waits for the Covering merge (the dispatcher's baseline) — see A15.
Final: after the fix pass: pg18 `cargo pgrx test` 391/391, pg17 390/390, isolation 8/8 + TAP PASS on 18 and 17 (t/033 skipped without LEAD_PORT). Engine unchanged by the fix pass (360 + 360 with oracle, before it).
Security review 3 (coordinator, after the fix pass), fixed test-first: the `_bound` twins are SQL-callable by anyone with any index oid; after I3 dropped their SELECT check, bound_field reads the descriptor (and, through snippets, df) with no privilege check. Ruling (the dispatcher's, "fall back to standalone"): the index definition and field settings may be read (public via pg_get_indexdef); row-derived data (df, statistics, the discovered jsonb path list) only for a caller who may SELECT the field (column-level) and whom RLS doesn't restrict, decided once per call site (`trusted` in `bound`); an untrusted path resolves through the index-level jsonb settings without consulting discovered paths; the rule is stated on docs/functions/internal.md.
- bound_twins_without_select_score_standalone: a role with no SELECT on the table calling snippet_bound / highlight_bound directly gets the standalone results; through a view, right marks and standalone scoring; the owner gets the df choice. It passed at once (the I3 fix already gated df on may_select); RED shown by mutation (df gated on RLS alone: FAILED, "<b>rare</b>" vs "<b>common</b>"). The path change is defence in depth (the outcome was already the same analysis either way).
- functions_tests 63/63 on pg18, 63 on pg17 after the change; every_function_has_page green.

## Merge of wave2 ed045fb (Covering a152663 + "residuals through a view" regression tests)
- Conflicts: src/lib.rs (pub use lines: ours + Covering's ArrayOp/RangeTest), pg/src/sql.rs (ours + Covering's window_value), pg/docs/errors/README.md (both sets of rows). No code conflict in part A's walks: Query gained no variant.
- Integration: inspect.rs ERROR_PAGES regenerated (63 pages: Covering's agg-memory-exceeded, array-shape-unsupported, facet-top-invalid, facet-type-unsupported, json-path-not-indexed, numrange-too-wide, pushed-expression-error); docs/functions/facet.md written; internal.md names facet_transfn, facet_finalfn, window_value, and every_function_has_page treats a name internal.md lists as internal; llms.txt regenerated (numrange-unsupported has a page but no README row: summary written by hand).
- Deferred Covering cases finished: index_info_caps_json_paths_and_lists_kinds (1,100 distinct keys: json_paths.count == MAX_JSON_PATHS == 1000, first 1000; numeric and range columns listed with their kinds) — green.
- The 0b "bogus varno" planner bug I found arrives fixed with this merge (coordinator: e1707d1).
Merged branch fc084d6 suites: engine `cargo test` 408/408, `--features oracle` 408/408, `cargo pgrx test` pg18 425/425, pg17 424/424, isolation 9/9 + TAP PASS on 18 and 17 (t/033 skipped: no LEAD_PORT).
Task A15: baseline ed045fb (wave2 with Covering a152663; Covering's second merge had not landed), head fc084d6.

## A15 gate (baseline wave2 ed045fb = W2 + Covering a152663; head fc084d6). Script /Volumes/ExternalData/gate-fn/gate.sh, outputs there.
Engine (bench/det ab.py, fixed seeds, no ASLR; 250k-doc gate segment; segment open subtracted). The first pass ran one pass per workload (60-150M instructions against a ~2G-instruction open with +-1.5% noise: pairs spread +-10%, unjudgeable); re-run with REPS=60 (engine-reps.sh), 6 pairs each:
| workload | B/A median | verdict (<= 1.010) |
| or/top10 | 1.0002 | pass |
| or/count | 1.0027 | pass |
| and/top10 | 1.0005 | pass |
| and/count | 1.0001 | pass |
| phrase/top10 | 1.0002 | pass |
| phrase/count | 1.0002 | pass |
| build 250k (<= 1.03) | 1.0005 | pass |
Extension (Query shape's single-user procedure: two copies of the release 18.7, `cargo pgrx install --release` of base and head, 100k Wikipedia docs, every file first through psql ON_ERROR_STOP, `STDIN=<wl>.sql postgres --single`, open file subtracted), 6 pairs:
| workload | B/A median | verdict |
| top10-or | 0.9980 | pass (<= 1.010) |
| top10-and | 1.0115, then 0.9987 (8 pairs), 1.0009, 0.9987 | pass: in the first run every base count sat in a lower mode (633-639M vs 638-641M in every later run, both sides); three reruns agree |
| count-or | 1.0006 | pass |
| count-and | 0.9993 | pass |
| plan-top10-or | 1.0000 | pass (<= 1.010) |
| plan-top10-and | 1.0000 | pass |
| plan-count-or | 0.9989 | pass |
| plan-count-and | 1.0020 | pass |
| build (REINDEX 100k, <= 1.03) | 1.0006 | pass |
Task A15: Ruling: the extension gate's tables are one clean 100k Wikipedia table (no churned copy, no two-field/sparse tables) — part A edits no default path; Query shape's fuller tables are its Task 22's — low.
Task A15: Ruling: the engine query workloads are judged on the REPS=60 rerun (the plan's command with one pass can't resolve 1% under the subtracted open) — none.
Spec's added workloads (bench/functions.py timed; release server 28900 under bench.lock, head installed; db fn_gate, 250k Wikipedia docs (avg 1,458 bytes), positions on; 50 OR + 50 AND queries; 10 s each), reported against our default top 10 (not judged):
| workload | 1 client qps (x top 10) | 8 clients qps (x top 10) |
| top 10 | 14,396 (1.000) | 21,482 (1.000) |
| + snippet(body) | 845 (0.059) | 4,127 (0.192) |
| + snippets(body, max_num_chars => 50) | 801 (0.056) | 3,964 (0.185) |
| + highlight(body) (bound) | 970 (0.067) | 4,980 (0.232) |
| + highlight_ansi(body, 80) | 834 (0.058) | 4,293 (0.200) |
| tokenize of a 10 kB text | 3,102 (0.215) | 19,168 (0.892) |
pg_search counterparts are defined in bench/functions.py (PG_SEARCH) for the per-wave gate (ParadeDB isn't on the release server). The fn_gate database is left on the release server (drop it when convenient).
Task A15: complete (judged: all pass)
Task A16: complete (fresh Opus review; fix pass C1, C2, I1-I4, M4; security fix 3; merge notes; suites green on fc084d6; gate 040987f)

# Part B (branch piece-functions-b from wave3 7df4e28 = W3a: wave2 ed045fb + piece-functions c62a285 + Query shape part 1 56cb611)
Bench: open-search-bench fnb-bench from wave3-bench 049cda4. B10's gate baseline: W3a 7df4e28. pgrx home pgrx-an (PGPORT 29218/29217), as part A.
Task B0: interfaces checked against W3a:
- Query shape: `Query::AtLeast { min, kids }` (query.rs), `Query::pinned_terms(&self) -> HashSet<&str>` (pub), `Query::parse_tin_leaf(..) -> io::Result<(Query, Weighting)>` (pub), `Query::positive_weighted` additive (foundation rev 5); `bitbm25.alias(anyelement, text)`, `bitbm25.match_bound(text, text, oid, int2)` (+ text[] form), `bitbm25.disjunction_max(boolean[], real)` in scan/shape.rs. `tinql::parse(field, text) -> (Query, Weighting)`, `tinql::parse_element`.
- 0b as Query shape left it: `bind_scores(root, rel) -> Vec<i64>` (plan.rs; called from set_rel_pathlist and join_only_paths), `is_score_of(e, rel)` (also read by agg.rs's collect_order), `Private { index, mode, keys, key_names, k, scores, scan_key, agg_note, tree, sources }` with hand-written `encode`/`decode`, `Inner` (`above`, `last`, `slot`, `evaluate_leaf`, plus `truths`/`engine_idx` per tree leaf), `score_bound`, `score_function()` (mod.rs, `LookupFuncName(bitbm25.score, [tid])`, cached per (am, user)). `plan_custom_path` sets custom_exprs to the tree's exprs.
- Query shape's plan: multi-index leaves run as one matcher path (`multi_path`, `Private.sources`); part 2 (multi.rs/multi_exec.rs) is in progress on piece-query-shape and merges after this piece.
- `Search::with_contributions`/`Cursor::contributions` exist (per-leaf contributions, query shape ruling 7).
- explain_query's `"constant": c` (merger's ruling) fits B7: B7 adds `syntax`, `words`, `terms[].pinned` beside it.
Task B0: Ruling: `resolve_field` names a `bitbm25.alias(col, 'name')` index column by its alias name (`column_name` reads the index expression), and field lists show it so (DETAIL "body, plain") — the spec's `tokenize(.., field => 'plain')`; synonyms.rs (Analysis's `field_names`) untouched, its names overridden for base fields in `listed` — none.
Task B0: complete (commits 7df4e28..eb7fc95, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 71 passed; 0 failed; 0 ignored; 0 measured; 407 filtered out; finished in 12.54s)
Task B1: RED: tests/functions.rs `without_scoring` module failed to compile (no method). GREEN after the method.
Task B1: Ruling: `without_scoring` returns the general path's plan of the search's whole predicate (the `alt` plan: leaves numbered as `Cursor::leaves`), dropped terms at weight 0, `upper` recomputed by `plan_range` (check_ext's composition lifted out of check_ext, which now calls it); nothing dropped returns the search unchanged (so `dense_ratio > 1` without stop words scores bit for bit as the default) — none.
Task B1: Ruling: `without_scoring_drops_terms` compares with the t2-only search within the score contract's 1e-5 relative, not bit for bit: the dropped search runs on the general path (f64 accumulation), the one-term search on the fast path (f32 folded weights) — none (the plan's "equals" read as the contract's).
Task B1: complete (commits eb7fc95..abac7c9, tests: cargo test --test functions → test result: ok. 41 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s)
Task B2: TDD note: rescore.rs written with its tests; all six green at the first run; RED shown by mutation (the k1 override ignored: rescore_equals_oracle and k1_only_keeps_each_b FAILED).
Task B2: Ruling: `Rescore::new(search: &Search, schema, policy, pinned)` takes the scan's Search instead of `pred` + `CollectionStats`: the leaves are the search's general-path plan (patterns expanded by the engine's own `expand_in`, numbered as `Cursor::leaves`), and the statistics are read from the same parts (N_f, total length, each scored and edit term's df), which is what the spec's statistics-only Search would report — none (the host builds no second search).
Task B2: Ruling: `Policy { dense_ratio, stop_words, edit: Option<TermEdit::{Add, Replace}(Vec<String>)> }`: edit texts raw, analyzed per scored field with its index analyzer inside Rescore (the plan's `add` flag + per-field `edits` map) — none.
Task B2: Ruling: `score`/`explain` return `io::Result` (k1 ∈ [0, 10000], b ∈ [0, 1] refused as `value-out-of-range`; also `pub fn check_params`), `Rescore::elided(field, term)` is the driving policy's drop set, `weights()` is score_inspect's list — none.
Task B2: Ruling: pinning holds per field (the union of its leaves' `pinned_terms`), so the driving policy's per-(field, term) `without_scoring` and rescore agree; TIN's pinned set is group-wide — low (a term pinned in one leaf and not another on the same field is pinned in both).
Task B2: Ruling: a stop word is elided even when pinned and is never added (spec: "never re-add a stop word"); under term_replace a constant-scored (`^=c`) leaf keeps its constant (it scores no term) — low.
Task B2: Ruling: explain lists every leaf (truth; a TRUE leaf's terms, absent ones with tf 0), pseudo-leaves with `leaf: None`, `taken` under dis-max; its top `sum` is the score's own single accumulator (so `value == sum as f32` exactly); a leaf's `sum` is its own contributions — none.
Task B2: complete (commits abac7c9..5a24d6d, tests: cargo test --features oracle --lib rescore:: → test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 186 filtered out; finished in 2.99s)
Task B3: RED: score_stop_words_parsed / plain_score_unaffected failed with "index option score_stop_words is not supported yet"; GREEN after the option (own Raw field, ShareUpdateExclusiveLock, no check) and `options::score_stop_words` (comma split, trimmed, empties dropped, never analyzed). options_tests 75/75 (refuse_score_stop_words removed; option-unsupported.md's example now initial_segment_count).
Task B3: Ruling: the tests use `zebra`/`yak` where the plan says `the` — `the` is a stop word of the default analyzer (never indexed), so `the cat` could not test anything — cost if wrong: none (same shape of test).
Task B3: Ruling: score_stop_words_alter_without_reindex is `#[ignore]`d until B6 (pgrx 0.20 forwards `#[ignore]`), so suites between B3 and B6 stay green — cost if wrong: B6 must remove the attribute.
Task B3: complete (commits 5a24d6d..85a1b82, tests: sh -c 'cd pg && cargo pgrx test pg18 score_stop_words' → test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 477 filtered out; finished in 5.06s)
Security-review fix (Lead, MEDIUM, during B4): `score_stop_words` didn't count toward CLAUSE_BYTES in `amoptions`'s check, so a huge list bloated the catalog row and every relcache/planner read. Fixed: it joins `others` beside `order_field`. score_stop_words_over_cap and score_stop_words_over_cap_alter RED (accepted) → GREEN ("index options of one clause hold 1648 bytes, more than 1536", option-invalid, the over-cap `order_field` error, pinned by order_field_over_cap); options_tests 78/78, score_stop_words 4 + 1 ignored.
Security-review fix: Ruling: no separate term-count limit — the 1536-byte clause cap bounds the list at ~768 one-byte terms, and the list is read once per scan (Rescore::new), so a second validator and page add nothing — cost if wrong: a later cheaper cap would need its own error page.
Task B4: RED: score_signature failed (no six-argument score); diag engine_ids_mapped failed ("score-option-conflict unmapped": B2's rescore id, mapped here to score-option-conflict 22023). GREEN: score_signature; full pg18 482/484 + 1 ignored with every_error_id_has_page failing only on docs/errors/README.md's index (rows added), then diag_tests 6/6 and every_function_has_page 1/1.
Task B4: Ruling: B4's interim refusals raise `not-supported-yet` through a pg-side `functions::not_supported_yet` (Diag id not-supported-yet, its page exists); pg had only the engine mapping of that id — cost if wrong: none (replaced in B5/B7/B8).
Task B4: Ruling: `score`'s `tid` is `Option` (the options make the function non-STRICT, as pgrx declares a function with any Option argument); a NULL tid returns NULL as the STRICT one-argument score did — cost if wrong: none.
Task B4: Ruling: the stubs of max_score, explain_score and the bound twins call 0b's `exec::score`, which raises score-without-search (no scan) or score-unbound — cost if wrong: none (bodies in B5-B7).
Task B4: Ruling: more_like_this's options are all `Option` (NULL handled in B8: NULL max = no bound, boost_factor NULL = no boosts, others refused or defaulted there) — low.
Task B4: docs: score.md rewritten for the options; max_score, explain_score, score_inspect, more_like_this pages; internal.md (score_variant_bound, max_score_bound, explain_score_bound); llms.txt (4 functions, 6 errors); errors/README.md index; README Functions bullets and the score_stop_words option row.
Task B4: planning ratio (Lead decision 2), bench/det EXPLAIN ×100 of 50 queries, W3a 7df4e28 vs 8cd1d2f (one six-argument score with five defaults): plan-top10-or 1.1122, plan-top10-and 1.1116, plan-count-or 1.0012, plan-count-and 1.0014. Over +1.0%: Postgres expands the defaults (proargdefaults through stringToNode) when it parses and when it plans every score call, and a top 10 has one. Fallback applied: `score(tid)` (STRICT, W3a's oid and binding untouched) beside `score(tid, dense_ratio real, k1/b/term_add/term_replace DEFAULT NULL)`; the two arities never overlap. score_signature GREEN (both forms; pronargdefaults 4). The fallback's ratio is measured next (plan-b4.sh) and at B10.
Task B4: Ruling: with dense_ratio required, `score(ctid, k1 => 2)` is written `score(ctid, dense_ratio => NULL, k1 => 2)` (docs/functions/score.md says so and why); the plan's B5/B6/B9/B10 tests and workloads that write `k1 =>` alone add `dense_ratio => NULL` — cost if wrong: a TIN-style call without dense_ratio fails to resolve ("function does not exist"), loud.
Task B4: complete (commits 85a1b82..8fe6e69, tests: sh -c 'cd pg && cargo pgrx test pg18 score_signature' → test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 483 filtered out; finished in 9.67s)
Task B4: planning ratio after the fallback (W3a 7df4e28 vs 8fe6e69, plan-b4.sh, 6 reps): plan-top10-or 1.0008, plan-top10-and 1.0010, plan-count-or 0.9987, plan-count-and 1.0026 — all within +1.0%.
Task B5: RED (impl set aside, tests at 8fe6e69): all 8 failed for the right reasons — default_score_unchanged "0 golden rows" (BITBM25_PIN wrote gold-setup.sql/gold-queries.sql), own_k1/bind_max/policy_drives plans unbound, the error tests "score-unbound" instead of their ids. Golden pinned at W3a 7df4e28 (gate-fn pg-base release install, psql -At -F tab): 1921 rows over 197 queries with hits. GREEN: functions_tests 82/82 + 1 ignored after one test fix (a doubled dense_ratio in score_option_out_of_range's in-domain line).
Task B5: Ruling: a variant's options are stored in `Private.scores` (a new `scan/variants.rs`: `Scores {keys, policies, variants}`, `Variant` of `Opt<T> {Null, Value(T), Param(i32)}`), constants by value and parameters by their PARAM_EXTERN id, not as `custom_exprs` indexes; no `plan_custom_path` change — options are Consts or external Params only (spec), so there is nothing for setrefs to fix up and the scan reads a Param's value from the estate's ParamListInfo at start — cost if wrong: a Param kind setrefs would rewrite (none is accepted: anything but Const/PARAM_EXTERN raises score-option-not-constant).
Task B5: Ruling: `Private.scores: Vec<i64>` became `Scores` (keys plus policies and variants); agg.rs reads `scores.keys` — cost if wrong: none (same encoding of the keys first).
Task B5: Ruling: a driving-policy call with the fields' own k1/b binds `score_bound(tid, K)` (the scan's score is that policy's), so `is_score_of` and the count/aggregate paths are unchanged rather than taught a variant — cost if wrong: none (the spec's "is_score_of accepts that variant's bound call" holds by construction).
Task B5: Ruling: planning a relation again (its calls already bound, options gone from the tree) recalls its Scores from a per-backend registry by K (latest 1024 keys; a plain binding isn't recorded, it needs nothing back) — cost if wrong: a re-plan of a key older than 1024 later bindings loses its variants and its calls raise score-unbound (loud).
Task B5: Ruling: options and explain_score on a multi-source scan (leaves on several indexes) are refused (`query-unsupported`): rescoring walks one index's Search — cost if wrong: those queries fail loudly; plain score and max_score still work there.
Task B5: Ruling: "own k1/b" is the one value every source-0 leaf's field has (a jsonb path leaf takes the json field's), NaN when they differ, so a constant equal to it is dropped only when it equals every scored field's (spec) — none.
Task B5: Ruling: a plain `score(ctid)` beside an options call counts as the default policy, so `score(ctid)` with `score(ctid, term_add => ..)` (or dense_ratio given) raises score-options-differ, as TIN refuses tin.score beside tin.full_score — cost if wrong: a query mixing the two must pick one policy (loud).
Task B5: complete (commits 8fe6e69..27fcdd4, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 82 passed; 0 failed; 1 ignored; 0 measured; 409 filtered out; finished in 15.27s)
Task B5: full pg18 suite on 27fcdd4's code: 491 passed, 1 ignored (B3's, first run in B6).
Task B6: RED: 10 of the 12 new tests failed for the right reasons (unelided scores "hit 1: id 215 scores 3.94, want 3.54", variants unbound, parameters unchecked, B3's alter test); max_score_null_without_candidate and new_functions_unbound passed before the implementation: the first pins that max_score is NULL only where nothing is returned, the second the stubs' score-unbound, kept by the real bodies. GREEN: functions_tests 94/94 (variant_above_sort_and_limit also asserts the Limit's Output computes the variant and the scan's doesn't).
Task B6: Ruling: parameters are read at scan start from the execution's ParamListInfo as ExecEvalParamExtern does (paramFetch or the array), not through custom_exprs (B5's ruling) — cost if wrong: none for external params (the only kind accepted).
Task B6: Ruling: with any policy, variant or max_score the scan takes the general Search path (never `plain`), so the policy's Rescore and without_scoring see the same Search; the default path is unchanged — cost if wrong: none (the plain path is an equivalent shortcut).
Task B6: Ruling: a single-index matcher scan (Mode::Matcher) under a non-default policy rescores its own score per row (its batches score unelided), and max_score there scores every candidate from a second Batches; several indexes: max_score only (planning refused the rest), its candidates by three-valued evaluation of the tree over the leaves (residuals TRUE) and a filter beside them refused loudly (`query-unsupported`), the matcher's sources not evaluating filters — cost if wrong: max_score over several indexes with a filter fails loudly.
Task B6: Ruling: max_score's visibility test is `table_index_fetch_tuple_check` (HOT chain, the scan's snapshot) for the best-first walk; the term-edit policy fetches each candidate and rescores it — none.
Task B6: Ruling: dense_ratio_above_one's stop-word half uses B3's `zebra` table: `the` is the default analyzer's stop word, so it never reaches the index — none.
Task B6: Ruling: max_score_null_without_candidate: max_score is evaluated for a returned row, which is a visible candidate under the same snapshot, so NULL (no candidate) is reachable only where nothing is returned; the test pins the zero-row and aggregate forms — cost if wrong: none.
Task B6: full suite cargo pgrx test pg18 → 503 passed, 0 failed (log fn-logs/b6-full.log)
Task B6: complete (commits 27fcdd4..d32fcbf, tests: sh -c 'cd pg && cargo pgrx test pg18 functions_tests' → test result: ok. 94 passed; 0 failed; 0 ignored; 0 measured; 409 filtered out; finished in 84.72s)
Security review 4 (Lead, during B7; MEDIUM x2, information disclosure under row-level security), fixed test-first:
- (1) max_score kept scores for rows the scan's quals reject: MaxFrom::Search (best-first arm checked heap visibility only; the term-edit arm fetched and rescored every candidate) and MaxFrom::Batches (candidate_truth took a Residual as TRUE). (2) The rescoring paths (compute_max's fetch→rescore_row→keep, and a matcher scan's own score under a policy in next()) evaluated index expressions on rows before their security quals.
- RED (pg18): max_score_skips_hidden_rows ("max_score 4.50715 against the returned rows' 2.2655551"), max_score_respects_residuals (same numbers, residual-rejected row 1), max_score_rescoring_reads_no_hidden_row (fn_seen ran on 'apple secret').
- Fix: every candidate is fetched as the scan fetches it and counted only if it passes the scan's quals (`Inner::counted`: the plan's qual order, security quals first, in its own ExprContext with the scan's current row saved/restored; a rescore runs only after they pass). candidate_truth is gone (a residual decides its rows). A matcher scan's policy score is rescored lazily (`resolve_own`, at the first reading or when the row is kept), so after the security quals. docs/functions/max_score.md says so (and how it differs from TIN).
- Ruling: a qual that reads max_score itself (`score(ctid) >= 0.5 * max_score(ctid)`) is the one qual max_score doesn't apply (`max_qual` drops quals calling max_score_bound; ExecInitQual over the rest) — it can't decide its own rows, and refusing would break the common relative-score filter — cost if wrong: such a query's max is over the rows passing the other quals (the natural reading). This supersedes spec call 7 ("max_score ignores heap-only quals") at the Lead's instruction; the spec text is the Lead's to amend.
- Finding (not fixed, reported): the matcher scan itself (Batches::fill) computes index values for every heap row to match them, before any qual: pre-existing in Query shape's matcher, the row path and max_score's Batches arm alike. Fixing needs the security quals carried apart into the plan and evaluated in fill before FormIndexDatum.
- GREEN: max_score_* 5/5 on pg18 and on pg17; full suite cargo pgrx test pg18 → 506 passed, 0 failed (fn-logs/sec-full.log).
Task B7: RED (implementation written before the tests; RED shown by running the tests against HEAD 8ebc8e3's stubs): explain_query_part_b (no `syntax`), explain_score_keys ("bitbm25.score can't find the scan it belongs to": the stub), score_inspect_policies ("not supported yet"). outline_spans was written with its module (no separate RED). GREEN: outline_spans; functions_tests 100/100; engine cargo test --lib 193/193; full suite pg18 509/509 (fn-logs/b7-full.log).
Task B7: Ruling: explain_score's `value` is the row's score (the scan's own when it is the policy's: the default or a driving policy, or a matcher's), `sum` the f64 reference; the two differ by an f32 ulp at most a few (the scan sums in f32; observed 1 ulp), so the test bounds |sum - value| by 4 f32 epsilons — the spec's "within f32 rounding" — cost if wrong: none beyond the documented ulp.
Task B7: Ruling: explain_score's documents are kept by TID for every row that passed the quals (as variants are), for calls above a Sort/Limit — memory per passing row, only when explain_score is called — cost if wrong: a large unlimited explain_score query holds one document per row.
Task B7: Ruling: under a policy, explain_score keeps B2's binding (V = the policy as a variant, k1/b NULL) and explains with the fields' own k1/b; the variant costs one rescore per kept row — cost if wrong: explain_score with a policy does one extra rescore per row.
Task B7: Ruling: explain_score's leaf `query` is the leaf's text as written (an ANY's elements joined " | "), `weighting` "bm25" or "constant" (with "constant"), `truth` true/false/null — the spec names the keys, not their forms — cost if wrong: a key's spelling.
Task B7: Ruling: outline words inside a phrase report their own tokens (the phrase analyzes its run together) and `phrase`, or `dropped` when they have none (they drop out of the phrase, not match-nothing); a pattern's or fuzzy term's tokens are its literal tokens; became is decided by the lowering itself (`Lower::word`) — cost if wrong: a word's `tokens` inside a multi-word phrase can differ from the run's joint analysis at word boundaries.
Task B7: Ruling: score_inspect hides nothing under row-level security: its weights and dense elision derive from df, which `score` already shows the same caller; SELECT on the column is checked (resolve_field) — cost if wrong: denseness of terms across hidden rows is visible (as score values already make it).
