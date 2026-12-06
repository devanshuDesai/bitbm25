# Piece 4: Functions — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** add TIN's and ParadeDB's presentation, inspection and per-query scoring functions to pg_bitbm25 as plain SQL functions:
- **Part A** (runs beside Query shape): `highlight`, `highlight_ansi`, `highlight_info`, `snippet`, `snippets`, `snippet_positions`, the planner support function that binds them to the statement's `==>`, `tokenize`, `maybe_quote`, `explain_query`, `index_info`, `verify`/`cache_bytes` on `regclass`, `explain_error`, `llms.txt` and the agent skill.
- **Part B** (after Query shape and part A merge): `score`'s scoring controls (`dense_ratio`, `k1`, `b`, `term_add`, `term_replace`), `max_score`, `explain_score`, `score_inspect`, the `score_stop_words` index option, `more_like_this`, and `explain_query`'s syntax, word and pinning sections.

**Architecture:**
- **Engine (`src/`).** Marks and fragments are pure functions of a row's text, the field's analysis and a lowered `Query`, in `src/highlight.rs`. `explain_query`'s statistics and expansions, TINQL rendering and quoting are in `src/explain.rs`. Part B adds `Search::without_scoring` and `src/rescore.rs`.
- **Extension (`pg/`).** Every declaration is in `pg/src/sql.rs`. Highlight, snippet and tokenize bodies and the support function are in `pg/src/functions.rs`; inspection is in `pg/src/inspect.rs`. A highlight call with no `query` is rewritten at planning (`SupportRequestSimplify`) into a `_bound` twin that carries the statement's `==>` texts and the index field, so execution never searches the plan.
- **Costs.** Nothing runs unless called. The support function runs only on calls to highlight and snippet functions. Part B's controls cost something only in statements that write them.

**Tech stack:** Rust; pgrx `=0.20.1`; Postgres 17 and 18; the bitbm25 engine (path dependency); Perl TAP; Python 3 (open-search-bench); `bench/det` for instruction counts.

**Spec:** `docs/superpowers/specs/2026-12-04-functions-design.md`, revision 6 ("the spec"). Read it whole before any task. Section names in quotes below are its sections. Read these too:
- `2026-12-03-parity-foundation-design.md`, revision 4 plus revision 5's weights ("the foundation");
- `2026-12-04-query-shape-design.md` ("Query shape"), for part B's boundary and the merge rules;
- `2026-12-04-execution-scale-design.md` §1, for the gates.

Where code and spec differ, the code wins for names. This plan names code as it stands at:
- `found-ext-0b` `348c6ff`, on `found-engine-0a` `1cb418b` (contract v2, wide numerics, additive term weights);
- `piece-query-language` `bb68a4c` (its pg half built: `tinql::parse`, `engine_mapping`);
- `piece-analysis` `eb77bb3`. Its Task 12 landed: `options::resolve`, `synonyms::field_names`, and `check_select`, which at `ece40c9` refuses jsonb readers under row-level security;
- `piece-covering` `e1707d1`.

Wave-2 branches still move. Task A0 checks every assumed interface against W2, not against these pins.

Query shape's plan (`2026-12-04-query-shape.md`) landed while this plan was in review. Its ruling 26 binds `==>` to `match_bound` in the planner hook (`set_rel_pathlist`), after expression preprocessing, so the highlight support function sees `==>` operators. Its ruling 25 makes `tinql::parse` return the weighting. Task B0 re-reads it against the merged code.

**Branches and worktrees:**
- Part A: branch `piece-functions` in `/Volumes/ExternalData/repos/bitbm25-fn`, cut from bitbm25 `main` at the wave-2 merge ("W2", the commit where Query language, Analysis and Covering have all merged).
- Part B: branch `piece-functions-b` in `/Volumes/ExternalData/repos/bitbm25-fn-b`, cut from `main` once Query shape **and** part A have merged ("W3a").
- open-search-bench: branch `fn-bench` in `/Volumes/ExternalData/repos/open-search-bench-fn`, cut from the open-search-bench commit holding wave 2's merged bench branches (`found-gate-0b`, `ql-bench`, Covering's).
- Never commit to `main` of either repository. Never push.

## Global Constraints

- **Environment.**
  - Shell: `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5 PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-fn`.
  - `pgrx-fn` is an APFS clone of `pgrx-ql`, made in Task A0 with `/bin/cp -cR` (no download). It uses `base_port = 29400` and `base_testing_port = 33400`, so servers are on 29417/29418 and tests on 33417/33418.
  - Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls` and `/bin/df`. Everything stays on `/Volumes/ExternalData`. No downloads.
- **Machine.**
  - 16 GB, and it falls over under swap. At most three code-running sessions machine-wide, and one `cargo pgrx test` at a time in this session.
  - Tests use small tables (≤ 50k rows).
  - The gate tasks (A15, B10) run with the other code-running sessions paused. Timing runs take `/Volumes/ExternalData/bench.lock` and use the release server at port 28900.
- **Test commands.**
  - Engine: `cargo test --lib highlight::`, `cargo test --lib explain::`, `cargo test --test functions`, `cargo test --features oracle --lib rescore::`.
  - Extension: `cd pg && cargo pgrx test pg18 <name>`, then `pg17`. TAP and isolation: `PGPORT=294$v ./check.sh $v` (0b's script).
  - Lead: `LEAD_PORT=<port> make installcheck PROVE_TESTS=t/033_lead_functions.pl`, with Lead started as `scripts/lead-fixtures.sh` shows.
- **Ownership.** A task edits only the files it lists. They are the spec's "File ownership", plus these departures, each a named addition:
  - R11: `src/tin/outline.rs` and one `mod` line in `src/tin.rs` (part B);
  - R14: one function in `pg/src/options.rs`, if Analysis lands none;
  - R30: `Diag::notice` in `pg/src/diag.rs`;
  - Task A12: `verify::verify`'s `deep` argument in `pg/src/verify.rs`;
  - Task B5: `plan_custom_path` in `pg/src/scan/plan.rs`.
  - **Part A owns** `src/highlight.rs`, `src/explain.rs` (new), `tests/functions.rs` (new), and one `mod`/`pub use` line each in `src/lib.rs` and `pg/src/lib.rs`.
  - In `pg/`, part A owns `src/sql.rs`, `src/functions.rs` (new), `src/inspect.rs` (new), `src/functions_tests.rs` (new), `t/033_lead_functions.pl` (new), `t/034_functions_notice.pl` (new, R10), `docs/llms.txt`, `docs/agent-skill/`, `docs/functions/` (new, R26), the pages of its ids and its rows in `src/diag.rs`.
  - In open-search-bench, part A owns its workload file `bench/functions.py` (new).
  - **Part B owns** `src/rescore.rs` (new) and `src/tin/outline.rs` (new, R11), and edits only the named functions listed in its tasks.
- **No wildcard arm** (`_ =>`, or a catch-all binding such as `pattern =>`) in a `match` this piece writes over `Query`, `Span` or `PosFilter`. A variant Query shape adds then fails to compile here, rather than being mishandled.
  - The wave-3 merge of part A with Query shape (the merging agent's job, from Task A16's merge notes) adds the arms for `Query::AtLeast`: in `highlight.rs`'s new walks (every kid marks, as `Or`) and in `explain.rs`'s `node`, `render` and `labels`. Query shape's own spec allows it only the `leaves()` arm in part A's files, so the merge, not Query shape, does this.
  - 0a's existing `leaves()` keeps its catch-all; this piece doesn't edit it.
- **Contract only.** `pg/` calls the engine's public API only. Engine code holds no Postgres concepts.
- **Errors.**
  - Every refusal goes through `diag::Diag`, with a real SQLSTATE, a HINT ending `See bitbm25 error <id>.` (appended by `Diag`), and a page `pg/docs/errors/<id>.md` with 0b's sections (`Message`, `SQLSTATE`, `Causes`, `Diagnose`, `Fix`, `Example`), listed in `docs/errors/README.md`.
  - NOTICEs (`highlight-truncated`, `mlt-terms-dropped`) also have pages.
  - Client text never carries row contents beyond what the function returns.
- **Speed.** The default `==>` scan, `bitbm25.score(ctid)`, builds and inserts cost what they cost at the branch point:
  - no new hook on the default path (R10's hooks install only after a truncation);
  - no new work in `bind_scores` beyond one comparison per bound call (part B).
- **Commits.** Messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-04-functions/progress.md` in the worktree records each task's commit, deviations, and each wave-2 or Query-shape interface found different from this plan.

## Review Focus

1. **Highlights mark exactly what produced the match** (spec anti-goal 1). This covers Lead's span rules (whole intervals; relations' witness queries with the other side first), stemmed and stacked words wrapped whole, `NOT` marking nothing, and `text[]` elements. Tests:
   - `marks_equal_brute` (Task A3), the property test against `highlight::brute`;
   - `before_marks_satisfying_side` (Task A2);
   - `lead_highlight_equal` (Task A14).
2. **The statement-query search** finds every `==>` in the places step 2 lists, and only those. It keeps two aliases of one CTE apart, follows `USING` columns, and finds nothing under `NOT`. Test: `bound_search_places` (Task A9), one case per place.
3. **No default-path cost**:
   - a plain statement's plan text is unchanged (`plain_plan_unchanged`, Task A9 and Task B5);
   - the hooks are absent until a truncation (`no_hooks_until_truncation`, Task A8);
   - default scores are bit-identical (`default_score_unchanged`, Task B5);
   - the gate (Tasks A15, B10).
4. **Snippets equal pg_search's text**: byte windows, overlap-only merges, Tantivy's tie rule, HTML-escaped fragments (R8). Test: `fragments_equal_tantivy_rule` (Task A5).
5. **Scoring controls never change the default score** (spec anti-goal 2), and a control's policy is one per relation. Tests: `default_score_unchanged`, `score_options_differ`, `own_k1_binds_plain_score` (Task B5).

## Interfaces assumed from wave 2

Each entry is checked in Task A0. One found different stops the task; the difference goes to the ledger and the dispatcher. The plan gets a refresh pass when wave 2 merges.

Query language (`piece-query-language`), engine (built, as named):
- `Query::{Span(Box<Span>), Unscored { inner, src }, Range { lower, upper }, AnyTerm}`.
- `span::{Span, PosFilter}` (`pub`).
- `Span::compile(&self, slot) -> io::Result<Prog>`, `Prog::intervals(&self, &mut Scratch, pos, len, extent, out)`, `Scratch: Default`. These are `pub(crate)`, which `src/highlight.rs` can reach.
- Lowering shapes this plan relies on:
  - a fuzzy literal `t~N` lowers to `Or[Term(t), Unscored { inner: Fuzzy { term: t, .. }, src }]` (`tin.rs:1118-1119`);
  - a non-prefix wildcard lowers to `Unscored { inner: Regex("(?s)…") }` (`tin.rs:1189`);
  - `NOT` exists only before `ENCLOSES`, `ENCLOSED BY` and `OVERLAPPING` (`tin.rs:711`).
- `span::brute` is `#[cfg(test)]` only (R6).
- `Query::matcher() -> io::Result<Matcher>`; `Matcher::matches_value(&self, &Analyzer, PositionGaps, TextValue) -> bool`.
- `Query::parse_tin_field(&Analyzer, PositionGaps, &str, &TinqlOptions)`; `TinqlOptions::for_field(&FieldSpec)`.
- `Query::pattern(&self) -> io::Result<Option<Pattern>>` and `Pattern::matches(&mut self, &[u8])`, both `pub(crate)`.
- `Query::matches(&self, &[String]) -> bool` (`pub(crate)`).
- `bitbm25::diagnostic(&io::Error) -> Option<&Diagnostic>`, with `Diagnostic::Refused { id, construct, span, values }`.

Query language, extension (being built; per its plan's Task 10):
- `crate::tinql::parse(field: &bitbm25::FieldSpec, text: &str) -> io::Result<bitbm25::Query>`, which sets `fuzzy_transpositions` from the GUC `bitbm25.fuzzy_transposition_cost`.
- The engine id `tinql-syntax-error` maps to our `query-syntax` in `diag.rs`'s `ENGINE_IDS`.

Analysis (`piece-analysis`), engine (built):
- `Analyzer::for_each_token(&self, &str, impl FnMut(&str, Range<usize>, u32))`, whose third argument is the position increment.
- `Analyzer::stacks()` (`pub`) and `Analyzer::stack_width()` (`pub(crate)`).
- `highlight.rs`'s `STACKED_TOKENS` (`1 << 20`) and `prefix(text, bytes)` (same file).
- `field_tokens(&Analyzer, PositionGaps, TextValue, impl FnMut(&str, u32))`.
- n-gram token byte ranges that overlap; stacked tokens with increment 0.

Analysis, extension (its Task 12, landed at `34a4751`):
- The text-field options and values of its spec's "Options" table.
- Their resolution: `options::resolve(p: &Picked, at: &Clause) -> Result<Analyzer, OptionError>`, over `Picked` (each option's value and level) and `Clause` (where it was written, for HINTs).
- It has no entry point for options given as arguments. Task A7 therefore adds one additive function to `options.rs` (R14), which builds a `Picked` from the arguments, at the field level, over either TIN's defaults or a field's own picks, and calls `resolve`. So these options validate exactly as `CREATE INDEX` does (`option-invalid`, `analyzer-not-built`):

  ```rust
  pub(crate) fn analysis_from_args(field: Option<(&PgRelation, i16)>, args: &[(&'static str, Option<String>)]) -> (bitbm25::Analyzer, bitbm25::PositionGaps)
  ```

- Field naming: `synonyms::field_names(index, desc) -> Vec<String>` names fields `body`, `expr` and `meta #>> '{k}'`. `resolve_field` accepts those names.
- `synonyms::check_select` accepts table-level or column-level `SELECT` (Postgres's convention), and `require_select` (R13) does the same.

Covering (`piece-covering`), extension (being built):
- `ColumnKind`'s range and numeric kinds in the descriptor (`index_info` lists every kind through `ColumnKind`'s `Debug`).
- The jsonb discovery cap `row::MAX_JSON_PATHS = 1000` (`pg/src/row.rs`, `descriptor.rs:440`): discovery stops there, so `index_info`'s path list never exceeds it.

Foundation (`found-ext-0b`), facts the tests rely on:
- `==>` is answered only as a restriction of a bitbm25 scan over a base relation. `plan.rs:331` raises `query-unsupported` when it is in `joininfo`, `operator-without-index` when no index is eligible, and the operator's own body raises when evaluated anywhere else (`sql.rs:10-16`). So a statement with a `==>` elsewhere doesn't run before Query shape's `match_bound`, and Task A9 tests the binding decision itself (R29).
- `Diag` raises errors only (`diag.rs:79`). Task A8 adds `Diag::notice` (R30).

Piece 5 §1 (built at the start of wave 3, not by this piece):
- `bench/gate.py --instr`, which counts SQL instruction counts per backend. If it hasn't landed when a gate task runs, that task's SQL half falls back as R18 says.

From Query shape, for part B and for the merge (spec "Interfaces consumed"; Task B0 checks them against the merged code):
- `Query::AtLeast { min, kids }`, `Query::pinned_terms(&self) -> HashSet<&str>`, `Query::parse_tin_leaf(..) -> io::Result<(Query, Weighting)>`.
- `bitbm25.alias(col, name)`, `bitbm25.match_bound(text, text, oid, int2)`, `bitbm25.disjunction_max(boolean[], real)`.
- Its multi-source plans, and `Private` and `bind_scores` as it leaves them.

## Rulings (where this plan pins or departs from the spec, and why)

- **R1. `Mark` gains `element: u32` and `terms: Vec<String>`.** `text[]` marks are per element. A span interval that crosses elements (positions collapse across elements) marks, in each element it touches, the bytes from its first token there to its last token there. `terms` holds the row terms inside the mark that a query part matched, one per token; snippets score from it (R7). The spec's `Mark { range, parts }` keeps both of its fields.
- **R2. `Highlights` also carries `parts: Vec<String>`**: the `$QUERY_PART` text of each part, which `Mark.parts` indexes and `highlight_info`'s `"parts"` reports. Parts are numbered in the order the query walk first reaches them.
- **R3. Merging.**
  - `highlights` returns the raw marks, one per term occurrence or span interval per part. Marks with an equal `(element, range)` are united, their parts and terms combined.
  - TIN's merge (`merge_touching`: overlapping or touching, `next.start <= last.end`, within one element) is applied by `highlight`, `highlight_ansi` and `highlight_info`. `highlight_info` reports the merged marks, which are what `highlight` wraps.
  - Tantivy's merge (overlap only) is applied inside fragments.
- **R4. 0a's `highlight()` and `snippet()` stay unchanged.** They are the Python host's API, with their own tests. The SQL functions use the new `highlights` and `fragments`.
- **R5. Token placement with byte ranges** is a function in `highlight.rs` that mirrors `analyzer::place`. A test checks its positions equal `field_tokens`'s on random values in both gap modes, so a change to placement fails a test rather than drifting. Neither `analyzer.rs` nor the build path is edited.
- **R6. The brute reference and the random-query property test are unit tests in `src/highlight.rs`.** They are behind `#[cfg(test)]`, not `oracle`. `span::brute`, `Prog` and `Span::compile` are crate-private, and `span::brute` is `cfg(test)`, so neither an integration test nor the `oracle` feature can reach them without editing `src/span.rs`, which the spec forbids. `tests/functions.rs` holds the public-API tests (fragments, truncation, rendering, explain).
- **R7. Snippet scoring and events.**
  - Tantivy's `FragmentAccumulator` observes one event per mark (its range, score `Σ 1/(1+df(t))` over `Mark.terms`) and one event per token outside every mark (score none), in `(start, end)` order.
  - A term mark is one token, so this is exactly Tantivy's rule there. A span interval mark is one event, and a mark wider than the window gets a fragment of its own, as Tantivy treats a long token.
  - Standalone calls use `df = 1`, so a fragment's score counts its terms (spec call 2).
- **R8. Snippet text is HTML-escaped as pg_search's is.** The spec says to render "exactly as `snippet/mod.rs` does".
  - Tantivy's `Snippet::to_html` escapes the fragment with htmlescape 0.3.1's `encode_minimal`: `"`→`&quot;`, `&`→`&amp;`, `'`→`&#x27;`, `<`→`&lt;`, `>`→`&gt;`.
  - `highlight` doesn't escape the document (TIN).
  - `$QUERY_PART` is escaped with the same five entities.
- **R9. NULL results follow pg_search** (`scan_state.rs`):
  - `snippet` is NULL when the rendered text is empty or all whitespace;
  - `snippets` drops such elements, and is `{}` when none are left;
  - `snippet_positions` is NULL when there is no mark.
  - Every function is NULL when `document` or a tag is NULL. A NULL `query` means "bind from the statement".
- **R10. The truncation NOTICE's flag and hooks.**
  - The hooks (`ExecutorStart_hook`, `ExecutorRun_hook`, `ExecutorFinish_hook` and `ProcessUtility_hook`, each chaining to the one before) are installed the first time a highlight truncates in a backend, never in `_PG_init`. So statements in backends that never truncate pay nothing.
  - They keep `pg_stat_statements`'s nesting level: `ExecutorRun`, `ExecutorFinish` and `ProcessUtility` raise it around the call, and restore it on error (`PgTryBuilder::finally`, as `PG_FINALLY`).
  - `ExecutorRun_hook`'s signature differs: 17 passes `execute_once` and 18 doesn't. So that hook has `#[cfg(feature = "pg17")]` and `#[cfg(feature = "pg18")]` arms.
  - The flag clears on **entry** to a nesting-0 `ExecutorStart` or `ProcessUtility`, the start of each top-level statement. The spec clears it at the top-level `ExecutorEnd`, but a statement that errors never reaches `ExecutorEnd` (`PortalCleanup` skips it for a failed portal), which would leave the flag set and silence the next statement's NOTICE.
  - Three cases raise extra NOTICEs, never a missing one:
    - the first truncating statement of a backend, if its truncation happened below the top level (hooks installed mid-statement can't know the current depth);
    - a truncation during planning (a stable function folded for an estimate), whose statement's `ExecutorStart` clears the flag again;
    - a parallel worker (the functions are `PARALLEL SAFE`), which has its own flag, so each worker that truncates raises its own NOTICE.
  - The NOTICE tests run as real top-level statements, in a TAP file (`pg/t/034_functions_notice.pl`). A `#[pg_test]` runs inside one SPI statement, where the nesting count can't be observed honestly.
- **R28. A mark's bytes come from the tokens the query matched.** At an interval's first position, the mark starts at the smallest start among the tokens there that a slot matched. At its last position, it ends at the largest end among those. A term mark takes the matched token's own range.
  - A stemmed word is one token, so it is wrapped whole, as the spec wants. Gap words inside an interval are inside the mark (spec call 12).
  - The spec says "the smallest start and the largest end among them" (all the tokens at the position). For n-grams that marks grams the query never matched: ngram 1..3 puts `c` (3..4) and `cx` (3..5) at one position, so `"abc"` on `xabcx` would mark `abcx`. That is anti-goal 1. It is also not Analysis's rule for stacked analyzers, whose `words` lights only matched tokens.
  - `brute` follows the same rule.
- **R29. Binding decisions are tested by recording them.**
  - Under `cfg(any(test, feature = "pg_test"))`, the support function appends each decision to a thread-local `LAST_BINDINGS`, as 0b's `LAST_TREE` does (`plan.rs:375`). A decision is `unbound`, or the bound queries (deparsed), the index name, `attno` and `path`.
  - `test_fn_bindings(sql text, types regtype[] DEFAULT '{}') RETURNS jsonb` plans `sql`, its `$n` typed by `types`, (`pg_parse_query`, `pg_analyze_and_rewrite_fixedparams`, `pg_plan_query`) inside `BeginInternalSubTransaction`, as plpgsql's exception blocks do. On an error from a later planning step (0b's `query-unsupported`, `operator-without-index`), it rolls back with `RollbackAndReleaseCurrentSubTransaction` and restores the memory context and resource owner. It returns the decisions either way.
  - So every place of step 2 is tested at W2, though 0b runs `==>` only as a scan restriction. The places 0b can run are also tested end to end.
- **R30. `Diag::notice(self)`** is added to `pg/src/diag.rs`: the same id, HINT suffix and object fields, at `NOTICE`. 0b's `Diag` raises errors only. This is one additive method in 0b's file.
  - `Diag`'s error path links a callback into `error_context_stack` (`push_extra`, `diag.rs:135-158`) and relies on the catching frame to unlink it. A NOTICE returns, so `notice` restores `error_context_stack` itself after `errfinish`. Otherwise a later error would call a dangling callback.
- **R31. Per call site caches.**
  - The highlight and snippet functions cache in `flinfo->fn_extra` (Postgres's per-call-site cache, in `fn_mcxt`): the resolved field, the parsed queries keyed by their texts, the `Matcher`, and for snippets the `df` of each term seen.
  - A row whose texts match the cached ones costs only its own analysis.
  - The cache key includes the index's generation (from the cached view), so a statement that sees a new generation re-reads `df`.
- **R32. Render conventions.**
  - The shape `Or[Term(t), Unscored { inner: Fuzzy { term: t, distance, prefix, .. } }]` (QL's lowering of `t~N`) is one fuzzy node: kind `fuzzy`, one part, rendered `t~N` (prefix 1) or `t~P:N` (Lead's `fuzzy_suffix`). Its marks are the occurrences of `t` and of its expansions.
  - A `Regex` renders as `MATCHES <regex>`, minus one leading `(?s)`, which QL's wildcard lowering prepends (`tin.rs:1189`). So `*tion` labels as `MATCHES .*tion`, as Lead does. A written `MATCHES (?s)x` loses its `(?s)` in the label only (the marks are unchanged), and the ledger records this.
- **R34. pg_search's and TIN's defaults where the spec leaves them open.**
  - `snippets("limit" => 0)` returns every fragment after `"offset"`, as Tantivy's `select_top_fragments` does, and the docs page says so.
  - A standalone call's NULL `position_gaps` means TIN's default, `preserve` ([ps-indexes]). Standalone highlights of phrases over removed tokens then mark what Lead's do (Task A14). An index's default stays 0b's `collapse`, and both docs pages say which applies.
- **R35. Postgres 18's group RTE.** On 18, a `GROUP BY` query's target list and `HAVING` refer to grouped columns through Vars of `RTE_GROUP`. These are flattened only after expression preprocessing (`planner.c:1126` versus `:916`).
  - So step 1 expands them first, with `flatten_group_exprs(root, root->parse, node)` (`#[cfg(feature = "pg18")]`, when `parse->hasGroupRTE`), on the document and on every `==>` left side before comparing.
  - On 17 there is no group RTE.
- **R38. Row-level security.** Postgres's own convention is that `pg_stats` hides the statistics of a table whose row security is active for the caller. The same applies to data this piece derives from every row, including rows the caller can't see.
  - When `rls_applies` holds:
    - field lists (`field-ambiguous`'s DETAIL, `field-unknown`'s HINT, `index_info`) show a jsonb column as `meta #>> '{…}' (hidden: row-level security)`, never its discovered paths;
    - naming a jsonb path (`path =>`) raises `permission-denied` (as Analysis's `check_select` does at `ece40c9`);
    - `explain_query`'s `expansions[].first`, `terms[].df` and `stats` are `null`, with `"hidden": "row-level security"`;
    - `index_info`'s `json_paths.first` is `null`.
  - Highlights, snippets, `tokenize` without `path`, and `score_inspect`'s weights are unchanged: they show the caller's own rows or the query's own terms. Their `df` use is the scan's own scoring, which every query on the table already reflects.
- **R37. `snippet_positions` returns every mark in document offsets**, as the spec's text says ("the marks' byte ranges .. in document order, after `offset` and `limit`").
  - pg_search's `get_snippet_positions` (`scan_state.rs:372-390`) returns instead the best fragment's highlights, relative to that fragment's start, after `apply_matches_window`.
  - The two agree whenever the best fragment starts at byte 0, as in [pdb-hl]'s `{{14,19}}` example of a short text.
  - The docs page states the difference. Document offsets are the only form a caller can apply to the document without the fragment.
- **R36. Plan invalidation and truncation reporting.**
  - The support function adds the bound index's OID to `root->glob->relationOids`, so a cached plan holding a `_bound` call is replanned when the index is dropped, altered or retired.
  - `snippet_positions` raises `highlight-truncated` too, though it returns `int[]` and the spec names the text-returning functions: a truncated position list would otherwise be silent. `highlight_info` reports truncation in its data instead.
- **R33. `maybe_quote('')` returns the empty string**, as the spec says. Lead returns `""`, so Task A14's comparison leaves the empty word out and the ledger records it. The identity analyzer uses `max_token_bytes = 2692` (the largest), so only longer words are split and therefore quoted.
- **R11. `explain_query`'s `syntax` (the TINQL tree with byte spans) and `words` sections land in part B.**
  - They need the private AST of `src/tin.rs`. Query shape owns that file in wave 3 and adds productions to it (`^`, `AT LEAST`).
  - Part B reads the AST from a child module `src/tin/outline.rs`, which has exhaustive matches, after Query shape's grammar is final. That takes one `mod outline;` line in `tin.rs` and one `pub use` line in `src/lib.rs`.
  - Part A's `explain_query` reports the lowered query tree, expansions, statistics and weights. The JSON keys "may grow" (spec "Left to the builder").
- **R12. `maybe_quote` uses the public parser** with an identity analyzer (Analysis's `literal` tokenizer, case and accent folding off). `term` comes back unchanged when `Query::parse_tin_field` returns `Ok(Query::Term(t))` with `t == term`. Otherwise the term is quoted with QL's phrase escapes, which are Lead's `PhraseElement` escapes. Neither `tin.rs` nor its lexer is touched.
- **R13. Two new ids:**
  - `field-unknown` (`42703`), for `field`/`path` naming no text field of the index (HINT lists them);
  - `permission-denied` (`42501`), for a caller without `SELECT` on the index's table, or on each indexed column the call reads (Postgres's column privileges suffice, as Analysis's `check_select`). HINT: `GRANT SELECT ON <table> TO <role>`.
    - The `_bound` twins check it too, once per call site (R31), since they take an index oid and read `df`.
    - Analysis's synonym functions raise Postgres's own `aclcheck_error` (no bitbm25 id). This piece follows the user's stable-id rule instead, and the ledger records the difference for a later alignment.
- **R14. Analysis options given as arguments** resolve through one helper, `options::analysis_from_args(field: Option<(&PgRelation, i16)>, args) -> (Analyzer, PositionGaps)`. Task A7 adds it as one additive function in `pg/src/options.rs` over Analysis's `resolve`, since Analysis landed none and `Picked::over` is private.
  - With `None` it serves standalone calls: the arguments over TIN's defaults.
  - With a field it serves R25's conflict check: the arguments over that field's own picks.
  - That file is not otherwise part A's.
- **R15. `index_info` reports the formats that built the index** (the metapage's `layout_version`, the descriptor's `VERSION`, the segments' format) and the running extension's version. Nothing records the building extension's version, and the spec allows no storage change.
- **R16. The `_bound` twins carry `(queries text[], index oid, attno int2, path text[])` and the call's analysis option arguments.** `attno` is the index column number (1-based), for an expression column too. The engine field is resolved at execution from the descriptor, so a jsonb path discovered after planning still resolves. Options are checked against the field there too (`highlight-options-conflict`).
- **R17. What the search walks.**
  - It descends `BoolExpr`, `BooleanTest`, `RestrictInfo`, the array of a `bitbm25.disjunction_max` call (by name, when the function exists), and the subqueries and SubLinks of step 2.
  - A `NOT`, `IS FALSE` or `IS NOT TRUE` flips the polarity. `IS UNKNOWN` and `IS NOT UNKNOWN` drop it. A `==>` found in negative polarity is skipped.
  - A `==>` inside any other expression (a `CASE`, a function argument, a boolean comparison) is not a restriction the scan uses, and is not taken.
  - Quals already preprocessed are an implicit-AND `List` (a highlight in `HAVING` sees `WHERE` after `preprocess_qual_conditions`), which the walk reads as `AND`.
  - A `SubPlan` (a SubLink already planned) is not entered. Such a `==>` lies outside step 2's places, and the call needs `query =>` (spec call 9).
  - `pull_up_sublinks` runs before any support function (`planner.c:762` on 18), so an `EXISTS`/`IN` is usually a `JoinExpr` by then.
    - A `JOIN_SEMI`'s quals count for its preserved (left) side.
    - A `JOIN_ANTI`'s quals (from `NOT EXISTS`) count as **negative**: no `NOT` node is left, and the row passes only where they fail.
  - **A right side is usable only if each of its Vars is available, unchanged, where the call is evaluated.** "Where the call is evaluated" is the call itself, or the SubLink holding it at the `==>`'s level. For every Var of the `==>`'s own level:
    - (a) its relation is outside the inner (righthand) side of every `JOIN_SEMI` and `JOIN_ANTI` of that level, since those columns don't exist above the join;
    - (b) its relation is not on the nullable side of an outer join of that level, since above the join the value may be NULL-extended. A Var copied there would keep empty `varnullingrels`, which setrefs refuses on 16+;
    - (c) if the level groups (`groupClause`, `hasAggs` or `groupingSets`), the Var is inside a grouping expression, so its value is the group's, not an arbitrary row's.
      - The support function sees a copy of the call (`clauses.c`), so it can't tell where the call sits. (c) therefore applies to every call of a grouping level.
      - With `groupingSets`, Var right sides are never used: on 18 a copied base Var lacks the group RTE's nulling bit.

    A right side failing any of these is skipped, never rewritten. If none is left, the call raises `highlight-no-query`, whose HINT says to pass `query =>`.
  - Vars of levels above the `==>`'s are outer references, and are usable. Vars of levels below it (an unflattened subquery's) are not.
  - Planning order differs by level. A CTE is planned (`planner.c:742` on 18) before its parent's `transform_MERGE_to_join` (747) and `pull_up_sublinks` (762), so a call inside a CTE sees its parent's quals raw: SubLinks, an untransformed `MERGE`. The walk handles both forms at every level.
  - A `ScalarArrayOpExpr` over `==>` with `useOr` (Query shape's `==> ANY (arr)`; `ALL` is refused there) counts too: its array's elements join the call's queries.
  - Query shape's ruling 26 rewrites `==>` into `match_bound` only in `set_rel_pathlist`. That runs after every level's expressions are preprocessed, and after `set_base_rel_sizes` has planned every `FROM` subquery (`allpaths.c`). So the walk never meets `match_bound`, and nothing recognizes it.
  - Inside a semi-join's inner side, where a correlated `IN` lands after it becomes a lateral `ANY` subquery and is flattened (17+), a `==>` on the document counts as positive. Inside an anti-join's inner side it counts as negative.
- **R18. The per-piece gate.**
  - Engine: `bench/det` A/B instruction counts are judged (queries ≤ +1.0%, builds ≤ +3%, the user's thresholds; Analysis's and Query language's gates used them). The spec's 1.005× is piece 5's later setting; the user's numbers rule here.
  - Extension: instruction counts of single-user backends, judged with the same thresholds. This is Query shape's procedure (its ruling 2 and Task 22): `postgres --single` under `bench/det/ab.py` with its `STDIN=<file>` word, setup subtracted, every workload file first run once through `psql -v ON_ERROR_STOP=1`.
    - Part B (Task B10) always uses it; it is in-tree at W3a. Part B changes code every default query passes through (`score`'s signature, `bind_scores`, `exec.rs`).
    - Part A uses it too, judged. `ab.py`'s `STDIN=` is a measuring tool, so Task A15 runs Query shape's copy of `ab.py` (from `main` if merged, else from Query shape's branch) against the W2 and head builds.
    - Piece 5 §1's `bench/gate.py --instr` replaces either if it has landed.
  - The spec's added workloads are reported for the wave gate. The wall-clock gate is per wave and the parent's.
- **R19. Truncation over `text[]`:** the `STACKED_TOKENS` cap is shared by the elements in order; `read_bytes` counts the bytes read over all elements, and `document_bytes` their total.
- **R20. Bound queries with NULL right sides** (`body ==> $1` with `$1` NULL) are skipped. All NULL: no marks, the document returned unmarked.
- **R21. Bound queries that fail to parse raise the error the scan would raise** (`query-syntax` and the rest, with CONTEXT). The scan already raised it if it ran first.
- **R22. Part B starts from `main` after both Query shape and part A have merged.** It edits part A's files (`explain.rs`, `inspect.rs`, `functions.rs`, `sql.rs`).
- **R23. `bench/sql_oracle_scores.py` is written in part B** (Task B9). It checks part B's variants, and the spec lists it under piece 4.
- **R24. The analysis option arguments**, in this order, all `DEFAULT NULL` (NULL: TIN's default, or the field's for a bound call), are appended to `highlight`, `highlight_ansi`, `highlight_info` and `tokenize`, and to the `_bound` twins of the first three:
  1. `tokenizer text`
  2. `case_folding text`
  3. `accent_folding text`
  4. `long_tokens text`
  5. `max_token_bytes int`
  6. `graphemes text`
  7. `position_gaps text`
  8. `stemmer text`
  9. `regex_pattern text`
  10. `ngram_min int`
  11. `ngram_max int`
  12. `ngram_prefix_only boolean`
  13. `token_chars text`
  14. `jieba_search_mode boolean`
  15. `chinese_convert text`
  16. `lindera_nfkc boolean`
  17. `lindera_reading_form boolean`
  18. `lindera_keep_whitespace boolean`
  19. `stopwords text`
  20. `stopword_list text`
  21. `min_token_bytes int`
  22. `alpha_num_only boolean`
  23. `trim boolean`

  1–8 are TIN's `tin.tokenize` options. The rest are Analysis's table. The snippet functions take none (the spec's signatures), so standalone snippets use the defaults.
- **R25. Options on a bound call conflict** when the field's settings with the given non-NULL options applied resolve to a different analyzer text form or different `position_gaps` than the field's own.
- **R26. Function docs pages are `pg/docs/functions/<name>.md`**, one per SQL function name (overloads share a page). `llms.txt` lists them. The regression test of spec "Docs for agents" walks `pg_proc` for schema `bitbm25`.
- **R27. The `_text` twins are `LANGUAGE sql` wrappers: `SELECT jsonb_pretty(bitbm25.<f>(..))`** (Postgres's own pretty-printer; the spec leaves their layout to the builder).

## Files

Engine (`src/`):
- `src/highlight.rs`: `Mark`, `Highlights`, `highlights`, `merge_touching`, `render_tags`, `Fragment`, `fragments`, `best_fragment`, `top_fragments`, `fragment_html`, `mark_scores`, the placement function, span marks, and the `cfg(test)` brute reference (Tasks A1–A5).
- `src/explain.rs` (new): `render`, `label`, `quote_term`, `explain` and its types (Tasks A4, A6). Part B adds weights and pinning (Task B7).
- `src/lib.rs`: `mod explain;`, and `pub use highlight::{..}` and `explain::{..}` (one line each). Part B adds `mod rescore;`, `pub use rescore::{..}` and `Search::without_scoring`.
- `tests/functions.rs` (new): public-API tests.
- Part B: `src/rescore.rs` (new), `src/tin/outline.rs` (new) with `mod outline;` in `src/tin.rs`.

Extension (`pg/`):
- `src/sql.rs`: every declaration, the `extension_sql!` blocks (SUPPORT attachments, REVOKEs, `_text` wrappers).
- `src/functions.rs` (new): the analysis-argument resolution, field resolution, `tokenize`, `maybe_quote`, highlight and snippet bodies, the support function, the NOTICE flag and its hooks; part B adds `more_like_this`.
- `src/inspect.rs` (new): `explain_query`, `index_info`, `verify`/`cache_bytes` on `regclass`, `explain_error`.
- `src/functions_tests.rs` (new), `t/033_lead_functions.pl` (new).
- `docs/llms.txt`, `docs/agent-skill/SKILL.md`, `docs/functions/*.md`, `docs/errors/<id>.md` for this piece's ids, `docs/errors/README.md` rows.
- `src/diag.rs`: no engine id is added; the new ids are raised by `Diag::new` only.
- `src/lib.rs`: `mod functions; mod inspect;` and `#[cfg(any(test, feature = "pg_test"))] mod functions_tests;`.

open-search-bench (`fn-bench`): `bench/functions.py` (new: the spec's workloads, Task A15); part B: `bench/sql_oracle_scores.py` (new), `tests/test_sql_oracle_scores.py` (new).

---

# Part A (beside Query shape)

### Task A0: Worktree, environment, wave-2 interface check

**Files:** none in the repository (the ledger only).

- [ ] **Step 1:** Create the worktree and branch:
  - `git -C /Volumes/ExternalData/repos/bitbm25 worktree add -b piece-functions /Volumes/ExternalData/repos/bitbm25-fn <W2>`;
  - `/bin/cp -cR /Volumes/ExternalData/XDG/pgrx-ql /Volumes/ExternalData/XDG/pgrx-fn`, then in its `config.toml` set `base_port = 29400` and `base_testing_port = 33400`, and the `pg17`/`pg18` paths to `pgrx-fn`;
  - the open-search-bench worktree `fn-bench`.
- [ ] **Step 2:** Check every entry of "Interfaces assumed from wave 2" at W2, with `grep -n` on the named item in its file. Record each as found or different in the ledger. If one differs: stop, and send the difference to the dispatcher.
- [ ] **Step 3:** Baseline. `cargo test` (engine) and `cd pg && cargo pgrx test pg18` at W2. Expected: PASS. Record the counts.
- [ ] **Step 4:** Commit the ledger: `git commit -m "functions: ledger, W2 interfaces checked"`.

## Part A, engine

### Task A1: Placement with byte ranges; term, pattern and boolean marks; truncation

**Files:**
- Modify: `src/highlight.rs` (additive), `src/lib.rs` (`pub use highlight::{highlights, merge_touching, Highlights, Mark}`)
- Create: `tests/functions.rs`

**Interfaces:**

```rust
#[derive(Clone, Debug, PartialEq)]
pub struct Mark { pub element: u32, pub range: Range<usize>, pub parts: Vec<u32>, pub terms: Vec<String> }

#[derive(Clone, Debug, PartialEq)]
pub struct Highlights { pub marks: Vec<Mark>, pub parts: Vec<String>, pub truncated: bool, pub read_bytes: usize }

/// Marks in `value` for the OR of `qs` (each lowered with the field's search analyzer), the
/// value analyzed with the field's index analyzer `analyzer` and placed with `gaps`, as the index
/// places it. The row matches when some query's `Matcher` matches; then every query marks, as an
/// `Or`'s children do. One matcher per query, so several `==>` texts never add up past one query's
/// limits. Parts are numbered across the queries. Fails as `Query::matcher` fails.
pub fn highlights(analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, qs: &[Query]) -> io::Result<Highlights>;

/// TIN's merge: within one element, marks that overlap or touch become one, parts and terms united.
pub fn merge_touching(marks: &[Mark]) -> Vec<Mark>;

// crate-private:
struct Placed { term: String, pos: u32, element: u32, range: Range<usize> }
/// `analyzer::place` with byte ranges (R5); stops at the stacking cap (R19).
fn place(a: &Analyzer, gaps: PositionGaps, value: TextValue) -> (Vec<Placed>, /*truncated*/ bool, /*read_bytes*/ usize);
```

Rules (spec "Highlighting", "Which text is marked"):
- **Whether the row matches.** `q.matcher()?` is evaluated on the placed tokens (the read prefix under truncation). A row that doesn't match gets no marks.
- **Marks in a matching row**, by node:
  - `Term`: each occurrence.
  - `Prefix`, `Wildcard`, `Fuzzy`, `Regex`, `Range`: each occurrence of a row term the node's `pattern()` matches.
  - `Unscored { inner }` and `Boost(inner)`: as `inner`.
  - `And` and `Or`: each child, whether or not it matches by itself.
  - `Not`, `All` and `AnyTerm`: nothing.
  - `Phrase` and `Span`: Task A2.
- **A mark's bytes** (R28). An occurrence is the matched token's own byte range. A stemmed word is one token, so it is wrapped whole.
- **Fuzzy** follows R32: `t~N` is one part, marking the occurrences of `t` and of its expansions.

Steps:

- [ ] **Step 1: Write the failing tests** (`tests/functions.rs`; `parse(a, q)` is `Query::parse_tin_field(a, Collapse, q, &TinqlOptions::default())`):
  - `stemmed_word_marked_whole`: analyzer `standard stem=english`, `run runs running runner`, query `runs`. The marks' ranges are `[0..3, 4..8, 9..16]`; `runner` is not marked (TIN's example).
  - `or_of_and_marks_both`: whitespace, `t0 t1`, query `t0 OR (t1 AND t9)`. Ranges `[0..2, 3..5]`.
  - `not_marks_nothing`: whitespace, `a b c`, query `a OR (b AND NOT c)`. Ranges `[0..1, 2..3]`; `4..5` is never marked.
  - `unmatched_row_has_no_marks`: `a AND z` on `a b` gives no marks; `truncated == false`.
  - `pattern_marks_expanded_words`: standard, `send email emailing now`, `email*`. Ranges `[5..10, 11..19]`.
  - `array_marks_per_element`: whitespace, `Many(["a b", "c a"])`, query `a`. Marks `(element 0, 0..1)` and `(element 1, 2..3)`.
  - `merge_touching_unites_parts`: input `[(0, 0..2, {0}), (0, 2..4, {1}), (0, 5..6, {0}), (1, 0..1, {1})]` gives `[(0, 0..4, {0,1}), (0, 5..6, {0}), (1, 0..1, {1})]`.
  - `truncated_past_cap`:
    - analyzer: Analysis's `ngram` with min 1, max 3, so `stack_width() == 3`;
    - value: `"nee " + "x".repeat(400_000) + " needle"`;
    - query `n`: one gram, so a `Term` (a longer word lowers to a span, which marks in Task A2);
    - expect `truncated == true`, `read_bytes == 349_525` (`(1 << 20) / 3`), and marks exactly `[(0, 0..1)]` (the `n` of `needle` is past the cap).
  - `untruncated_reads_everything`: standard analyzer, the same text: `truncated == false`, `read_bytes == text.len()`.
  - Unit test in `highlight.rs` `placement_equals_field_tokens`: over 2,000 random values (1–3 elements of words `t0..t9`, `the`, punctuation, multibyte `é`), for the whitespace, standard, `standard stop=english` and ngram 2..3 analyzers, both gap modes, `place`'s `(term, pos)` sequence equals `field_tokens`'s.
- [ ] **Step 2: Run** `cargo test --test functions` and `cargo test --lib highlight::`. Expected: FAIL (unresolved `highlights`).
- [ ] **Step 3: Implement.** No change to `highlight()`, `snippet()`, `words()`, `leaves()` or `partition()` (R4).
- [ ] **Step 4: Run** both. Expected: PASS, along with the existing `highlight::tests`.
- [ ] **Step 5: Commit:** `git commit -m "highlight: marks by Lead's rules for terms, patterns and booleans; placement with byte ranges"`

### Task A2: Span marks (Lead's `collect_span_marks`)

**Files:** Modify: `src/highlight.rs`; `tests/functions.rs`.

**Interfaces** (crate-private; spec "Which text is marked"):

```rust
/// Marks of a span node `s` under the participating span `part`: Lead's `collect_span_marks`.
fn span_marks(node: &Span, part: &Span, row: &Row, label: u16, out: &mut Vec<RawMark>) -> io::Result<()>;
/// Each slot query's positions in the row (Term; Unscored/pattern via `pattern()`; Or; Boost).
fn slot_positions(q: &Query, row: &Row, out: &mut Vec<u32>) -> io::Result<()>;
```

Rules:
- `Query::Phrase(words)` is the span `Gaps { lo: 0, hi: 0, inner: Ordered(Slot(Term(w))..) }`, marked as a span. That is the shape QL collapses into `Phrase` (`tin.rs:1000-1010`). A plain `Ordered` would also yield non-adjacent intervals.
- `Gaps`, `MaxWidth` and `Window` descend to the node they wrap, keeping the whole filtered expression as the participating span.
- `Slot`, `AllAt`, `Ordered`, `Unordered`, `Or` (and the disjoint form `compile` builds) mark every interval `Prog::intervals` yields for the participating span, as one mark each.
- Relations: the kept (left) side recurses with the participating span. The other side recurses with the witness span, which puts the other side first:

  | Relation | Witness span for the other side |
  |---|---|
  | `a BEFORE b` | `After(b, part)` |
  | `a AFTER b` | `Before(b, part)` |
  | `big ENCLOSES little` | `ContainedBy(little, part)` |
  | `little ENCLOSED BY big` | `Containing(big, part)` |
  | `a OVERLAPPING b` | `Overlapping(b, part)` |

  The negated relations mark the kept side only. `Whole` and `Empty` mark nothing.
- An interval `[s, e]` marks, in each element it touches, from the first position it holds there to the last (R1). The bytes come from the tokens a slot matched at those positions (R28).
- `Mark.terms` for an interval holds the row term of each token inside it that some slot matched.

Steps:

- [ ] **Step 1: Write the failing tests** (`tests/functions.rs`, whitespace analyzer unless named):
  - `gap_phrase_marks_whole_interval`: `a x b`, `"a _ b"`. One mark `0..5`.
  - `phrase_marks_one_interval`: `fuji apple pie`, `"fuji apple"`. One mark `0..10`.
  - `phrase_marks_only_adjacent`: `fuji x apple`, `apple OR "fuji apple"`. The row matches through `apple`; the phrase has no adjacent occurrence and marks nothing. Marks `[7..12]`.
  - `before_marks_satisfying_side`: `b a b`, `a BEFORE b`. Marks `[2..3, 4..5]` (spec's [ps-hl] example; `0..1` not marked).
  - `after_marks_witnesses`: `a b a`, `a AFTER b`. Marks `[2..3, 4..5]`.
  - `encloses_marks_contained`: `x a y z`, `"x _ _ z" ENCLOSES a`. Raw marks `0..7` (the left side's interval) and `2..3` (`a` under `ContainedBy(a, part)`); `merge_touching` gives `0..7`.
  - `negated_relation_marks_kept_side`: `b a`, `a NOT OVERLAPPING b`. Marks `[2..3]`. TINQL has `NOT` only before `ENCLOSES`, `ENCLOSED BY` and `OVERLAPPING`.
  - `stacked_marks_matched_grams`: ngram 1..3, `xabcx`, `"abc"`. One mark `1..4` (R28; not `1..5`).
  - `star_marks_nothing`: `a b`, `a OR *`. Marks `[0..1]`.
  - `slot_positions_agree_with_matches` (unit test in `highlight.rs`): over 5,000 random slot queries (terms, prefixes, wildcards, fuzzy, ranges, regex, ORs of them, unscored) and random rows, `!slot_positions(q).is_empty() == q.matches(&row_terms)`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Spans are built and compiled through `Span::compile`, and evaluated with `Prog::intervals` only. `src/span.rs` is not edited.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "highlight: span marks as Lead's collect_span_marks, over span::intervals"`

### Task A3: The brute reference and the property test

**Files:** Modify: `src/highlight.rs` (`#[cfg(test)]` only).

**Interfaces:**

```rust
#[cfg(test)]
pub(crate) fn brute(analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, q: &Query) -> Vec<(u32, Range<usize>)>;
#[cfg(test)]
fn random_tinql(seed: u64, depth: u32) -> String;
```

- `brute` enumerates, per node:
  - every position whose term the node's term or pattern matches (its own loop over `Placed`);
  - for spans, the witness intervals through QL's `span::brute` (never `Prog::intervals`) over the same participating and witness programs.
- Positions become byte ranges through its own loop, by R28's rule.
- Whether the row matches comes from `Matcher::matches_value` (the spec's "same `Matcher`" rule; `Query::matches` places terms at 0, 1, 2 … and so ignores `Preserve` gaps). Only the marking is independent.
- `random_tinql` covers:
  - terms over `t0..t9`, phrases with `_` and slop, wildcards, fuzzy, ranges, `MATCHES`;
  - `NEAR/n`, `THEN/n`, `WITHIN`, all five relations, the `NOT` forms of `ENCLOSES`, `ENCLOSED BY` and `OVERLAPPING` (the only ones TINQL has), `IN FIRST/LAST n WORDS`;
  - lists `[..]`, `ALL OF`, `AND`/`OR`/`AND NOT`, `*`.

Steps:

- [ ] **Step 1: Write the failing test** `marks_equal_brute`:
  - 2,000 random queries × random rows of 1–12 words over `t0..t9`, values of 1–3 elements, both gap modes;
  - plus 300 cases with Analysis's ngram 2..3 over short words (stacked tokens);
  - assertion: the set of `(element, range)` of `highlights(..).marks` equals `brute(..)`, and `merge_touching` of both are equal.
  - A query that fails `check` is skipped and counted. Fewer than 1,500 checked cases fails the test.
- [ ] **Step 2: Run** `cargo test --lib highlight::tests::marks_equal_brute`. Expected: FAIL (no `brute`).
- [ ] **Step 3: Implement** `brute` and the generator.
- [ ] **Step 4: Run.** Expected: PASS. Any counterexample is minimized and kept as a named test.
- [ ] **Step 5: Commit:** `git commit -m "highlight: brute reference through span::brute; random TINQL property test"`

### Task A4: Labels, placeholders, rendering, quoting

**Files:** Create: `src/explain.rs`. Modify: `src/lib.rs` (`mod explain; pub use explain::{render, label, quote_term};` and `render_tags` added to the `pub use highlight::{..}` line), `src/highlight.rs` (`render_tags`), `tests/functions.rs`.

**Interfaces:**

```rust
// src/explain.rs
/// A lowered query as TINQL, in Lead's surface forms (ast.rs's `fmt_expr`, `PhraseElement`):
/// terms as analyzed; phrases quoted with `\` before `\ " [ ] _`; a gap as `_`; wildcards and
/// regexes as `MATCHES <regex>`; fuzzy terms `t~N` (prefix 1) or `t~P:N`; ranges `lo TO hi`,
/// `*` for an open bound; span operators as TINQL writes them.
pub fn render(q: &Query) -> String;
/// `$QUERY_LABEL` of one part: lower-cased, each run of characters outside `[a-z0-9]` one `-`.
pub fn label(part: &str) -> String;
/// TIN's `maybe_quote` (R12).
pub fn quote_term(term: &str) -> String;

// src/highlight.rs
/// `text` (one element) with `begin`/`end` around each merged mark; `$QUERY_PART` in `begin`
/// becomes the mark's parts, each escaped (R8), space-separated in part order; `$QUERY_LABEL`
/// their labels, space-separated. The text itself is not escaped.
pub fn render_tags(text: &str, marks: &[Mark], parts: &[String], begin: &str, end: &str) -> String;
```

A part's text (spec "Tags and placeholders"):
- a term's analyzed text;
- a phrase or span as `render` writes it;
- a pattern as `MATCHES <regex>`, where a wildcard's regex is Lead's normalization (`*`→`.*`, `?`→`.`, other regex metacharacters escaped);
- a fuzzy term as `render` writes it.

Steps:

- [ ] **Step 1: Write the failing tests** (`tests/functions.rs`):
  - `query_part_placeholder`: standard analyzer, `send email now`, begin `<b title="$QUERY_PART">`, end `</b>`, query `email*`. Result `send <b title="MATCHES email.*">email</b> now` ([ps-hl]).
  - `query_label_placeholder`:
    - input: `fuji apple`, begin `<mark class="hl-$QUERY_LABEL">`, end `</mark>`, query `apple OR "fuji apple"`;
    - the phrase mark `0..10` and the term mark `5..10` merge, parts in walk order `apple`, `"fuji apple"`;
    - result: `<mark class="hl-apple -fuji-apple-">fuji apple</mark>`.
  - `query_part_is_escaped`: the same, with `$QUERY_PART`. Result `<b title="apple &quot;fuji apple&quot;">fuji apple</b>`.
  - `label_values`: `label("MATCHES email.*") == "matches-email-"`, `label("t~2") == "t-2"`, `label("Apple") == "apple"`.
  - `render_values`:
    - `render` of the parse of `"a _ b"` is `"a _ b"`;
    - of `t~2` (lowered to `Or[Term(t), Unscored(Fuzzy)]`) is `t~2` (R32);
    - of `*tion` is `MATCHES .*tion` (R32);
    - of `a NEAR/3 b` is `a NEAR/3 b`;
    - of `[a TO c]` (a range) is `a TO c`.
  - `quote_term_values`:
    - `apple` → `apple`; the empty string → the empty string; `AND` → `"AND"`;
    - `a b` → `"a b"`; `say "hi"` → `"say \"hi\""`;
    - `email*` → `"email*"`; `t~2` → `"t~2"`; `x_y[1]` → `"x\_y\[1\]"`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Labels are filled into `Highlights.parts` in walk order (A1's and A2's walks number parts as they first reach them).
- [ ] **Step 4: Run.** Expected: PASS. Differences from Lead found later (Task A14) are fixed toward Lead, and these values updated with a ledger line.
- [ ] **Step 5: Commit:** `git commit -m "explain: TINQL rendering, labels, maybe_quote; highlight: tag placeholders"`

### Task A5: Fragments (Tantivy's rule)

**Files:** Modify: `src/highlight.rs`, `src/lib.rs` (`pub use`), `tests/functions.rs`.

**Interfaces:**

```rust
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment { pub range: Range<usize>, pub score: f32, pub marks: Vec<(Range<usize>, f32)> }

/// `(range, score)` per mark (R7): `Σ 1/(1+df(t))` over `Mark.terms`; `df` None means standalone (1).
pub fn mark_scores(h: &Highlights, df: Option<&dyn Fn(&str) -> u64>) -> Vec<(Range<usize>, f32)>;
/// Tantivy's `FragmentAccumulator` over events (R7) in bytes: a fragment opens at byte 0, later
/// ones at the event that overflowed it (`end − fragment.start > max_bytes`), ends at the largest
/// end taken; kept when its score > 0; its marks merged where they overlap (`last.end > start`),
/// scores summed.
pub fn fragments(analyzer: &Analyzer, text: &str, marks: &[(Range<usize>, f32)], max_bytes: usize) -> Vec<Fragment>;
/// The highest score; ties to the smaller `(start, end)` (Tantivy's `select_best_fragment_combination`).
pub fn best_fragment(f: &[Fragment]) -> Option<&Fragment>;
/// Best first (`by_score`) or in text order, then `offset`, then `limit` (Tantivy's `select_top_fragments`).
pub fn top_fragments(f: &[Fragment], limit: usize, offset: usize, by_score: bool) -> Vec<&Fragment>;
/// Tantivy's `Snippet::to_html`: text escaped with `encode_minimal`'s five entities (R8), tags
/// around each mark (marks touching stay two).
pub fn fragment_html(text: &str, f: &Fragment, start: &str, end: &str) -> String;
```

Steps:

- [ ] **Step 1: Write the failing tests** (`tests/functions.rs`):
  - `fragments_equal_tantivy_rule`:
    - write `tantivy_ref` in the test file, a direct transcription of Tantivy's `FragmentAccumulator::observe`/`keep`/`finish`, `merge_highlighted`, `select_best_fragment_combination` and `merge_overlapping_ranges`, over `(start, end, Option<score>)` events;
    - 3,000 random texts of ASCII and multibyte words (`é`, `日本`), random marks over random token subsets (and some two-token intervals), random scores, `max_bytes ∈ {1, 5, 20, 150}`;
    - assert `fragments(..)` equals `tantivy_ref`'s fragments, and `best_fragment` equals its choice.
  - `window_is_bytes`: standard analyzer, `éé apple` (8 characters, 10 bytes), mark `apple` (5..10), `max_bytes` 8. `fragment_html(best)` is `<b>apple</b>`. A character window would give `éé <b>apple</b>`.
  - `html_escapes_five`: whitespace, `a<b &x "c" 'd' apple`, mark `apple`, `max_bytes` 150. Result `a&lt;b &amp;x &quot;c&quot; &#x27;d&#x27; <b>apple</b>`.
  - `touching_marks_stay_two`: whitespace analyzer, text `ab`, marks `(0..1, 1.0)` and `(1..2, 1.0)` (the token `ab` overlaps marks, so it is no event of its own). Result `<b>a</b><b>b</b>`.
  - `overlapping_marks_merge_scores`: marks `(0..2, 0.5)` and `(1..3, 0.25)` give one mark `(0..3, 0.75)`.
  - `standalone_scores_count_terms`: `mark_scores(h, None)` gives `0.5` per term.
  - `top_fragments_order`: three fragments of scores `1, 3, 2` in text order. `by_score` gives `[3, 2, 1]`. With `offset 1, limit 1` it gives `[2]`. In text order it gives `[1, 3, 2]`.
    - With `limit 0` it gives all three: Tantivy's `select_top_fragments` prunes by `limit` only when `limit > 0 && limit + offset < len`. `tantivy_ref` includes this, and the `snippets` docs page states it (R34).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "highlight: Tantivy's fragments, selection and HTML, over Lead's marks"`

### Task A6: `explain` (engine half of `explain_query`)

**Files:** Modify: `src/explain.rs`, `src/lib.rs` (`pub use explain::{explain, Explained, ExplainNode, Expansion, TermInfo}`), `tests/functions.rs`.

**Interfaces:**

```rust
pub struct Explained { pub tree: ExplainNode, pub expansions: Vec<Expansion>, pub terms: Vec<TermInfo>, pub rows: u64, pub avglen: f64 }
/// `kind`: the lowered node's variant in snake_case (R32's fuzzy shape is one `fuzzy` node) (`term`, `phrase`, `and`, `or`, `not`, `prefix`,
/// `wildcard`, `fuzzy`, `regex`, `boost`, `all`, `unscored`, `range`, `any_term`, `span`, and the
/// span nodes `slot`, `all_at`, `whole`, `empty`, `ordered`, `unordered`, `gaps`, `max_width`,
/// `window`, `containing`, `contained_by`, `not_containing`, `not_contained_by`, `overlapping`,
/// `non_overlapping`, `before`, `after`); `tinql`: `render` of it; `span`: an `Unscored` node's
/// source range, else None (the parser's spans are R11's part B).
pub struct ExplainNode { pub kind: &'static str, pub tinql: String, pub span: Option<Range<usize>>, pub kids: Vec<ExplainNode> }
/// One pattern, fuzzy or range node: its expansion against the parts' terms in `field` (0a's
/// `expand_in`), the first 100 terms in term order and the count.
pub struct Expansion { pub node: String, pub first: Vec<String>, pub count: usize }
/// Each distinct positive term the leaf scores (`positive_weighted`, additive), its `df`.
pub struct TermInfo { pub term: String, pub df: u64, pub weight: f64 }
pub fn explain(schema: Arc<Schema>, parts: Vec<Part>, field: u16, q: &Query) -> io::Result<Explained>;
```

Statistics come from `Search::in_schema(schema, parts, Pred::Leaf { field, query, weight: Bm25 })?.stats()`. So `df`, `N_f` and `avglen_f` are the scan's (spec "Exactness").

Steps:

- [ ] **Step 1: Write the failing tests** (`tests/functions.rs`; an in-memory index of `oracle::corpus`-style rows `t0..t299`, built with `Builder` under a one-field `Schema` whose `FieldSpec` has `positions: true`, so `"t1 _ t2"` can search):
  - `explain_expands_with_counts`: query `t1*`. One expansion with `count == 111` (`t1`, `t10..t19`, `t100..t199`), `first.len() == 100`, `first` ascending.
  - `explain_stats_equal_search`: query `t3 OR t7`. `terms` (`t3`, `t7`, weights 1.0) have the `df` of `Search::stats` for the same leaf, `rows` its `rows`, `avglen` its `total_len / rows`.
  - `explain_weights_additive`: query `t3 OR (t3 AND t7)` gives `t3` weight 2.0 and `t7` 1.0 (foundation revision 5).
  - `explain_tree_kinds`: query `"t1 _ t2" OR t3~1`. Root `or`, kids `[span, fuzzy]`, the second QL's `Or[Term, Unscored(Fuzzy)]` read as one node (R32) with `tinql == "t3~1"`. Each `tinql` equals `render` of its node.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement** over `views`, `expand_in` and `positive_weighted` (crate-private, reachable from a child of the crate root).
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "explain: expansions, statistics and weights of a leaf"`

## Part A, extension

### Task A7: Shared helpers, `tokenize`, `maybe_quote`

**Files:**
- Create: `pg/src/functions.rs`, `pg/src/functions_tests.rs`, `pg/docs/errors/{field-ambiguous,field-unknown,permission-denied,tokenize-options-with-index}.md`
- Modify: `pg/src/sql.rs`, `pg/src/lib.rs`, `pg/docs/errors/README.md`; if R14 applies, `pg/src/options.rs` (one function)

**Interfaces:**

```rust
// pg/src/functions.rs
pub(crate) struct AnalysisArgs([Option<String>; 23]); // R24's order; ints and bools as text
pub(crate) struct BoundField { pub index: pg_sys::Oid, pub heap: pg_sys::Oid, pub attno: i16, pub path: Option<Vec<String>>, pub field: u16, pub spec: bitbm25::FieldSpec }
/// `field`/`path` → one text field of `index`: an index column's name, a `bitbm25.alias` name
/// (when Query shape's function exists), Analysis's `expr` naming, or a jsonb column with `path`.
/// None with several text fields: `field-ambiguous` (DETAIL lists them). No match: `field-unknown`.
pub(crate) fn resolve_field(index: pg_sys::Oid, field: Option<&str>, path: Option<&[String]>) -> BoundField;
/// SELECT on the index's table, or on each of `columns` (index column numbers mapped to the
/// table's), else `permission-denied` (R13).
pub(crate) fn require_select(index: &PgRelation, columns: &[i16]);
/// Whether row-level security applies to the caller on the index's table (`check_enable_rls`).
pub(crate) fn rls_applies(index: &PgRelation) -> bool;
pub(crate) fn standalone_field(args: &AnalysisArgs) -> bitbm25::FieldSpec; // analysis_from_args(None, ..); positions true
```

SQL (in `sql.rs`'s `mod bitbm25`; the bodies in `functions.rs`):

```sql
bitbm25.tokenize(document text, index regclass DEFAULT NULL, field text DEFAULT NULL,
                 path text[] DEFAULT NULL, search boolean DEFAULT false, <R24 arguments>)
  RETURNS TABLE (token text, position int4, start_byte int4, end_byte int4)   -- STABLE PARALLEL SAFE
bitbm25.maybe_quote(term text) RETURNS text                                    -- IMMUTABLE PARALLEL SAFE STRICT
```

Behaviour:
- `tokenize` places tokens as `field_tokens` does (positions with increment-0 stacking and preserved gaps), with byte ranges from `for_each_token`.
  - With `index`: the field's index analyzer, or its search analyzer with `search => true`.
  - Analysis options beside `index`: `tokenize-options-with-index` (`22023`).
  - A non-bitbm25 `index`: 0b's `not-a-bitbm25-index`.
- `maybe_quote` calls `bitbm25::quote_term`.

Steps:

- [ ] **Step 1: Write the failing tests** (`functions_tests.rs`, `#[pg_test]`):
  - `tokenize_defaults`: `SELECT * FROM bitbm25.tokenize('Hello, World')` gives `(hello,0,0,5)`, `(world,1,7,12)`.
  - `tokenize_preserved_gaps`: `tokenize('the cat of hat', stopwords => 'en', position_gaps => 'preserve')` gives `(cat,1,4,7)`, `(hat,3,11,14)`.
  - `tokenize_stacked_positions`: `tokenize('abc', tokenizer => 'ngram', ngram_min => 1, ngram_max => 2)`. Every row with `position` equal to the previous row's has increment 0, and the `(start_byte, end_byte)` ranges overlap.
  - `tokenize_index_field`:
    - index `i` on `t(title text, body text) USING bitbm25 (title, body bitbm25_text_ops (stemmer = 'en'))`;
    - `tokenize('running', 'i', 'body')` gives `(run,0,0,7)`;
    - `tokenize('running', 'i')` raises `42702`, id `field-ambiguous`, DETAIL naming `title, body`;
    - `field => 'nope'` raises `42703` `field-unknown`.
  - `tokenize_options_with_index`: `tokenize('x', 'i', 'body', stemmer => 'en')` raises `22023` `tokenize-options-with-index`.
  - `tokenize_not_bitbm25`: a btree index raises `not-a-bitbm25-index`.
  - `maybe_quote_values`: `AND` → `"AND"`, `apple` → `apple`, `''` → `''`, `a b` → `"a b"`, NULL → NULL.
  - `permission_denied_without_select`: a role without SELECT on `t`; `tokenize('x', 'i', 'body')` raises `42501` `permission-denied`. With `GRANT SELECT (body) ON t`, it succeeds (column privilege).
  - `rls_hides_paths_and_terms` (R38): a table with a jsonb column and a row policy hiding a row whose key is `secret`, queried as a role the policy applies to:
    - `tokenize('x', 'i', path => '{secret}')` raises `permission-denied`;
    - `field-ambiguous`'s DETAIL lists no path;
    - (with Task A11) `explain_query(.., 'sec*', ..)` has `expansions[0].first` null and `"hidden"` set.
- [ ] **Step 2: Run** `cargo pgrx test pg18 tokenize`. Expected: FAIL.
- [ ] **Step 3: Implement.** Write the four pages and their README rows.
- [ ] **Step 4: Run** pg18, then pg17. Expected: PASS, along with `every_error_id_has_page`.
- [ ] **Step 5: Commit:** `git commit -m "pg: bitbm25.tokenize and maybe_quote; field resolution and its ids"`

### Task A8: Standalone `highlight`, `highlight_ansi`, `highlight_info`; the truncation NOTICE

**Files:**
- Modify: `pg/src/sql.rs`, `pg/src/functions.rs`, `pg/src/functions_tests.rs`, `pg/src/diag.rs` (`Diag::notice`, R30)
- Create: `pg/docs/errors/{highlight-no-query,highlight-truncated}.md`, `pg/t/034_functions_notice.pl` (R10)

**Interfaces** (SQL, spec "Highlighting"):

```sql
bitbm25.highlight(document text, begin_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                  query text DEFAULT NULL, <R24>) RETURNS text                    -- STABLE PARALLEL SAFE
bitbm25.highlight(document text[], begin_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                  query text DEFAULT NULL, <R24>) RETURNS text[]                  -- STABLE PARALLEL SAFE
bitbm25.highlight_ansi(document text, wrap_to integer DEFAULT NULL, query text DEFAULT NULL, <R24>)
  RETURNS text                                                                   -- STABLE PARALLEL SAFE
bitbm25.highlight_info(document text, query text DEFAULT NULL, <R24>) RETURNS jsonb  -- STABLE PARALLEL SAFE
```

```rust
// pg/src/functions.rs
/// Raises `highlight-truncated` once per top-level statement (R10); installs the hooks on first use.
/// Per-backend state: the statement's flag, whether the hooks are in, the nesting level.
pub(crate) fn notice_truncated(read_bytes: usize, document_bytes: usize);
```

Behaviour:
- `query` NULL at execution (the support function, Task A9, bound nothing) raises `highlight-no-query` (`42601`), HINT "pass `query => '<tinql>'`, or call it on the column the `==>` searches".
- The query is parsed with the standalone field (`tinql::parse`), cached per call site (R31).
- `highlight_ansi` wraps marks in `\x1b[1m`/`\x1b[22m`. With `wrap_to > 0`, it rewraps at whitespace to that many characters before marking, and no mark is split.
- `highlight_info` returns the keys `marks` (merged, `[start, end, [parts..]]`, byte offsets, half-open), `parts`, `truncated`, `read_bytes` and `document_bytes`.
- The NOTICE:
  - DETAIL: `only the first <read_bytes> of <document_bytes> bytes of a document were highlighted (the field's analyzer stacks tokens)`;
  - HINT: `use bitbm25.highlight_info to see where; highlight an expression column with a non-stacking analysis, e.g. bitbm25.alias(body, 'plain')`.

Steps:

- [ ] **Step 1: Write the failing tests:**
  - `highlight_tin_examples`:
    - `highlight('run runs running runner', query => 'runs', stemmer => 'en')` is `<b>run</b> <b>runs</b> <b>running</b> runner`;
    - `highlight('send email now', '<b title="$QUERY_PART">', '</b>', 'email*')` is `send <b title="MATCHES email.*">email</b> now`;
    - `highlight('b a b', query => 'a BEFORE b')` is `b <b>a</b> <b>b</b>`;
    - `highlight('a x b', query => '"a _ b"')` is `<b>a x b</b>`;
    - `highlight('t0 t1', query => 't0 OR (t1 AND t9)', tokenizer => 'whitespace')` is `<b>t0</b> <b>t1</b>`.
  - `highlight_not_excluded`: `highlight('a b c', query => 'a OR (b AND NOT c)', tokenizer => 'whitespace')` is `<b>a</b> <b>b</b> c`.
  - `highlight_one_position_phrase` (the spec's "stacked one-position phrase"): `highlight('abcd', query => '"abc"', tokenizer => 'edge_ngram', ngram_min => 1, ngram_max => 3)` is `<b>abc</b>d`. The word's grams `a`, `ab` and `abc` share position 0, so the query is a top-level `AllAt`, and the mark ends at the matched `abc` (R28).
  - `highlight_stacked_phrase`: `highlight('xabcx', query => '"abc"', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)` is `x<b>abc</b>x`. The query's grams lower to a chain of one-position `AllAt` slots, which mark as one interval. Its bytes run from the matched tokens only (R28), not to `cx`.
  - `highlight_array`: `highlight(ARRAY['a b', NULL, 'c a'], query => 'a', tokenizer => 'whitespace')` is `{"<b>a</b> b",NULL,"c <b>a</b>"}`.
  - `highlight_null_inputs`: a NULL document or tag gives NULL.
  - `highlight_no_query`: `SELECT bitbm25.highlight('a')` raises `42601` `highlight-no-query`.
  - `highlight_ansi_bold`: `highlight_ansi('a b', query => 'b', tokenizer => 'whitespace')` is `E'a \x1b[1mb\x1b[22m'`. With `wrap_to => 3` on `'aa bb cc'` and `query => 'bb'`, it is `E'aa\n\x1b[1mbb\x1b[22m\ncc'`.
  - `highlight_info_keys`: `highlight_info('fuji apple', query => 'apple OR "fuji apple"')` is `{"marks": [[0, 10, ["apple", "\"fuji apple\""]]], "parts": ["apple", "\"fuji apple\""], "truncated": false, "read_bytes": 10, "document_bytes": 10}`.
  - TAP `t/034_functions_notice.pl`: real top-level `psql` statements, with NOTICEs read from `psql`'s stderr. `big(t text)` is a table of one row, `repeat('x', 400000) || ' needle'`, and `HL` stands for `bitbm25.highlight(big.t, query => 'nee', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)`.
    - `notice_once_per_statement`:
      - a warm-up truncating statement runs first;
      - `SELECT HL FROM big, generate_series(1, 3)` gives exactly 1 NOTICE, with the id `highlight-truncated` in its HINT and DETAIL `only the first 349525 of 400007 bytes of a document were highlighted (the field's analyzer stacks tokens)`;
      - the same statement again gives 1 more;
      - a plpgsql function running `SELECT HL FROM big` through SPI, called by `SELECT f() FROM generate_series(1, 3)`, gives 1;
      - a `DO` block running it three times gives 1;
      - all with `max_parallel_workers_per_gather = 0`.
    - `notice_after_error`: `SELECT HL, 1 / (g - 1) FROM big, generate_series(1, 1) g` truncates, then fails at execution (division by zero). A following `SELECT HL FROM big` still gives its NOTICE (R10).
  - `no_hooks_until_truncation` (`#[pg_test]`): in a fresh backend, a non-truncating highlight leaves `ExecutorStart_hook` as it was. The test compares the pointer through a test-only SQL function `test_fn_hooks_installed() -> bool` in `functions_tests.rs`. After a truncation, the function returns true.
- [ ] **Step 2: Run** `cargo pgrx test pg18 highlight` and `PGPORT=29418 ./check.sh 18` (TAP). Expected: FAIL.
- [ ] **Step 3: Implement** and write the two pages.
- [ ] **Step 4: Run** pg18 then pg17, and `./check.sh` for each. Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "pg: highlight, highlight_ansi, highlight_info; truncation NOTICE once per statement"`

### Task A9: Binding the statement's query (support function and `_bound` twins)

**Files:**
- Modify: `pg/src/functions.rs`, `pg/src/sql.rs`, `pg/src/functions_tests.rs`
- Create: `pg/docs/errors/highlight-options-conflict.md`

**Interfaces:**

```sql
bitbm25_highlight_support(internal) RETURNS internal   -- IMMUTABLE PARALLEL UNSAFE, attached by
  -- ALTER FUNCTION .. SUPPORT to highlight (both), highlight_ansi and highlight_info in an
  -- extension_sql! block (finalize); Task A10 attaches it to the snippet functions it declares
bitbm25.highlight_bound(document text, begin_tag text, end_tag text, queries text[], index oid,
                        attno int2, path text[], <R24>) RETURNS text             -- STABLE PARALLEL SAFE
-- likewise highlight_bound(text[], ..) RETURNS text[], highlight_ansi_bound and highlight_info_bound:
-- each its function's arguments with `query` replaced by
-- `queries text[], index oid, attno int2, path text[]`. The snippet twins are Task A10's.
```

```rust
// pg/src/functions.rs
#[pg_guard] unsafe extern "C-unwind" fn highlight_support(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
#[cfg(any(test, feature = "pg_test"))] thread_local! { static LAST_BINDINGS: RefCell<Vec<serde_json::Value>> } // R29
// functions_tests.rs: `test_fn_bindings(sql text, types regtype[] DEFAULT '{}') RETURNS jsonb` (R29)
/// Step 1: the document's identity.
enum DocId { Var { varno: i32, varattno: i16, levelsup: u32 }, Json { var: .., path: Vec<String> }, Expr(*mut pg_sys::Node) }
fn doc_identity(root: *mut pg_sys::PlannerInfo, document: *mut pg_sys::Node) -> DocId;
/// Steps 2–3: every positive `==>` on the document, right sides lifted to the call's level.
fn collect_queries(root: *mut pg_sys::PlannerInfo, doc: &DocId) -> Vec<*mut pg_sys::Node>;
/// Step 4: the index field (catalog, as Lead's `find_matching_tin_index`).
fn find_index(root: *mut pg_sys::PlannerInfo, doc: &DocId, quals: &[*mut pg_sys::Node]) -> Option<(pg_sys::Oid, i16, Option<Vec<String>>)>;
```

Behaviour: spec "Binding the statement's query", steps 1–4, with R16 and R17.
- With `query` given, the call is bound only when the document is an index field. Its `queries` is `ARRAY[query]`.
- `root` NULL leaves the call unchanged.
- With `query` NULL and nothing found, the call is left unchanged (it raises `highlight-no-query` when run).
- Step 1's normalization also strips `PlaceHolderVar` wrappers (to their `phexpr`), as it clears `varnullingrels`. A pulled-up subquery's expression under an outer join arrives wrapped in one, and Query shape's ruling 26 matches documents the same way.
- A document that is a subquery's or CTE's column is translated through that query's target list (step 1) down to a base table's column or expression. Step 4 looks up that table's indexes. A column that translates to no base table's column or expression stays unbound.
- Two candidate indexes with different field settings raise 0b's `index-settings-conflict`.
- `highlight-options-conflict` (`22023`) per R25, at execution.
- The `_bound` twins cache per call site (R31).

Steps:

- [ ] **Step 1: Write the failing tests.**
  - Tables:
    - `docs(id int PRIMARY KEY, body text, tags text[], meta jsonb)` with `docs_idx USING bitbm25 (body bitbm25_text_ops (stemmer = 'en'), tags, meta) WITH (positions = true)`. Positions are on for the phrase queries; 0b's default is off.
    - `authors(id int, bio text)` with `authors_idx USING bitbm25 (bio)`.
    - `src(id int)`.
  - Every bound call marks with the field's analysis: standard, and `body` stemmed.
  - "Decision" means `test_fn_bindings(sql)` (R29) returns, for the call, the bound queries `['apple']`, the index `docs_idx` and the column's `attno`, or `unbound`.
  - "Run" means the statement also executes and returns `<b>apple</b> pie` for the row `apple pie`. A place marked run that 0b turns out not to plan becomes decision-only, with a ledger line.
  - `bound_search_places` (`SELECT bitbm25.highlight(<doc>) .. <place>`), one sub-case per place of step 2:
    - plain `WHERE body ==> 'apple'`: decision and run;
    - `WHERE body ==> 'apple' GROUP BY body` with `highlight(body)` in the target list: decision and run (on 18, through R35's group-RTE expansion);
    - `HAVING` (`GROUP BY body HAVING body ==> 'apple'`, which Postgres moves to `WHERE`): decision and run;
    - inner `JOIN authors a ON a.id = docs.id AND docs.body ==> 'apple'`: decision and run;
    - the nullable side, `docs d LEFT JOIN authors a ON a.id = d.id AND a.bio ==> 'apple'` with `highlight(a.bio)`: decision bound, and run;
    - the preserved side, the same `ON` with `d.body ==> 'apple'` and `highlight(d.body)`: decision `unbound`;
    - `FULL JOIN .. ON` holding `==>` on either side: decision `unbound` for both sides;
    - a subquery in `FROM` (`OFFSET 0`, so it isn't pulled up): decision and run;
    - a `MATERIALIZED` CTE with one alias, `WITH c AS MATERIALIZED (SELECT * FROM docs WHERE body ==> 'apple') SELECT highlight(c.body) FROM c`: decision and run. The `==>` is inside the CTE, on its base table, so 0b plans it;
    - two aliases of one CTE kept apart, `WITH c AS MATERIALIZED (SELECT * FROM docs) SELECT highlight(c1.body) FROM c c1, c c2 WHERE c2.body ==> 'apple'`: decision `unbound` for `c1.body`, bound for `c2.body`;
    - two aliases of one table, `docs d1, docs d2 WHERE d2.body ==> 'apple'` with `highlight(d1.body)`: decision `unbound`, and run raises `highlight-no-query`;
    - a `JOIN .. USING (body)` column: decision;
    - `UPDATE docs SET id = id WHERE body ==> 'apple' RETURNING bitbm25.highlight(body)`: decision and run;
    - `MERGE INTO docs USING src ON docs.id = src.id AND docs.body ==> 'apple' WHEN MATCHED THEN UPDATE SET id = docs.id RETURNING highlight(docs.body)`: decision. `transform_MERGE_to_join` has already moved the `ON` condition into an inner join's quals.
    - The same with `WHEN NOT MATCHED BY SOURCE THEN DELETE` added, which keeps it in `mergeJoinCondition`: decision;
    - `MERGE .. WHEN MATCHED AND docs.body ==> 'apple' THEN UPDATE ..` (action quals): decision;
    - `INSERT .. ON CONFLICT (id) DO UPDATE .. WHERE docs.body ==> 'apple' RETURNING highlight(docs.body)` (`onConflictWhere`): decision;
    - `EXISTS` pulled up into a semi-join, `WHERE EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple')`: decision and run;
    - `IN` pulled up, `WHERE id IN (SELECT a.id FROM authors a WHERE docs.body ==> 'apple')`: decision;
    - a SubLink left in the quals, `WHERE EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple' OFFSET 0)`: decision. `OFFSET` keeps it a SubLink: `simplify_EXISTS_query` refuses `limitOffset`.
    - a `==>` in a scalar subquery's target list, `WHERE (SELECT docs.body ==> 'apple')`: decision `unbound` (not a place of step 2; R17).
  - `scan_rows_always_marked`: 200 random TINQL queries over terms, phrases and patterns (no `*`, no top-level `NOT`). For every row `WHERE body ==> q` returns, `highlight(body) <> body` (spec "Exactness": the highlight's `Matcher` is the recheck's). Run.
  - `bound_not_excluded`:
    - `WHERE NOT (body ==> 'pie') AND body ==> 'apple'`: decision `['apple']`;
    - `WHERE (body ==> 'apple') IS FALSE`: decision `unbound`;
    - `WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple')` (a `JOIN_ANTI` by then): decision `unbound` (R17).
  - `bound_several_or`: `WHERE body ==> 'apple' AND body ==> 'pie'` on `apple pie` gives `<b>apple</b> <b>pie</b>`. Run.
  - `bound_array_and_jsonb`. Run.
    - `highlight(tags) WHERE tags ==> 'red'` on `{'red car','blue'}` gives `{"<b>red</b> car",blue}`;
    - `highlight(meta->>'title') WHERE meta->>'title' ==> 'apple'` on `{"title": "Apple pie"}` gives `<b>Apple</b> pie` (the jsonb sub-field's analysis, case-folded), with decision `path = {title}`.
  - `bound_explicit_query_takes_field_analysis`: the field has `stemmer = 'en'`; `SELECT highlight(body, query => 'running') FROM docs WHERE id = 1` on `run` gives `<b>run</b>`. Standalone, without the stemmer, `highlight('run', query => 'running')` gives `run`.
  - `bound_options_conflict`: `highlight(body, stemmer => 'fr') .. WHERE body ==> 'x'` raises `22023` `highlight-options-conflict`. With `stemmer => 'en'` (the field's), no error.
  - `bound_right_side_levels`:
    - a `$1` parameter (prepared, `plan_cache_mode = force_generic_plan`) is bound, and evaluated: run;
    - an enclosing level's Var, at the call's own level (no lifting): `SELECT (SELECT highlight(d.body) FROM docs d WHERE d.body ==> a.bio LIMIT 1) FROM authors a` has decision `[a.bio]` (0b evaluates the outer Var as a `PARAM_EXEC`). Run;
    - a `==>` one level up, lifted with `IncrementVarSublevelsUp`: `SELECT (SELECT highlight(d.body)) FROM docs d, authors a WHERE d.body ==> a.bio` has decision `[a.bio]` with `varlevelsup = 1`. Decision only, since 0b refuses the join clause;
    - a right side on a semi-join's inner side, `SELECT highlight(d.body) FROM docs d WHERE EXISTS (SELECT 1 FROM authors a WHERE d.body ==> a.bio)`: decision `unbound` (R17 (a): `a` exists only inside the `JOIN_SEMI`);
    - above grouping, `SELECT highlight(d.body) FROM docs d JOIN authors a ON d.body ==> a.bio GROUP BY d.body`: decision `unbound` (R17 (c)). With `GROUP BY d.body, a.bio`: decision `[a.bio]`;
    - across an outer join, `SELECT highlight(d.body) FROM src s LEFT JOIN (docs d JOIN authors a ON d.body ==> a.bio) ON s.id = d.id`: decision `unbound` (R17 (b)).

    The `$1` case calls `test_fn_bindings(sql, '{text}')`.
  - `bound_partial_index`: the only index is partial, `WHERE id > 0`. With `AND id > 5` the decision is bound; without, `unbound`.
  - `bound_retired_skipped`: with the only index `retired`, decision `unbound`.
  - `bound_null_right_side` (R20): `SELECT bitbm25.highlight_bound('apple pie', '<b>', '</b>', ARRAY[NULL::text], 'docs_idx'::regclass, 1::int2, NULL, <R24 NULLs>)` returns `apple pie`.
  - `plain_plan_unchanged`: `EXPLAIN (VERBOSE, COSTS OFF)` of `SELECT id FROM docs WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC LIMIT 10` equals its text at W2 (a golden string in the test). The binding key in `score_bound(ctid, K)` is a per-backend counter (`plan.rs:222`), so it is masked (`K` replaced by `<K>`) on both sides.
- [ ] **Step 2: Run** `cargo pgrx test pg18 bound_`. Expected: FAIL.
- [ ] **Step 3: Implement.**
  - The partial-index test follows Lead: `eval_const_expressions`, `canonicalize_qual`, `ChangeVarNodes(pred, 1, varno)`, `predicate_implied_by`.
  - Expressions are renumbered to varno 1 for comparison.
  - The jsonb sub-field parser takes `->>`, `#>>` and a `->` chain of constant keys.
- [ ] **Step 4: Run** pg18, then pg17. Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "pg: bind highlights to the statement's ==> (support function, _bound twins)"`

### Task A10: Snippets

**Files:**
- Modify: `pg/src/sql.rs`, `pg/src/functions.rs`, `pg/src/functions_tests.rs`
- Create: `pg/docs/errors/snippet-option-invalid.md`

**Interfaces** (SQL; spec "Snippets (ParadeDB)"):

```sql
bitbm25.snippet(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                max_num_chars int DEFAULT 150, query text DEFAULT NULL) RETURNS text
bitbm25.snippets(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                 max_num_chars int DEFAULT 150, "limit" int DEFAULT 5, "offset" int DEFAULT 0,
                 sort_by text DEFAULT 'score', query text DEFAULT NULL) RETURNS text[]
bitbm25.snippet_positions(document text, "limit" int DEFAULT NULL, "offset" int DEFAULT NULL,
                          query text DEFAULT NULL) RETURNS int[]
-- all STABLE PARALLEL SAFE (they read df)
-- their twins snippet_bound, snippets_bound, snippet_positions_bound (`query` replaced by
-- `queries text[], index oid, attno int2, path text[]`), and `ALTER FUNCTION .. SUPPORT
-- bitbm25_highlight_support` for the three, declared here (Task A9's support function)
```

Behaviour:
- `snippet_positions` returns a two-dimensional `int[]` (`{{start,end},..}`; SQL has no `int[][]` type distinct from `int[]`).
- In a bound call, `df` per mark term comes from `Search::in_schema(schema, all_parts, Pred::Leaf { field, Or(terms), Bm25 }).stats()`. It is asked only for terms not yet in the call site's `df` cache (R31), so each term is looked up once per statement. Standalone calls use R7's `df = 1`.
- A truncated call raises `highlight-truncated` as Task A8's functions do (spec: "every text-returning highlight and snippet function"; `snippet_positions` too, R36). `fragments` then reads only the prefix `highlights` read (`read_bytes`), so the cap bounds it too.
- `snippet-option-invalid` (`22023`) for `max_num_chars < 1`, a negative `limit` or `offset`, or a `sort_by` other than `score` and `position`.
- NULL results per R9.

Steps:

- [ ] **Step 1: Write the failing tests:**
  - `snippet_window_and_escape`:
    - `snippet('a < b ' || repeat('x ', 100) || 'apple', max_num_chars => 20, query => 'apple')` is `x x x <b>apple</b>`. Fragments open at byte 0, then at `x7` (byte 20) and every tenth `x` after it. The last one opens at `x97` (byte 200) and takes `apple` (206..211, `211 − 200 ≤ 20`), and it is the only one with a mark.
    - `snippet('<i>apple</i>', query => 'apple')` is `&lt;i&gt;<b>apple</b>&lt;/i`. The fragment ends at its last token's end (byte 11), so the final `>` is not in it, as in Tantivy.
  - `snippet_null_when_unmatched`: `snippet('pear', query => 'apple')` is NULL; `snippet_positions('pear', query => 'apple')` is NULL; `snippets('pear', query => 'apple')` is `{}`.
  - `snippets_limit_offset_sort`: a 600-byte text with `apple` at three places 200 bytes apart and `apple apple` at the third, `max_num_chars => 50`:
    - `snippets(..)` gives 3 fragments, the third first;
    - `sort_by => 'position'` gives text order;
    - `"offset" => 1, "limit" => 1` gives the second best only.
  - `snippet_positions_values`: `snippet_positions('I like apples and apple pie', query => 'apple')` is `{{18,23}}`. Bound on a field with `stemmer = 'en'` (`WHERE body ==> 'apple'` on that row), it is `{{7,13},{18,23}}`.
  - `snippet_bound_uses_df`: a table where `rare` has df 1 and `common` df 100. `snippet(body, max_num_chars => 10) WHERE body ==> 'rare OR common'` on a row `common ... rare` (beyond one window) picks the fragment holding `rare`.
  - `snippet_option_invalid`: `max_num_chars => 0`, `"limit" => -1`, `sort_by => 'x'` each raise `22023` `snippet-option-invalid`, DETAIL naming the valid values.
  - `snippet_fuzzy_marked`: `snippet('apple', query => 'aple~1')` is `<b>apple</b>` (spec: a superset of ParadeDB).
- [ ] **Step 2: Run** `cargo pgrx test pg18 snippet`. Expected: FAIL.
- [ ] **Step 3: Implement** and write the page.
- [ ] **Step 4: Run** pg18, then pg17. Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "pg: snippet, snippets, snippet_positions (Tantivy's fragments)"`

### Task A11: `explain_query` and `explain_error`

**Files:** Create: `pg/src/inspect.rs`. Modify: `pg/src/sql.rs`, `pg/src/lib.rs`, `pg/src/functions_tests.rs`.

**Interfaces:**

```sql
bitbm25.explain_query(index regclass, query text, field text DEFAULT NULL, path text[] DEFAULT NULL)
  RETURNS jsonb                                                                  -- STABLE PARALLEL SAFE
bitbm25.explain_query_text(index regclass, query text, field text DEFAULT NULL, path text[] DEFAULT NULL)
  RETURNS text LANGUAGE sql AS 'SELECT jsonb_pretty(bitbm25.explain_query($1, $2, $3, $4))'   -- R27
bitbm25.explain_error(id text) RETURNS text                                      -- STABLE PARALLEL SAFE
```

```rust
// pg/src/inspect.rs
pub(crate) fn explain_query(index: pg_sys::Oid, query: &str, field: Option<&str>, path: Option<Vec<String>>) -> pgrx::JsonB;
pub(crate) fn explain_error(id: &str) -> String;
/// Every page, compiled in: `include_str!` of each `pg/docs/errors/<id>.md`.
const ERROR_PAGES: &[(&str, &str)];
```

`explain_query`'s keys in part A:
- `index`, `field`;
- `analysis`: `index_analyzer`, `search_analyzer`, `positions`, `position_gaps`, `k1`, `b`;
- `query`;
- `tree` (from `ExplainNode`: `kind`, `tinql`, `span` or null, `kids`);
- `expansions`: `node`, `first`, `count`;
- `terms`: `term`, `df`, `weight`;
- `stats`: `rows`, `avglen`.

A parse failure returns `{"error": {"id": <our id via engine_mapping>, "span": [s, e] | null, "message": <construct>, "hint": <the mapping's hint>}}`. `field-ambiguous`, `field-unknown`, `permission-denied` and `not-a-bitbm25-index` still raise.

Steps:

- [ ] **Step 1: Write the failing tests:**
  - `explain_query_keys`: on `docs_idx`, field `body`, `apple OR appl*`:
    - `analysis.index_analyzer` equals the descriptor's text;
    - `tree.kind == 'or'`;
    - one expansion whose `count` equals `SELECT count(DISTINCT token) FROM docs, bitbm25.tokenize(body, 'docs_idx', 'body') WHERE token LIKE 'appl%'` (the field's index analyzer, stemmed, so its terms are the index's);
    - `terms[0].df` equals the count of rows matching `body ==> 'apple'`;
    - on a freshly loaded table with no deletes, so `df` counts no excluded rows.
  - `explain_query_every_node_kind`: one query per construct, each `tree` containing the kinds QL's lowering gives (`tin.rs` tests 1539-1559):
    - `apple`: `term`;
    - `"fuji apple"`: `phrase`;
    - `apple~1`: `fuzzy` (R32);
    - `inter*`: `unscored` over `prefix`;
    - `*tion` and `MATCHES ap.*`: `unscored` over `regex`;
    - `[a TO c]`: `unscored` over `range`;
    - `*`: `unscored` over `any_term`;
    - `a NEAR/3 b`, `a THEN/3 b`, `WITHIN 5 (..)`: `span`, with its `gaps`/`ordered`/`unordered`/`max_width` kids as lowered;
    - the five relations: `span` over `before`, `after`, `containing`, `contained_by` and `overlapping`;
    - `NOT ENCLOSES`, `NOT ENCLOSED BY`, `NOT OVERLAPPING`: `not_containing`, `not_contained_by`, `non_overlapping`;
    - `IN FIRST 3 WORDS`: `window`.

    The assertion is that each listed kind occurs in that query's `tree`. A kind QL never produces (`wildcard`: QL lowers wildcards to `prefix` or `regex`) stays in `ExplainNode`'s list because the engine's `Query` has it, but has no case.
  - `explain_query_syntax_error_is_data`: `explain_query('docs_idx', 'apple AND )', 'body')` does not raise. It returns `{"error": {"id": "query-syntax", "span": [s, e], "message": .., "hint": ..}}`, where `[s, e]` is the `Diagnostic::Refused` span that `tinql::parse` gives for the same text.
  - `explain_query_text_twin`: `explain_query_text(..)` equals `jsonb_pretty(explain_query(..))`.
  - `explain_error_pages` (`#[test]`, no server, as 0b's `every_error_id_has_page`): the ids in `ERROR_PAGES` are exactly the files in `pg/docs/errors/` other than `README.md`, each with the file's text.
  - `explain_error_values` (`#[pg_test]`): `explain_error('highlight-no-query')` equals its page. `explain_error('nope')` returns every id, one per line, sorted.
- [ ] **Step 2: Run** `cargo pgrx test pg18 explain_`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** pg18, then pg17. Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "pg: explain_query (jsonb and text), explain_error"`

### Task A12: `index_info`; `verify` and `cache_bytes` on `regclass`

**Files:** Modify:
- `pg/src/inspect.rs`, `pg/src/functions_tests.rs`;
- `pg/src/sql.rs`: 0b's `verify(oid)` and `cache_bytes(oid)` replaced, and the `bitbm25_privileges` REVOKEs updated;
- `pg/src/verify.rs`: `verify::verify` gains `deep: bool`. This is 0b's file, and the spec's `deep` argument needs it.
- 0b's callers pass `'x'::regclass` or an oid, which casts to `regclass` implicitly, so no other file changes.

**Interfaces:**

```sql
bitbm25.index_info(index regclass) RETURNS jsonb              -- STABLE PARALLEL RESTRICTED
bitbm25.index_info_text(index regclass) RETURNS text LANGUAGE sql  -- jsonb_pretty (R27); STABLE PARALLEL RESTRICTED
-- (explain_query_text: STABLE PARALLEL SAFE, as explain_query)
bitbm25.verify(index regclass, deep boolean DEFAULT true) RETURNS void   -- VOLATILE PARALLEL UNSAFE
bitbm25.cache_bytes(index regclass) RETURNS bigint            -- VOLATILE PARALLEL UNSAFE
-- REVOKE EXECUTE ON FUNCTION bitbm25.verify(regclass, boolean), bitbm25.cache_bytes(regclass) FROM PUBLIC
```

`index_info`'s keys:
- `index`, `table`, `extension_version` (running), `formats` (`layout`, `descriptor`, `segment`; R15), `retired`;
- `options`: `stored` (the reloptions as written) and `built` (the descriptor);
- `fields`: per field `name`, `column`, `analyzer`, `search_analyzer`, `k1`, `b`, `positions`, `position_gaps`;
- `columns`: per column `name`, `kind`, `type`, `typmod`, `collation`;
- `order_field`;
- `json_paths`: `count`, and `first` (at most 1,000). The keys come from rows, so under row-level security (`rls_applies`) `first` is `null`, with `"hidden": "row-level security"`, as Analysis's `check_select` keeps jsonb keys from RLS-restricted readers;
- `generation`;
- `segments`: `count`, `rows`, `excluded`, `bytes`, and `first` (at most 64, each `rows`, `excluded`, `bytes`, `schema`);
- `pending`: `rows`, `bytes`, `max_mutable_segment_size`;
- `merge_debt`: `excluded_fraction`, `dead_percent_threshold`;
- `metapage`: `claims`, `capacity`;
- `cache`: `files`, `bytes`.

`verify(deep => false)` runs `Segment::verify` (checksums and layout) instead of `verify_deep`; the rest of 0b's `verify::verify` is unchanged (it gains a `deep: bool` argument). All four functions open the index with `am::open_bitbm25_index` (`not-a-bitbm25-index`) and call `require_select` (spec "Inspection": "All take `regclass` .. require `SELECT`"):
- `index_info`, `verify` and `cache_bytes` pass every key column of the index;
- `explain_query` (Task A11) and `tokenize` pass the resolved field's column.

Steps:

- [ ] **Step 1: Write the failing tests:**
  - `index_info_matches_counters`: after inserts, a flush and deletes, `index_info`'s `generation`, `pending.rows`, `segments.count` and `segments.excluded` equal 0b's `test_generation`, `test_pending_rows`, `test_segments` and `test_excluded`.
  - `index_info_lists_fields_and_columns`: on `docs_idx`, `fields` names `body`, `tags` and the jsonb settings, and `columns` lists none.
  - `index_info_caps_lists`:
    - jsonb paths: rows with 1,100 distinct keys stop discovery at Covering's cap, so `json_paths.count == 1000` and `first` has length 1000;
    - segments: 70 flushes with no VACUUM (`max_mutable_segment_size` small) give `segments.count == 70`, `first` of length 64, and `rows` and `bytes` as totals over all 70. If 0b merges on flush, use its merge-policy test setting, with a ledger line.
  - `verify_regclass`: `verify('docs_idx')` and `verify('docs_idx', deep => false)` return. After one byte of a segment's cache file (found through `cache::index_dir`) is flipped, both raise `index-corrupted`.
  - `verify_oid_form_gone`: `to_regprocedure('bitbm25.verify(oid)') IS NULL`.
  - `cache_bytes_regclass`: after a query, `cache_bytes('docs_idx') > 0`.
  - `index_info_needs_select`: without SELECT on `docs`, it raises `permission-denied`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 index_info` and `verify_`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** pg18, pg17, and `./check.sh 18`. Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "pg: index_info; verify and cache_bytes on regclass"`

### Task A13: Docs for agents

**Files:** Create: `pg/docs/llms.txt`, `pg/docs/agent-skill/SKILL.md`, `pg/docs/functions/<name>.md` (one per SQL function name in schema `bitbm25`). Modify: `pg/src/functions_tests.rs`.

- `llms.txt` (ParadeDB's form) lists, one line each with a one-line summary:
  - the README's sections;
  - every `docs/errors/<id>.md`;
  - every `docs/functions/<name>.md`.
- `SKILL.md` teaches:
  - TINQL, with the tsquery-to-TINQL table (no converter);
  - the switches (GUCs and index options);
  - the error catalog and `explain_error`;
  - the inspection functions. It carries the spec's sentence: "when results look wrong, run `explain_query`; when a query is slow, run `EXPLAIN (ANALYZE)` and `index_info`".
- Each function page has `Signature`, `Arguments`, `Returns`, `Example`, `Errors`. `score_inspect`'s page (part B) says its `dense_ratio` default is NULL, not TIN's 0.10 (spec call 4).

Steps:

- [ ] **Step 1: Write the failing test** `every_function_has_page` (`#[pg_test]`). For each distinct `proname` in `pg_proc` of schema `bitbm25`, `concat!(env!("CARGO_MANIFEST_DIR"), "/docs/functions/<proname>.md")` exists (read with `std::fs` at run time, as 0b's page test reads `docs/errors`), and `docs/llms.txt` has a line naming it. The internal functions (the `_bound` twins, `score_bound`, `leaf`, the `test_*` helpers) are exempt: they are listed on one page, `internal.md`, which the test checks names each of them. Conversely, every file in `docs/functions/` and `docs/errors/` (other than `README.md`), and each `##` section of `pg/README.md`, has a line in `llms.txt` ("every page is listed").
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Write the pages.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit:** `git commit -m "docs: llms.txt, agent skill, a page per function"`

### Task A14: Lead equality (part A functions)

**Files:** Create: `pg/t/033_lead_functions.pl`.

The setup is `t/030_lead_compat.pl`'s: the same 20,000 texts in Lead and here, at TIN's defaults and at `tokenizer 'whitespace'`. It is skipped without `LEAD_PORT`. Part B appends its cases (Task B9).

- [ ] **Step 1: Write the test.** Equal output, row by row, for:
  - `lead_highlight_equal`: `tin.highlight(body[, tags, query])` and `bitbm25.highlight(..)`, over 200 queries from `t/lead_queries.txt` that both support. Cases: default tags; begin tag `<b class="$QUERY_LABEL" title="$QUERY_PART">`; `a BEFORE b`; stemmed words (`stemmer => 'en'`); prefix and mid-word wildcards (`email*`, `*tion`, `t?1`); fuzzy terms; phrases; `NOT`.
  - `lead_tokenize_equal`: `SELECT token FROM bitbm25.tokenize(t, <opts>)` against `tin.tokenize(t, <opts>)`, for every option TIN takes (`tokenizer`, `case_folding`, `accent_folding`, `long_tokens`, `max_token_bytes`, `graphemes`, `position_gaps`, `stemmer`) over 500 texts.
  - `lead_maybe_quote_equal`: 200 words (keywords, punctuation, `*`, `~`, quotes, spaces), leaving out the empty word (R33).
- [ ] **Step 2: Run** with `LEAD_PORT` set. Fix our side toward Lead where they differ (labels, rendering), and record each fix in the ledger. Expected: PASS.
- [ ] **Step 3: Commit:** `git commit -m "pg: Lead equality for highlight, tokenize, maybe_quote"`

### Task A15: Gate (part A)

**Files:** open-search-bench `bench/functions.py` (new); the ledger.

- [ ] **Step 1: Engine instruction counts** (`bench/det`; judged).
  - Build `bench` and `bench_v2` at W2 and at the head. Copy each binary aside. Then `sh bench/det/build.sh`.
  - Run `python3 bench/det/ab.py 6 '<W2>/bench run <seg> <queries.tsv> /dev/null' '<head>/bench run ..'` over the gate corpus (`/Volumes/ExternalData/gate-0a/corpus.txt`, `queries.tsv`, 250k docs), and the same for `bench_v2`.
  - Subtract the setup with `ab.py`'s `OPEN_A OPEN_B` commands (the same run over an empty `queries.tsv`), so each ratio is the workloads' own. This is the measurement Analysis's ledger (line 42) and Query language's Task 8 made, with `bench/det` in place of `scripts/engine-instr.py`.
  - Build: `bench build` under `ab.py`.
  - Pass: every query workload's median ratio ≤ 1.010, and the build ≤ 1.03 (R18).
- [ ] **Step 2: Extension, default paths** (R18): single-user `bench/det`, W2 against the head, as Task B10 Step 2, with Query shape's `ab.py` (from `main` or its branch). Judged: queries and planning ≤ 1.010, build ≤ 1.03.
  - Part A doesn't edit those paths, so a failure is a layout effect to find.
  - As a cross-check, `plain_plan_unchanged` passes and `git diff W2 -- pg/src/lib.rs` shows only `mod` lines.
- [ ] **Step 3: The spec's workloads** (`bench/functions.py`, top 10, 1 and 8 clients, Wikipedia 250k prefix on the release server).
  - Each is run and timed, and reported against our default top 10.
  - `bench/functions.py` also defines the pg_search counterparts (`pdb.snippet(body)`, `pdb.snippets(body, max_num_chars => 50)`, `paradedb.tokenize`), which the per-wave gate runs against ParadeDB.
  - The workloads:
  - `bitbm25.snippet(body)`;
  - `bitbm25.snippets(body, max_num_chars => 50)`;
  - `bitbm25.highlight(body)` (bound);
  - `bitbm25.tokenize` of a 10 kB text;
  - `highlight_ansi(body, 80)`.
- [ ] **Step 4: Record** the verdicts and numbers in the ledger.
  - A judged failure is fixed before merging: the default paths aren't edited by part A, so a failure means a layout effect to find.
  - An inconclusive result goes to the user.
- [ ] **Step 5: Commit** (both repositories): `git commit -m "functions: part A gate"`.

### Task A16: Whole-branch review and merge notes

- [ ] **Step 1:** Run the full suites:
  - `cargo test`;
  - `cargo test --features oracle`;
  - `cd pg && cargo pgrx test pg18` and `pg17`;
  - `./check.sh 18` and `./check.sh 17`.
  Expected: PASS.
- [ ] **Step 2:** A fresh reviewer reads the branch against the spec's part A. Fix the blocking findings.
- [ ] **Step 3:** Write the merge notes in the ledger, for the agent merging part A with Query shape:
  - Query shape's `AtLeast`: the exhaustive matches that need its arm (`highlight.rs`'s mark walk, `slot_positions` and `brute`; `explain.rs`'s `node`, `render` and label walk);
  - its `tinql::parse` signature change: the call sites in `functions.rs` and `inspect.rs`;
  - pages for its functions (`alias`, `match_bound`, `disjunction_max`, its GUCs) in `docs/functions/` and `llms.txt`, which `every_function_has_page` requires;
  - its error pages added to `inspect.rs`'s `ERROR_PAGES` and to `llms.txt`, which `explain_error_pages` and the listing test require;
  - `plain_plan_unchanged`'s golden text re-pinned if Query shape changed the plain plan's EXPLAIN text (Task B5 pins it again at W3a).
- [ ] **Step 4: Commit:** `git commit -m "functions: part A review fixes and merge notes"`

---

# Part B (after Query shape and part A merge)

The spec's part B, written against 0b's names. Query shape owns `plan.rs` and `exec.rs` in wave 3 and may restructure them, so Task B0 re-reads them, and each task here names the function it edits, not lines.

### Task B0: Refresh

- [ ] **Step 1:** Worktree `piece-functions-b` from W3a; `pgrx-fn` reused.
- [ ] **Step 2:** Check against the merged code, and record in the ledger:
  - Query shape's interfaces ("Interfaces assumed", last group);
  - 0b's `bind_scores`, `is_score_of`, `Private` (`encode`/`decode`), `Inner` (`above`, `last`, `slot`, `evaluate_leaf`), `score_bound` and `score_function` as Query shape left them;
  - Query shape's plan.
  Rewrite any task step whose names moved before starting it.
- [ ] **Step 3:** Add to `functions_tests.rs` the spec's part-A tests that need Query shape's surface. Run: PASS, or fix part A's code here.
  - `highlight_join_query_text`: `SELECT highlight(p.body) FROM posts p JOIN authors a ON p.body ==> a.topics` marks `a.topics`'s terms. It runs now that Query shape evaluates the join clause through `match_bound`.
  - `highlight_any_array`: `WHERE body ==> ANY (ARRAY['apple', 'pie'])` binds both elements and marks both words.
  - `highlight_alias_field`: an index on `(body, bitbm25.alias(body, 'plain'))`; `highlight(bitbm25.alias(body, 'plain')) WHERE bitbm25.alias(body, 'plain') ==> 'running'` marks with the alias field's analysis, and `tokenize(.., field => 'plain')` resolves it.
  - `highlight_constant_score_text`: `WHERE body ==> '(apple pie)^=1'` marks `apple` and `pie` (the `^=c` text parsed whole, its constant ignored).
  - `highlight_at_least`: `WHERE body ==> 'AT LEAST 2 OF [a, b, c]'` on `a b` marks both.
  - `explain_query_at_least`: its `tree` has an `at_least` node.
- [ ] **Step 4: Commit:** `git commit -m "functions B: refresh against Query shape"`

### Task B1 (engine): `Search::without_scoring`

**Files:** `src/lib.rs` (the one method), `tests/functions.rs`.

**Interface:** `pub fn without_scoring(self, drop: impl Fn(u16, &str) -> bool) -> Search`. The same matches, with every term `drop(field, term)` holds weighted 0 in every leaf, and every bound recomputed.

- [ ] **Step 1: Failing tests:**
  - `without_scoring_same_matches`: count equal over 300 random preds;
  - `without_scoring_pruned_equals_exhaustive`: top 10 pruned equals unpruned bit for bit;
  - `without_scoring_drops_terms`: on `t1 OR t2`, with `t1` dropped, every score equals the `t2`-only leaf's score on rows holding `t2`, and 0 elsewhere.
- [ ] **Steps 2–4:** run (FAIL), implement, run (PASS).
- [ ] **Step 5: Commit:** `git commit -m "search: without_scoring (dense and stop-word elision, pruned)"`

### Task B2 (engine): `src/rescore.rs`

**Files:** `src/rescore.rs` (new), `src/lib.rs` (`mod rescore; pub use rescore::{Policy, Rescore, ScoreExplain};`).

**Interfaces:**

```rust
pub struct Policy { pub dense_ratio: Option<f64>, pub stop_words: Vec<String>, pub add: bool /* term_add vs term_replace */,
                    pub edits: BTreeMap<u16, Vec<String>> /* per field, analyzed with its index analyzer */ }
pub struct Rescore { /* per scan: the Pred, weighted terms after the policy, CollectionStats, pinned terms */ }
impl Rescore {
    /// `stats` covers the scored terms and every field's edit terms (spec "How it runs": a
    /// statistics-only `Search` whose predicate adds each field's edit terms as an `Or` leaf);
    /// `pinned` per leaf ordinal from `Query::pinned_terms` on the parsed query.
    pub fn new(pred: &Pred, schema: &Schema, stats: CollectionStats, policy: &Policy, pinned: &[HashSet<String>]) -> io::Result<Rescore>;
    /// One row: leaf truths as the scan's (`Cursor::leaves()` order); `text(field)` the row's value
    /// of that field; `k1`, `b` the call's overrides, each None meaning every field's own value
    /// (a field's `b` stays its own under a `k1`-only call). One f64, rounded once, in
    /// `Eval::score`'s order; dis-max takes its best child.
    pub fn score(&self, truths: &[Truth], text: &dyn Fn(u16) -> Option<TextValue>, k1: Option<f64>, b: Option<f64>) -> f32;
    pub fn explain(&self, truths: &[Truth], text: &dyn Fn(u16) -> Option<TextValue>, k1: Option<f64>, b: Option<f64>) -> ScoreExplain;
}
```

- [ ] **Step 1: Failing tests** (`rescore::tests`, `cfg(test)`). They call the oracle's public entry points (`oracle::search`, as 0a's tests do); `Eval` itself is private to `oracle.rs`.
  - `rescore_equals_oracle`: 2,000 random preds (dis-max included) × random k1 ∈ [0, 10000], b ∈ [0, 1]. The override goes in as the schema field's params of the index the oracle searches (the spec's "Exactness"). No term edits; bit for bit;
  - `term_add_counts_once`: `term_add` on two TRUE leaves of one field adds the term once;
  - `stop_word_not_readded`: a stop word in `term_add` is skipped;
  - `dense_dropped_unless_pinned`: `t^1.0` stays (`^1.0` counts);
  - `empty_row_scores_zero`: a row with no scored term scores exactly 0;
  - `k1_only_keeps_each_b`: a two-field schema with `b` 0.75 and 0.3. `score(.., k1: Some(2.0), b: None)` equals the oracle over the schema with both fields' `k1` set to 2.0 and each `b` unchanged.
`Rescore` checks `k1 ∈ [0, 10000]` and `b ∈ [0, 1]` itself (0a's `Params::valid` stops at 1000), and refuses outside them as `value-out-of-range`.

- [ ] **Steps 2–5:** run, implement, run, commit `rescore: a row's score under a scoring policy, bit-equal to the oracle`.

### Task B3 (pg): `score_stop_words`

**Files:** `pg/src/options.rs` (the option; `score_stop_words` out of `REFUSED`; not in `descriptor.rs`'s `encode`), `pg/src/functions_tests.rs`.

- [ ] **Step 1: Failing tests:**
  - `score_stop_words_parsed`: `WITH (score_stop_words = 'the,a')` builds, and `ALTER INDEX i SET (score_stop_words = 'the')` raises no `reindex-required` on the next query.
  - `score_stop_words_plain_score_unaffected`: `score(ctid)` is unchanged.
  - `score_stop_words_alter_without_reindex` is written here but first run in Task B6 (it needs the variants): after `ALTER INDEX i SET (score_stop_words = 'the')`, the next statement's `score(ctid, dense_ratio => 2)` for `the cat` equals `cat`'s on rows holding both.
- [ ] **Steps 2–5:** run, implement, run, commit `pg: score_stop_words (catalog only)`.

### Task B4 (pg): Declarations

**Files:**
- `pg/src/sql.rs`;
- `pg/src/scan/mod.rs`: `score_function_uncached`'s argument list only;
- `pg/src/scan/plan.rs`: `bind_scores`'s plain case (below);
- the error pages for `score-option-out-of-range`, `score-option-conflict`, `score-option-not-constant`, `score-options-differ`, `mlt-terms-dropped` and `mlt-option-invalid`;
- the function pages `docs/functions/{max_score,explain_score,score_inspect,more_like_this}.md`, `score.md` updated, `internal.md` (`score_variant_bound`, `max_score_bound`, `explain_score_bound`), and the matching `llms.txt` lines;
- `pg/src/inspect.rs`'s `ERROR_PAGES`: the six new pages.

Declarations:
- `score(tid, dense_ratio real, k1 real, b real, term_add text[], term_replace text[])`, defaults NULL.
- `score_variant_bound(tid, int8, int4)`, `max_score(tid)`, `max_score_bound(tid, int8)`, `explain_score(tid) RETURNS jsonb`, `explain_score_bound(tid, int8, int4) RETURNS jsonb` (the variant index is `-1` for the default policy). All are `STABLE PARALLEL UNSAFE`.
- `score_inspect(index regclass, query text, dense_ratio real DEFAULT NULL, term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL, field text DEFAULT NULL, path text[] DEFAULT NULL) RETURNS TABLE (term text, weight real)` (`STABLE PARALLEL SAFE`).
- `more_like_this(index regclass, document text, field text DEFAULT NULL, path text[] DEFAULT NULL, min_term_frequency int DEFAULT 1, min_doc_frequency int DEFAULT 1, max_doc_frequency int DEFAULT NULL, max_query_terms int DEFAULT 25, min_word_length int DEFAULT 0, max_word_length int DEFAULT NULL, boost_factor real DEFAULT 1.0, stopwords text[] DEFAULT NULL) RETURNS text`, and the same over `document jsonb` returning `jsonb` (`STABLE PARALLEL SAFE`).
- `score_function()` looks up `(tid, float4, float4, float4, text[], text[])`.
- `pg/src/scan/plan.rs`'s `bind_scores`: the plain case only. A call whose five options are all NULL Consts (the planner's `eval_const_expressions` expands the defaults into `FuncExpr.args` before `bind_scores` runs) has its arguments **replaced** by `(tid, K)` and binds `score_bound`. 0b's code appends `K`, which would give `score_bound` seven arguments, and pgrx's STRICT functions return NULL on the NULLs. A call with any other option raises 0b's `not-supported-yet` until Task B5.
- Bodies until their tasks:
  - `explain_score`, `max_score` and the bound twins raise 0b's `score-unbound` until B5 and B6 (nothing binds them yet);
  - `score_inspect` and `more_like_this` raise 0b's `not-supported-yet` until B7 and B8.
- Planning cost: the six-argument `score` makes every plain `score(ctid)` pay `expand_function_arguments` (five defaults fetched and read) at planning. Measure it now, not only at B10: the single-user planning workload of Task B10 Step 2 (`EXPLAIN` of the plain top 10), W3a against this commit, judged ≤ 1.010. If it fails, stop. The spec's one-signature `score` would then cost default queries something (anti-goal 2), and the choice of remedy goes to the user through the dispatcher.

- [ ] **Step 1: Failing test** `score_signature`: `to_regprocedure('bitbm25.score(tid,real,real,real,text[],text[])') IS NOT NULL`, `to_regprocedure('bitbm25.score(tid)') IS NULL`, and 0b's score tests (`exec_tests`, `plan_tests`) pass unchanged.
- [ ] **Steps 2–5:** run, implement, run, commit `pg: score's controls declared`.

### Task B5 (pg): Binding

**Files:**
- `pg/src/scan/plan.rs`: `bind_scores`, `is_score_of`, `Private.variants` with `encode`/`decode`, and `plan_custom_path`, which places the variants' option expressions in `custom_exprs`. `plan_custom_path` is one more named function than the spec lists, needed because `create_customscan_plan` fixes up only `custom_exprs`.
- `pg/src/functions_tests.rs`, `pg/src/golden/default_scores.tsv` (new).

**Interfaces:**
- `Private.variants: Vec<Variant>`.
- `struct Variant { dense_ratio: Option<i32>, k1: Option<i32>, b: Option<i32>, term_add: Option<i32>, term_replace: Option<i32> }`. Each is a `custom_exprs` index.
- The bound call's arguments **replace** the call's six.
  - A call with every option NULL binds `score_bound(tid, K)` (Task B4).
  - Otherwise it binds `score_variant_bound(tid, K, V)`, its options moved into `Private.variants`. This replaces B4's `not-supported-yet`.
- A constant `k1`/`b` equal to every scored field's own is dropped first (spec).
  - Options are `real` (f32) and a field's params are f64, so equality is `opt == field.k1 as f32` (likewise `b`). When equal, the field's own f64 value scores.
  - A variant scores with `opt as f64`.
- `max_score(tid)` binds `max_score_bound(tid, K)`. `explain_score(tid)` binds `explain_score_bound(tid, K, V)` under the relation's policy.
- Policy equality is checked at planning for constants, and at scan start for parameters.
- A parameter's value is checked against its domain at scan start. Out of domain, it raises `score-option-out-of-range` (`22023`, the spec's id), before `Rescore` is built, so rescore's own `value-out-of-range` check is never what a user sees.

- [ ] **Step 1: Failing tests:**
  - `default_score_unchanged`: 200 random TINQL queries (fixed seed) on a fixed 5,000-row table.
    - Every `(id, score(ctid).to_bits())` of their top 10 equals a golden file pinned at W3a (`pg/src/golden/default_scores.tsv`, written once by running the test at W3a with `BITBM25_PIN=1`).
    - Bit equality is against W3a's own scores. The engine's f32 contributions meet the oracle only within the contract, which is checked separately with `oracle::check_ranking_mass`, as 0b's `exec_tests` do. `EXPLAIN (VERBOSE, COSTS OFF)` of the plain top 10 equals its text at W3a, with `K` masked as in Task A9.
  - `own_k1_binds_plain_score`: `score(ctid, k1 => 1.2)` on a field with k1 1.2 plans `score_bound`.
  - `score_options_differ`: `score(ctid, dense_ratio => 0.1)` beside `score(ctid, dense_ratio => 0.2)` on one relation raises `42601` `score-options-differ`, DETAIL showing both. `k1 => 2` beside `k1 => 3` is allowed.
  - `score_option_not_constant`: `k1 => random()::real` raises `42601`.
  - `score_option_out_of_range`: `k1 => 10001`, `b => 1.5` and `dense_ratio => -1` each raise `22023` with the domain in DETAIL.
  - `score_option_conflict`: `term_add` with `term_replace`, or either beside `bitbm25.disjunction_max(..)`, raises `22023`.
  - `policy_drives_scan`: `ORDER BY score(ctid, dense_ratio => 0.1) DESC LIMIT 10`'s EXPLAIN shows the scan's pathkey (no Sort). `k1 => 2` shows a Sort.
- [ ] **Steps 2–5:** run, implement, run, commit `pg: scoring variants bound per relation policy`.

### Task B6 (pg): Execution

**Files:** `pg/src/scan/exec.rs` (the per-row variant store beside `above`, `max_score`, the `Search` the scan builds when a policy drives it), `pg/src/functions_tests.rs`.

The behaviour is spec "How it runs" and "`max_score`":
- Variants are rescored per returned row and stored by TID.
- A driving policy builds the scan's `Search` with `without_scoring`.
- `max_score` is computed once per execution: a best-first cursor over a clone reordered by score, or every candidate in multi-source plans.
- [ ] **Step 1: Failing tests:**
  - `variant_scores_equal_rescore`: each option alone and combined, against `Rescore::score` on the same rows;
  - `two_k1_variants_one_statement`: `score(ctid, k1 => 2)` and `score(ctid, k1 => 3)` in one target list each equal their own `rescore`;
  - `variant_above_sort_and_limit`: a variant read above a Sort and a Limit equals the value the scan stored;
  - `driving_policy_equals_rescore`: `score(ctid, dense_ratio => 0.1)` (pruned, the scan's own score) equals `rescore` within the contract (`max(1e-5·max(|s|, 1), GAMMA·mass)`);
  - `max_score_is_max`: equal to `max()` of the same score over the visible candidates, under the default policy, an elided policy and a multi-source plan;
  - `max_score_null_without_candidate`;
  - `no_scored_term_scores_zero`: a row with no scored term scores exactly 0;
  - `new_functions_unbound`: `max_score`, `explain_score` and a variant outside a bitbm25 scan (a correlated subquery) raise 0b's `score-unbound`;
  - `param_option_out_of_range`: `PREPARE p(real) AS .. score(ctid, k1 => $1) ..` under `force_generic_plan`, then `EXECUTE p(20000)`, raises `22023` `score-option-out-of-range` at scan start (this task's `exec.rs` owns the scan-start checks B5 names);
  - `param_options_differ`: two calls `dense_ratio => $1` and `dense_ratio => $2`, executed with different values, raise `score-options-differ`. Executed with equal values, they don't;
  - Task B3's `score_stop_words_alter_without_reindex`, first run here;
  - `dense_ratio_above_one`: with no stop words, `score(ctid, dense_ratio => 2)` equals `score(ctid)` bit for bit (elision off). With `score_stop_words = 'the'`, `the`'s contribution is gone (stop words kept, spec).
- [ ] **Steps 2–5:** run, implement, run, commit `pg: variants rescored per row; max_score`.

### Task B7 (pg + engine): `explain_score`, `score_inspect`, `explain_query`'s weights and syntax

**Files:**
- `pg/src/inspect.rs`, `pg/src/sql.rs`, `pg/src/functions_tests.rs`;
- `src/explain.rs` (pinning in `TermInfo`: `pub pinned: bool`);
- `src/tin/outline.rs` (new) with `pub(crate) mod outline;` in `src/tin.rs` (R11), and in `src/lib.rs` `pub use tin::outline::{outline, Outline, OutlineNode, Word as OutlineWord};` (`tin` is a private module):

```rust
pub struct Outline { pub tree: OutlineNode, pub words: Vec<Word> }
pub struct OutlineNode { pub kind: &'static str, pub span: Range<usize>, pub kids: Vec<OutlineNode> }
pub struct Word { pub text: String, pub span: Range<usize>, pub tokens: Vec<String>, pub became: &'static str /* term|phrase|nothing|dropped */, pub reason: String }
pub fn outline(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<Outline>;
```

- [ ] **Step 1: Failing tests:**
  - `explain_score_keys`: the spec's keys. `sum` equals `value` within f32 rounding. Dis-max children are marked `taken` true or false. Term-edit pseudo-leaves are listed with `"pseudo": true`.
  - `score_inspect_policies`: a 3-term query, in term order:
    - plain: `positive_weighted`'s weights;
    - with `dense_ratio`: the dense terms and stop words gone;
    - with `term_add`: the added term at weight 1;
    - with `term_replace`: only the replacements.
  - `explain_query_part_b`: `explain_query` gains `syntax`, `words` (a stopword shows `became: "dropped"`) and `terms[].pinned` (`t^1.0` is pinned).
  - `outline_spans` (engine, `src/tin/outline.rs` tests): `apple AND "fuji _ pie"` gives the root span `0..22` and kid spans `[0..5]` and `[10..22]`.
- [ ] **Steps 2–5:** run, implement, run, commit `functions B: explain_score, score_inspect, explain_query syntax and pinning`.

### Task B8 (pg): `more_like_this`

**Files:** `pg/src/functions.rs`, `pg/src/sql.rs`, `pg/src/functions_tests.rs`. `mlt-terms-dropped` is raised through `Diag::notice` (R30).

The behaviour is spec "More like this":
- the text form and the `jsonb` several-field form;
- Tantivy's selection;
- boosts normalized over the written terms;
- `mlt-terms-dropped` and `mlt-option-invalid`.
- [ ] **Step 1: Failing tests:**
  - `mlt_reparses`: the output re-parses (`explain_query`) to the chosen terms and boosts, the best boost equal to `boost_factor`;
  - `mlt_ties_by_bytes`: terms of equal `tf × idf` are kept in byte order;
  - `mlt_no_boosts`: `boost_factor => NULL` writes no `^`;
  - `mlt_drops_unwritable`: a field whose search analyzer differs from its index analyzer drops terms with one NOTICE `mlt-terms-dropped`, its DETAIL giving the count, and boosts normalized over the written terms;
  - `mlt_jsonb_joint`: the jsonb form selects jointly over two fields and returns only the fields that kept a term;
  - `mlt_option_invalid`: `min_doc_frequency > max_doc_frequency` or a negative count raises `22023` `mlt-option-invalid`;
  - `mlt_rows_match_terms`: its rows equal those of a `==>` of the same terms;
  - `mlt_field_ambiguous`: on a two-field index without `field`, `field-ambiguous`.
- [ ] **Steps 2–5:** run, implement, run, commit `pg: more_like_this (text and jsonb forms)`.

### Task B9: SQL oracle and Lead (scoring)

**Files:** open-search-bench `bench/sql_oracle_scores.py`, `tests/test_sql_oracle_scores.py`; `pg/t/033_lead_functions.pl` (appended).

- [ ] **Step 1:**
  - The oracle (its own BM25 over the heap's texts) checks, within the contract: `k1`/`b` overrides, dense elision, stop words, `term_add` and `term_replace`.
  - `max_score` against `max()` over visible matches.
  - Lead, within relative `1e-4`:
    - `tin.full_score(ctid, k1, b)` against `score(ctid, k1 =>, b =>)`;
    - `tin.score(ctid)` against `score(ctid, dense_ratio => 0.1)` with `score_stop_words`;
    - `tin.max_score`;
    - `tin.score_inspect` against `score_inspect(.., dense_ratio => 0.1)` (TIN's default is 0.1 and ours NULL, spec call 4).
- [ ] **Steps 2–3:** run (PASS), commit `functions B: scoring oracle and Lead equality`.

### Task B10: Gate (part B) and the anti-goal

- [ ] **Step 1:** Engine `bench/det` A/B, W3a against the head, as Task A15 Step 1. Judged: queries ≤ +1.0%, build ≤ +3%.
- [ ] **Step 2:** Extension, single-user `bench/det` (R18; Query shape's Task 22 procedure and files), W3a's install against the head's. Judged:
  - queries: top 10 and count × OR and AND × clean and churned, two-field, sparse → median ratio ≤ 1.010;
  - planning: the same statements as `EXPLAIN (COSTS OFF)`, which runs `bind_scores` → ≤ 1.010;
  - build: `REINDEX INDEX` of the clean table's index → ≤ 1.03.
- [ ] **Step 3: The anti-goal.**
  - `default_score_unchanged` and `plain_plan_unchanged` (Task B5) pass.
  - The default top 10 and count workloads are within the thresholds.
  - No hook or GUC was added on the default path (a grep of `_PG_init` against W3a).
- [ ] **Step 4:** The spec's workloads (timed, reported, for the wave gate):
  - top 10 with `explain_score`;
  - `more_like_this` then top 10;
  - `score(ctid, dense_ratio => 0.1)` top 10 (pruned) and `k1 => 2` (unpruned);
  - `score / max_score`;
  - `score_inspect` of a 20-term query.
- [ ] **Step 5:** Whole-branch review by a fresh reviewer; fix the blocking findings; commit `functions B: gate and review`.

## Not in this plan (owner)

- Moving scores into the scan's output columns, parallel score functions: piece 5.
- Index-level `ALTER INDEX .. SET (k1, b)` at full speed: foundation non-goal.
- TIN's default elision as our default: spec non-goal; `dense_ratio => 0.1` is opt-in.

---

## Review log

Adversarial plan reviews by fresh subagents (Opus 5.5), each given the plan, the spec and the code locations, and asked for blocking findings, minors and a verdict.

- **Round 1: NOT ALIGNED, 7 blocking.**
  1. A9's cases asserted executed outcomes that 0b can't produce. 0b runs `==>` only as a scan restriction: `query-unsupported` in `joininfo`, `operator-without-index` elsewhere, and the operator is STRICT. Fixed: the binding decision is recorded and tested (R29); the places 0b runs are also run end to end; the lower-level case is decision-only; R20 is tested through `highlight_bound` directly.
  2. `a NOT BEFORE b` isn't TINQL. Fixed: `NOT` only before `ENCLOSES`, `ENCLOSED BY` and `OVERLAPPING`, in A2, A3 and A11.
  3. The stacked-phrase value contradicted the spec's byte rule. Fixed: R28, bytes from the matched tokens (anti-goal 1), with tests in A2 and A8.
  4. `brute` matched with `Query::matches`, which ignores `Preserve` gaps. Fixed: `Matcher::matches_value`.
  5. 1,200 jsonb paths can't exist (Covering's cap is 1000). Fixed: test the cap at 1000 and the 64-segment list.
  6. An erroring statement left the NOTICE flag set. Fixed: R10 clears it on entry to a top-level `ExecutorStart`/`ProcessUtility`, restores nesting with `finally`, and A8 tests it.
  7. QL lowers `t~N` to `Or[Term, Unscored(Fuzzy)]`. Fixed: R32, one fuzzy node and part, plus the `(?s)` wildcard regex normalization.

  Minors taken:
  - `Diag::notice` (R30);
  - `verify.rs` and its call sites listed;
  - visibility wording;
  - `maybe_quote` and its empty word (R33);
  - per-call-site caches (R31);
  - fragments bounded by the read prefix;
  - pg_search counterparts in `bench/functions.py`;
  - the page-listing test and part B's pages;
  - B5's argument replacement, `plan_custom_path` and `explain_score_bound`;
  - named B6–B8 tests, `driving_policy_equals_rescore` and `new_functions_unbound`;
  - `attno` defined;
  - a real truncation test;
  - the `AtLeast` arms given to the merge;
  - R24's wording.
- **Round 2: NOT ALIGNED, 4 blocking.**
  1. `Phrase` was marked as a plain `Ordered`, which yields non-adjacent intervals. Fixed: `Gaps{0,0,Ordered}`, QL's own shape, with the test `phrase_marks_only_adjacent`.
  2. On Postgres 18, `GROUP BY` Vars point at `RTE_GROUP` when the support function runs. Fixed: R35, which expands them with `flatten_group_exprs`, plus a `WHERE .. GROUP BY body` case.
  3. Sublinks are already semi- and anti-joins when the support function runs. Fixed: R17 now handles them. A right side is usable only outside every semi- or anti-join's inner side, and anti-join quals are negative. Added a `NOT EXISTS` case and corrected the stated reason.
  4. Test constructions:
     - the after-error test folded `1/0` at planning;
     - the NOTICE tests ran inside one SPI statement;
     - the scalar-SubLink case was not a place.

     Fixed: the NOTICE tests moved to a TAP file of top-level statements (`t/034`), an execution-time error is used, and an `OFFSET 0` `EXISTS` SubLink is used. The target-list SubLink now expects `unbound`.

  Minors taken:
  - snippet twins and SUPPORT moved to A10;
  - `truncated_past_cap` uses a one-gram query;
  - B3's variant test runs in B6;
  - `ERROR_PAGES` edits named in B4 and the merge notes;
  - `render_tags` exported;
  - A12's call-site churn dropped (implicit cast);
  - `Diag::notice` restores `error_context_stack`;
  - `test_fn_bindings` uses an internal subtransaction;
  - `ExecutorStart_hook` compared;
  - the index OID added to `relationOids` (R36);
  - parallel workers named in R10;
  - the f32/f64 `k1` comparison pinned;
  - the oracle reached through `oracle::search`;
  - `position_gaps` and `limit => 0` defaults pinned (R34);
  - A9's setup (positions, primary key, stemmed field);
  - node kinds pinned to QL's lowering;
  - B9 compares with `dense_ratio => 0.1`;
  - MERGE and right-side wording;
  - `df` cached per call site;
  - `snippet_positions` raises the NOTICE (R36).
- **Round 3: NOT ALIGNED, 3 blocking.**
  1. Between B4 and B5, the six-argument `score` bound with an appended `K` returned NULL. Fixed: B4 owns `bind_scores`'s plain case (arguments replaced), with stub bodies.
  2. `explain_query_keys` counted unstemmed tokens against a stemmed field. Fixed: `tokenize(body, 'docs_idx', 'body')`, with no deletes.
  3. A right side's Vars were copied above grouping or outer joins. Fixed: R17's availability rules (a)–(c), and three new `bound_right_side_levels` cases.

  Minors taken:
  - R37, `snippet_positions` in document offsets (the spec's text), with the pg_search difference stated;
  - Analysis's field names and column-level `SELECT` reused;
  - the `_bound` twins check privileges;
  - pins refreshed (QL `bb68a4c`, Analysis `34a4751`, Covering `7250ab8`). Analysis's `resolve` exists and `analysis_from_args` doesn't, so R14 now adds it;
  - `ExecutorRun_hook` arms for 17 and 18;
  - CTE planning order;
  - a typed `test_fn_bindings`;
  - `==> ANY` counted;
  - a top-level `AllAt` test;
  - B0's tests rewritten for Query shape's ruling 26;
  - the TAP column fixed;
  - B4's stub bodies;
  - the golden plan re-pinned at the merge;
  - a `dense_ratio > 1` test.
- **Round 4: NOT ALIGNED, 1 blocking.**
  1. Part B's pg default-path gate could fall back to an unjudged smoke. Fixed: R18, A15 and B10 use Query shape's single-user `bench/det` procedure (its ruling 2, Task 22: `postgres --single` with `ab.py`'s `STDIN=`), judged at ≤ 1.010 for queries and planning and ≤ 1.03 for builds. Part A uses it too when it is on `main`.

  Minors taken:
  - R17 (c) applies to every call of a grouping level, and grouping sets use no Var right sides;
  - the `match_bound` recognition and its B0 test dropped (the walk can't meet it);
  - semi- and anti-join inner sides;
  - one `analysis_from_args` serving standalone calls and the conflict check;
  - `require_select` per column, and RLS hiding `index_info`'s jsonb keys;
  - `K` masked in golden EXPLAINs;
  - one matcher per bound query;
  - `u32` parts;
  - scan-start domain errors;
  - B7's `pub use`;
  - CTE column translation;
  - positions in A6's index;
  - the jsonb value pinned;
  - node-kind assertions made exact;
  - R34's reason corrected.
- **Round 5 (the cap): NOT ALIGNED, 3 blocking.** All three were fixed after the round. No round 6 was run, per the five-round cap.
  1. Data from every row reached row-level-security-restricted callers: field lists named discovered jsonb paths, and `explain_query` listed expansions and `df`. Fixed: R38, Postgres's `pg_stats` convention, and Analysis's `check_select` at `ece40c9`, with the test `rls_hides_paths_and_terms`.
  2. `Rescore` took `Option<Params>`, which can't express a `k1`-only override on fields with different `b`. Fixed: separate `k1`/`b` options, and the test `k1_only_keeps_each_b`.
  3. `default_score_unchanged` compared engine scores with the oracle bit for bit, but they agree only within the contract. Fixed: bit equality against a golden pinned at W3a, with the oracle checked by `check_ranking_mass`.

  Minors taken:
  - scan-start checks of parameter options tested in B6;
  - B4 measures the six-argument signature's planning cost at once (a failure goes to the user);
  - `PlaceHolderVar`s stripped in step 1;
  - part A's extension gate judged with Query shape's `ab.py`;
  - the MATERIALIZED CTE case pinned;
  - B4's interim bodies;
  - `require_select`'s columns;
  - R10's count;
  - `slot_positions` in the merge notes;
  - pins refreshed (Analysis `eb77bb3`, Covering `e1707d1`).

**Where this leaves the plan.** Blocking findings per round: 7, 4, 3, 1, 3. The round-5 findings were a new class (row-level security) and two part-B details. They were fixed but not re-reviewed. What remains open is the review of those three fixes, and the refresh pass when wave 2 merges (Task A0) and when Query shape merges (Task B0).

## Lead decisions (2026-12-05, after round 5)

These close the plan's open items; none went to the user (the user's standing direction: follow Postgres conventions over competitor syntax, and features that cost speed go behind switches or don't ship).

1. **R37 stands.** `snippet_positions` returns every mark in document byte offsets. The docs page states that pg_search returns only the best fragment's marks, relative to that fragment's start, and that the two agree on texts shorter than one fragment.
2. **B4's planning-cost check does not go to the user.** If the six-argument `score` costs more than +1.0% in planning instructions, keep a separate `score(tid)` alongside the scoring-options form, declared so that a plain `score(ctid)` resolves to exactly one function (the options form takes its first option without a default, so the two arities never overlap). Ledger the measured ratio either way.
3. **The three round-5 fixes are reviewed at Task A0.** A0's refresh pass checks R38 (`rls_hides_paths_and_terms`), the separate `k1`/`b` rescore options (`k1_only_keeps_each_b`) and the golden-pinned `default_score_unchanged` against the merged wave 2, before any part-A code is written.
