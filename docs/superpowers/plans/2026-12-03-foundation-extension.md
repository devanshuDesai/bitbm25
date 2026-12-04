# Parity Foundation, Piece 0b (Extension) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Change pg_bitbm25 from a one-text-column index into the spec's shared index shape. That means:
- multi-column bitbm25 indexes (text, keyword, typed, jsonb, array and range columns) with a schema descriptor;
- pending entry format 2;
- one three-valued predicate tree per table, with leaves, filters, residuals and a matcher scan;
- column and score pathkeys, and scores bound per range-table entry;
- count and aggregate modes;
- a selectivity function and real costs;
- agent-grade diagnostics;
- in open-search-bench, the independent SQL oracle and the paired A/B speed gate.

**Architecture:**
- The index's catalog definition (columns, opclasses, opclass parameters, `WITH` options) resolves into a `Descriptor`. It is stored as a copy-on-write page chain published through the manifest swap. Its identity is a base fingerprint over the catalog-derived part, plus a discovered-path count.
- Rows enter as portable `OwnedRow`s, built once from Datums. The same `OwnedRow` feeds the build, pending entry 2 and the matcher scan, and goes to the engine through `Builder::add_row`.
- The planner keeps each table's restrictions as a logical tree in negation normal form, with a leaf registry. A candidate tree is derived from it, with every residual as `True`; that becomes the engine's `Pred` at scan start. Postgres rechecks every restriction whole. A `==>` that is not implied reads its per-row three-valued value from the scan through `bitbm25.leaf(S, i)` (ruling R1).

**Tech Stack:** Rust, pgrx 0.20.1, Postgres 17 and 18 (built with injection points and TAP), the bitbm25 engine's contract v2 (path dependency), Postgres's isolation tester and TAP, Python 3 with psycopg, numpy and pytest (open-search-bench), Docker (Colima) for the gate.

**Spec:** `docs/superpowers/specs/2026-12-03-parity-foundation-design.md` (revision 4). Read it whole before any task. Section names in quotes below are its sections. It builds on `2026-11-20-postgres-extension-design.md` and `2026-11-25-engine-contract-design.md`, and the existing `pg/` follows those.

## Global Constraints

- Postgres 17 and 18; pgrx `=0.20.1`; heap tables only; everything durable in index pages through Generic WAL (or the bulk writer for builds and init forks).
- **Contract only.** `pg/` calls only the engine's public API, and the engine holds no Postgres concepts. If 0b needs something contract v2 lacks, stop and send it to 0a as a contract question. Never work around it in `pg/`.
- Branches:
  - bitbm25: `found-ext-0b`, in `/Volumes/ExternalData/repos/bitbm25-found-0b`. Rebase it onto `found-engine-0a` as soon as 0a lands its stub types, and again whenever that branch moves.
  - open-search-bench: `found-gate-0b`, in `/Volumes/ExternalData/repos/open-search-bench-found-0b`, a worktree cut from open-search-bench `main`.
  - Never commit to `main` of either repository. Never push.
- `src/` belongs to 0a; never edit it here. `pg/` and the open-search-bench gate files are ours.
- Shell: `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5`. Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls` and `/bin/df`. Every download and cache stays on `/Volumes/ExternalData`.
- Machine:
  - 16 GB, and it falls over under swap. At most three code-running sessions machine-wide, and one `cargo pgrx test` at a time in this session.
  - The gate (Task 20) runs alone, with every other code-running session paused.
  - Tests use small tables (≤ 50k rows). No 5M-row runs outside Task 20.
- Test commands: `cd pg && cargo pgrx test pg18 <name>` then `pg17`. `make installcheck` (isolation and TAP) runs after `cargo pgrx install --features injection_points` against the matching version.
- **Test tags.** A test marked **[after Task N]** runs a code path that task builds; it is written in its own task and first run, and must pass, at the end of Task N. A test marked **[bodies]** needs 0a's real engine bodies, because it builds, flushes, merges or searches a non-empty index. It is written in its task, and first run at the body checkpoint (Task 8). Every untagged test passes against the stubs: an empty table, a codec, or EXPLAIN without ANALYZE.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Names:
  - extension `pg_bitbm25`, access method `bitbm25`, schema `bitbm25`; `==>` and the opclasses go in the install schema;
  - GUCs `bitbm25.enable_matcher_scan` (default on) and `bitbm25.planner_warnings` (default off);
  - index option `retired` (default false).
- Every error goes through `diag::Diag` (Task 1):
  - a real SQLSTATE (never `XX000` for a user error);
  - a HINT that ends with `See bitbm25 error <id>.`;
  - a page `pg/docs/errors/<id>.md` for every id.
  "Not supported yet" refusals name the construct and the alternative.
- Exactness:
  - Every pushed filter only shrinks the candidates. Postgres rechecks every original restriction.
  - Scores equal `bitbm25::oracle` over the index's physical rows.
  - Aggregates equal the heap's (float sums within ruling R3's bound).
  - Pruned results equal unpruned ones bit for bit.
- Speed: the single-`==>` query (one text column, one leaf, top-k or count) must cost what it costs today:
  - no leaf function in the quals;
  - no per-row Datum conversion;
  - no extra page reads per scan beyond one cached descriptor read;
  - at planning, no pending-segment build and no work beyond cached statistics.

## Engine signatures consumed

From 0a's stub commit `3bee086` on `found-engine-0a` (`src/lib.rs`, `src/value.rs`, `src/pred.rs`) and its plan `docs/superpowers/plans/2026-12-03-foundation-engine.md`; take later names where they differ:
- **Building:**
  - `FieldSpec`, `ColumnSpec`, `ColumnKind`, `PositionGaps`, `SchemaId { base: u64, paths: u32 }`;
  - `bitbm25::Schema { id, fields, columns, order_field: Option<u16> }` (here always `Some` for an index with a text field: ruling R2);
  - `BuildOptions.schema: Option<Schema>`;
  - `ColumnKind` (with `Timestamp` and `TimestampTz` apart, and `Range(Box<ColumnKind>)`).
- **Rows:**
  - `Value<'a>` (its `Keyword` and `Multi` are `Cow`s, `Range(Box<RangeValue>)` with `RangeFlags`, and `into_owned()` gives `Value<'static>`), `Decimal`, `TextValue<'a>` (`One(&str)` / `Many(&[&str])`);
  - `Builder::add_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<()>`;
  - `Builder::mark_impure(col)`;
  - `Builder::finish`, `write_to` and `memory_bytes`.
  - `SegmentInfo { schema: SchemaId, fields, columns, order_field, impure, .. }`.
- **Predicates:** `Pred`, `Weighting`, `Filter`, `CmpOp`, `RangeOp`, `SortKey`, `SortTuple`, `Truth`, and the trait `SharedThreshold { fn get(&self) -> Option<SortTuple> }`.
- **Searching:**
  - `Search::new(parts, impl Into<Pred>)` (today's calls with a `Query` still compile) and `Search::in_schema(Arc<Schema>, parts, impl Into<Pred>)`, which accepts prefix-compatible parts;
  - `.stats() -> io::Result<CollectionStats>`, `.with_stats(..)`, `.order(Vec<SortKey>)`;
  - `.cursor()`, `.bounded(k, Arc<dyn SharedThreshold>)`, `.count(..)`, `.aggregate(&[Agg], &[u16], ..) -> io::Result<AggOutput>`;
  - `Cursor::tuple() -> Option<&SortTuple>` and `Cursor::leaves() -> &[Truth]`, the last row's value of each `Pred::Leaf`, numbered in depth-first order;
  - `Visibility::visible(&mut self, ids: &[u64], out: &mut Vec<bool>)`.
- **Other:**
  - `Merge::in_schema(Arc<Schema>, parts)`;
  - `Query::parse_tin(&Analyzer, &str)`;
  - `Matcher::matches_value(&self, a: &Analyzer /*the field's index analyzer*/, gaps: PositionGaps, value: TextValue) -> bool`, evaluated over the builder's own `field_tokens`, so a recheck agrees with the index in both gap modes (under `collapse`, array elements follow on as they do in the index);
  - the error payload: since 0a's `9d03a1a`, every engine `io::Error` carries a `Diagnostic`, read with `bitbm25::diagnostic(&e) -> Option<&Diagnostic>`. `Diagnostic::Incompatible(i)` is the old payload (`downcast_ref::<Incompatible>()` no longer matches), and `Diagnostic::Refused { id, construct, span, values }` has a stable `id`, a message `construct`, and a byte `span` into the query text. Error kinds are unchanged.

Asks to 0a (Task 0), with what 0a's plan already answers:
- (a) Statistics for a predicate without running it: answered by `Search::in_schema(..).stats()`.
- (b) A leaf's matching fraction under term independence (`Query::estimate(&CollectionStats, field) -> f64`): not in 0a's plan. Fallback: the extension treats the leaf as an OR of its terms, `1 − Π(1 − df/N)`, and the README notes the over-estimate for AND.
- (c) Rechecking multi-valued text the way the index does: answered by `Matcher::matches_value`.
- (d) Threshold and cursor semantics: answered by `Cursor::tuple()` and the trait `SharedThreshold`. `bounded()` follows the cursor's own refill rules, plus the host's threshold, which comes only from k accepted rows (0a's Task 12). In one backend, with the Limit directly above the scan, the threshold changes nothing; it exists for piece 5's parallel workers.
- (e) Per-row leaf values: answered by `Cursor::leaves()`.

## Rulings (where the plan departs from the spec's wording, and why)

- **R1: leaf values are a function, not a `PARAM_EXEC`.** The spec says each `==>` in the qual list is replaced by a `PARAM_EXEC` parameter. Postgres's `finalize_plan` (`subselect.c`, "plan should not reference subplan's variable") rejects a scan whose own qual references a `PARAM_EXEC` that is not in `valid_params`, and a custom scan has no way to add one; `locally_added_param` exists only for ModifyTable and friends. So the value goes through a STABLE function, `bitbm25.leaf(S, i)`. Postgres folds stable functions only for estimates (`eval_const_expressions` with `estimate`), so the call survives planning. It reads the value the scan with key S stored last. The semantics are the spec's: three-valued, per row, from the engine (`Cursor::leaves()`) for an index row or a matcher-scan row, and from `Matcher::matches_value` for an EvalPlanQual row or a `==>` inside a residual atom, with every restriction evaluated whole by Postgres. Implied leaves (a top-level restriction that is exactly one `==>`) leave the qual list, exactly as `==>` does today, so the single-leaf path pays nothing.
- **R2: the default order field is chosen by raw text bytes.** The spec says row order follows "the text field with the largest average length in the build". The choice must be made before the first segment is written, and the memory stays bounded. So for an index with two or more declared text fields and no `order_field`, the build first runs a sizing pass: `table_index_build_scan` with a callback that adds each text value's uncompressed size from Postgres's `toast_raw_datum_size`, which reads the toast pointer's raw size and never detoasts. For a `text[]`, the callback adds its elements' sizes. The field with the largest average non-NULL size wins. jsonb text sub-fields, discovered as the build goes, never become the order field. Within one analyzer, bytes track emitted terms. The choice affects only bound tightness, never results. One-field indexes and indexes with `order_field` skip the pass, so today's build cost is unchanged.
- **R3: the float sum bound is stated against Σ|x|.** No bound in ulps of the result exists: the heap's `[1e16, 1, -1e16]` sums to 0 in one row order and 1 exactly. Postgres's float `sum` is recursive summation, whose error is at most `γ(n−1)·Σ|xᵢ|`, with `γ(m) = m·u/(1 − m·u)`. The engine's sum is exactly rounded. So float `sum` is compared as `|engine − heap| ≤ γ(n−1)·Σ|xᵢ| + 1 ulp(result)`, and `avg` as `|engine − heap| ≤ γ(n−1)·Σ|xᵢ|/n + 1 ulp(result)`, with `u` the type's unit roundoff (f32 for `sum(float4)`, f64 otherwise). An overflow of the exact sum raises Postgres's `value out of range` error in both. An overflow of only the heap's intermediate sum (row-order dependent) is a documented difference.
- **R4: in 0b's own gate, the two-field and sparse workloads are measured, not judged.** The baseline (`main` before the foundation) cannot build a two-field index. So in 0b's gate these workloads are reported against:
  - single-field indexes on the baseline (the cost of sharing one index);
  - pg_search's equivalent covering index.
  They join the pass rules from the next piece on, whose baseline is the foundation. The spec's "Each piece adds workloads ... reports ratios below 1.0" covers them.

- **R5: `numrange` is refused at `CREATE INDEX`.** The spec lists `numrange` among the range kinds. 0a's contract has `Range(Box<ColumnKind>)` over `Numeric { scale }`, with one fixed scale per column, and the engine refuses a bound at any other scale. `numrange`'s subtype is unconstrained `numeric`, which takes no typmod, so no scale exists to store it exactly. Refusing it is the only exact choice under the frozen contract (id `numrange-unsupported`; hint: index two `numeric(p,s)` columns, `lower(r)` and `upper(r)`, as expressions). Task 0 asks 0a whether a per-value scale for numeric ranges belongs in a later contract revision, and this goes to the user as a departure from the spec.
- **R6: integer cross-type comparisons push down.** The spec says "no cross-type ... casts". Btree's `integer_ops` family compares `int2`/`int4`/`int8` exactly, and every such value is exactly an `i64`, so `big > 5` (`int84gt`) involves no cast and loses nothing. Every other cross-type operator stays residual.
- **R7: at most eight value chains, then one body chain.** The spec says "one chain per long value, ... values move to overflow chains, largest first, until it fits". A row with hundreds of long values would need hundreds of chains, each one a metapage claim, and its references alone can exceed a page. So after eight value chains, the whole body moves into one chain. It is still "values in overflow chains, owned by the entry", and the entry always fits one page.

## Review Focus

1. **`varchar`, `citext` and expression columns.** `varchar_col ==> 'x'` arrives as a `RelabelType`. `lower(body) ==> 'x'` must match the expression column. Filters on a `varchar` keyword column must push down. Test: `relabel_and_expression_columns` (Task 6).
2. **A covering index must not hijack ordinary queries.** `WHERE id = 5` with a btree on `id` keeps the btree plan. A covered `price` with a selective btree keeps the cheaper plan. Our filter-only path competes on cost and never clears the pathlist. Test: `filter_only_path_competes` (Task 15).
3. **Cached plans and `retired`.** A prepared statement under `plan_cache_mode = force_generic_plan` is replanned after `ALTER INDEX ... SET (retired = true)`, and from then on uses the other index. Test: `retired_invalidates_cached_plans` (Task 7).
4. **Several scored scans, and the first query of a backend.** In a self-join where both sides use `bitbm25.score(a.ctid)` and `bitbm25.score(b.ctid)`, each side gets its own scan's scores, including as the very first statement of a new connection (the library loads during that planning). A score in a correlated subquery raises `score-unbound`, never another scan's score. Tests: `score_binding_self_join` and `first_query_binds` (Task 11).
5. **Empty and NULL query text under NOT.** `NOT (body ==> '')` keeps every non-NULL-body row and drops NULL-body rows. `body ==> NULL` and `NOT (body ==> NULL)` return nothing. Test: `not_empty_and_null_query` (Task 11).

## Not in this plan (owner)

- Leaves on several indexes, `==>` across tables, boost/constant/dis-max syntax: piece 3 (0b refuses with ids).
- `explain_query`, `index_info`, `verify`/`cache_bytes` on `regclass`, `llms.txt` and the agent skill: piece 4 (the error catalog they index is 0b's, Task 1).
- `EXPLAIN` scan counters, parallel scan, partitions, cost calibration: piece 5 (0b's constants are named for it).
- Multi-valued and range semantics beyond the frozen table, jsonb discovery limits, more aggregates and group keys: piece 7.
- The engine benchmark and every `src/` change: 0a.

---

## Files

Extension (`pg/`):
- `src/diag.rs` (new): `Diag` and `raise_engine`, which replace `errors.rs` (Task 1). Error pages go in `docs/errors/*.md` with an index `docs/errors/README.md`.
- `src/options.rs`: index-level `WITH` options, opclass parameters, and the resolution into per-field settings (Task 2).
- `src/sql.rs`: opclasses, options support functions, `==>` for `text` and `text[]` with `RESTRICT`, `score`/`score_bound`/`leaf`, GUCs (Tasks 2, 7 and 15).
- `src/am.rs`: `amcanmulticol`, `amsupport`/`amoptsprocnum`, `amvalidate`, multi-column `aminsert` (Tasks 2 and 5).
- `src/descriptor.rs` (new): `Descriptor`, the fingerprint, encode and decode, catalog resolution, jsonb path append (Task 3).
- `src/page/meta.rs`, `src/page/stamp.rs`, `src/page/manifest.rs`: layout 2 (the schema chain and `Delta::ReplaceSchema`) (Task 3).
- `src/row.rs` (new): Datum to `OwnedRow`, `OwnedRow` to `add_row`, and the sparse pending-entry body codec (Task 4).
- `src/pending.rs`: entry format 2, overflow, path discovery on insert (Task 5).
- `src/scan/pred.rs` (new): the logical tree, the leaf registry, the pushdown rules, node encoding, and `candidate_pred` (Task 6).
- `src/scan/plan.rs`, `src/scan/count.rs` (the `Private` adapter only): index choice, `retired`, paths, pathkeys, score binding, leaf rewrite, EXPLAIN, warnings (Task 7).
- `src/build.rs`, `src/vacuum.rs`, `src/view.rs`: building, merging and viewing through `Descriptor` (Task 9).
- `src/scan/exec.rs`: the row scan over `Pred`, leaf values, bounded cursors, scores by binding key (Task 11).
- `src/scan/matcher.rs` (new): the matcher scan (Task 13).
- `src/scan/count.rs`, `src/scan/agg.rs` (new): count and aggregate modes over the tree (Task 14).
- `src/scan/cost.rs` (new): the selectivity function and path costs (Task 15).
- `specs/*.spec`, `expected/*.out`, `t/*.pl`: isolation and TAP additions (Tasks 3, 5, 11, 14 and 16).
- `README.md` (Task 17).

open-search-bench (branch `found-gate-0b`):
- `bench/sql_oracle.py` (new): random tables, the leaf oracle, the statement generator, the comparison (Task 18).
- `bench/gate.py` (new): paired A/B runs, machine checks, statistics, the verdict (Task 19).
- `bench/run.py`: `gate` and `sql-oracle` subcommands. `run_workload` keeps per-query latencies, and runs only the workloads it is given.
- `bench/engines/postgres.py`: `BitBm25Pg` variants (two-field, sparse, steady inserts, cold, filter, sort, aggregate) and `ParadeDB` equivalents.
- `docker-compose.yml`: the image tag carries the engine ref.
- `tests/test_sql_oracle.py`, `tests/test_gate.py` (new); `README.md`.

---

## Milestone A: Shapes against the stubs

Every untagged test in this milestone passes against 0a's stub bodies. Tests tagged [bodies] are written here and first run in Task 8.

### Task 0: Contract questions to 0a

**Files:** none (a message).

- [ ] **Step 1:** Send 0a (through the dispatcher) ask (b) of "Engine signatures consumed" and R5's question (a per-value scale for numeric ranges), each with its caller and fallback, and confirm that 0a's answers to (a), (c), (d) and (e) are as recorded there.
- [ ] **Step 2:** Record the answers under "Engine signatures consumed", and use 0a's names from then on. Commit: `git commit -m "plan 0b: engine answers recorded"`.

### Task 1: Diagnostics: `Diag`, error ids, catalog pages

**Files:**
- Create: `pg/src/diag.rs`, `pg/docs/errors/README.md`, `pg/docs/errors/<id>.md` (one per id)
- Modify: every `error!`/`ereport!` site in `pg/src` (`options.rs`, `build.rs`, `cache.rs`, `verify.rs`, `sql.rs`, `scan/plan.rs`, `scan/exec.rs`, `page/meta.rs`, `page/alloc.rs`, `page/chain.rs`, `pending.rs`, `view.rs`)
- Delete: `pg/src/errors.rs` (its `engine_interrupt` moves to `diag.rs`)

**Interfaces:**
- Produces:
  - `pub(crate) struct Diag` with builder methods:
    - `Diag::new(id: &'static str, code: PgSqlErrorCode, message: impl Into<String>)`;
    - `.detail(String)`, `.hint(String)` (the id sentence is appended automatically) and `.detail_log(String)`;
    - `.relation(heap: pg_sys::Oid, index: pg_sys::Oid)`, through `errtableconstraint`;
    - `.query_span(text: &str, span: Range<usize>, location: i32)`, which gives a caret through `errposition` when `location >= 0`, and always a CONTEXT line `bitbm25 query text, character N: <text up to the error, at most 60 chars>`;
    - `.raise() -> !`.
  - `pub(crate) fn raise_engine(e: io::Error, at: EngineAt) -> !`, with `enum EngineAt { Query { text, location }, Other }`. It reads `bitbm25::diagnostic(&e)`. A `Refused` id that a user can act on is used verbatim as our error id (with its own page), its `construct` as the message, its `span` as the caret and CONTEXT, and its `values` in DETAIL. Ids that only a bug in this extension can cause map to `internal` (`XX000`), with the engine id in DETAIL. The SQLSTATE and HINT follow spec "Diagnostics":

    | Engine id | SQLSTATE | HINT |
    |---|---|---|
    | `tinql-unsupported-construct` | `0A000` | the TINQL alternative, if one exists |
    | `query-too-many-patterns`, `query-too-many-terms`, `query-too-deep` | `54000` | narrow the pattern or split the query |
    | `phrase-needs-positions` | `55000` | `ALTER INDEX <idx> SET (positions = true); REINDEX INDEX <idx>`, with its cost |
    | `params-mismatch`, `schema-mismatch`, and `Incompatible` | `55000` | `REINDEX INDEX <idx>` (id `reindex-required`) |
    | `value-out-of-range`, `weight-out-of-range` | `22003` | the allowed range |
    | `builder-limit` | `54000` | the limit and what exceeded it |
    | `exclusion-foreign` | `XX002` | id `index-corrupted`: `REINDEX` |
    | `filter-type-mismatch`, `order-too-many-keys`, `order-unsupported-column`, `stats-missing-term` | `XX000` | id `internal`: report it (the planner should never send these) |
    | `invalid-input`, and anything else | `42601` for query text, `22023` otherwise | what to check |

    Without a payload (never expected), it maps by `io::ErrorKind` as `errors.rs` does today.
  - `pub(crate) fn engine_interrupt() -> bool`, unchanged.
- SQLSTATE rule (spec "Diagnostics"):
  - `42601` for query syntax;
  - `0A000` for not supported yet;
  - `22023` for an invalid option or definition;
  - `55000` with a REINDEX hint;
  - `40001` for retry;
  - `XX001`/`XX002` for corruption;
  - `XX000` only for invariant failures.
- Ids this plan introduces (each gets a page): `query-syntax`, `query-unsupported`, `option-invalid`, `reindex-required`, `operator-without-index`, `index-settings-conflict`, `metapage-full`, `replica-page-reused`, `index-corrupted`, `column-type-unsupported`, `numeric-needs-typmod`, `keyword-citext`, `numeric-too-wide`, `numrange-unsupported`, `leaves-on-several-indexes`, `matcher-scan-disabled`, `score-unbound`, `score-without-search`, `internal`.
- Client text never carries row contents beyond the query text, file paths, or `Debug` dumps; those go to `detail_log`.

- [ ] **Step 1: Write the failing tests:**
  - Unit test (`#[test]`, no server) `every_error_id_has_page`:
    - collect every literal `id` in `Diag::new("<id>"` across `pg/src/**/*.rs`;
    - assert `pg/docs/errors/<id>.md` exists for each, has the sections `Message`, `SQLSTATE`, `Causes`, `Diagnose`, `Fix` and `Example`, and is listed in `docs/errors/README.md`.
  - `#[pg_test] option_error_is_22023_with_id`: `CREATE INDEX ... WITH (stemmer = 'englsh')` raises SQLSTATE `22023`, the message `invalid value for index option "stemmer": "englsh"`, a DETAIL listing the valid codes, and a HINT ending `See bitbm25 error option-invalid.`.
  - `#[test] engine_ids_mapped`: every id in the table has a mapping, and a `Refused` with an unknown id maps to `invalid-input`.
  - `#[pg_test] query_syntax_has_caret_and_context` (empty table): `SELECT * FROM t WHERE body ==> 'apple AND )'` raises `42601`, its CONTEXT contains `bitbm25 query text, character`, and its cursor position is the literal's location + 1.
  - `#[pg_test] no_debug_dumps`: the stamp-mismatch error's client DETAIL contains no `Stamp {`. The full stamp goes to `detail_log`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 diag` and `cargo test -p pg_bitbm25 every_error_id_has_page`. Expected: FAIL.
- [ ] **Step 3: Implement** `diag.rs` over `pg_sys::errstart`/`errcode`/`errmsg`/`errdetail`/`errhint`/`errdetail_log`/`errtableconstraint`/`errposition`/`errfinish`. The CONTEXT comes from an `ErrorContextCallback` pushed around query parsing (`setup_parser_errposition_callback`'s pattern). Convert every site and write the pages.
- [ ] **Step 4: Run** both versions. Expected: PASS, along with the existing suite.
- [ ] **Step 5: Commit.** `git commit -m "pg: errors through Diag with SQLSTATEs, stable ids, catalog pages"`

### Task 2: Opclasses, operators, per-field options, index-level options

**Files:**
- Modify: `pg/src/sql.rs`, `pg/src/am.rs`, `pg/src/options.rs`, `pg/src/scan/mod.rs` (`match_operators`)
- Test: `pg/src/options_tests.rs`

**Interfaces:**
- Produces:
  - Operators:
    - `==>(text, text)` as today;
    - a new `==>(text[], text)` (strict, the same error body as today's when called outside a scan).
    `scan::match_operators() -> [Option<Oid>; 2]` replaces `match_operator`. It looks both up as strategy 1 of the default opclasses for `text` and `text[]`.
  - Opclasses (spec "The index shape"):
    - `bitbm25_text_ops DEFAULT FOR TYPE text` (`OPERATOR 1 ==> (text,text)`, `FUNCTION 1 bitbm25_text_options(internal)`);
    - `bitbm25_text_array_ops DEFAULT FOR TYPE text[]` (`OPERATOR 1 ==> (text[],text)`, the same function);
    - `bitbm25_keyword_ops FOR TYPE anyelement` (`FUNCTION 1 bitbm25_column_options(internal)`);
    - `bitbm25_column_ops DEFAULT FOR TYPE anyelement` (same function);
    - `bitbm25_json_ops DEFAULT FOR TYPE jsonb` (same function).
    Each column's kind is validated at build (Task 3). Postgres accepts `anyelement` as a binary-coercible target (`IsBinaryCoercible`), and `GetDefaultOpClass` prefers an exact or binary-coercible type, so `citext` and `varchar` get `bitbm25_text_ops`.
    - Fallback if `CREATE OPERATOR CLASS ... FOR TYPE anyelement` is refused: one opclass per concrete type, generated in `extension_sql!` (`bitbm25_keyword_ops` for text and varchar, `bitbm25_keyword_array_ops` for their arrays), recorded in the README.
  - `am.amcanmulticol = true`, `am.amsupport = 1`, `am.amoptsprocnum = 1`.
    - `amoptionalkey` and `amsearchnulls` stay false (spec "The index shape": no AM scans; keyless and `IS NULL` scans come only from the hook).
    - `amvalidate` checks every member is strategy 1 `==>` or support 1 with signature `(internal) → void`.
  - Per-field opclass parameters. `bitbm25_text_options(internal)` only fills the `local_relopts *` it is given, as `brin_bloom_options` does; Postgres calls `init_local_reloptions` before it and `build_local_reloptions` after it. The parameters are:
    - `tokenizer`, `case_folding`, `accent_folding`, `stemmer` and `max_token_bytes` (today's ranges and values);
    - `positions` (bool), `position_gaps` (`collapse` | `preserve`), `k1`, `b`;
    - `search_tokenizer`, `search_case_folding`, `search_accent_folding` and `search_stemmer`.
    Each one registers an "unset" default: a NULL string, `-1` for ints and reals, or a tri-state int for bools. Unset means inherit the index-level `WITH` value, then the built-in default. `stopwords` and other piece-6 options are refused with `option-invalid`: "not supported yet". `bitbm25_column_options` registers none.
  - Index-level `WITH`: today's options act as defaults for text fields, plus:
    - `positions` (default true), `position_gaps`;
    - `order_field` (a column name);
    - `retired` (bool, default false, lock `ShareUpdateExclusiveLock`).
    `position_gaps` leaves `REFUSED`.
  - `pub(crate) struct FieldOptions { analyzer: Analyzer, search_analyzer: Option<Analyzer>, params: Params, positions: bool, gaps: PositionGaps }`.
  - `pub(crate) fn field_options(index: &PgRelation, attno: i16) -> FieldOptions`: opclass parameters (through `RelationGetIndexAttOptions`) over index-level defaults.
  - `IndexOptions` gains `order_field: Option<String>` and `retired: bool`.
  - `pub(crate) fn is_retired(index: &PgRelation) -> bool` reads `rd_options` only.

- [ ] **Step 1: Write the failing tests** (all on empty tables):
  - `per_field_options_override`: index `(title, body bitbm25_text_ops (stemmer='en', k1=2.0)) WITH (k1 = 1.5, tokenizer='whitespace')`. Then `field_options(1)` has k1 1.5, a whitespace analyzer and no stemmer, and `field_options(2)` has k1 2.0, `stem=english` and the whitespace tokenizer.
  - `search_analyzer_resolves`: `search_tokenizer='whitespace'` gives `search_analyzer == Some(..)`; unset gives `None`.
  - `positions_and_gaps_options`: `positions=false` and `position_gaps='preserve'` resolve; `position_gaps='x'` raises `22023` `option-invalid`.
  - `retired_settable_without_rebuild`: `ALTER INDEX i SET (retired = true)` succeeds, the relfilenode is unchanged, and `is_retired` is true.
  - `opclass_defaults`: `pg_index.indclass` of `(body, tags, meta, price, v)` over `text, text[], jsonb, int4, varchar` names `bitbm25_text_ops, bitbm25_text_array_ops, bitbm25_json_ops, bitbm25_column_ops, bitbm25_text_ops`.
  - `array_operator_resolves`: `EXPLAIN SELECT * FROM t WHERE tags ==> 'a'` plans (on an index over `tags`).
  - Every existing `options_tests` passes. `refused_options` no longer lists `position_gaps`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 options`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** pg17 and pg18. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: multi-column opclasses, ==> on text[], per-field options, retired and order_field"`

### Task 3: The schema descriptor and metapage layout 2

**Files:**
- Create: `pg/src/descriptor.rs`
- Modify: `pg/src/page/meta.rs`, `pg/src/page/stamp.rs` (`Kind::Schema`), `pg/src/page/manifest.rs` (`Delta::ReplaceSchema`), `pg/src/am.rs` (`ambuild`, `ambuildempty`), `pg/src/verify.rs`, `pg/src/scan/plan.rs` (`check_built_with`), and the readers of the removed metapage fields: `pg/src/build.rs` (`built_options` becomes `read_schema(..).build_options()`), `pg/src/view.rs`, `pg/src/pending.rs`, `pg/src/testing.rs`
- Modify: `pg/t/003_recycle.pl`, `pg/t/004_unlogged.pl`, `pg/t/010_crash.pl`
- Test: `pg/src/build_tests.rs`

**Interfaces:**
- Consumes: Task 2's `field_options`, and `FieldSpec`, `ColumnSpec`, `ColumnKind`, `SchemaId` and `BuildOptions`.
- Produces:
  - `pub(crate) struct Descriptor { version: u32, base: BaseDescriptor, order_field: u16 /*resolved*/, paths: Vec<PathDesc> }`.
  - `BaseDescriptor` is everything the catalog alone determines:
    - `fields: Vec<FieldDesc { column: i16, analyzer: String, search_analyzer: String, analysis_version: u32, k1: f64, b: f64, positions: bool, gaps: PositionGaps }>`;
    - `columns: Vec<ColumnDesc { column: i16, kind: ColumnKind, pg_type: Oid, typmod: i32, collation: Oid, multi: bool }>`;
    - `json_columns: Vec<i16>`;
    - `order_option: Option<i16>` (the `order_field` option as given, or None for automatic);
    - `tuning: String`;
    - `indexes_every_row: bool`.
  - `PathDesc { column: i16, path: Vec<String>, seq: u32, json_kind: JsonKind }`. The fields and columns a path adds are derived from the path list, never stored in `BaseDescriptor`:
    - always a text sub-field and a keyword sub-column;
    - `Int` and `Float` typed sub-columns when the first value seen was a JSON number;
    - `Bool` when it was a JSON boolean.
  - Numbering: declared fields and columns in index-column order, then each path's in `seq` order. Paths only append, so a prefix schema numbers its parts identically.
  - `Descriptor::field_count/column_count(paths: u32)`, `field_for(column, path)`, `column_for(column, path, kind)`.
  - `BaseDescriptor::from_catalog(index: &PgRelation) -> BaseDescriptor`:
    - a text opclass gives a field;
    - keyword gives `ColumnKind::Keyword`, refused on `citext` (`keyword-citext`);
    - column gives the kind by type per the spec's kind table, arrays of scalars as `multi`, unconstrained `numeric` refused (`numeric-needs-typmod`), `numeric(p,s)` with p > 38 refused (`numeric-too-wide`, since it doesn't fit i128), `numrange` refused (`numrange-unsupported`, R5), `varchar[]` refused (`column-type-unsupported`, hint `(col::text[])` as an expression column: it isn't binary-coercible to `text[]`), and anything else refused (`column-type-unsupported`, with a hint naming a cast or opclass);
    - jsonb gives `json_columns`.
  - `BaseDescriptor::fingerprint(&self) -> u64`: FNV-1a 64 over `BaseDescriptor::encode()`, a 10-line function in `descriptor.rs`. Rust std has no stable hash, and the descriptor is ours. The resolved `order_field` (a build decision, ruling R2) and the paths are outside the fingerprint, so `from_catalog` can always recompute it.
  - `Descriptor::id(&self) -> SchemaId { base: fingerprint, paths: self.paths.len() as u32 }`.
  - `Descriptor::engine_schema(&self) -> Arc<bitbm25::Schema>`, cached in the descriptor. It holds every field and column, `order_field: Some(self.order_field)` when the index has a text field, and `id()`. `Descriptor::build_options(&self) -> BuildOptions` carries it.
  - `encode`/`decode`, little-endian like `meta.rs`.
  - `Descriptor::with_paths(&self, new: &[(i16, Vec<String>, JsonKind)]) -> Descriptor` appends the paths not present yet.
  - Metapage layout 2: `analyzer_text`, `k1`, `b`, `analysis_version` and `tuning` are replaced by `schema: ChainRef`. A layout-1 metapage, pending-only or not, raises `reindex-required`.
  - `pub(crate) fn read_schema(rel: &PgRelation, meta: &Meta) -> Arc<Descriptor>` is cached per backend by (relfilelocator, incarnation, schema chain id).
  - Publication goes through `manifest::swap(index, Delta::ReplaceSchema { chain: ChainRef, crc: u32, claim: Claim })`. One swap, under the structure lock, in the swap's one Generic WAL record:
    - sets `meta.schema`;
    - moves the claim's written pages out of `in_flight` and its unwritten pages to `free`;
    - retires the old schema chain's pages behind the recycle horizon, like an old manifest;
    - bumps the generation.
    `pub(crate) fn publish_schema(index, guard: &StructureGuard, s: &Descriptor)` writes the chain with `write_exact(Kind::Schema)`, then swaps.
  - The analysis-version check moves from the metapage to the descriptor: `read_schema` raises `reindex-required` when any field's `analysis_version` isn't `bitbm25::ANALYSIS_VERSION`. Every path reads the descriptor through it: scans, `aminsert`, flush, VACUUM.
  - `check_built_with`'s catalog fingerprint is cached per backend by the index's relcache entry (invalidated with it), so planning doesn't recompute it per query.
  - `ambuild` publishes the first schema before any segment. `ambuildempty` (an empty unlogged init fork) records the `order_field` option, else the first declared text field, as R2 does for an empty build.
  - A pg_test-only SQL function `bitbm25.test_republish(index)` publishes the current descriptor again, so this task's crash and recycle tests have a second publication before Task 5's discovery exists. `check_built_with(index)` compares `BaseDescriptor::from_catalog(index).fingerprint()` with the stored base. A difference raises `reindex-required`, whose DETAIL names the option or column that differs. `retired`, `max_mutable_segment_size` and `dead_percent_threshold` aren't in the fingerprint.

- [ ] **Step 1: Write the failing tests:**
  - `schema_round_trip` (empty table), for an index over `(title, body bitbm25_text_ops(stemmer='en'), tags, category bitbm25_keyword_ops, price numeric(10,2), at timestamptz, flag bool, id uuid, during tstzrange, nums int4[], meta)`:
    - `decode(encode(s)) == s`;
    - the fields are title, body and tags;
    - the columns are category `Keyword`, price `Numeric(2)`, at `TimestampTz`, flag `Bool`, id `Uuid`, during `Range(TimestampTz)` and nums `Int` multi;
    - `json_columns` is `[11]`.
  - `fingerprint_stable_and_path_free`: the same definition in two databases gives equal fingerprints; `with_paths` leaves the base unchanged and increases `paths`; an automatically resolved `order_field` doesn't change it.
  - `refusals`:
    - `numeric` without typmod raises `22023` `numeric-needs-typmod`, with a HINT naming `numeric(p,s)`;
    - `citext bitbm25_keyword_ops` raises `keyword-citext` (skipped if citext isn't installable);
    - `numeric(40,2)` raises `numeric-too-wide`;
    - `numrange` raises `numrange-unsupported`, and `varchar[]` raises `column-type-unsupported`;
    - a `point` column raises `column-type-unsupported`.
  - `old_layout_refused`: a metapage written as layout-1 bytes (a pg_test helper writes one) raises `55000` `reindex-required`.
  - `option_change_needs_reindex`: `ALTER INDEX SET (k1 = 2)`, then a query raises `reindex-required`, with DETAIL `k1`. `ALTER INDEX SET (retired = true)` doesn't.
  - `schema_publication_owns_pages`: after `publish_schema` twice, the new chain's pages are in no claim and not free. The first chain's pages are retired, and after the horizon passes, `Recycle` frees them and never the live chain's.
  - `003_recycle.pl` gets a case: a schema chain retired under an open `REPEATABLE READ` snapshot stays until that snapshot ends.
  - `010_crash.pl` gets points:
    - `bitbm25-schema-after-write` (chain written, not swapped): after the crash, the old schema is in force, the claim is reclaimed, and `verify` passes;
    - `bitbm25-schema-after-swap` (swapped, not committed by the caller): after the crash, the new schema is in force and `verify` passes.
  - `004_unlogged.pl`: an unlogged multi-column index's init fork holds the metapage and schema chain (written through the bulk writer to `INIT_FORKNUM`). After a crash restart, `verify` passes. The insert and search afterwards are Task 5's `unlogged_after_crash` [bodies].
  - `verify` checks the schema chain's stamps and CRC.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS, except tests tagged [bodies].
- [ ] **Step 5: Commit.** `git commit -m "pg: schema descriptor chain published through the manifest swap; metapage layout 2"`

### Task 4: Rows: Datums to the engine's values, and back from bytes

**Files:**
- Create: `pg/src/row.rs`
- Test: `pg/src/row_tests.rs` (new)

**Interfaces:**
- Consumes: Task 3's `Descriptor`, and `Value`, `Decimal` and `TextValue`.
- Produces:
  - `pub(crate) struct OwnedRow { texts: Vec<Option<Vec<String>>>, values: Vec<Value<'static>>, impure: Vec<u16>, new_paths: Vec<(i16, Vec<String>, JsonKind)> }`. `impure` lists the typed jsonb sub-columns whose value at this row didn't parse.
  - `OwnedRow::with_texts<R>(&self, f: impl FnOnce(&[Option<TextValue>]) -> R) -> R`. It builds the borrowed `TextValue::Many(&[&str])` slices in scratch vectors that live for the call. The values need no scratch: `Value`'s `Cow`s own their data.
  - `pub(crate) unsafe fn from_datums(desc: &Descriptor, values: *const Datum, isnull: *const bool) -> OwnedRow`. Conversions:
    - text: detoasted UTF-8;
    - `text[]`: `deconstruct_array`, with NULL elements skipped, passed to the engine as `TextValue::Many` (one element each, never joined), so the field's `position_gaps` rule applies as the builder defines it;
    - int2/4/8 to `Int`;
    - float4/8 to `Float`, with every NaN made one NaN and `-0.0` kept;
    - `numeric(p,s)` to `Decimal`, by parsing `numeric_out`'s text (NaN, ±Infinity as specials; the scale from the typmod, signed);
    - date to `Date` (±infinity as Postgres's i32 extremes);
    - timestamp/timestamptz to `Time` (kinds `Timestamp`/`TimestampTz`);
    - bool, uuid;
    - ranges through `range_deserialize`, to `Range(RangeValue { lower, upper, flags: RangeFlags })`;
    - arrays of scalars to `Multi`;
    - jsonb through `JsonbIteratorInit`/`JsonbIteratorNext`, to the object-key paths with scalar or container values. Each path's text is `jsonb_extract_path_text` (Postgres's own `#>>`). The typed values come from `InputFunctionCallSafe` with `int8in`/`float8in` on that text (a soft error makes it impure). `Bool` comes only from a JSON boolean; any other non-NULL value at a `Bool` path (`"yes"`, which casts to true, or `"maybe"`, which errors) makes the path impure. A path not in `schema` goes to `new_paths`, and its values aren't produced.
  - `pub(crate) fn add_to(&self, b: &mut Builder, id: u64) -> io::Result<()>`. It calls `b.mark_impure(col)` for each of `impure`, and passes `Null` there.
  - `pub(crate) fn is_indexed(&self, desc: &Descriptor) -> bool`: false only when the schema doesn't index every row and every text is NULL.
  - `pub(crate) fn encode(&self, out: &mut Vec<u8>)` and `decode(desc: &Descriptor, paths: u32, bytes: &[u8]) -> OwnedRow`. The encoding is sparse: `count: varint`, then for each non-NULL slot `(slot: varint, tag: u8, payload)`. NULL slots cost nothing, so the overhead grows only with values present. This is pending entry 2's body (Task 5).
  - `pub(crate) fn slot_sizes(&self) -> Vec<(u32 /*slot*/, usize /*encoded bytes*/)>`, for overflow.
  - `ponytail:` numeric goes through `numeric_out` text. The ceiling is build speed on numeric-heavy tables; read the digit array if the gate's build check flags it.

- [ ] **Step 1: Write the failing `#[pg_test]`s.** Each reads values from a real row through SPI into `from_datums`, then round-trips `decode(encode(r)) == r`. None needs the engine:
  - `floats_nan_negzero`: `'NaN'::float8`, `'-0'::float8`, `'Infinity'` give `Float(NaN)` (one bit pattern), `Float(-0.0)` (sign kept) and `Float(inf)`.
  - `numeric_scales`:
    - `numeric(1,-100)` holding `1e100` gives `Finite { digits: 1, scale: -100 }`;
    - `numeric(2,5)` holding `0.00012` gives `Finite { digits: 12, scale: 5 }`;
    - `'NaN'`, `'Infinity'` and `'-Infinity'` give the specials.
  - `dates_and_times_infinite`: `'infinity'::date` gives `i32::MAX`, `'-infinity'::timestamptz` gives `i64::MIN`, and a UTC instant gives µs since 2000-01-01.
  - `ranges_and_arrays`: `'empty'::int4range`, `'(,5]'::int8range` and `'{1,NULL,3}'::int4[]` (the NULL element kept as `Null` in `Multi`). The text array `'{a,NULL,b}'::text[]` as a field gives `["a","b"]`.
  - `jsonb_paths_and_purity`, over `'{"a":1,"b":{"c":"x"},"d":1.5,"e":true,"f":[1,2],"g":null}'`:
    - paths a, b, b.c, d, e, f and g are discovered;
    - b.c's text is `x`, f's is `[1, 2]`, and g's is NULL;
    - a's Int is 1, d's Int is impure while its Float is 1.5, and e's Bool is true.
  - `text_only_skips_all_null`: a text-only schema with every text NULL gives `is_indexed == false`; a schema with a typed column indexes the row.
  - `sparse_encoding_size`: a row with 2,000 schema slots of which 3 are non-NULL encodes in under 64 bytes plus the values.
- [ ] **Step 2: Run** `cargo pgrx test pg18 row`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: rows as engine values for every covered type, with a sparse byte codec"`

### Task 5: Pending entry 2, multi-column inserts, path discovery

**Files:**
- Modify: `pg/src/pending.rs`, `pg/src/am.rs` (`aminsert`), `pg/src/view.rs` (`pending_segment`)
- Create: `pg/specs/discover.spec`, `pg/expected/discover.out`
- Modify: `pg/t/010_crash.pl`, `pg/t/020_replica.pl`
- Test: `pg/src/pending_tests.rs`

**Interfaces:**
- Consumes: Task 4's codec and Task 3's `publish_schema`.
- Produces:
  - Entry 2 is `id u64 | base u64 | paths u32 | flags u8 | body_len u32 | body | crc32`, where the body is `OwnedRow::encode`.
  - The layout is decided from `slot_sizes` before any chain is written, so no claim is left over. When the entry doesn't fit one page (`CAPACITY`), values move to overflow chains, largest first, one chain per value (slot tag `OVERFLOW` with `(first, chain_id, pages, bytes, crc)`), up to `MAX_VALUE_CHAINS = 8`.
  - If the entry still wouldn't fit after eight values moved, the whole encoded body goes into one chain instead: every value inline in it, no per-value chains (`flags` bit `BODY`, the entry holds one reference). The entry is then a fixed-size header plus one reference, so it always fits. At most eight claims per insert keep the metapage's in-flight list small.
  - All of an entry's chains are claimed by the inserter and handed to the list in the entry's link record, as today.
  - The flush threshold counts inline and overflow bytes.
  - `aminsert`:
    1. builds the `OwnedRow` against the cached schema;
    2. returns at once for a row that isn't indexed;
    3. if `new_paths` is non-empty, takes the structure lock (waiting), re-reads the schema, appends the paths still missing, calls `publish_schema`, releases the lock, then **converts the row again** against the schema it just read, so its slot numbers match the published descriptor even when another session appended other paths first;
    4. appends the entry with that schema's id;
    5. calls `maybe_flush`.
  - `read_pending` returns `Vec<(u64, SchemaId, OwnedRow)>`. An entry whose `base` differs from the schema's raises `reindex-required`.
  - The pending segment is built with the current descriptor's `build_options()`. An entry with fewer paths has no values in the later slots (NULL), which the engine counts as absent.
  - Injection point: `bitbm25-overflow-after-write` keeps its place.

- [ ] **Step 1: Write the failing tests:**
  - `entry2_round_trip`: insert rows covering every kind of Task 4 into an index created on an empty table (below the flush threshold). `read_pending` returns rows equal to `from_datums` of the heap rows.
  - `wide_row_overflows_largest_first`: a row with three text columns of 6 KB, 3 KB and 10 bytes overflows only the 6 KB one. Its `read_pending` is equal, and the CRCs are checked: corrupting one byte of an overflow page raises `XX001` `index-corrupted`.
  - `many_values_use_body_chain`:
    - a jsonb row with 3,000 distinct small keys is stored with the `BODY` flag and reads back equal;
    - a row of 40 text columns of 1 KB each moves 8 values, then `BODY`, and reads back equal;
    - both entries are at most one page.
  - `null_only_rows_appended`: with a typed column, a row whose every column is NULL is in the pending list; with text only, it isn't.
  - `insert_discovers_path`: an insert with a new key `z` raises the metapage generation, adds `z` to `schema.paths`, and records the new count in the entry.
  - `discover.spec`:
    - two sessions insert rows with the same new key at once; both commit, and the schema holds the key once;
    - two sessions insert rows with different new keys `p` and `q` at once; both entries decode with each value in the slot that the published schema gives `p` and `q`.
  - [bodies, after Task 9] `unlogged_after_crash` (`004_unlogged.pl`): after a crash restart, an unlogged multi-column index accepts an insert and finds it.
  - [bodies, after Task 9] `two_huge_texts_flush`: a row of two 50 MB texts is stored, flushed and searchable.
  - [bodies] `010_crash.pl`: a crash at `bitbm25-overflow-after-write` with a multi-column row leaves `verify` passing and every committed row searchable.
  - [bodies] `020_replica.pl`: a path discovered on the primary is visible on the standby after replay. A standby query started before the replay is exact or raises `40001`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS, except [bodies].
- [ ] **Step 5: Commit.** `git commit -m "pg: pending entry 2 with per-value overflow; inserts discover jsonb paths safely"`

### Task 6: The logical tree, the leaf registry, the pushdown rules

**Files:**
- Create: `pg/src/scan/pred.rs`
- Modify: `pg/src/scan/plan.rs` (the old refusals go; `test_tree` is wired)
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: Task 3's `Descriptor`, and `Pred`, `Filter`, `CmpOp`, `RangeOp` and `Weighting`.
- Produces:
  - `pub(crate) enum PlanPred`, the full logical tree in negation normal form. Nothing is dropped, and `NOT` sits only above an atom. The variants:
    - `And(Vec<PlanPred>)`, `Or(Vec<PlanPred>)`, `Not(Box<PlanPred>)`;
    - `Leaf(u16 /*leaf ordinal*/)`;
    - `Absent { leaf: u16 }`: a `==>` on a jsonb path not discovered at planning. Its `LeafEntry` keeps `LeafTarget::Path`, and execution resolves it against the descriptor then (see `candidate`);
    - `Filter { kind: FilterKind, col: u16, op: u8, arg: u16 /*custom_exprs index*/, json_typed: bool }`;
    - `Residual { clause: u16 /*index into the residual list*/, rule: Rule }`.
  - `pub(crate) struct LeafEntry { op: Oid, target: LeafTarget /*Field(u16) | Path(i16, Vec<String>)*/, query: u16 /*custom_exprs index*/, key: u16 /*custom_exprs index of the indexed expression, for the Matcher*/, expr: *mut OpExpr /*a copy, for equal() matching*/, in_tree: bool }`.
    - The leaf registry is `Vec<LeafEntry>`, one entry per `==>` occurrence, in the tree's depth-first order. Each occurrence scores separately, as each `Pred::Leaf` does in the engine (spec "Statistics and scoring": each `==>` predicate is a leaf), and the SQL oracle sums the same way.
    - Occurrences inside a residual atom (a `CASE`, `COALESCE`, `IS NOT TRUE` around a `==>`) are registered with `in_tree = false`. They get their per-row value from the Matcher, and they add no score.
  - `pub(crate) enum Rule` lists why an atom stays residual, each with a fixed message. It covers:
    - `UncoveredColumn`, `VolatileExpression`, `SubLink`;
    - `SecurityQual`: a restriction with `security_level < root->qual_security_level` when `qual_security_level > 0` (RLS policies and security-barrier views);
    - `NonDefaultOperator`, `CrossTypeOperand`;
    - `NondeterministicCollation`, `KeywordOrderNeedsCCollation`;
    - `NumericJsonCast`, `NumericConstantNotAtScale`, `MultiValuedColumn` (piece 7);
    - `NotOverResidual`, `OtherIndex` (piece 3).
  - `pub(crate) unsafe fn build(root, rel, restrictions: &[*mut RestrictInfo], index: &IndexOptInfo, desc: &Descriptor) -> Tree`, with `Tree { pred: PlanPred, leaves: Vec<LeafEntry>, exprs: Vec<*mut Expr>, implied: Vec<u16> /*leaf ordinals whose restriction is exactly one ==>*/ }`. Implication is structural, never positional: `plan_custom_path` drops every top-level clause that is exactly one in-tree `==>`, since `order_qual_clauses` reorders the list before it.
    - NNF uses Postgres's `negate_clause`.
    - A leaf is a `==>` (either operator of Task 2) whose left side `match_index_to_operand` matches a text-field column of `index`, or a jsonb text sub-field: `<jsonb col> ->> 'k'`, `#>> '{a,b}'`, or a chain `-> 'a' -> 'b' ->> 'c'` of constant keys.
      - The right side has no Vars of this rel and no volatile functions.
      - A right side with Vars of another rel raises `query-unsupported` ("query text from another table", piece 3).
      - A `==>` whose left side is another index's column becomes `Residual(OtherIndex)` here, and Task 7 raises `leaves-on-several-indexes`.
      - A `==>` on `->>`/`#>>` of an indexed jsonb column, at a path the descriptor doesn't hold yet, is `Absent`.
    - A filter follows the spec's "Logical types and comparison semantics (frozen)" exactly:
      - the operator is the type's default btree opfamily member (`get_op_opfamily_strategy`) or a listed range operator;
      - the other operand is a Const, a Param, or a stable expression without Vars, of the column's type. One exception: for `Int` columns, any operator of btree's `integer_ops` family (`int2`/`int4`/`int8` mixed) pushes, since every int2, int4 or int8 value is exactly an `i64`. So `(meta->>'a')::bigint > 1` (`int84gt`) and `big > 5` push;
      - the collation is deterministic, and keyword `<`, `>`, `BETWEEN` and `LIKE 'p%'` need the `C` or `POSIX` collation;
      - `IN` comes from `ScalarArrayOpExpr` `= ANY`;
      - `IS [NOT] NULL` comes from `NullTest`;
      - a bare bool Var is `= true`;
      - `LIKE` must be a Const pattern with an escape-free prefix and one trailing `%`;
      - typed jsonb is `(col->>'k')::int8|float8|bool` against a typed sub-column (`json_typed = true`), and `::numeric` gives `NumericJsonCast`;
      - a filter on a jsonb path not discovered yet is residual (`UncoveredColumn`);
      - a numeric constant is passed to the engine at the column's own scale, since the engine refuses a `Decimal` of another scale (0a's `constant_fits`). The host rescales it to `ColumnKind::Numeric { scale }`. When the rescaling is exact and fits i128 (`10` → `1000` at scale 2), it pushes; Postgres's order is preserved because the value is unchanged. Otherwise (`10.555` at scale 2, or digits beyond i128) the atom is residual (`NumericConstantNotAtScale`): never rounded. NaN and ±Infinity push as the specials.
      - A numeric Param or stable value is known only at execution. If it can't be rescaled exactly there, `to_engine` turns its atom (with a `Not` directly above it) into `True`, as for an impure column, and Postgres decides. Count and aggregate modes aren't planned with a numeric filter whose value isn't a Const.
    - Anything else is `Residual`, and a `NOT` directly over it is part of it (`Not(Residual)` is stored as `Residual(NotOverResidual)`).
  - `PlanPred::has_residual(&self) -> bool`, `has_json_typed_filter`, and `Tree::has_leaf()`, which counts `in_tree = false` occurrences too. A tree whose only `==>` sits inside a residual still clears the pathlist, chooses an index, and plans the matcher, since the bare `==>` can't run anywhere else.
  - `pub(crate) fn candidate(&self, impure: &BTreeSet<u16>, unknown: &BTreeSet<u16> /*leaf ordinals*/) -> PlanPred`. This is the spec's "each residual subtree replaced by `True`", with no other rewriting:
    - every `Residual`, and every `json_typed` filter whose column is in `impure` (with a `Not` directly above it), becomes `True`;
    - every leaf in `unknown` (with a `Not` directly above it) becomes `False`. An unknown leaf is UNKNOWN for every row, never TRUE under either polarity, so no row is a candidate through it. At execution, `unknown` is:
      - the leaves whose query text evaluated to NULL (spec: `==>` is UNKNOWN when the query text is NULL; no engine form is needed);
      - the `Absent` leaves whose path the descriptor still lacks. An `Absent` leaf whose path has appeared since planning resolves to its field and becomes an ordinary `Leaf`, so a cached plan outlives discovery;
    - `And` drops `True` children. Nothing else is simplified. `Or(x, True)` stays, so every leaf in the tree stays in the engine's `Pred`, is scored when satisfied, and reports its value.
  - `PlanPred::narrows(&self) -> bool`: a leaf, an `Absent` leaf, a filter or `False` narrows; `True` doesn't; `And` narrows if any child does; `Or` if all do; `Not(atom)` does. `admits_every_row()` is `!candidate(∅, absent_at_planning).narrows()`, used only to choose the path, so a lone undiscovered `==>` plans a row scan that returns nothing, never the matcher.
  - `Tree::engine_leaf_indexes(&self, cand: &PlanPred) -> Vec<Option<usize>>`, computed at execution from the resolved candidate: each ordinal's position among the `Pred::Leaf`s of the engine's `Pred` in depth-first order (the order of `Cursor::leaves()`). It is `None` for `in_tree = false` leaves and for leaves in `unknown`.
  - `Tree::to_node(&self) -> *mut List` and `from_node(*mut List) -> Tree`: nested Lists of Integer nodes, the leaf registry's OpExpr copies, and `String` nodes for the residual clause texts. `copyObject`-able.
  - `pub(crate) fn to_engine(cand: &PlanPred, tree: &Tree, values: &[Option<Datum>], desc: &Descriptor) -> io::Result<Pred>`:
    - a leaf becomes `Pred::Leaf { field, query: Query::parse_tin(search analyzer of field, text)?, weight: Bm25 }`;
    - `True` becomes `Pred::True`;
    - `False` becomes `Pred::Not(Box::new(Pred::True))`, except that an `Or`'s `False` children are dropped (no leaf is lost), so an absent or NULL-query leaf beside others doesn't send the engine down its general path.

- [ ] **Step 1: Write the failing tests.** They go through a pg_test-only SQL function `bitbm25.test_tree(sql text) → text` that plans `sql` and prints the scan's `Tree` in a fixed form. This task removes `plan.rs`'s old refusals ("==> under OR or NOT", "more than one ==>"), so the trees reach `build`. The tests run on empty tables unless they say otherwise:
  - `nnf_keeps_everything`:
    - `NOT (body ==> 'a' OR price > 3)` gives `And(Not(Leaf 0), Filter price <= 3)`;
    - `body ==> 'a' OR note = 'x'` (note uncovered) gives `Or(Leaf 0, Residual(UncoveredColumn))`, whose candidate is `Or(Leaf 0, True)`, and which admits every row;
    - `body ==> 'a' AND note = 'x'` gives `And(Leaf 0, Residual)`, with `has_residual` true and candidate `Leaf 0`;
    - `title ==> 'b' AND (body ==> 'a' OR note = 'x')` has candidate `And(Leaf 0, Or(Leaf 1, True))`, which narrows, and both leaves are in the engine's `Pred` (engine indexes 0 and 1).
  - `leaf_ordinals`:
    - `(body ==> 'a' OR price > 3) AND (body ==> 'a' OR title ==> 'b')` gives three leaves, one per occurrence, in depth-first order, and `implied` is empty;
    - `body ==> 'a' AND price > 3` has `implied == [0]`;
    - `(body ==> 'a') IS NOT TRUE AND title ==> 'b'` registers `body ==> 'a'` with `in_tree = false`.
  - `filter_rules`:
    - `price > 3` and `price = ANY('{1,2}')` push;
    - `price > 3.5` (int4 against numeric: cross-type) doesn't, with `CrossTypeOperand`;
    - `at > now() - interval '1 year'` pushes (stable);
    - `at > clock_timestamp()` doesn't (`VolatileExpression`);
    - `category < 'm'` pushes only under `COLLATE "C"`;
    - `category = 'x'` pushes under `"en-x-icu"`, and not under a nondeterministic ICU collation;
    - `category LIKE 'ab%'` pushes under C, and `LIKE 'a_b%'` doesn't;
    - `during && tstzrange(...)` pushes;
    - `nums @> '{1}'` doesn't (`MultiValuedColumn`).
  - `json_rules`, on a table with rows inserted (below the flush threshold) so paths are discovered through Task 5's `aminsert`:
    - `meta->>'color' ==> 'red'` is a leaf on that path;
    - `meta->>'color' = 'red'` is a keyword filter;
    - `(meta->>'a')::bigint > 1` is a typed filter with `json_typed`;
    - `(meta->>'a')::numeric > 1` doesn't push (`NumericJsonCast`);
    - `meta->>'nope' ==> 'x'` is `Absent`; `admits_every_row` is false, and its candidate with the path still missing is `False`.
  - `impure_candidate`: `NOT ((meta->>'a')::bigint > 1) AND body ==> 'x'` with `a` impure has candidate `Leaf 0`, never `Not(True)`.
  - `numeric_constants`: on `price numeric(10,2)`, `price > 10` and `price > 10.5` push (rescaled to 1000 and 1050), while `price > 10.555` and `price = 1e40` are residual (`NumericConstantNotAtScale`). [after Task 11] Each returns exactly the heap's rows.
  - `relabel_and_expression_columns` (Review Focus 1): a `varchar` column matches `==>` and keyword filters, and `lower(body) ==> 'x'` matches an expression index column.
  - `security_quals_residual`:
    - under a policy `USING (price > 0)` on a covered column, the policy's qual is `Residual(SecurityQual)` while the user's `body ==> 'x'` is `Leaf 0`;
    - with two policies, both are residual;
    - a `security_barrier` view's qual is residual too.
  - `node_round_trip`: `from_node(copyObject(to_node(t))) == t` for every tree above.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: logical restriction trees, a leaf registry, and the frozen pushdown rules"`

### Task 7: Index choice, paths, pathkeys, score binding, leaf rewrite, EXPLAIN

**Files:**
- Modify: `pg/src/scan/plan.rs`, `pg/src/scan/count.rs` and `pg/src/scan/exec.rs` (both only read the new `Private`), `pg/src/scan/mod.rs`, `pg/src/sql.rs`, `pg/src/lib.rs` (GUCs; the old `planner_hook` and `SCORED` count go)
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: Task 6's `Tree`, and Task 2's `is_retired`.
- Produces:
  - **Index choice** (spec "Index choice"):
    - Leaves find their candidates by `match_index_to_operand` on every column. Retired indexes are skipped. Partial indexes need `predOK`.
    - The candidates' settings for the same field (resolved analyzers, k1, b) must agree; otherwise `index-settings-conflict`.
    - The winner is an index that covers every leaf, preferring the most covered filters, then the fewest pages, then the lowest oid.
    - No index covering every leaf raises `leaves-on-several-indexes` (piece 3). No eligible index raises `operator-without-index`, with the existing partial-index hint.
  - **Paths:**
    - With a leaf, the pathlist is cleared. Then the hook adds:
      - a row scan (unordered);
      - a row scan with pathkeys when `query_pathkeys` starts with keys we supply;
    - When the tree admits every row (`admits_every_row`), a matcher-mode path is added instead, and is the only path. Here it only plans and EXPLAINs; Task 13 gives it its executor. If the matcher scan is off, raise `matcher-scan-disabled`, with a hint `SET bitbm25.enable_matcher_scan = on`. The matcher never competes on cost with an index path, so it runs only for queries that would otherwise error (spec "Calls made": the reason it defaults on).
    - With no leaf but at least one pushed filter on a covering index (partial indexes need `predOK`), filter-only row-scan paths are added beside the existing ones, and the pathlist isn't cleared.
    - Every bitbm25 index considered, chosen or not (a retired one included), goes into `glob->relationOids`, so `ALTER INDEX ... SET (retired = ...)` on any of them invalidates cached plans.
  - **Pathkeys:**
    - the supported prefix of `root->query_pathkeys`, at most 3 keys;
    - `score DESC` for an EC member `bitbm25.score_bound(Var ctid of rel, K)`;
    - a column key when the member matches an index column of a scalar kind (never `Range` or a multi-valued column) with the default btree opfamily, a matching collation (keyword only under C/POSIX), and the key's NULLS placement;
    - `SortKey`s stored in `custom_private`.
  - **Bounded:** `k = root->limit_tuples` is stored only when every one of these holds:
    - `limit_tuples > 0` and `parse->limitOption != LIMIT_OPTION_WITH_TIES`;
    - `bms_membership(root->all_baserels) == BMS_SINGLETON`;
    - `parse->rowMarks == NIL`;
    - `query_pathkeys` is non-empty and the path's pathkeys equal all of it.
    Otherwise k is `-1` and the scan uses the exhaustive cursor.
  - **Score binding:** in `set_rel_pathlist`, for rel `rti`:
    1. find every `FuncExpr` calling `bitbm25.score(tid)` or `bitbm25.score_bound(tid, int8)` whose first argument is `Var(varno = rti, varlevelsup = 0, attno = SelfItemPointer)`;
    2. look in `root->processed_tlist`, `root->parse` (`returningList`, `havingQual`, `jointree`), every rel's `reltarget` and `baserestrictinfo`/`joininfo`, every member of `root->eq_classes` (which holds `copyObject` copies), and every `root->append_rel_list` entry's `translated_vars`, and every `root->placeholder_list` entry's PlaceHolderVar;
    3. turn each 1-argument call **in place** into `score_bound` (`funcid` changed, `Const int8 K` appended). `K` is one value per rel, from a per-backend monotonic counter, so equal calls stay `equal()` across the target list and the equivalence-class copies.
    The planner's target lists, pathtargets and EC members share these nodes (they are built from `processed_tlist` after preprocessing), so every user sees the bound form. An existing `score_bound` keeps its K. A rel's scan is scored iff it has a K, and it records every K. No planner hook is involved, so the first query of a backend, whose planning loads the library, binds too.
    - `bitbm25.score_bound(tid, int8) RETURNS real` is STABLE and PARALLEL UNSAFE, documented as internal.
  - **Leaf rewrite** (ruling R1): in `plan_custom_path`, a restriction in `implied` leaves the qual list. Every other `==>` in the quals is replaced (`expression_tree_mutator`, matched against the registry by `equal()`) by `bitbm25.leaf(S, i)`, where `S` is the scan's key from the same counter and `i` is the leaf ordinal.
    - `bitbm25.leaf(bigint, int) RETURNS boolean`: STABLE, PARALLEL UNSAFE, not STRICT, documented as internal.
  - **Private:** `Private { index: Oid, mode: Row | Matcher | Count | Agg, keys: Vec<SortKey>, k: i64, scores: Vec<i64>, scan_key: i64, tree: Tree }`, as nodes. `count.rs` and `exec.rs` read it through `Private::from_list` (adapters only: `ordered` is `!keys.is_empty()`, and `score_used` is `!scores.is_empty()`). Until Task 14, `count.rs` plans count mode only for a tree that is exactly one implied leaf, so a filter-only or OR tree is never read as `==>`'s arguments. `exec.rs` keeps today's one-leaf execution until Task 11, and raises `query-unsupported` ("until foundation Task 11") for any other tree. So the crate builds, and the existing exec tests pass, after every task.
  - **EXPLAIN:**
    - `Index`, `Predicate` (the logical tree as text: leaves as `field ==> query`, filters as SQL, residuals by their clause text);
    - `Sort Keys`, `Limit Hint` (k);
    - `Not Pushed Down` (each residual's clause and its rule's message), in every format, as typed properties.
  - **GUCs:**
    - `bitbm25.enable_matcher_scan` (bool, on, `PGC_USERSET`);
    - `bitbm25.planner_warnings` (bool, off, `PGC_USERSET`), which, when on, emits a NOTICE for every residual, every matcher-scan choice, and every `LIMIT` not used as k, with the rule.

- [ ] **Step 1: Write the failing tests** (EXPLAIN without ANALYZE, on empty tables):
  - `two_leaves_one_index`: an index over `(title, body)`; `title ==> 'a' AND body ==> 'b'` plans one bitbm25 scan whose Predicate shows both leaves.
  - `leaves_on_two_indexes_refused`: separate indexes on title and body raise `0A000` `leaves-on-several-indexes`.
  - `retired_skipped`: with two indexes on body, one retired, there is no conflict error and the other one is chosen.
  - `retired_invalidates_cached_plans` (Review Focus 3): `PREPARE`, then `force_generic_plan`, `EXPLAIN EXECUTE`, `ALTER INDEX a SET (retired = true)`, and `EXPLAIN EXECUTE` again, which now names index b.
  - `pathkeys_mixed`:
    - `ORDER BY bitbm25.score(ctid) DESC, at DESC LIMIT 10` has no Sort node above the scan, with both keys and k 10;
    - `ORDER BY at, price, flag, id` has three keys, an Incremental Sort above, and k -1.
  - `no_limit_hint`: a join, `FOR UPDATE`, DISTINCT, `FETCH FIRST 5 ROWS WITH TIES`, or a bare `LIMIT 5` without ORDER BY gives no `Limit Hint`.
  - `score_binding_in_place`: `EXPLAIN VERBOSE` of a self-join shows two scans with distinct K, and the target list shows `score_bound(a.ctid, K1)` and `score_bound(b.ctid, K2)`.
  - `leaf_rewrite`:
    - `body ==> 'a' AND price > 3` shows no `leaf(` in the scan's Filter;
    - `title ==> 'b' AND (body ==> 'a' OR note = 'x')` shows `bitbm25.leaf(S, 1) OR (note = 'x')` in the row scan;
    - `body ==> 'a' OR note = 'x'` plans the matcher scan only.
  - `explain_names_unpushed`: `body ==> 'a' AND note = 'x'` shows `Not Pushed Down: note = 'x' (column not covered by the index)`, and `FORMAT JSON` has it as an array.
  - `planner_warnings_notice`: with the GUC on, the same query emits one NOTICE naming `note = 'x'` and the rule.
  - `matcher_scan_disabled_error`: with `enable_matcher_scan = off`, `body ==> 'a' OR note = 'x'` raises `matcher-scan-disabled`.
  - `finalize_plan_accepts_leaf`: the plan of `body ==> 'a' OR note = 'x'` completes on pg17 and pg18, so `finalize_plan` raised nothing.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS, along with the existing `plan_tests`.
- [ ] **Step 5: Commit.** `git commit -m "pg: index choice with retired, column and score pathkeys, scores bound in place, leaf rewrite, EXPLAIN of the tree"`

## Milestone B: Execution (needs 0a's bodies)

### Task 8: Body checkpoint

- [ ] **Step 1:** Rebase `found-ext-0b` onto `found-engine-0a` with its bodies.
- [ ] **Step 2:** Run every test of Tasks 1–7 on pg17 and pg18, the [bodies] ones included, and `make installcheck`. Expected: PASS, except tests tagged [after Task 9], [after Task 11] or [after Task 13], which wait for those tasks. Today those are Task 6's `numeric_constants` heap comparison [after Task 11], and Task 5's `two_huge_texts_flush` and `unlogged_after_crash` [after Task 9: the build over the descriptor]. A failure belongs to the task that owns the test, and is fixed there before Task 9.
- [ ] **Step 3: Commit** the fixes, if any: `git commit -m "pg: Milestone A passes against the engine's bodies"`.

### Task 9: Building, merging and viewing over the schema

**Files:**
- Modify: `pg/src/build.rs`, `pg/src/vacuum.rs`, `pg/src/view.rs`, `pg/src/pending.rs` (`flush_all`), `pg/src/cache.rs`
- Test: `pg/src/build_tests.rs`, `pg/src/vacuum_tests.rs`

**Interfaces:**
- Consumes: Tasks 3–5, and `Builder::add_row` and `Merge`.
- Produces:
  - The order field is decided by ruling R2, before any segment is written: the `order_field` option if set, else the only text field, else the sizing pass. It is stored as `Descriptor::order_field`, outside the fingerprint, and always passed to the engine as `Some`, so the engine's first-build resolution never runs.
    - The `order_field` option names a column; it is resolved to an index column number at build and stored in `BaseDescriptor::order_option`. After a `RENAME COLUMN`, `check_built_with` raises `option-invalid` with the hint `ALTER INDEX ... SET (order_field = '<new name>')`.
  - An index with a jsonb column runs the same pre-pass (shared with R2's sizing, one scan) to discover every path the build will see, and publishes the descriptor once before the first builder starts.
  - The build callback converts each row with `row::from_datums` and skips rows that aren't indexed.
  - A row that still brings new paths (a row the pre-pass's snapshot didn't see, under `CREATE INDEX CONCURRENTLY`) makes the build:
    1. cuts the current builder to a file;
    2. publishes the extended schema (`publish_schema`, under the structure lock);
    3. starts a new builder with the extended descriptor's `build_options()`, so a path is published before any segment that references it;
    4. converts the discovering row again against the extended schema and adds it to the new builder, so its new paths' values are indexed.
  - Each segment's identity, impure columns and order field come from the engine's `SegmentInfo`. Merges go through `Merge::in_schema(desc.engine_schema(), parts)`, which ORs impurity and writes the current identity. The manifest gains nothing.
  - `built_options(meta)` becomes `read_schema(...).build_options()`.
  - `View` gains `desc: Arc<Descriptor>` and `impure: BTreeSet<u16>`, the union over parts' `SegmentInfo` (the pending segment's included).

- [ ] **Step 1: Write the failing tests** (all [bodies]):
  - `multi_column_build_rows`: 1,000 rows over `(title, body, category bitbm25_keyword_ops, price int4)`. Every row is indexed, rows whose title and body are both NULL included, and each segment reports 2 fields and 2 columns.
  - `text_only_skips_null_rows`: a text-only two-field index skips rows with both fields NULL and keeps rows with one NULL.
  - `jsonb_discovery_prepass`: rows 1–500 have key `a` and rows 501–1000 add key `b`:
    - the build publishes the descriptor once, with a and b, before its first builder (`test_schema_publishes` is 1);
    - there is one build file;
    - `meta->>'b' ==> <row 501's value>` returns row 501.
  - `jsonb_discovery_mid_build`: a row with key `c` that the pre-pass's snapshot didn't see (injected through a test hook that adds it to the build scan only) makes the build cut, publish, and add that row with its `c` value, and `meta->>'c' ==> ...` finds it.
  - `merge_carries_impurity`: one segment impure for `meta.d::bigint` and one pure merge (VACUUM) into one whose `impure` contains that column.
  - `order_field_choice`:
    - with title averaging 5 words and body 200, body is the order field;
    - with the long rows only after the first `maintenance_work_mem` cut (an inverted-order table), body is still chosen;
    - `WITH (order_field = 'title')` gives title;
    - a `(body)` index runs no sizing pass (a counter `test_sizing_passes` stays 0);
    - the engine's `SegmentInfo::order_field` always equals the descriptor's, so the engine's own first-build resolution never ran.
  - `one_field_index_unchanged`: for `(body) WITH (positions = false)`, a segment's bytes are byte-for-byte those of `Builder::add` over the same rows with the same `build_options()` (the schema identity is part of the bytes). Its lexicon and postings sections equal those built with today's options (spec: a one-field index without positions stores today's bytes).
  - `build_options_reach_engine`: per-field k1/b and the search analyzer reach `FieldSpec` (the engine's segment info shows them).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck` (`012_merge.pl` and `011_vacuum.pl` unchanged). Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: build, merge and view through the schema; the order field chosen before writing"`

### Task 10: HOT and the one-field path, pinned

**Files:**
- Test: `pg/src/build_tests.rs`, `pg/t/006_concurrent_inserts.pl`

This task only pins behaviour Postgres gives for free, plus a speed guard. It has no code of its own.

- [ ] **Step 1: Write the tests:**
  - `covered_update_not_hot`: an update to `price` (covered) of a row is not HOT (`pg_stat_get_tuples_hot_updated` is unchanged). An update to an unindexed `note` is HOT.
  - `one_field_aminsert_no_extra_lookups`: `test_schema_reads`, bumped in `read_schema`'s uncached path, stays at 1 over 1,000 inserts into a `(body)` index.
  - `006_concurrent_inserts.pl` gets a two-field variant: 4 writers × 2,000 rows, and then the pending list plus segments hold exactly 8,000 rows.
- [ ] **Step 2: Run.** Expected: PASS (they pin behaviour; fix only if they fail).
- [ ] **Step 3: Commit.** `git commit -m "pg: tests pin HOT and the one-field insert path"`

### Task 11: The row scan over the tree

**Files:**
- Modify: `pg/src/scan/exec.rs`, `pg/src/scan/count.rs` (only adapted to `query_text`'s `Option`: `unwrap_or_default()`, which is result-correct on today's one-leaf count, where a NULL and an empty query both count 0, until Task 14 rewrites it)
- Modify: `pg/specs/epq.spec`, `pg/expected/epq.out`
- Test: `pg/src/exec_tests.rs`

**Interfaces:**
- Consumes: Task 7's `Private`, Task 6's `candidate` and `to_engine`, and `Search::in_schema/order/cursor/bounded`, `SharedThreshold`, `Cursor::tuple()` and `Cursor::leaves()`.
- Produces:
  - `start()`:
    1. evaluates `custom_exprs` once;
    2. opens the view;
    3. builds `Pred` from `tree.pred.candidate(view.impure, unknown)`, where `unknown` is the leaves whose query evaluated to NULL plus the `Absent` leaves still missing from the current descriptor (an `Absent` leaf now present resolves to its field), and computes `engine_leaf_indexes`;
    4. creates `Search::in_schema(desc.engine_schema(), view.all_parts(), pred)?.order(keys)?`;
    5. creates a cursor: `bounded(k, Arc::new(HostThreshold::default()))` when `k > 0` and the sort keys include a column, else `cursor()`. Score-only order keeps today's `cursor()` path, because 0a's `bounded` builds a `SortTuple` per hit and the threshold changes nothing in one backend.
    The unordered mode collects hits sorted by heap order, as today: `for_each` (ids only) when the scan needs neither scores nor leaf values, and otherwise `cursor()`, collecting `(id, score, leaves)` per hit. An impure column found at `start()` turns its filter atom into `True` in the candidate only. The original qual still runs in Postgres, so the cast raises its error exactly as without the index.
  - **Leaf values**, for a returned row whose quals contain `leaf()` calls:
    - before `ExecScan`'s quals run, the scan stores the value of each such leaf:
      - an in-tree leaf takes `cursor.leaves()[engine_leaf_indexes[i]]`, the engine's value;
      - a leaf in `unknown` (NULL query text, or a path still absent) is UNKNOWN, so `leaf()` returns SQL NULL;
      - an `in_tree = false` leaf is evaluated lazily, on the first `leaf()` call for the row: the indexed expression on the slot, where NULL gives UNKNOWN, and otherwise `Matcher::matches_value` with the field's index analyzer, its gaps, and the row's `TextValue`.
    - The leaf's `Matcher` comes from the query parsed with the field's search analyzer, exactly as the engine parses it.
    - Values are stored by value (`Vec<Truth>`), never by pointer, in the scan's entry of the `SCORED` registry, which `free_inner` removes.
    - `bitbm25.leaf(S, i)` resolves its scan as `score()` does: the nearest query context holding a scan with key `S`. Among that query's states with key `S` (the EvalPlanQual state shares it), it takes the one that stored a row last; a state's qual evaluation always follows its own store directly. An unknown `S` raises `score-unbound`.
  - `query_text` returns `Option<String>` everywhere (it returns `""` for NULL today).
  - **The EvalPlanQual `recheck`** (the EPQ state never runs `start()`, so it applies the same rules itself):
    1. evaluates every leaf: a leaf whose query text evaluates to NULL, or whose jsonb path is still absent, is UNKNOWN and never built into a Matcher; any other leaf goes through its Matcher (`matches_value`, with the field's index analyzer, gaps and `TextValue`);
    2. stores them for `leaf()`;
    3. returns the AND of the implied leaves (UNKNOWN counts as false), since implied leaves aren't in the quals.
    The row has no score (as today).
  - **Bounded:** the scan's `HostThreshold` implements the `SharedThreshold` trait over a `Mutex<Option<SortTuple>>` (the trait is `Send + Sync`), passed as `Arc<dyn SharedThreshold>`. After a row passes the quals in `exec`, its id goes into an accepted set. At the k-th distinct accepted id, the threshold is set to `cursor.tuple()` of that row.
  - **`score_bound(tid, K)`:**
    - looks up, in the nearest query context, the scan holding `K` (the `SCORED` registry stores each scan's K list);
    - an unknown K raises `score-unbound`, with the hint "call bitbm25.score in the select list of the query that has the ==>";
    - the one-argument `score(tid)`, left unbound only in an expression the planner never showed us (a correlated subquery), raises `score-unbound` too.

- [ ] **Step 1: Write the failing tests.** Each compares with `bitbm25::oracle` over the index's rows and with plain SQL for the filters, through the `testing.rs` helpers extended to `Pred`:
  - `leaf_alone_is_todays_search`: one `(body)` index, 2,000 rows. Top 10 and full match sets equal the oracle's, and the plan's quals hold no `leaf(` call.
  - `three_valued_not`: rows with body NULL, `''` and `'x'`. `NOT (body ==> 'x')` returns only the `''` row.
  - `not_empty_and_null_query` (Review Focus 5): `NOT (body ==> '')` returns every non-NULL-body row. `body ==> NULL` and `NOT (body ==> NULL)` return none. A prepared `$1 = NULL` behaves the same.
  - `or_with_filter_scores`: `title ==> 'a' OR price > 10` (both covered). Scores equal the oracle's sum over satisfied leaves. A row matching only `price > 10` scores 0.
  - `mixed_residual_recheck`: `(body ==> 'a' OR price > 10) AND note = 'x'` (note uncovered) gives rows equal to plain SQL with the leaf from the oracle.
  - `residual_only_leaf`: `(body ==> 'a') IS NOT TRUE AND title ==> 'b'` returns the oracle's rows, and the scores count only `title`'s leaf.
  - `absent_path_leaf`, three statements prepared under `force_generic_plan` before any row has the key `nope`:
    - `meta->>'nope' ==> 'x'`;
    - `body ==> 'a' OR meta->>'nope' ==> 'x'`;
    - `NOT (meta->>'nope' ==> 'x')`.
    Executed before discovery, they return nothing, then the `body` matches, then nothing. After an insert adds `{"nope": "x"}` to a row whose body doesn't match, the same prepared statements (not replanned) return that row, then the `body` matches plus that row, then every row whose `nope` is present and lacks `x`.
  - `null_query_generic`, under `force_generic_plan` with `$1 = NULL`, on an index over `(body, n)`:
    - `NOT (body ==> $1) OR n = 1` returns exactly the rows with `n = 1` (row scan: `n` is pushed);
    - `body ==> $1` returns nothing.
    The matcher-planned cases are Task 13's `null_query_matcher`.
  - `leaf_values_from_engine_with_search_analyzer`: a field with `search_stemmer='en'` and an index analyzer without a stemmer. `body ==> 'running' OR price > 10` returns exactly the oracle's rows (the value comes from the engine, not a re-analysis).
  - `column_order_nulls_nan_ties`, over float `v` with NaN, ±Infinity, -0.0, 0.0 and NULL:
    - `ORDER BY v DESC NULLS LAST LIMIT 7` and `ORDER BY v NULLS FIRST LIMIT 7` return the same rows, in the same order, as the fenced `SELECT ... FROM (SELECT ... OFFSET 0) s ORDER BY v DESC NULLS LAST, ctid` (and `v NULLS FIRST, ctid`);
    - ties, -0.0 against 0.0 included, break by ctid ascending;
    - EXPLAIN of the unfenced query shows the bitbm25 scan with `Sort Keys`, so the test exercises our ordering, not a Sort node.
  - `bounded_with_heap_qual`: `ORDER BY score DESC LIMIT 5` with an uncovered `note` residual that drops 90% of rows equals the unbounded answer.
  - `impure_json_filter_errors_like_heap`: a path pure at plan time, then an insert of `{"a":"x", ...}` into the only row whose body matches `y`. `(meta->>'a')::bigint > 1 AND body ==> 'y'` raises Postgres's cast error (`22P02`), because that row reaches the qual. A candidate that silently dropped it would return no rows instead.
  - `score_binding_self_join` (Review Focus 4): `SELECT bitbm25.score(a.ctid), bitbm25.score(b.ctid) FROM t a JOIN t b USING (id) WHERE a.body ==> 'x' AND b.body ==> 'y'` returns each side's oracle score. A correlated-subquery score raises `score-unbound`.
  - `first_query_binds` (TAP, `t/005_cache.pl` or new `t/013_first_query.pl`): in a new connection, the very first statement is the self-join above, and its scores are right.
  - `param_and_generic_plan_tree`: the tree tests above, run as constants, as parameters and under `force_generic_plan`, give identical rows.
  - `epq.spec` gets a second table `e2` with the same rows and an index over `(body, n)`, so `n > 5` is a pushed filter and these permutations go through the row scan's `recheck`:
    - an `UPDATE e2 ... WHERE body ==> 'apple' OR n > 5` waits on a concurrent update that moves `body` out of the match while `n` passes; the row is updated;
    - one where neither passes; the row isn't;
    - under `force_generic_plan`, a prepared `UPDATE e2 SET n = 0 WHERE NOT (body ==> $1) OR n > 5` with `$1` NULL waits on a concurrent update that sets `n = 0`; the row is not updated (SQL: `NULL OR FALSE`);
    - an implied leaf `UPDATE ... WHERE body ==> 'apple' AND n >= 0` drops a row whose new body no longer matches.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: the row scan evaluates the tree; leaf values from the engine; scores by binding key"`

### Task 12: Multi-field scoring, jsonb and arrays, end to end

**Files:**
- Test: `pg/src/exec_tests.rs`

This task is tests only. It pins the spec's "Statistics and scoring" from the host side.

- [ ] **Step 1: Write the tests:**
  - `two_field_equals_two_single_indexes`: `title ==> 'a' OR body ==> 'b'` on one `(title, body)` index returns the same rows and bit-identical scores as the same query over two single-field indexes (TIN's model), which `bitbm25::oracle` matches within relative 1e-5.
  - `sparse_field_statistics`: a field that is NULL in 95% of rows gives `N_f` equal to its non-NULL count, checked through the score of a one-term query against the oracle.
  - `jsonb_text_subfield`: `meta->>'color' ==> 'red'` matches exactly the rows where `meta #>> '{color}'` contains the term after analysis, number and object values included as JSON text.
  - `text_array_field`: `tags ==> 'a'` matches rows with an element `a`. `tags ==> 'a b'` (AND) matches an element pair `{a, b}` and `{"a b"}` alike, as the oracle does. Phrase boundaries under `collapse` and `preserve` are piece 1+2's to test, through `matches_value`.
- [ ] **Step 2: Run.** Expected: PASS once Tasks 1–11 are right; a failure is a bug in the task that owns it.
- [ ] **Step 3: Commit.** `git commit -m "pg: tests pin multi-field, sparse, jsonb and array scoring"`

### Task 13: The matcher scan

**Files:**
- Create: `pg/src/scan/matcher.rs`
- Modify: `pg/src/scan/plan.rs` (the matcher-mode plan gets its scan methods), `pg/src/lib.rs`
- Test: `pg/src/exec_tests.rs`

**Interfaces:**
- Consumes: Task 4's `from_datums`, Task 6's `Tree`, `Search::stats()`, `with_stats` and `Cursor::leaves()`.
- Produces:
  - A CustomScan `bitbm25 matcher`: a heap sequential scan (`table_beginscan` under the query's snapshot) in batches of 1,024 rows. For each batch:
    1. the `OwnedRow`s are built into an in-memory segment with the index's schema (ids are the ctids);
    2. the segment is searched with the same `candidate(impure, unknown)` as the row scan (NULL-query leaves `False`, absent paths resolved per execution), otherwise unchanged (it admits every row, `Or(Leaf, True)` and the like), through `Search::in_schema(..).with_stats(index_stats)` and `cursor()`. `index_stats` is `Search::in_schema(schema, view.all_parts(), pred).stats()`, taken once at the scan's start. Every row of the batch comes back, with its exact score over the satisfied leaves and every leaf's value from `leaves()`;
    3. a row the index wouldn't hold (a text-only index skips rows whose every text field is NULL) is in the batch all the same, so its leaves are UNKNOWN and it scores 0, exactly as SQL evaluates it;
    4. Postgres's quals decide.
  - No pathkeys (a Sort goes above it).
  - Cost: Task 15's matcher formula. Until then, a seq scan's cost plus `cpu_operator_cost × 100` per row.
  - `ponytail:` the batch segments cost an analysis per row. The ceiling is that the scan is O(table) by design (the spec's "exact and slow").

- [ ] **Step 1: Write the failing tests:**
  - `matcher_scan_equals_oracle`: `body ==> 'a' OR note < 10` (note uncovered) over 3,000 rows, NULL bodies included. Rows equal plain SQL with the leaf from the oracle, and scores equal the oracle's with the index's statistics (not the batch's).
  - `matcher_scan_not_chosen_for_index_queries`: `body ==> 'a'`, and `body ==> 'a' AND note < 10`, plan the row scan even on a 1M-row short-text table where a common term matches 30% of rows (statistics faked with `pg_statistic` rows, no data), with `enable_matcher_scan = on`.
  - `matcher_scores_satisfied_leaves`: `title ==> 'a' OR body ==> 'b' OR note < 10` returns, for every row, the oracle's sum over the satisfied leaves.
  - `matcher_scan_epq`: isolation permutations in `epq.spec` on table `e` (index on `body` only, so `n` is uncovered and these plan the matcher), under a concurrent update:
    - `UPDATE e ... WHERE body ==> 'apple' OR n > 5` gives the right rows;
    - the generic-plan NULL-parameter case of Task 11, on `e`: the row is not updated.
  - `null_query_matcher`, under `force_generic_plan` with `$1 = NULL`:
    - `NOT (body ==> $1) OR note = 1` returns exactly the rows with `note = 1`;
    - `(body ==> $1) IS NOT FALSE` returns every row.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: matcher scan for trees the index can't narrow"`

### Task 14: Count and aggregate modes

**Files:**
- Modify: `pg/src/scan/count.rs`
- Create: `pg/src/scan/agg.rs`
- Modify: `pg/specs/count_stale.spec`, `pg/expected/count_stale.out`, `pg/t/020_replica.pl`
- Test: `pg/src/count_tests.rs`

**Interfaces:**
- Consumes: Task 7's scan path and `Private`, `Search::count`, `Search::aggregate`, `Agg`, `AggOutput` and `Visibility::visible`.
- Produces:
  - Both modes are planned only when the tree has no residual (RLS and security-barrier quals are residuals), and no `json_typed` filter (an impurity found at execution could not keep the cast's error).
  - **Count mode:** today's path and today's staleness protocol, unchanged, over any such tree. The query is `count(*)` alone, with no FILTER, DISTINCT, GROUP BY or HAVING.
  - **Aggregate mode** (`agg.rs`): a `create_upper_paths_hook` path at `UPPERREL_GROUP_AGG`. It applies when:
    - there is one base rel and our scan path;
    - every target is one of:
      - `count(*)`, or `count(col)` over a scalar, non-multi-valued column (the engine's non-NULL input count);
      - `sum`/`avg` over Int, Float or Numeric;
      - `min`/`max` over Int, Float, Numeric, Date or Time, or over Keyword under the `C`/`POSIX` collation;
    - there are zero or one `GROUP BY` covered columns of a scalar kind (Int, Float, Numeric, Bool, Date, Time, Uuid, or Keyword under a deterministic collation);
    - there is no FILTER, DISTINCT, ORDER BY in the aggregate, or HAVING.
    The scan's tuple is the group key and the aggregate values, through `custom_scan_tlist`.
  - Grouping follows Postgres's equality: NaN groups with NaN, and `-0.0` with `0.0`. For the latter, the key shown may differ in the sign of zero, a documented difference like min/max's.
  - **Finalization** with Postgres's own functions:
    - a sum goes through `numeric_in` of the big integer's decimal text; `sum(int2/int4)` gives an `int8` (checked);
    - `avg` is `numeric_div(sum, count)`;
    - specials follow Postgres's rules: any NaN gives NaN, and +Inf with −Inf gives NaN;
    - a sum over zero rows is NULL;
    - `sum(float4)` is f32-rounded and `sum(float8)` is f64, under ruling R3, and an exact sum beyond the type's range raises Postgres's `value out of range`;
    - `avg(float*)` is float8;
    - `min`/`max` keep the column's type.
  - `HeapVisibility` gets `visible(ids, out)`: a row on a page the map marked all-visible at the start is visible without a fetch (consistent with `count_visible`), and any other row is fetched under the snapshot.
  - **Aggregate staleness**, following the spec's "Aggregates and MVCC". `MapOnly` wraps the run's own `HeapVisibility`, so it answers from the all-visible bits captured at the start, as `count.rs` does, never from a fresh map read:
    1. after the run, read the generation again;
    2. if only exclusions changed, rerun over `newly_excluded` with `MapOnly` (whose `visible` is the map bit) and subtract when every aggregate is subtractable (counts, exact integer and numeric sums); otherwise rerun;
    3. if a flush or merge happened, rerun, up to 3 times, then use `use_vm = false`;
    4. during recovery, any change raises `40001` `replica-page-reused`.

- [ ] **Step 1: Write the failing tests.** Each compares with the same SQL over `(SELECT * FROM t WHERE <same restrictions> OFFSET 0) s`, which runs the row scan and Postgres's Aggregate:
  - `count_with_filters`: `count(*) ... WHERE body ==> 'a' AND price > 10` plans the count mode and is equal.
  - `aggregates_exact`: `sum`, `avg`, `min`, `max`, `count(*)` and `count(col)` over `int4`, `int8`, `numeric(12,3)`, `numeric(1,-100)`, `float8` with NaN and ±Inf, `date`, `timestamptz` and C-collated keyword are equal (floats under R3's bound).
  - `float_sum_cancellation_and_overflow`:
    - `[1e16, 1, -1e16]` in several heap orders is within R3's bound;
    - `[1e308, 1e308]` raises `value out of range` in both;
    - `float4` values are checked against the f32 bound.
  - `sum_int8_no_overflow`: values near `i64::MAX` sum exactly as numeric.
  - `group_by_kinds`: `GROUP BY category` with NULLs, `GROUP BY v` (float with NaN, -0.0 and 0.0) and `GROUP BY price` (numeric) give the same groups, compared as sets, the sign of zero aside.
  - `residual_or_json_keeps_aggregate`: with an uncovered filter, a policy, or a typed jsonb filter, EXPLAIN shows Postgres's `Aggregate` over the row scan.
  - `count_stale.spec` gets permutations:
    - `sum` while VACUUM excludes rows (subtract path);
    - `min` while VACUUM excludes rows (rerun path);
    - `sum` across a flush (recompute).
    Each result equals the snapshot's.
  - `020_replica.pl`: an aggregate on the standby during replayed VACUUM is exact or `40001`. Count keeps its current behaviour.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: count and aggregate modes over the tree, exact under VACUUM"`

### Task 15: Selectivity and costs

**Files:**
- Create: `pg/src/scan/cost.rs`
- Modify: `pg/src/sql.rs` (both `==>` get `RESTRICT = bitbm25_match_sel`), `pg/src/scan/plan.rs`, `pg/src/scan/count.rs`, `pg/src/scan/agg.rs`, `pg/src/scan/matcher.rs`
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: `Search::stats()` and `Query::estimate` (or fallback (b)).
- Produces:
  - `bitbm25_match_sel(internal, oid, internal, int4) RETURNS float8`. When the left side matches an eligible index's field and the right side is a Const:
    - it uses a per-backend statistics cache keyed by (index relfilelocator, generation of the segments). It opens the segments' parts only on a miss, and never builds the pending segment: pending rows count toward N with no terms;
    - it parses the query with the field's search analyzer and returns `estimate`, clamped to `[1/N, 1]`. A parse error returns the default instead, so execution raises the real error with its caret, and EXPLAIN still plans;
    - a Param or a non-constant right side gives `0.005` (`DEFAULT_MATCH_SEL`, as Postgres's `DEFAULT_TS_MATCH_SEL`).
  - `pub(crate) struct Estimate { matches: f64, segments: f64, blocks: f64, heap_pages: f64 }` and `estimate(root, rel, view_stats, tree) -> Estimate`:
    - `matches = rel.tuples × sel(candidate)`;
    - `blocks = min(total_blocks, matches)` (scattered matches each cost a block);
    - `heap_pages = index_pages_fetched(matches, rel.pages, rel.pages, root)`.
  - The costs below use named constants `C_SEGMENT = 1000 × cpu_operator_cost`, `C_BLOCK = 64 × cpu_operator_cost` and `C_ROW = cpu_index_tuple_cost`, which piece 5 calibrates:
    - row scan: startup `segments × C_SEGMENT`, total `startup + blocks × C_BLOCK + matches × (C_ROW + cpu_tuple_cost) + heap_pages × random_page_cost`;
    - ordered scan: the same total, with startup `segments × C_SEGMENT + blocks × C_BLOCK × min(1, 10/matches)`;
    - count and aggregate: `segments × C_SEGMENT + blocks × C_BLOCK + matches × (1 − rel.allvisfrac) × (cpu_tuple_cost + random_page_cost / tuples per page)`;
    - matcher: `cost_seqscan`'s numbers plus `rel.tuples × width / 8 × cpu_operator_cost`.

- [ ] **Step 1: Write the failing tests:**
  - `selectivity_tracks_df`: over 10,000 rows where `rare` is in 10 rows and `common` in 5,000, EXPLAIN's scan rows for `body ==> 'rare'` are in `[5, 20]`, and for `common` in `[2500, 10000]`.
  - `join_order_uses_estimate`: `small JOIN big ON ... WHERE big.body ==> 'rare'` plans the bitbm25 scan as the outer side of a nested loop. With `'common'`, it plans a hash join.
  - `filter_only_path_competes` (Review Focus 2): with a btree on `id` and a covering bitbm25 index, `WHERE id = 5` plans an Index Scan. `WHERE price > 10 ORDER BY price LIMIT 5` (no btree on price) plans the bitbm25 scan with `Sort Keys: price` and `Limit Hint: 5`.
  - `count_cheaper_than_scan_plus_agg`: the count path's cost is below the cost of Aggregate over the scan for the same query.
  - `param_query_default_sel`: `body ==> $1` under a generic plan estimates `0.005 × tuples`.
  - `planning_reads_no_pending`: with 1,000 pending rows, planning `body ==> 'x'` twice builds no pending segment (`test_pending_builds` unchanged) and opens no part the second time (`test_part_opens` unchanged).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS, with every earlier plan test unchanged.
- [ ] **Step 5: Commit.** `git commit -m "pg: selectivity from cached document frequencies; costs for every path"`

### Task 16: TIN compatibility

**Files:**
- Modify: `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`

- [ ] **Step 1: Add** to `030_lead_compat.pl` a section that runs every query pair through `title ==> q1 AND body ==> q2`, `title ==> q1 OR body ==> q2`, and `NOT (body ==> q)`. Lead has single-column indexes on title and body, and pg_bitbm25 has one `(title, body)` index. The rows must be equal, and the top-10 ids equal up to ties.
- [ ] **Step 2: Run** with `LEAD_PORT` set. Expected: PASS.
- [ ] **Step 3: Commit.** `git commit -m "pg: Lead parity for several predicates on one index"`

### Task 17: README and docs

**Files:**
- Modify: `pg/README.md`, `pg/docs/errors/*.md` (Examples from real output)

- [ ] **Step 1: Write the sections:**
  - **Index shape:** kinds, opclasses, per-field options, rows indexed, and covered columns preventing HOT.
  - **Feature cost and switches:** the spec's three-class table with our switches, `retired`, and the switchover procedure verbatim from spec "Index choice".
  - **TINQL equivalents of tsquery operators:** one table covering `&`, `|`, `!`, `<->`, `<N>`, `:*` and weights → fields.
  - **For agents:** `\set VERBOSITY verbose`, error ids in HINT, EXPLAIN's `Not Pushed Down`, `bitbm25.planner_warnings`, and `bitbm25.leaf`/`score_bound` in EXPLAIN VERBOSE.
  - **Documented differences:**
    - R3's float bound and the intermediate-overflow case;
    - the sign of a zero in min/max and in group keys;
    - the order-field choice (R2);
    - fallback (b) if in use.
- [ ] **Step 2: Run** `cargo test -p pg_bitbm25 every_error_id_has_page`. Expected: PASS.
- [ ] **Step 3: Commit.** `git commit -m "pg: README for the index shape, switches and agents"`

## Milestone C: Oracle and gate (open-search-bench, branch `found-gate-0b`)

Tasks 18 and 19 have no dependency on the engine and can be built at any time. Their server tests run after Task 14.

### Task 18: The SQL oracle

**Files:**
- Create: `bench/sql_oracle.py`, `tests/test_sql_oracle.py`
- Modify: `bench/run.py` (subcommand `sql-oracle`)

**Interfaces:**
- Produces:
  - `make_table(con, name, seed, rows) -> Spec`. The random table has these columns:
    - `id bigint`;
    - `title`, `body` (text from a 300-word lowercase ASCII vocabulary, 10% NULL, 2% `''`);
    - `tags text[]` (0–4 elements, some NULL arrays);
    - `category text` (keyword), plus copies `category_c text COLLATE "C"` and `category_ci text COLLATE` a nondeterministic ICU collation the harness creates (skipped without ICU);
    - `n int4`, `big int8`, `price numeric(12,3)`, `huge numeric(1,-100)`, `tiny numeric(2,5)`;
    - `v float8` (NaN, ±Infinity, ±0, NULL), `at timestamptz` (±infinity), `d date`;
    - `flag bool`, `u uuid`, `during tstzrange` (empty, unbounded);
    - `meta jsonb` (keys `color` text, `n` integer, `x` mixed number and string; typed filters are generated on `n` only, since a typed filter on `x` raises the cast error at whichever row Postgres reaches first);
    - `note text` (uncovered).
    The index is `bitbm25 (title, body, tags, category bitbm25_keyword_ops, category_c bitbm25_keyword_ops, category_ci bitbm25_keyword_ops, n, big, price, huge, tiny, v, at, d, flag, u, during, meta) WITH (tokenizer = 'whitespace')`.
  - `leaf_rows(con, spec, field, query) -> dict[id, (bool|None, float)]`: the independent leaf oracle, in Python.
    - Terms are whitespace-split and lowercase. TINQL is the subset `a b` (AND) and `a OR b`.
    - A NULL field gives `None`; an empty field gives `False`; a NULL query gives `None` for every row.
    - BM25 uses per-field `N_f` and `avglen_f` over the index's rows (non-NULL field values), and `df` per field, with the Lucene idf `ln(1 + (N − df + .5)/(df + .5))`, k1 1.2 and b 0.75.
    - A `text[]` field's length is the number of terms emitted over all its elements (whitespace tokens), not characters.
    - Contributions stay f64, unrounded.
  - `oracle_sql(stmt: Stmt) -> str`: rewrites each `field ==> 'q'` occurrence into `l<i>.m`, joined from a temp table `l<i>(id, m bool, s float8)` loaded from `leaf_rows`, one per occurrence (a repeated `==>` scores per occurrence, as the extension does). The heap is read as `WITH h AS MATERIALIZED (SELECT ctid AS c, * FROM t)`: a scan with no restriction, which gets no bitbm25 path, so every filter, sort and aggregate runs over the heap in ordinary Postgres nodes. The score is `(coalesce(CASE WHEN l1.m THEN l1.s END, 0) + ...)::real`: one f64 sum rounded once to f32, as spec "Statistics and scoring — Arithmetic" requires.
  - `random_stmt(rng, spec) -> Stmt`: 1–3 leaves (including `tags`, `meta->>'color'` and NULL query text) and 0–3 filters from the frozen table (collations, NULL tests, `IN`, range ops, typed jsonb), under AND/OR/NOT, plus a residual on `note` half the time. It asks for one of:
    - top-k by score with column tiebreakers;
    - top-k by columns;
    - `count(*)`;
    - an aggregate with or without one group key.
  - **The snapshot procedure.** Each comparison runs in one `REPEATABLE READ` transaction on one connection: `leaf_rows` reads the heap's texts, the temp tables are loaded, then the oracle statement and the extension statement both run. Both see one snapshot.
  - `compare(con, stmt, scores_valid: bool)`:
    - match sets are equal;
    - column-ordered results are compared tie group by tie group: groups of rows equal on every SQL sort key are equal as sets, in order, and the last group cut by `LIMIT` is a subset of the oracle's group. When EXPLAIN shows our scan supplying every key and not `concurrent`, ties also follow `ctid` exactly. Under `concurrent`, HOT updates make the returned `ctid` differ from the engine's id (the chain's root), so tie groups are compared as sets;
    - aggregates are equal, floats under R3.
    When `scores_valid`:
    - every returned row's score is within the engine's own ranking tolerance of the oracle's: relative `1e-5`, as `check_ranking` allows (the engine computes each term in f32);
    - the extension's order is sorted by its own (score, tiebreak keys, ctid);
    - its top-k ids equal the oracle's, except rows whose oracle score is within that tolerance of the k-th.
  - `run(dsn, seeds, rows, concurrent: bool)`. Scores are valid only when the index's rows equal the heap's rows: after the build, after inserts with no update or delete, or after `VACUUM FULL`. With `concurrent`, a writer thread updates and deletes rows between comparisons. Index statistics then include row versions the heap oracle doesn't see, so `scores_valid = False`. A score-ordered statement then runs without its `LIMIT` and without the score, and is compared as a match set (membership doesn't depend on statistics). Counts, aggregates and column-ordered statements are compared exactly.

- [ ] **Step 1: Write the failing tests:**
  - `test_leaf_oracle_matches_bench_oracle` (no server): on a 2,000-doc corpus, `leaf_rows` for an OR query equals `bench.oracle.Oracle.scores` on the matching ids, in f64.
  - `test_three_valued_rewrite` (no server): `NOT (body ==> 'a')` rewrites to `NOT l1.m`, and the SQL text is golden.
  - `test_single_rounding` (no server): two leaves whose f32-rounded sum differs from the f64 sum rounded once produce the latter.
  - `test_tie_groups` (no server): two outputs that differ only in the order within a tie group, or in which members of the cut boundary group they hold, compare equal; a missing row from a full group doesn't.
  - `test_oracle_statement_has_no_bitbm25` (server): EXPLAIN of every oracle statement of one seed has no bitbm25 node.
  - `test_sql_oracle_against_extension` (server, skipped without the container): 20 seeds × 50 statements on 5,000 rows, all equal, plus 2 seeds with `concurrent=True`.
- [ ] **Step 2: Run** `uv run pytest tests/test_sql_oracle.py -k "not against"`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS. The server test runs after Task 14, against a container built from `found-ext-0b`.
- [ ] **Step 5: Commit.** `git commit -m "SQL oracle: independent leaf scores joined into Postgres's own evaluation under one snapshot"`

### Task 19: The paired A/B gate harness

**Files:**
- Create: `bench/gate.py`, `tests/test_gate.py`
- Modify: `bench/run.py` (`gate` subcommand; `run_workload` returns `latencies_ms` and takes an explicit workload list, so `phrase` and unlisted workloads don't run), `bench/engines/postgres.py`, `docker-compose.yml` (`image: bench-paradedb-bitbm25:${BITBM25_REF:-local}-${PARADEDB_TAG:-0.26.6-pg18}`, so a plain `docker compose build` still works), `README.md`

**Interfaces:**
- Produces:
  - `bench gate <dataset> --baseline <ref> --candidate <ref> [--pairs 5] [--max-pairs 10]`.
  - **Images:** each ref is checked out with `git worktree add --detach` into `/Volumes/ExternalData/tmp-gate-<ref>`, and its image built from the same Dockerfile and ParadeDB tag, `BITBM25_DIR` naming the worktree. The spec's "the same container image" is read as the same Dockerfile and base digest, differing only in the engine checkout: on PG17, two installs can't hold one extension name twice.
  - **Containers:** one side runs at a time, each on its own named volume, so the 16 GB machine never runs two servers. Tables per volume:
    - `clean`: built once;
    - `churned`: a copy churned once;
    - `steady`: rebuilt before every steady-insert run from the first 1M rows of `clean` (`CREATE TABLE ... AS`, `CREATE INDEX`), so each run starts from the same state;
    - `two_field` and `sparse` (R4).
  - **Pairs:** pair i runs baseline then candidate for even i, and the reverse for odd i. Each run is an untimed warm-up, then the timed workloads. Each timed workload repeats its query list until at least 10 s have passed, then finishes the pass, so a run is never a sub-second sample. The cold workload has no warm-up: before it, the container restarts with the index's cache directory removed, and every query opens a new connection.
  - **Run validity:** a run counts only if every query succeeded (`status == "ok"`), nothing was `unsupported`, and every answer passed its workload's check. Otherwise the gate stops `fail: incorrect`, naming the workload and query. The checks:
    - today's eight and `cold`: `correct == 1.0` against `queries.jsonl` (clean and churned answers are the same);
    - `steady-insert`: inserted rows use only tokens absent from every query (`zzins<n>`), so match sets don't move, but statistics do. Counts must equal the subset's answers, which `prepare` computes once with the existing oracle over the 1M-row subset. Every top-10 id must be in the subset's match set;
    - `two-field:*` and `sparse`: `prepare` derives their corpora (title = each document's first 8 tokens; the sparse field = the document text for 5% of rows, chosen by seed, else NULL) and computes their answers with the existing oracle over the derived field, so `correct == 1.0` applies;
    - the feature workloads: the extension's answers must equal pg_search's on the same data (counts exact, top-10 ids as sets up to score ties). A mismatch is reported, not gated, since pg_search isn't the oracle.
  - `machine_ok(prev) -> (bool, state)`. All three must hold, or the run is discarded and retried, at most 3 times; then the gate stops `inconclusive: machine`:
    - host `sysctl -n kern.memorystatus_vm_pressure_level` is 1 (normal), the level the spec's `memory_pressure` check means;
    - the used figure of host `sysctl vm.swapusage` hasn't grown since the previous run;
    - inside the Colima VM (`colima ssh -- cat /proc/meminfo`), `SwapTotal − SwapFree` hasn't grown either.
  - **Workloads judged by the pass rules:** today's eight, `top10:or`, `top10:and`, `count:or` and `count:and` at 1 and 8 clients, on `clean` and on `churned`; `steady-insert` (a writer inserting 50 rows/s throughout); and `cold`.
  - **Workloads measured and reported, not judged:**
    - R4: `two-field:order`, `two-field:other` and `sparse`;
    - the feature workloads, against pg_search's same feature on the same data:
      - `filter-top10` (`==>` AND a covered int range);
      - `sort-col` (`==>`, `ORDER BY` a covered int, `LIMIT 10`);
      - `agg-group` (`count(*)` and `sum` by a keyword with `==>`).
    Each reports its ratio, and every ratio below 1.0 goes in the README.
  - `paired_verdict(base: list[Run], cand: list[Run]) -> Verdict`, per judged workload:
    - `ratios = cand.qps / base.qps` per pair;
    - the mean, and a 95% BCa bootstrap CI over the pair ratios (10,000 resamples, seeded; a 20-line BCa in `gate.py`), since a percentile interval undercovers at 5 pairs;
    - `p99_ratios = cand.p99 / base.p99` per pair, with its mean and its own 95% bootstrap CI.
    The verdict is:
    - `fail` if the qps CI high < 0.98, or if the p99 CI low > 1.10 (a p99 regression the pairs agree on);
    - `pass` if the qps mean ≥ 0.98, the qps CI low > 0.95, and the p99 mean ≤ 1.10;
    - `more` otherwise (straddling on qps or p99), which adds pairs up to `--max-pairs`. Still straddling there is `inconclusive`, reported to the user.
  - `size_build_verdict`, for the configuration as today: one field, with `WITH (tokenizer = 'whitespace', positions = false)` on the candidate, and without `positions` on the baseline, which doesn't know the option. The DDL is per side: index plus cache bytes ≤ 1.02 × baseline, and the paired build-time mean ≤ 1.05. Every pair builds the size-check index once per side, on a 1M-row table so the build stays short, so build time is paired like qps. Positions-on size and build time are reported beside pg_search's and decide nothing.
  - **Report:** a markdown table with every workload's mean, CI, p99 ratio and verdict (or ratio, for the measured ones), written to `results/gate-<stamp>.md`, with the per-query latencies in JSONL.

- [ ] **Step 1: Write the failing tests** (no server):
  - `test_verdict_pass`: 5 pairs of ratios `[1.0, 0.99, 1.01, 1.0, 0.995]` with equal p99 give `pass`.
  - `test_verdict_fail_mean`: ratios around 0.9 give `fail`.
  - `test_verdict_straddle_then_inconclusive`: ratios `[1.05, 0.93, 1.04, 0.92, 1.0]` give `more`; ten such pairs give `inconclusive`.
  - `test_p99_fails_alone`: qps ratios 1.0 and per-pair p99 ratios around 1.2 give `fail`. One p99 outlier pair among five ratios of 1.0 gives `more`, not `fail`.
  - `test_incorrect_run_fails`: a run with `correct = 0.99` stops the gate with `fail: incorrect`.
  - `test_steady_insert_check`: a top-10 id outside the subset's match set fails; a different order of valid ids passes.
  - `test_min_duration`: a 302-query list taking 0.5 s per pass runs 20 passes.
  - `test_machine_check_discards`: with `memory_pressure`, `sysctl` and `colima ssh` stubbed, a growing VM swap gives `False`.
  - `test_pair_order_alternates`: pair 0 is (base, cand) and pair 1 is (cand, base).
  - `test_cold_has_no_warmup`: the cold workload's plan has no warm-up step and has a restart before it.
  - `test_size_build`: 1.03 × size fails; 1.01 passes.
- [ ] **Step 2: Run** `uv run pytest tests/test_gate.py`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Paired A/B gate: alternating runs, bootstrap CI, independent p99, machine and correctness checks"`

### Task 20: Run the gate and set the positions default

Run this only after every earlier task passes, with every other code-running session paused, and one benchmark machine-wide.

- [ ] **Step 1:** Run `uv run bench gate paradedb-wikipedia --baseline <0b branch point on main> --candidate found-ext-0b` with positions on (the default).
- [ ] **Step 2:** If every judged term workload passes, keep positions on. If any fails on qps or p99, set the default `positions = false` in `options.rs` and run again. Then write what positions cost (gate terms, positions-on size and build beside pg_search's) in `pg/README.md`.
- [ ] **Step 3:** Any other `fail` or `inconclusive` goes to the user with the report. Never weaken the gate's numbers.
- [ ] **Step 4:** Run `uv run bench sql-oracle` (Task 18) once more on the final build. Expected: all equal.
- [ ] **Step 5: Commit** the report under open-search-bench `results/` and the README ratios: `git commit -m "Gate: foundation extension against the pre-foundation baseline"`.

---

## Review log

- Round 4, the Claude stand-in: **NOT ALIGNED** (2 blocking), on revision 7. It found Grok's round-4 fixes in place and R1–R4 justified. Both fixed in revision 8:
  - tests scheduled before their code: the `[after Task N]` tag, a row-scan `epq.spec` table indexed on `(body, n)`, the matcher-planned cases moved to Task 13, and a Task 8 list of deferred tests;
  - `numrange`: refused by ruling R5 and raised with 0a.
  Non-blocking taken:
  - score-only order keeps `cursor()`;
  - `count.rs` only for one implied leaf until Task 14;
  - oracle ties as sets under concurrency;
  - `count(col)` over scalar columns;
  - `γ(n−1)` in R3;
  - R6 and R7 recorded;
  - `varchar[]` refused;
  - the matcher's candidate;
  - a defined cast-error test;
  - the cached fingerprint.
  Carried and accepted: 2% sensitivity (spec: a straddle is inconclusive); the placeholder filter-only cost until Task 15 (the test sits there); `enable_matcher_scan` not invalidating plans.
  - Also folded in, from the coordinator: 0a's `9d03a1a` `Diagnostic` payload and its stable ids, mapped to SQLSTATEs and HINTs in Task 1.
  - **The review stopped here,** at the coordinator's limit of one round after round 3. Neither reviewer has seen revision 8; Codex gets one confirmation round after its quota reset.
- Round 4:
  - **Grok: NOT ALIGNED** (2 blocking), on revision 6. Both fixed:
    - numeric constants are rescaled exactly to the column's scale, which 0a's stubs require, and are otherwise residual;
    - Task 11 adapts `count.rs` to `query_text`'s `Option`.
    Non-blocking taken: the compose image tag keeps its defaults. Noted: 2% sensitivity (spec: a straddle is inconclusive).
- Round 3, the Claude stand-in: **NOT ALIGNED** (1 blocking), on revision 5. It found Grok's three fixed and R1–R4 justified. Fixed: the EvalPlanQual recheck applies the NULL-query and absent-path rules itself, `query_text` returns an `Option`, and a generic-plan `epq.spec` case covers it. Non-blocking taken:
  - structural implication;
  - a `Mutex` threshold;
  - Task 3 owns every reader of the removed metapage fields, and the analysis-version check is in `read_schema`;
  - integer cross-type pushdown;
  - execution-time numeric overflow;
  - selectivity parse errors;
  - residual-only `==>`;
  - jsonb `Bool` impurity and `->` chains;
  - two test comparisons;
  - pure typed paths in the oracle;
  - file lists and `test_republish`;
  - one K per rel and `placeholder_list`;
  - the overflow layout decided first;
  - a BCa interval and paired builds;
  - `ambuildempty`'s order field;
  - scalar-only column pathkeys;
  - `Or` dropping `False` children.
  Left as stated: the cold workload's p99 and 2% sensitivity (the spec reports straddles as inconclusive).
- Round 3:
  - **Grok: NOT ALIGNED** (3 blocking), on revision 4. All fixed:
    - an `Absent` leaf is resolved at every execution, so a prepared plan outlives discovery; it is `False` in candidates only while still absent, and `admits_every_row` uses the paths missing at planning;
    - NULL query text is a host rule: the leaf is `False` in candidates under both polarities, and `leaf()` returns NULL, with generic-plan tests;
    - Task 7 owns the `exec.rs` adapter, so the crate builds after every task.
    Non-blocking taken: `numeric(p,s)` with p > 38 refused at `CREATE INDEX`; the `text[]` length wording.
    Noted and left: the gate's sensitivity to a 2–3% loss (spec: a straddle is inconclusive); the placeholder cost of filter-only paths until Task 15 (the test sits in Task 15); per-value claims left until xid reclaim when a row moves to `BODY` (bounded at 8 pages' worth of claims per insert); `enable_matcher_scan` not invalidating cached plans (it only affects trees that otherwise error).
  - Aligned the interfaces with 0a's stub commit `3bee086` (coordinator's message): `Value`'s `Cow`s (so `OwnedRow` holds `Value<'static>`), `RangeValue`/`RangeFlags`, `Timestamp`/`TimestampTz`, `BuildOptions.schema: Option<Schema>`, `Search::new(parts, impl Into<Pred>)`, and the `Diagnostic` payload. `Matcher::matches_value` landed in 0a's `cf4b9dc`, as the plan uses it.
- Round 2:
  - **Codex:** refused on its usage limit (`.reviews/codex-r2.md`). A fresh-context Claude reviewer stood in, as the coordinator directed. Codex gets one confirmation round after its reset; its blocking findings are folded in during execution.
  - **Claude stand-in: NOT ALIGNED** (4 blocking, on revision 3). It judged R1–R4 justified. All four points were taken:
    - the candidate tree no longer absorbs `Or(x, True)`, so every leaf stays in the engine's `Pred` and is scored, and its value maps to `Cursor::leaves()` by depth-first index; residual-only `==>` get Matcher values and no score; the matcher scan searches the unabsorbed tree;
    - the matcher path is offered only when the tree admits every row;
    - the SQL oracle uses the engine's 1e-5 ranking tolerance, compares by tie group, and reads the heap through a restriction-free materialized CTE;
    - every gate workload has its answer check.
    Non-blocking taken:
    - ask (d) reworded;
    - leaf values stored by value and resolved by query context;
    - binding walks `reltarget` and `translated_vars`;
    - reconciled with 0a's real API (`in_schema`, `Cursor::leaves`/`tuple`, `Search::stats`, `mark_impure`/`SegmentInfo` replacing the manifest's impure list, `Descriptor` renamed from `Schema`);
    - test ordering;
    - absent jsonb paths as UNKNOWN leaves, with discovery folded into the build's pre-pass;
    - `relationOids` for every considered index, `predOK` for filter-only paths, `order_field` after `RENAME COLUMN`;
    - numeric constants beyond i128 left residual;
    - per-occurrence leaves;
    - gate durations, a paired p99 interval, the pressure level, per-side DDL;
    - the order-field override test.
  - **The wave-2 spec writer** (message): the Matcher must analyze the row with the field's index analyzer and gaps rule. That is `Matcher::matches_value`, now used everywhere; under `collapse`, array elements follow on, as in the index.
  - **Grok: NOT ALIGNED** (3 blocking: the one-page entry invariant, the discovering row in the build, score-ordered statements under concurrency). All fixed:
    - at most 8 value chains, then one `BODY` chain;
    - the discovering row is converted again and added;
    - score-ordered statements under concurrency drop `LIMIT` and compare as sets.
    Non-blocking taken: `toast_raw_datum_size` for R2; `text[]` as a multi-valued `TextValue`; forcing the scan in the order test; the `avg` bound divided by n; the `bounded()` guarantee in ask (d); `MapOnly` on the captured bits.
    Declined: letting count and aggregate modes use pure typed jsonb filters. An impurity can appear between planning and execution, and those modes have no heap qual to raise the cast's error. The spec permits, and doesn't require, the pushdown.
    Not acted on: its warning that the gate may not flag a 2% regression on this laptop. The gate already reports straddles as inconclusive rather than passing them.
- Round 1:
  - **Codex: NOT ALIGNED** (18 blocking). Every point was taken:
    - leaf values not as `PARAM_EXEC` (R1);
    - the full tree with a leaf registry;
    - impure jsonb at the atom, and no count/aggregate with typed jsonb filters;
    - security quals by `qual_security_level`;
    - score binding in place, with no planner hook;
    - a catalog-only fingerprint;
    - the order field before writing (R2);
    - concurrent discovery that re-converts the row;
    - the schema published through the manifest swap;
    - sparse entries with a rest chain;
    - `==>(text[], text)`;
    - WITH TIES;
    - the aggregate scope widened;
    - the float bound (R3);
    - [bodies] tags and the body checkpoint;
    - oracle single rounding, ulp checks and the snapshot;
    - gate p99, validity, cold, resets, and the feature workloads.
  - **Grok: NOT ALIGNED** (9 blocking). It overlapped Codex on RLS, `text[]`, the fingerprint, stub-only tests, gate p99 and the oracle. Also taken:
    - leaf values from the engine (e);
    - `one_field_index_unchanged` with positions off;
    - two-field and sparse measured, not judged, in 0b's own gate (R4);
    - fenced orders with ctid tiebreaks.
    Its non-blocking notes were taken too: planning reads cached statistics; Colima VM swap; the options callback's shape; count's protocol unchanged; `count(col)`; the latest-store rule for `leaf()` under EvalPlanQual; `count.rs` in Task 7.
