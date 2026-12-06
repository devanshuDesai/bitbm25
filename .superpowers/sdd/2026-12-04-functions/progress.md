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
