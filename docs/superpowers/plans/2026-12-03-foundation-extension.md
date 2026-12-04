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
- The index's catalog definition (columns, opclasses, opclass parameters, `WITH` options) resolves into a `Schema`. It is stored as a copy-on-write page chain, and its identity is a base fingerprint plus a discovered-path count.
- Rows enter as portable `OwnedRow`s, built once from Datums. The same `OwnedRow` feeds the build, pending entry 2 and the matcher scan, and goes to the engine through `Builder::add_row`.
- The planner turns each table's restrictions into an NNF tree of leaves, filters and residuals. The tree is stored as Postgres nodes, becomes the engine's `Pred` at scan start, and is rechecked whole by Postgres through per-leaf `PARAM_EXEC` values.

**Tech Stack:** Rust, pgrx 0.20.1, Postgres 17 and 18 (built with injection points and TAP), the bitbm25 engine's contract v2 (path dependency), Postgres's isolation tester and TAP, Python 3 with psycopg, numpy and pytest (open-search-bench), Docker (Colima) for the gate.

**Spec:** `docs/superpowers/specs/2026-12-03-parity-foundation-design.md` (revision 4). Read it whole before any task. Section names in quotes below are its sections. It builds on `2026-11-20-postgres-extension-design.md` and `2026-11-25-engine-contract-design.md`, and the existing `pg/` follows those.

## Global Constraints

- Postgres 17 and 18; pgrx `=0.20.1`; heap tables only; everything durable in index pages through Generic WAL (or the bulk writer for builds and init forks).
- **Contract only.** `pg/` calls only the engine's public API, and the engine holds no Postgres concepts. If 0b needs something contract v2 lacks, stop and send it to 0a as a contract question. Never work around it in `pg/`. The engine calls this plan expects beyond the spec's sketch are listed in "Engine signatures consumed".
- Branches:
  - bitbm25: `found-ext-0b`, in `/Volumes/ExternalData/repos/bitbm25-found-0b`. Rebase it onto `found-engine-0a` as soon as 0a lands its stub types, and again whenever that branch moves.
  - open-search-bench: `found-gate-0b`, in `/Volumes/ExternalData/repos/open-search-bench-found-0b`, a worktree cut from open-search-bench `main`.
  - Never commit to `main` of either repository. Never push.
- `src/` belongs to 0a; never edit it here. `pg/` and the open-search-bench gate files are ours.
- Shell: `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5`. Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls` and `/bin/df`. Every download and cache stays on `/Volumes/ExternalData`.
- Machine:
  - 16 GB, and it falls over under swap. At most three code-running sessions machine-wide, and one `cargo pgrx test` at a time in this session.
  - The gate (Task 19) runs alone, with every other code-running session paused.
  - Tests use small tables (≤ 50k rows). No 5M-row runs outside Task 19.
- Test commands: `cd pg && cargo pgrx test pg18 <name>` then `pg17`. `make installcheck` (isolation and TAP) runs after `cargo pgrx install --features injection_points` against the matching version.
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
  - Aggregates equal the heap's (float sums within the stated ulp bound).
  - Pruned results equal unpruned ones bit for bit.
- Speed: the single-`==>` query (one text column, one leaf, top-k or count) must take the same code path cost as today. In particular, no per-row `Matcher`, no per-row Datum conversion, and no extra page reads per scan beyond one cached descriptor read.

## Engine signatures consumed

From contract v2 (spec "Contract v2"; take 0a's final names where they differ):
- **Building:** `FieldSpec`, `ColumnSpec`, `ColumnKind`, `PositionGaps`, `SchemaId { base: u64, paths: u32 }`, and `BuildOptions { fields, columns, order_field, schema, params, tuning, .. }`.
- **Rows:** `Value<'a>`, `Decimal`, `TextValue`, `Builder::add_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<()>`, `Builder::finish`, `Builder::write_to` and `Builder::memory_bytes`.
- **Predicates:** `Pred`, `Weighting`, `Filter`, `CmpOp`, `RangeOp` and `SortKey`.
- **Searching:**
  - `Search::new(parts, pred)`, `.with_stats(CollectionStats)`, `.order(Vec<SortKey>)`, `.cursor()`, `.bounded(k, Arc<SharedThreshold>)`, `.count(&mut impl Visibility)`;
  - `.aggregate(&[Agg], &[u16], &mut impl Visibility) -> io::Result<AggOutput>`;
  - `Visibility::visible(&mut self, ids: &[u64], out: &mut Vec<bool>)`.
- **Other:**
  - `Query::parse_tin(&Analyzer, &str)` and `Matcher`;
  - `Merge::new(parts)` over prefix-compatible parts;
  - the error payload type that carries `Incompatible` (written `EngineError` here: id, construct, byte span, named values).

Needed beyond the sketch. These are asked of 0a in Task 0; each has the fallback shown:
- (a) `CollectionStats` for a predicate's scored terms, computed from parts without running the search (`CollectionStats::for_pred(&[Part], &Pred)`). The selectivity function (Task 14) and the matcher scan (Task 12) need it. No fallback: this is required.
- (b) An estimate of a leaf query's matching fraction under term independence (`Query::estimate(&CollectionStats, field) -> f64`). Fallback: the extension treats the leaf as an OR of its terms, `1 − Π(1 − df/N)`, and the README notes the over-estimate for AND.
- (c) `Matcher::matches` over a multi-valued `TextValue`, where elements never match across their boundary. No fallback: this is required for `text[]` fields.
- (d) The cursor's hit exposing what `SharedThreshold` is raised to (`hit.sort_tuple()` or equivalent).

**The first tasks (1–9) need only the stub types and signatures above.** Their pg_tests plan, build, insert and decode, but run no search. Tests that search are in Tasks 10 onward and need 0a's bodies.

## Review Focus

1. **`varchar`, `citext` and expression columns.** `varchar_col ==> 'x'` arrives as a `RelabelType`. `lower(body) ==> 'x'` must match the expression column. Filters on a `varchar` keyword column must push down. Test: `relabel_and_expression_columns` (Task 8).
2. **A covering index must not hijack ordinary queries.** `WHERE id = 5` with a btree on `id`, and a covered `price` with a selective btree, must keep the cheaper btree plan. Our filter-only path competes on cost and never clears the pathlist. Test: `filter_only_path_competes` (Task 9).
3. **Cached plans and `retired`.** A prepared statement under `plan_cache_mode = force_generic_plan` is replanned after `ALTER INDEX ... SET (retired = true)`, and from then on uses the other index. Test: `retired_invalidates_cached_plans` (Task 9).
4. **Several scored scans.** In a self-join where both sides use `bitbm25.score(a.ctid)` and `bitbm25.score(b.ctid)`, each side gets its own scan's scores. A score in a correlated subquery gets the `score-unbound` error, never another scan's score. Test: `score_binding_self_join` (Task 10).
5. **Empty and NULL query text under NOT.** `NOT (body ==> '')` keeps every non-NULL-body row and drops NULL-body rows. `body ==> NULL` and `NOT (body ==> NULL)` return nothing. Test: `not_empty_and_null_query` (Task 10).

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
- `src/sql.rs`: opclasses, options support functions, `==>` with `RESTRICT`, `score`/`score_bound`, GUCs (Tasks 2, 9 and 14).
- `src/am.rs`: `amcanmulticol`, `amsupport`/`amoptsprocnum`, `amvalidate`, multi-column `aminsert` (Tasks 2 and 6).
- `src/schema.rs` (new): `Schema`, the fingerprint, encode and decode, catalog resolution, jsonb path append (Task 3).
- `src/page/meta.rs`, `src/page/stamp.rs`, `src/page/manifest.rs`: layout 2 (the schema chain, and per-segment `paths` and `impure`) (Tasks 3 and 5).
- `src/row.rs` (new): Datum to `OwnedRow`, `OwnedRow` to `add_row`, and the pending-entry body codec (Task 4).
- `src/build.rs`, `src/vacuum.rs`, `src/view.rs`: building, merging and viewing through `Schema` (Task 5).
- `src/pending.rs`: entry format 2, overflow largest-first, path discovery on insert (Task 6).
- `src/scan/pred.rs` (new): the restriction tree, the pushdown rules, node encoding, and `to_engine` (Task 8).
- `src/scan/plan.rs`: index choice, `retired`, paths, pathkeys, the score-binding rewrite, EXPLAIN, warnings (Task 9).
- `src/scan/exec.rs`: the row scan over `Pred`, leaf params, bounded cursors, scores by binding key (Task 10).
- `src/scan/matcher.rs` (new): the matcher scan (Task 12).
- `src/scan/count.rs`, `src/scan/agg.rs` (new): count and aggregate modes over `Pred` (Task 13).
- `src/scan/cost.rs` (new): the selectivity function and path costs (Task 14).
- `specs/*.spec`, `expected/*.out`, `t/*.pl`: isolation and TAP additions (Tasks 6, 10, 13 and 15).
- `README.md` (Task 16).

open-search-bench (branch `found-gate-0b`):
- `bench/sql_oracle.py` (new): random tables, the leaf oracle, the statement generator, the comparison (Task 17).
- `bench/gate.py` (new): paired A/B runs, machine checks, statistics, the verdict (Task 18).
- `bench/run.py`: `gate` and `sql-oracle` subcommands, and per-query latencies kept.
- `bench/engines/postgres.py`: `BitBm25Pg` variants (two-field, sparse, steady inserts, cold).
- `docker-compose.yml`: the image tag carries the engine ref.
- `tests/test_sql_oracle.py`, `tests/test_gate.py` (new); `README.md`.

---

## Milestone A: Shapes against the stubs

### Task 0: Contract questions to 0a

**Files:** none (a message).

- [ ] **Step 1:** Send 0a (through the dispatcher) items (a)–(d) of "Engine signatures consumed", each with its caller, the shape wanted and the fallback.
- [ ] **Step 2:** Record the answers at the top of this plan, under "Engine signatures consumed", and use 0a's names from then on. Commit: `git commit -m "plan 0b: engine answers recorded"`.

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
    - `.query_span(text: &str, span: Range<usize>, location: i32)`, which gives a caret through `executor_errposition`/`errposition` when `location >= 0`, and always a CONTEXT line `bitbm25 query text, character N: <text up to the error, at most 60 chars>`;
    - `.raise() -> !`.
  - `pub(crate) fn raise_engine(e: io::Error, at: EngineAt) -> !`, with `enum EngineAt { Query { text, location }, Other }`. It maps the `EngineError` payload (id, span, values) to the fields. Without a payload it maps by `io::ErrorKind` as `errors.rs` does today, with ids `query-syntax`, `query-unsupported`, `reindex-required`, `index-corrupted` and `internal`.
  - `pub(crate) fn engine_interrupt() -> bool`, unchanged.
- SQLSTATE rule (spec "Diagnostics"):
  - `42601` for query syntax;
  - `0A000` for not supported yet;
  - `22023` for an invalid option or definition;
  - `55000` with a REINDEX hint;
  - `40001` for retry;
  - `XX001`/`XX002` for corruption;
  - `XX000` only for invariant failures.
- Ids this plan introduces (each gets a page): `query-syntax`, `query-unsupported`, `option-invalid`, `reindex-required`, `operator-without-index`, `index-settings-conflict`, `metapage-full`, `replica-page-reused`, `index-corrupted`, `column-type-unsupported`, `numeric-needs-typmod`, `keyword-citext`, `leaves-on-several-indexes`, `matcher-scan-disabled`, `score-unbound`, `score-without-search`, `internal`.

- [ ] **Step 1: Write the failing tests:**
  - Unit test (`#[test]`, no server) `every_error_id_has_page`:
    - collect every literal `id` in `Diag::new("<id>"` across `pg/src/**/*.rs` with a regex over the source files;
    - assert `pg/docs/errors/<id>.md` exists for each, has the sections `Message`, `SQLSTATE`, `Causes`, `Diagnose`, `Fix` and `Example`, and is listed in `docs/errors/README.md`.
  - `#[pg_test] option_error_is_22023_with_id`: `CREATE INDEX ... WITH (stemmer = 'englsh')` raises SQLSTATE `22023`, the message `invalid value for index option "stemmer": "englsh"`, a DETAIL listing the valid codes, and a HINT ending `See bitbm25 error option-invalid.`. Read the fields through `PgTryBuilder` catching the `ErrorReport`.
  - `#[pg_test] query_syntax_has_caret_and_context`: `SELECT * FROM t WHERE body ==> 'apple AND )'` raises `42601`, its CONTEXT contains `bitbm25 query text, character`, and its cursor position is the literal's location + 1.
  - `#[pg_test] no_debug_dumps`: the stamp-mismatch error's client DETAIL contains no `{`/`Stamp {` text. The full stamp goes only to `detail_log`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 diag` and `cargo test -p pg_bitbm25 every_error_id_has_page`. Expected: FAIL.
- [ ] **Step 3: Implement** `diag.rs` over `pgrx::pg_sys::panic::ErrorReport`. Where pgrx doesn't expose a field (errtableconstraint, position, context, detail_log), use `pg_sys::errstart`/`errfinish` directly; set the CONTEXT with an `ErrorContextCallback` pushed around query parsing (`setup_parser_errposition_callback`'s pattern). Convert every site. Write the pages, and generate each page's Example by hand from a pg_test's output.
- [ ] **Step 4: Run** both versions. Expected: PASS, along with the existing suite.
- [ ] **Step 5: Commit.** `git commit -m "pg: errors through Diag with SQLSTATEs, stable ids, catalog pages"`

### Task 2: Opclasses, per-field options, index-level options

**Files:**
- Modify: `pg/src/sql.rs`, `pg/src/am.rs`, `pg/src/options.rs`
- Test: `pg/src/options_tests.rs`

**Interfaces:**
- Produces:
  - Opclasses (spec "The index shape"):
    - `bitbm25_text_ops DEFAULT FOR TYPE text` (`OPERATOR 1 ==> (text,text)`, `FUNCTION 1 bitbm25_text_options(internal)`);
    - `bitbm25_text_array_ops DEFAULT FOR TYPE text[]` (`FUNCTION 1 bitbm25_text_options(internal)`);
    - `bitbm25_keyword_ops FOR TYPE anyelement` (`FUNCTION 1 bitbm25_column_options(internal)`);
    - `bitbm25_column_ops DEFAULT FOR TYPE anyelement` (`FUNCTION 1 bitbm25_column_options(internal)`);
    - `bitbm25_json_ops DEFAULT FOR TYPE jsonb` (`FUNCTION 1 bitbm25_column_options(internal)`).
    Each opclass is validated per kind at build (Task 3).
    - Fallback if Postgres refuses `anyelement` opclasses: one opclass per concrete type, generated by a loop in `extension_sql!`, with the same names suffixed by type for typed columns and `bitbm25_keyword_ops` duplicated as `bitbm25_keyword_array_ops`. Record which way was taken in the README.
  - `am.amcanmulticol = true`, `am.amsupport = 1`, `am.amoptsprocnum = 1`; `amoptionalkey` and `amsearchnulls` stay false (spec "The index shape": no AM scans; keyless and `IS NULL` scans come only from the hook). `amvalidate` checks every member is strategy 1 `==>` or support 1 with signature `(internal) → void`.
  - Per-field opclass parameters, through local reloptions in `bitbm25_text_options`:
    - `tokenizer`, `case_folding`, `accent_folding`, `stemmer` and `max_token_bytes` (today's ranges and values);
    - `positions` (bool), `position_gaps` (`collapse` | `preserve`), `k1`, `b`;
    - `search_tokenizer`, `search_case_folding`, `search_accent_folding` and `search_stemmer`.
    - `stopwords` and the other piece-6 options are refused with `query-unsupported`-style `option-invalid`: "not supported yet".
    - `bitbm25_column_options` takes none.
  - Index-level `WITH`: today's options act as defaults for text fields, plus `positions` (default true), `position_gaps`, `order_field` (a column name), and `retired` (bool, default false, lock `ShareUpdateExclusiveLock`). `position_gaps` leaves `REFUSED`.
  - `pub(crate) struct FieldOptions { analyzer: Analyzer, search_analyzer: Option<Analyzer>, params: Params, positions: bool, gaps: PositionGaps }`.
  - `pub(crate) fn field_options(index: &PgRelation, attno: i16) -> FieldOptions`: opclass parameters over index-level defaults, through `RelationGetIndexAttOptions`.
  - `IndexOptions` gains `order_field: Option<String>` and `retired: bool`.
  - `pub(crate) fn is_retired(index: &PgRelation) -> bool` reads `rd_options` only.

- [ ] **Step 1: Write the failing tests:**
  - `per_field_options_override`: index `(title, body bitbm25_text_ops (stemmer='en', k1=2.0)) WITH (k1 = 1.5, tokenizer='whitespace')`. Then `field_options(1)` has k1 1.5, a whitespace analyzer and no stemmer, and `field_options(2)` has k1 2.0, `stem=english` and the whitespace tokenizer.
  - `search_analyzer_resolves`: `search_tokenizer='whitespace'` gives `search_analyzer == Some(..)`; unset gives `None`.
  - `positions_and_gaps_options`: `positions=false` and `position_gaps='preserve'` resolve; `position_gaps='x'` raises `22023` `option-invalid`.
  - `retired_settable_without_rebuild`: `ALTER INDEX i SET (retired = true)` succeeds, the index's relfilenode is unchanged, and `is_retired` is true.
  - `opclass_defaults`: `pg_index.indclass` of `(body, tags, meta, price)` over `text, text[], jsonb, int4` names `bitbm25_text_ops, bitbm25_text_array_ops, bitbm25_json_ops, bitbm25_column_ops`.
  - Every existing `options_tests` passes. `refused_options` no longer lists `position_gaps`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 options`. Expected: FAIL.
- [ ] **Step 3: Implement** with `init_local_reloptions`, `add_local_*_reloption` and `build_local_reloptions` in the options functions.
- [ ] **Step 4: Run** pg17 and pg18. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: multi-column opclasses, per-field options, retired and order_field"`

### Task 3: The schema descriptor and metapage layout 2

**Files:**
- Create: `pg/src/schema.rs`
- Modify: `pg/src/page/meta.rs`, `pg/src/page/stamp.rs` (`Kind::Schema`), `pg/src/am.rs` (`ambuild`, `ambuildempty`), `pg/src/verify.rs`, `pg/src/scan/plan.rs` (`check_built_with`)
- Test: `pg/src/build_tests.rs`

**Interfaces:**
- Consumes: Task 2's `field_options`, and `FieldSpec`, `ColumnSpec`, `ColumnKind`, `SchemaId` and `BuildOptions`.
- Produces:
  - `pub(crate) struct Schema`, with:
    - `version: u32`, `order_field: u16`;
    - `fields: Vec<FieldDesc { column: i16 /*index attno*/, path: Vec<String>, analyzer: String, search_analyzer: String, analysis_version: u32, k1: f64, b: f64, positions: bool, gaps: PositionGaps }>`;
    - `columns: Vec<ColumnDesc { column: i16, path: Vec<String>, kind: ColumnKind, pg_type: Oid, typmod: i32, collation: Oid, multi: bool }>`;
    - `paths: Vec<PathDesc { column: i16, path: Vec<String>, seq: u32, field: u16, keyword_col: u16, typed_cols: Vec<u16> }>`;
    - `tuning: String`;
    - `indexes_every_row: bool`.
  - `Schema::from_catalog(index: &PgRelation) -> Schema` resolves the definition:
    - a text opclass gives a field;
    - keyword gives `ColumnKind::Keyword`, refused on `citext` (`keyword-citext`) and on non-deterministic collations for ordering (the kind table);
    - column gives the kind by type per the spec's kind table, arrays of scalars as `multi`, unconstrained `numeric` refused (`numeric-needs-typmod`), anything else refused (`column-type-unsupported`) with a hint naming the cast or opclass;
    - jsonb gives no fields until paths are discovered.
    - Fields and columns are numbered in index-column order, then discovered paths append.
    - `order_field` is the option, else the text field with the largest average length, decided at build end (Task 5).
  - `Schema::base_fingerprint(&self) -> u64`: FNV-1a 64 over `encode()` without `paths`, a 10-line function in `schema.rs`. Rust std has no stable hash, and the descriptor is ours.
  - `Schema::id(&self) -> SchemaId { base, paths: self.paths.len() as u32 }`.
  - `Schema::build_options(&self, upto_paths: u32) -> BuildOptions` for a prefix of the paths.
  - `encode`/`decode`, little-endian like `meta.rs`.
  - `Schema::with_paths(&self, new: Vec<(i16, Vec<String>, JsonKind)>) -> Schema` appends only. The fields and columns of a path are fixed at discovery:
    - always a text field and a keyword column;
    - `Int` and `Float` typed columns when the first value is a JSON number;
    - `Bool` when it is a JSON boolean.
  - Metapage layout 2: `analyzer_text`, `k1`, `b`, `analysis_version` and `tuning` are replaced by `schema: ChainRef`. A layout-1 metapage, pending-only or not, raises `reindex-required`.
  - `pub(crate) fn read_schema(rel: &PgRelation, meta: &Meta) -> Arc<Schema>` is cached per backend by (relfilelocator, incarnation, schema chain id).
  - `pub(crate) fn publish_schema(rel, guard: &StructureGuard, s: &Schema)`:
    - writes a new chain with `write_exact(Kind::Schema)`;
    - swaps `meta.schema` and bumps the generation in one Generic WAL record;
    - retires the old chain's pages through the manifest's retired list.
  - `check_built_with(index)` compares `Schema::from_catalog(index).base_fingerprint()` with the stored base. Any difference raises `reindex-required`, whose DETAIL names the option or column that differs. `retired`, `max_mutable_segment_size` and `dead_percent_threshold` aren't in the fingerprint.

- [ ] **Step 1: Write the failing tests:**
  - `schema_round_trip`: for an index over `(title, body bitbm25_text_ops(stemmer='en'), tags, category bitbm25_keyword_ops, price numeric(10,2), at timestamptz, flag bool, id uuid, during tstzrange, nums int4[], meta)`:
    - `decode(encode(s)) == s`;
    - the fields are title, body and tags, in that order;
    - the columns are category `Keyword`, price `Numeric(2)`, at `TimestampTz`, flag `Bool`, id `Uuid`, during `Range(TimestampTz)` and nums `Int` multi.
  - `fingerprint_stable_and_path_free`: the same definition in two databases gives equal bases, and `with_paths` leaves the base unchanged and increases `paths`.
  - `refusals`:
    - `numeric` without typmod raises `22023` `numeric-needs-typmod`, with a HINT naming `numeric(p,s)`;
    - `citext bitbm25_keyword_ops` raises `keyword-citext` (skipped if citext isn't available);
    - a `point` column raises `column-type-unsupported`.
  - `old_layout_refused`: a metapage written with `LAYOUT_VERSION = 1` bytes (a pg_test helper writes one) raises `55000` `reindex-required`.
  - `option_change_needs_reindex`: `ALTER INDEX SET (k1 = 2)`, then a query raises `reindex-required`, with DETAIL `k1`; `ALTER INDEX SET (retired = true)` doesn't.
  - `unlogged_init_fork_has_schema`: `t/004_unlogged.pl` extended: after a crash restart, an unlogged multi-column index accepts inserts and searches.
  - `verify` checks the schema chain's stamps and CRC.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** `ambuildempty` writes the metapage and the schema chain into the init fork through the bulk writer (`WriteMode::Bulk` against `INIT_FORKNUM`).
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: schema descriptor chain, base fingerprint, metapage layout 2"`

### Task 4: Rows: Datums to the engine's values, and back from bytes

**Files:**
- Create: `pg/src/row.rs`
- Test: `pg/src/row_tests.rs` (new)

**Interfaces:**
- Consumes: Task 3's `Schema`, and `Value`, `Decimal` and `TextValue`.
- Produces:
  - `pub(crate) enum OwnedValue { Null, Int(i64), Float(f64), Numeric(Decimal), Bool(bool), Uuid([u8;16]), Date(i32), Time(i64), Keyword(Vec<u8>), Range { lower: Option<Box<OwnedValue>>, upper: Option<Box<OwnedValue>>, flags: u8 }, Multi(Vec<OwnedValue>) }`, with `as_value(&self) -> Value<'_>`.
  - `pub(crate) struct OwnedRow { texts: Vec<Option<Vec<String>>>, values: Vec<OwnedValue>, impure: Vec<u16> /* typed jsonb columns whose value didn't parse */, new_paths: Vec<(i16, Vec<String>, JsonKind)> }`.
  - `pub(crate) unsafe fn from_datums(schema: &Schema, values: *const Datum, isnull: *const bool) -> OwnedRow`. Conversions:
    - text: detoasted UTF-8;
    - `text[]`: `deconstruct_array`, with NULL elements skipped;
    - int2/4/8 to `Int`;
    - float4/8 to `Float`, with every NaN made one NaN and `-0.0` kept;
    - `numeric(p,s)` to `Decimal`, by parsing `numeric_out`'s text (NaN, ±Infinity as specials; the scale from the typmod, signed);
    - date to `Date` (±infinity as Postgres's i32 extremes);
    - timestamp/timestamptz to `Time`;
    - bool, uuid;
    - ranges through `range_deserialize`;
    - arrays of scalars to `Multi`;
    - jsonb through `JsonbIteratorInit`/`JsonbIteratorNext`, to the object-key paths with scalar or container values. Each path's text is `jsonb_extract_path_text` (Postgres's own `#>>`). The typed values come from `InputFunctionCallSafe` with `int8in`/`float8in` (soft errors make it impure), and `Bool` only from a JSON boolean.
  - `pub(crate) fn add_to(&self, b: &mut Builder, id: u64, upto_paths: u32) -> io::Result<()>`.
  - `pub(crate) fn is_indexed(&self, schema: &Schema) -> bool`: false only when the schema doesn't index every row and every text is NULL.
  - `pub(crate) fn encode(&self, out: &mut Vec<u8>)` and `decode(schema, paths: u32, bytes) -> OwnedRow`. Tag byte plus little-endian payload per value, in schema order; this is pending entry 2's body (Task 6).
  - `pub(crate) fn value_sizes(&self) -> Vec<(usize /*slot*/, usize /*encoded bytes*/)>`, for overflow.

- [ ] **Step 1: Write the failing `#[pg_test]`s.** Each reads values from a real row with `SELECT ... ` through SPI into `from_datums`, then round-trips `decode(encode(r)) == r`:
  - `floats_nan_negzero`: `'NaN'::float8`, `'-0'::float8`, `'Infinity'` give `Float(NaN)` (one bit pattern), `Float(-0.0)` (sign kept) and `Float(inf)`.
  - `numeric_scales`:
    - `numeric(1,-100)` holding `1e100` gives `Finite { digits: 1, scale: -100 }`;
    - `numeric(2,5)` holding `0.00012` gives `Finite { digits: 12, scale: 5 }`;
    - `'NaN'`, `'Infinity'` and `'-Infinity'` give the specials.
  - `dates_and_times_infinite`: `'infinity'::date` gives `i32::MAX`, `'-infinity'::timestamptz` gives `i64::MIN`, and a UTC instant gives µs since 2000-01-01.
  - `ranges_and_arrays`: `'empty'::int4range`, `'(,5]'::int8range` and `'{1,NULL,3}'::int4[]` (NULL element kept as `Null` in `Multi`). For text arrays, `'{a,NULL,b}'::text[]` as a field gives `["a","b"]`.
  - `jsonb_paths_and_purity`, over `'{"a":1,"b":{"c":"x"},"d":1.5,"e":true,"f":[1,2],"g":null}'`:
    - paths a, b, b.c, d, e, f and g are discovered;
    - b.c's text is `x`, f's is `[1, 2]`, and g's is NULL;
    - a's Int is 1, d's Int is impure while its Float is 1.5, and e's Bool is true.
  - `text_only_skips_all_null`: a text-only schema with every text NULL gives `is_indexed == false`. A schema with a typed column indexes the row.
- [ ] **Step 2: Run** `cargo pgrx test pg18 row`. Expected: FAIL.
- [ ] **Step 3: Implement.** `ponytail:` numeric goes through `numeric_out` text. The ceiling is build speed on numeric-heavy tables; read the digit array instead if the gate's build-time check flags it.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: rows as engine values for every covered type, with a byte codec"`

### Task 5: Building, merging and viewing over the schema

**Files:**
- Modify: `pg/src/build.rs`, `pg/src/vacuum.rs`, `pg/src/view.rs`, `pg/src/page/manifest.rs` (`SegmentEntry` gains `paths: u32` and `impure: Vec<u16>`), `pg/src/cache.rs`
- Test: `pg/src/build_tests.rs`, `pg/src/vacuum_tests.rs`

**Interfaces:**
- Consumes: Tasks 3–4, and `Builder::add_row` and `Merge`.
- Produces:
  - The build callback converts each row with `row::from_datums` and skips rows that aren't indexed.
  - When a row brings new jsonb paths, the build:
    1. cuts the current builder to a file;
    2. extends its in-memory `Schema`;
    3. starts a new builder with `build_options(paths)`.
  - At the end, under the structure lock, it publishes the final schema first and then the segments. This follows the spec's "published before its segment ... is sealed".
  - Each `SegmentEntry` records:
    - `paths`, the count it was built with;
    - `impure`, the typed jsonb columns with any impure row. For a merge it is the union of the inputs' and their `paths`' maximum.
  - `built_options(meta)` becomes `schema.build_options(schema.paths.len())`.
  - `View` gains `schema: Arc<Schema>` and `impure: BTreeSet<u16>`, the union over parts including the pending segment's.
  - `order_field` defaults, at build end, to the text field with the largest mean emitted length over the build's rows. It is recorded in the schema and changes the base fingerprint, so a later `REINDEX` may choose again.
  - `ponytail:` the built rows feed the decision; one builder pass then needs the order field before its first segment is written. Rows are therefore buffered as `OwnedRow`s until the first cut or the end. The ceiling is memory: at most `maintenance_work_mem`, the same budget as the builder's.

- [ ] **Step 1: Write the failing tests:**
  - `multi_column_build_matches_oracle_shape`: 1,000 rows over `(title, body, category bitbm25_keyword_ops, price int4)`:
    - the build gives segment rows equal to the table's rows (every row is indexed, since the index has typed columns), including rows whose title and body are both NULL;
    - each segment's info reports 2 fields and 2 columns.
  - `text_only_skips_null_rows`: a text-only two-field index skips rows with both fields NULL and keeps rows with one NULL.
  - `jsonb_discovery_cuts_builder`: rows 1–500 have key `a` and rows 501–1000 add key `b`. With `maintenance_work_mem` large, there are two build files, and the final schema has the paths a and b. Every segment's `paths` is ≤ 2 and the first's is 1.
  - `merge_carries_impurity`: one segment impure for `meta.d::bigint` and one pure merge (VACUUM) into one whose `impure` contains that column.
  - `order_field_default`: title averaging 5 words and body 200 make body the order field; `WITH (order_field = 'title')` makes title it.
  - `one_field_index_unchanged`: for `(body)` alone, a segment's bytes are byte-for-byte those of `Builder::add` over the same rows with today's `BuildOptions` (0a's one-field fast path, checked from the host).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck` (`012_merge.pl` and `011_vacuum.pl` unchanged). Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: build, merge and view through the schema; jsonb discovery cuts the builder"`

### Task 6: Pending entry 2 and multi-column inserts

**Files:**
- Modify: `pg/src/pending.rs`, `pg/src/am.rs` (`aminsert`), `pg/src/view.rs` (`pending_segment`)
- Create: `pg/specs/discover.spec`, `pg/expected/discover.out`
- Modify: `pg/t/010_crash.pl`, `pg/t/020_replica.pl`
- Test: `pg/src/pending_tests.rs`

**Interfaces:**
- Consumes: Task 4's codec and Task 3's `publish_schema`.
- Produces:
  - Entry 2 is: `id u64 | base u64 | paths u32 | body_len u32 | flags u8 | body | crc32`. The body is `OwnedRow::encode`.
  - A value too long for the page moves to its own overflow chain. Its slot then holds tag `OVERFLOW` with `(first, chain_id, pages, bytes, crc)`. Values move largest first until the entry fits one page (`CAPACITY`).
  - The flush threshold counts inline and overflow bytes.
  - `aminsert`:
    1. builds the `OwnedRow`;
    2. returns at once for a row that isn't indexed;
    3. if `new_paths` is non-empty, takes the structure lock (waiting), re-reads the schema, appends the still-new paths, calls `publish_schema` and releases the lock;
    4. appends the entry with the schema id it now holds;
    5. calls `maybe_flush`.
  - `read_pending` returns `Vec<(u64, SchemaId, OwnedRow)>`. A pending entry or segment whose `base` differs from the schema's raises `reindex-required`.
  - The pending segment is built with the current schema's `build_options`. An entry with fewer paths passes `Null` for the later ones. The engine counts those as absent (`N_f` excludes them).
  - Injection point `bitbm25-schema-after-write` fires between writing the schema chain and swapping it in.

- [ ] **Step 1: Write the failing tests:**
  - `entry2_round_trip`: insert rows covering every kind of Task 4. `read_pending` returns rows equal to `from_datums` of the heap rows.
  - `wide_row_overflows_largest_first`: a row with three text columns of 6 KB, 3 KB and 10 bytes overflows only the 6 KB one. A row of two 50 MB texts overflows both. Both read back equal, and the CRCs are checked: corrupting one byte of an overflow page raises `XX001` `index-corrupted`.
  - `null_only_rows_appended`: with a typed column, a row whose every column is NULL is in the pending list; with text only, it isn't.
  - `insert_discovers_path`: after the build, an insert with a new key `z`:
    - the metapage generation goes up and `schema.paths` gains `z`;
    - the entry records the new count;
    - a query `meta->>'z' ==> 'v'` (after Task 10) finds it.
  - `discover.spec`: two sessions insert rows with the same new key at once, both commit, and the schema holds `z` once.
  - `010_crash.pl`: a crash at `bitbm25-schema-after-write` leaves the old schema and a consistent index, `verify` passes, and a retry inserts.
  - `020_replica.pl`: a path discovered on the primary is visible on the standby after replay. A standby query started before the replay is exact or raises `40001`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS (the existing `flush`, `vacuum` and `009_pending` included).
- [ ] **Step 5: Commit.** `git commit -m "pg: pending entry 2 with per-value overflow; inserts discover jsonb paths"`

### Task 7: HOT, rows indexed, and the one-field path, pinned

**Files:**
- Test: `pg/src/build_tests.rs`, `pg/t/006_concurrent_inserts.pl`

This task only pins behaviour Postgres gives for free, plus a speed guard. It has no code of its own.

- [ ] **Step 1: Write the tests:**
  - `covered_update_not_hot`: an update to `price` (covered) of a row is not HOT (`pg_stat_get_tuples_hot_updated` is unchanged). An update to an unindexed `note` is HOT.
  - `one_field_aminsert_no_extra_lookups`: a counter `test_schema_reads`, bumped in `read_schema`'s uncached path, stays at 1 over 1,000 inserts into a `(body)` index.
  - `006_concurrent_inserts.pl` gets a two-field variant: 4 writers × 2,000 rows, and then the pending list plus segments hold exactly 8,000 rows.
- [ ] **Step 2: Run.** Expected: PASS (they pin behaviour; fix only if they fail).
- [ ] **Step 3: Commit.** `git commit -m "pg: tests pin HOT and the one-field insert path"`

### Task 8: The restriction tree and the pushdown rules

**Files:**
- Create: `pg/src/scan/pred.rs`
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: Task 3's `Schema`, and `Pred`, `Filter`, `CmpOp`, `RangeOp` and `Weighting`.
- Produces:
  - `pub(crate) enum PlanPred`, with variants:
    - `And(Vec<PlanPred>)`, `Or(Vec<PlanPred>)`, `Not(Box<PlanPred>)` (only over `Leaf` or `Filter`);
    - `Leaf { field: u16, query: u16 /*custom_exprs index*/, clause: u16 /*index into the original clause list, for its param*/ }`;
    - `Filter { kind: FilterKind, col: u16, op: u8, arg: u16 /*custom_exprs index*/ }`;
    - `Residual { reason: Rule }`.
  - `pub(crate) enum Rule` lists why a restriction stays residual, each with a fixed message. It covers:
    - `UncoveredColumn`, `VolatileExpression`, `SubLink`;
    - `RowSecurity` (RLS quals: `security_level > 0` stay residual);
    - `NonDefaultOperator`, `CrossTypeOperand`;
    - `NondeterministicCollation`, `KeywordOrderNeedsCCollation`;
    - `ImpureJsonPath` (decided at execution, Task 10);
    - `NumericJsonCast`, `MultiValuedColumn` (piece 7);
    - `NotOverResidual`, `OtherIndex` (piece 3).
  - `pub(crate) unsafe fn build(root, rel, restrictions: &[*mut RestrictInfo], index: &IndexOptInfo, schema: &Schema) -> (PlanPred, Vec<*mut Expr> /*custom_exprs*/)`:
    - It converts to negation normal form with Postgres's `negate_clause`.
    - A leaf is a `==>` whose left side `match_index_to_operand` matches a text-field column of `index`, or a jsonb text sub-field. The jsonb form is `<jsonb col> ->> 'k'` / `#>> '{a,b}'` with a constant path that the schema holds.
      - The right side has no Vars of this rel and no volatile functions; otherwise the rule is `OtherIndex` or `VolatileExpression`.
      - A right side with Vars of another rel raises `query-unsupported` ("query text from another table", piece 3).
    - A filter follows the spec's "Logical types and comparison semantics (frozen)" exactly:
      - the operator is the type's default btree opfamily member (`get_op_opfamily_strategy`) or a listed range operator;
      - the other operand is a Const, a Param, or a stable expression without Vars, of exactly the column's type;
      - the collation is deterministic, and keyword `<`, `>`, `BETWEEN` and `LIKE 'p%'` need the `C` or `POSIX` collation;
      - `IN` comes from `ScalarArrayOpExpr` `= ANY`;
      - `IS [NOT] NULL` comes from `NullTest`;
      - a bare bool Var is `= true`;
      - `LIKE` must be a Const pattern with an escape-free prefix and one trailing `%`;
      - typed jsonb is `(col->>'k')::int8|float8|bool` against a typed sub-column, and `::numeric` gives `NumericJsonCast`.
    - Anything else is `Residual`, and a `NOT` over it is part of it.
    - Simplification: `And` drops `Residual` children (the residual becomes `True`), and `Or` with a `Residual` child becomes `Residual`.
  - `PlanPred::admits_every_row(&self) -> bool`: the root is `Residual` or empty.
  - `PlanPred::has_residual(&self) -> bool` and `has_leaf`.
  - `PlanPred::implied_leaves(&self) -> Vec<u16 /*clause*/>`: the leaves reached from the root through `And` only, not negated.
  - `PlanPred::to_node(&self) -> *mut List` and `from_node(*mut List) -> PlanPred`: nested Lists of Integer nodes, `copyObject`-able. The reasons go in `String` nodes.
  - `pub(crate) fn to_engine(&self, exprs: &[Datum-or-NULL evaluated], schema: &Schema, impure: &BTreeSet<u16>) -> io::Result<Pred>`:
    - a leaf becomes `Pred::Leaf { field, query: Query::parse_tin(search analyzer of field, text)?, weight: Bm25 }`;
    - a NULL query text gives a leaf that is UNKNOWN for every row: `Pred::Leaf` with a NULL query, or 0a's equivalent;
    - a filter whose column is in `impure` becomes `Pred::True`;
    - `Residual` becomes `Pred::True`.

- [ ] **Step 1: Write the failing tests.** They go through a pg_test-only SQL function `bitbm25.test_plan_pred(sql text) → text`, which plans `sql` and returns the scan's `PlanPred` in a fixed text form:
  - `nnf_and_residuals`:
    - `NOT (body ==> 'a' OR price > 3)` gives `And(Not(Leaf body), Filter price <= 3)`;
    - `body ==> 'a' OR note = 'x'` (note uncovered) gives `Residual(UncoveredColumn)`, which admits every row;
    - `body ==> 'a' AND (note = 'x' OR price > 3)` gives `Leaf body`, with one residual named.
  - `filter_rules`:
    - `price > 3` and `price = ANY('{1,2}')` push;
    - `price > 3.5` (int4 against numeric: cross-type) doesn't, with `CrossTypeOperand`;
    - `at > now() - interval '1 year'` pushes (stable);
    - `at > clock_timestamp()` doesn't (`VolatileExpression`);
    - `category < 'm'` pushes only under `COLLATE "C"`;
    - `category = 'x'` pushes under `"en-x-icu"`;
    - `category LIKE 'ab%'` pushes under C, and `LIKE 'a_b%'` doesn't;
    - `during && tstzrange(...)` pushes;
    - `nums @> '{1}'` doesn't (`MultiValuedColumn`).
  - `json_rules`:
    - `meta->>'color' ==> 'red'` is a leaf on that path;
    - `meta->>'color' = 'red'` is a keyword filter;
    - `(meta->>'a')::bigint > 1` is a typed filter;
    - `(meta->>'a')::numeric > 1` doesn't push (`NumericJsonCast`).
  - `relabel_and_expression_columns` (Review Focus 1): a `varchar` column matches `==>` and keyword filters, and `lower(body) ==> 'x'` matches an expression index column.
  - `rls_quals_residual`: under a policy `USING (owner = current_user)`, the policy's qual is `Residual(RowSecurity)`.
  - `node_round_trip`: `from_node(copyObject(to_node(p))) == p` for every tree above.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: restriction trees in negation normal form with the frozen pushdown rules"`

### Task 9: Index choice, paths, pathkeys, score binding, EXPLAIN

**Files:**
- Modify: `pg/src/scan/plan.rs`, `pg/src/scan/mod.rs`, `pg/src/sql.rs`, `pg/src/lib.rs` (GUCs)
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: Task 8's `PlanPred`, and Task 2's `is_retired`.
- Produces:
  - **Index choice** (spec "Index choice"):
    - Leaves find their candidates by `match_index_to_operand` on every column. Retired indexes are skipped. Partial indexes need `predOK`.
    - The candidates' settings for the same field (the resolved analyzers, k1 and b) must agree; otherwise `index-settings-conflict`.
    - The winner is an index that covers every leaf, preferring the most covered filters, then the fewest pages, then the lowest oid.
    - If no index covers every leaf, raise `leaves-on-several-indexes` ("not supported yet", piece 3).
    - No eligible index raises `operator-without-index`, with the existing partial-index hint.
  - **Paths:**
    - With a leaf, the pathlist is cleared. Then the hook adds a row scan (unordered); a row scan with pathkeys when `query_pathkeys` starts with keys we can supply; and a matcher-scan path (Task 12) when `bitbm25.enable_matcher_scan` is on or the tree admits every row.
    - If the tree admits every row and the matcher scan is off, raise `matcher-scan-disabled`, with a hint `SET bitbm25.enable_matcher_scan = on`.
    - With no leaf but at least one pushed filter on a covering index, filter-only row-scan paths are added beside the existing paths, and the pathlist is not cleared.
  - **Pathkeys:**
    - the supported prefix of `root->query_pathkeys`, at most 3 keys;
    - `score DESC` for an EC member `bitbm25.score_bound(Var ctid of rel, K)`;
    - a column key when the member matches an index column with a pushable kind, the default btree opfamily, a matching collation (keyword only under C/POSIX) and the NULLS placement of the key;
    - `SortKey`s stored in `custom_private`.
  - **Bounded:** `k = root->limit_tuples` is stored only when all of these hold:
    - `limit_tuples > 0`;
    - `bms_membership(root->all_baserels) == BMS_SINGLETON`;
    - `parse->rowMarks == NIL`;
    - the path's pathkeys equal all of `query_pathkeys`.
    Otherwise k is `-1` and the scan uses the exhaustive cursor.
  - **Score binding:**
    - The planner hook first walks `parse` (`query_tree_walker` with `QTW_EXAMINE_RTES_BEFORE`, into sublinks and CTEs) for `bitbm25.score(tid)` calls. Only if there is one does it rewrite each call to `bitbm25.score_bound(tid, K)` with a fresh `K` (an int8 counter per top-level planning).
    - `set_rel_pathlist` collects the K of every `score_bound` whose first argument is `Var(varno = rti, varlevelsup = 0, attno = SelfItemPointer)`. It walks `root->parse` (depth 0) and the rel's `baserestrictinfo`.
    - A rel's scan is scored iff it has a K. Today's `SCORED` count and the "two scored scans" refusal go.
    - `bitbm25.score_bound(tid, int8) RETURNS real` is created STABLE and PARALLEL UNSAFE, documented as internal.
  - **Private:** `Private { index: Oid, mode: Row | Matcher | Count | Agg, keys: Vec<SortKey>, k: i64, scores: Vec<i64 /*K*/>, leaf_params: Vec<i32>, pred: PlanPred, unpushed: Vec<(String /*clause text*/, Rule)> }`, as nodes.
  - **Leaf params:** in `plan_custom_path`, each `==>` in the qual list is replaced (`expression_tree_mutator`) by `Param { PARAM_EXEC, paramid: assign_special_exec_param(root), BOOLOID }`, recorded in `leaf_params` by clause order. The qual list keeps every restriction.
  - **EXPLAIN:**
    - `Index`, `Predicate` (the tree as text: leaves as `field ==> query`, filters as SQL, `residual`);
    - `Sort Keys` and `Limit Hint` (k);
    - `Not Pushed Down` (each unpushed clause and its rule's message), in every format, as typed properties.
  - **GUCs:**
    - `bitbm25.enable_matcher_scan` (bool, on, `PGC_USERSET`);
    - `bitbm25.planner_warnings` (bool, off, `PGC_USERSET`), which, when on, emits a NOTICE for every unpushed restriction, every matcher-scan choice and every `LIMIT` not used as k, with the rule.

- [ ] **Step 1: Write the failing tests** (EXPLAIN without ANALYZE: no search runs):
  - `two_leaves_one_index`: an index over `(title, body)`; `title ==> 'a' AND body ==> 'b'` plans one bitbm25 scan whose Predicate shows both leaves.
  - `leaves_on_two_indexes_refused`: separate indexes on title and body raise `0A000` `leaves-on-several-indexes`.
  - `retired_skipped`: with two indexes on body, one retired, no conflict error, and the other one is chosen.
  - `retired_invalidates_cached_plans` (Review Focus 3): `PREPARE`, then `force_generic_plan`, `EXECUTE`, `ALTER INDEX a SET (retired = true)`, and `EXECUTE` again. EXPLAIN EXECUTE then names index b.
  - `filter_only_path_competes` (Review Focus 2): with a btree on `id` and a covering bitbm25 index, `WHERE id = 5` plans an Index Scan, while `WHERE price > 10 ORDER BY price LIMIT 5` (no btree on price) plans the bitbm25 scan with `Sort Keys: price` and `Limit Hint: 5`.
  - `pathkeys_mixed`:
    - `ORDER BY bitbm25.score(ctid) DESC, at DESC LIMIT 10` has no Sort node above the scan, and the scan shows both keys and k 10;
    - `ORDER BY at, price, flag, id` shows three keys and an Incremental Sort above, with k -1.
  - `no_limit_hint_through_join_or_lock`: with a join, `FOR UPDATE` or DISTINCT, there is no `Limit Hint`.
  - `score_binding_rewrite`: `EXPLAIN VERBOSE` of a self-join shows two scans with distinct K and `score_bound(a.ctid, 1)` / `score_bound(b.ctid, 2)`.
  - `explain_names_unpushed`: `body ==> 'a' AND note = 'x'` shows `Not Pushed Down: note = 'x' (column not covered by the index)`, and `FORMAT JSON` has the same as an array.
  - `planner_warnings_notice`: with the GUC on, the same query emits one NOTICE naming `note = 'x'` and the rule.
  - `matcher_scan_disabled_error`: with `enable_matcher_scan = off`, `body ==> 'a' OR note = 'x'` raises `matcher-scan-disabled`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Bump `PATH_METHODS` names only if needed; keep `"bitbm25"` as the CustomName.
- [ ] **Step 4: Run** both versions. Expected: PASS, along with the existing `plan_tests`.
- [ ] **Step 5: Commit.** `git commit -m "pg: index choice with retired, column and score pathkeys, scores bound per scan, EXPLAIN of the tree"`

## Milestone B: Execution (needs 0a's bodies)

Rebase onto `found-engine-0a` with its bodies before Task 10. Run every earlier task's tests again after the rebase.

### Task 10: The row scan over `Pred`

**Files:**
- Modify: `pg/src/scan/exec.rs`
- Modify: `pg/specs/epq.spec`, `pg/expected/epq.out`
- Test: `pg/src/exec_tests.rs`

**Interfaces:**
- Consumes: Task 9's `Private`, Task 8's `to_engine`, and `Search::new/order/cursor/bounded` and `SharedThreshold`.
- Produces:
  - `start()`:
    1. evaluates `custom_exprs` once;
    2. opens the view;
    3. builds `Pred` with `to_engine(.., view.impure)`;
    4. creates `Search::new(view.all_parts(), pred)?.order(keys)?`;
    5. creates a cursor: `bounded(k, Arc::new(SharedThreshold::new()))` when `k > 0`, else `cursor()`.
    The unordered mode with no score key collects ids sorted by heap order, as today.
  - Per returned row, before `ExecScan`'s quals run, each `leaf_params[i]`'s `ParamExecData` is set:
    - for leaves in `implied_leaves`: `true`, with no evaluation;
    - for any other leaf, the indexed column or expression is evaluated on the slot. NULL gives `isnull = true`. Otherwise the leaf's `Matcher` (made once, from the leaf's search analyzer) decides true or false; a NULL query gives `isnull = true`.
  - The EvalPlanQual `recheck` sets every leaf param through its Matcher (none are implied for a replacement row) and returns `true`. The quals decide, and the row has no score (as today).
  - `bounded`: after a row passes the quals in `exec`, its id is added to an accepted set. At the k-th distinct accepted id, `shared.raise(hit's tuple)` runs.
  - `score_bound(tid, K)`:
    - looks up the nearest query-context scan holding `K` (the `SCORED` registry is keyed by `(Inner, K list)`);
    - an unknown K raises `score-unbound`, with the hint "call bitbm25.score in the select list of the query that has the ==>";
    - the one-argument `score(tid)` keeps today's lookup for the single scored scan of the nearest query, else raises `score-without-search`.

- [ ] **Step 1: Write the failing tests.** Each compares with `bitbm25::oracle` over the index's rows and with plain SQL for the filters, through the `testing.rs` helpers extended to `Pred`:
  - `leaf_alone_is_todays_search`: one `(body)` index, 2,000 rows, top 10 and full match sets equal today's results for the same queries (oracle-equal). A counter `test_leaf_matcher_calls` stays 0.
  - `three_valued_not`: rows with body NULL, `''` and `'x'`. `NOT (body ==> 'x')` returns only the `''` row.
  - `not_empty_and_null_query` (Review Focus 5): `NOT (body ==> '')` returns every non-NULL-body row. `body ==> NULL` and `NOT (body ==> NULL)` return none. A prepared `$1 = NULL` behaves the same.
  - `or_with_filter_scores`: `title ==> 'a' OR price > 10` (both covered). Scores equal the oracle's sum over satisfied leaves. A row matching only `price > 10` scores 0.
  - `mixed_residual_recheck`: `(body ==> 'a' OR price > 10) AND note = 'x'` (note uncovered) gives rows equal to the SQL oracle's.
  - `column_order_nulls_nan_ties`, over float `v` with NaN, ±Infinity, -0.0, 0.0 and NULL:
    - `ORDER BY v DESC NULLS LAST, id LIMIT 7` and `ORDER BY v NULLS FIRST LIMIT 7` equal the same query run with the scan fenced off (`OFFSET 0` subquery plus Sort);
    - ties break by id ascending.
  - `bounded_with_heap_qual`: `ORDER BY score DESC LIMIT 5` with an uncovered `note` residual that drops 90% of rows equals the unbounded answer.
  - `impure_json_filter_falls_back`: a path pure at plan time, then an insert of `{"a":"x"}`. `(meta->>'a')::bigint > 1` raises Postgres's cast error, exactly as without the index.
  - `score_binding_self_join` (Review Focus 4): `SELECT bitbm25.score(a.ctid), bitbm25.score(b.ctid) FROM t a JOIN t b USING (id) WHERE a.body ==> 'x' AND b.body ==> 'y'` returns each side's oracle score. A correlated-subquery score raises `score-unbound`.
  - `param_and_generic_plan_tree`: the tree test above, run as a constant, a parameter and under `force_generic_plan`, gives identical rows.
  - `epq.spec` gets new permutations:
    - an `UPDATE ... WHERE body ==> 'apple' OR n > 5` waits on a concurrent update that moves `body` out of the match while `n` passes; the row is updated;
    - one where neither passes; the row isn't.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: the row scan evaluates the whole tree; leaves rechecked through exec params"`

### Task 11: Multi-field scoring and the jsonb sub-field, end to end

**Files:**
- Test: `pg/src/exec_tests.rs`

This task is tests only. It pins the spec's "Statistics and scoring" from the host side.

- [ ] **Step 1: Write the tests:**
  - `two_field_equals_two_single_indexes`: `title ==> 'a' OR body ==> 'b'` on one `(title, body)` index returns the same rows and bit-identical scores as the engine oracle computes for two single-field indexes (TIN's model).
  - `sparse_field_statistics`: a field that is NULL in 95% of rows gives `N_f` equal to its non-NULL count, checked through the score of a one-term query against the oracle.
  - `jsonb_text_subfield`: `meta->>'color' ==> 'red'` matches exactly the rows where `meta #>> '{color}'` contains the term after analysis, including number and object values as JSON text.
  - `text_array_field`: `tags ==> 'a'` matches rows with an element `a`.
- [ ] **Step 2: Run.** Expected: PASS once Tasks 1–10 are right; a failure is a bug in the task that owns it.
- [ ] **Step 3: Commit.** `git commit -m "pg: tests pin multi-field, sparse, jsonb and array scoring"`

### Task 12: The matcher scan

**Files:**
- Create: `pg/src/scan/matcher.rs`
- Modify: `pg/src/scan/plan.rs` (adds the path), `pg/src/lib.rs`
- Test: `pg/src/exec_tests.rs`

**Interfaces:**
- Consumes: Task 4's `from_datums`, Task 8's `PlanPred`, `CollectionStats::for_pred` and `with_stats`.
- Produces:
  - A CustomScan `bitbm25 matcher`, a heap sequential scan (`table_beginscan` under the query's snapshot).
  - The rows come in batches of 1,024:
    1. each batch's `OwnedRow`s are built into an in-memory segment with the index's schema (ids are the ctids);
    2. the segment is searched with the tree's engine `Pred`, `with_stats` from the index's view, `cursor()`, giving each matching row's exact score;
    3. every leaf param of every row comes from its Matcher;
    4. the quals decide.
  - No pathkeys (a Sort goes above it).
  - Cost: Task 14's matcher formula. Until then, a seq scan's cost plus `cpu_operator_cost × 100` per row.
  - `ponytail:` batch segments cost an analysis per row. The ceiling is that the scan is O(table) by design (the spec's "exact and slow").

- [ ] **Step 1: Write the failing tests:**
  - `matcher_scan_equals_oracle`: `body ==> 'a' OR note < 10` (note uncovered) over 3,000 rows, including NULL bodies. Rows equal plain SQL with the leaf from the oracle, and scores equal the oracle's with the index's statistics (not the batch's).
  - `matcher_scan_not_chosen_for_index_queries`: `body ==> 'a'` plans the row scan, even with `enable_matcher_scan = on`.
  - `matcher_scan_epq`: an `UPDATE ... WHERE body ==> 'a' OR note < 10` under a concurrent update gives the right rows. This is an isolation permutation in `epq.spec`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: matcher scan for trees the index can't narrow"`

### Task 13: Count and aggregate modes

**Files:**
- Modify: `pg/src/scan/count.rs`
- Create: `pg/src/scan/agg.rs`
- Modify: `pg/specs/count_stale.spec`, `pg/expected/count_stale.out`, `pg/t/020_replica.pl`
- Test: `pg/src/count_tests.rs`

**Interfaces:**
- Consumes: Task 9's scan path and `Private`, `Search::count`, `Search::aggregate`, `Agg`, `AggOutput` and `Visibility::visible`.
- Produces:
  - **Count mode:** today's path, generalized to any tree with `has_residual() == false` (RLS quals are residual), and leaves optional. The query is `count(*)` alone, with no FILTER, DISTINCT, GROUP BY or HAVING.
  - **Aggregate mode** (`agg.rs`): a `create_upper_paths_hook` path at `UPPERREL_GROUP_AGG`. It applies when:
    - there is one base rel, our scan path and no residual;
    - every target is one of `count(*)`, `count(col)`, `sum`, `avg`, `min` or `max` over a covered column of a supported kind (sum/avg: Int, Float, Numeric; min/max: Int, Float, Numeric, Date, Time);
    - there are zero or one `GROUP BY` covered columns, of kind Int, Bool, Date, Time, Uuid or Keyword;
    - there is no FILTER, DISTINCT, ORDER BY in the aggregate, or HAVING.
    The scan's tuple is the group key and the aggregate values, through `custom_scan_tlist`.
  - **Finalization** with Postgres's own functions:
    - a sum goes through `numeric_in` of the big integer's decimal text. `sum(int2/int4)` gives an `int8` (checked);
    - `avg` is `numeric_div(sum, count)`;
    - the specials follow Postgres's rules: any NaN gives NaN, and +Inf with −Inf gives NaN;
    - a sum over zero rows is NULL;
    - `sum(float4)` is f32-rounded and `sum(float8)` is f64;
    - `avg(float*)` is float8;
    - `min`/`max` keep the column's type.
  - `HeapVisibility` gets `visible(ids, out)`:
    - a row on a page the map marked all-visible at the start is visible without a fetch, which keeps it consistent with `count_visible`;
    - any other row is fetched under the snapshot.
  - **Staleness**, following the spec's "Aggregates and MVCC":
    1. after the run, read the generation again;
    2. if only exclusions changed, rerun over `newly_excluded` with `MapOnly` (whose `visible` is the map bit) and subtract when every aggregate is subtractable (counts, exact sums); otherwise rerun;
    3. if a flush or merge happened, rerun, up to 3 times, then use `use_vm = false`;
    4. during recovery, any change raises `40001` `replica-page-reused`.

- [ ] **Step 1: Write the failing tests.** Each compares with the same SQL over `(SELECT * FROM t WHERE <same restrictions> OFFSET 0) s`, which runs the row scan and Postgres's Aggregate:
  - `count_with_filters`: `count(*) ... WHERE body ==> 'a' AND price > 10` plans the count mode and is equal.
  - `aggregates_exact`: `sum`, `avg`, `min`, `max` and `count` over `int4`, `int8`, `numeric(12,3)`, `numeric(1,-100)`, `float8` with NaN and ±Inf, `date` and `timestamptz` are equal, with float sums and averages within the ulp bound of 4 ulps. The bound is chosen here and documented in the README.
  - `sum_int8_no_overflow`: values near `i64::MAX` sum exactly as numeric.
  - `group_by_keyword_nulls`: `GROUP BY category` with NULLs gives one NULL group and equal rows (compared as a set).
  - `minus_zero_min`: `min` over `{0.0, -0.0}` equals the heap's value or its sign-flip only. The documented difference is asserted as `= 0`.
  - `residual_keeps_aggregate`: with an uncovered filter, EXPLAIN shows `Aggregate` over the row scan, not our aggregate.
  - `count_stale.spec` gets permutations:
    - `sum` while VACUUM excludes rows (subtract path);
    - `min` while VACUUM excludes rows (rerun path);
    - `sum` across a flush (recompute).
    Each result equals the snapshot's.
  - `020_replica.pl`: an aggregate on the standby during replayed VACUUM is exact or `40001`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: count and aggregate modes over the tree, exact under VACUUM"`

### Task 14: Selectivity and costs

**Files:**
- Create: `pg/src/scan/cost.rs`
- Modify: `pg/src/sql.rs` (`==>` gets `RESTRICT = bitbm25_match_sel`), `pg/src/scan/plan.rs`, `pg/src/scan/count.rs`, `pg/src/scan/agg.rs`, `pg/src/scan/matcher.rs`
- Test: `pg/src/plan_tests.rs`

**Interfaces:**
- Consumes: `CollectionStats::for_pred` and `Query::estimate` (or fallback (b)).
- Produces:
  - `bitbm25_match_sel(internal, oid, internal, int4) RETURNS float8`. When the left side matches an eligible index's field and the right side is a Const:
    - it opens the view (cached segments), parses the query with the field's search analyzer, and returns `estimate`, clamped to `[1/N, 1]`;
    - a Param or a non-constant right side gives `0.005` (`DEFAULT_MATCH_SEL`, Postgres's `DEFAULT_TS_MATCH_SEL`).
  - `pub(crate) struct Estimate { matches: f64, segments: f64, blocks: f64, heap_pages: f64 }` and `estimate(root, rel, view, pred: &PlanPred) -> Estimate`:
    - `matches = rel.tuples × sel(index part)`;
    - `blocks = matches / 64` capped by rows/64;
    - `heap_pages = index_pages_fetched(matches, rel.pages, rel.pages, root)`.
  - The costs below use named constants `C_SEGMENT = 1000 × cpu_operator_cost`, `C_BLOCK = 64 × cpu_operator_cost` and `C_ROW = cpu_index_tuple_cost`, which piece 5 calibrates:
    - row scan: startup `segments × C_SEGMENT`, total `startup + blocks × C_BLOCK + matches × (C_ROW + cpu_tuple_cost) + heap_pages × random_page_cost`;
    - ordered scan: the same total, with startup `segments × C_SEGMENT + blocks × C_BLOCK × min(1, 10/matches)`;
    - count and aggregate: `segments × C_SEGMENT + blocks × C_BLOCK + matches × (1 − rel.allvisfrac) × (cpu_tuple_cost + random_page_cost / tuples per page)`;
    - matcher: `cost_seqscan`'s numbers plus `rel.tuples × width / 8 × cpu_operator_cost`.

- [ ] **Step 1: Write the failing tests:**
  - `selectivity_tracks_df`: over 10,000 rows where `rare` is in 10 rows and `common` in 5,000, EXPLAIN's scan rows for `body ==> 'rare'` are in `[5, 20]` and for `common` in `[2500, 10000]`.
  - `join_order_uses_estimate`: `small JOIN big ON ... WHERE big.body ==> 'rare'` plans the bitbm25 scan as the outer side of a nested loop. With `'common'` it plans a hash join.
  - `count_cheaper_than_scan_plus_agg`: the count path's cost is below the Aggregate-over-scan cost for the same query.
  - `param_query_default_sel`: `body ==> $1` under a generic plan estimates `0.005 × tuples`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS, with every earlier plan test unchanged.
- [ ] **Step 5: Commit.** `git commit -m "pg: selectivity from document frequencies; costs for every path"`

### Task 15: TIN compatibility and durability additions

**Files:**
- Modify: `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`, `pg/t/010_crash.pl`

- [ ] **Step 1: Add:**
  - `030_lead_compat.pl` runs every query pair of a new section: `title ==> q1 AND body ==> q2`, `title ==> q1 OR body ==> q2`, and `NOT (body ==> q)`. Lead has single-column indexes on title and body, and pg_bitbm25 has one `(title, body)` index. The rows are equal, and the top-10 ids are equal up to ties.
  - `010_crash.pl`: a crash during an insert with overflowed values (point `bitbm25-overflow-after-write` with a multi-column row) leaves `verify` passing and every committed row searchable.
- [ ] **Step 2: Run** with `LEAD_PORT` set, then `make installcheck`. Expected: PASS.
- [ ] **Step 3: Commit.** `git commit -m "pg: Lead parity for several predicates; crash test for multi-column overflow"`

### Task 16: README and docs

**Files:**
- Modify: `pg/README.md`, `pg/docs/errors/*.md` (Examples from real output)

- [ ] **Step 1: Write the sections:**
  - **Index shape:** kinds, opclasses, per-field options, rows indexed, and covered columns preventing HOT.
  - **Feature cost and switches:** the spec's three-class table with our switches, `retired`, and the switchover procedure verbatim from spec "Index choice".
  - **TINQL equivalents of tsquery operators:** one table covering `&`, `|`, `!`, `<->`, `<N>`, `:*` and weights → fields.
  - **For agents:** `\set VERBOSITY verbose`, error ids in HINT, EXPLAIN's `Not Pushed Down`, and `bitbm25.planner_warnings`.
  - **Documented differences:** float sum and avg within 4 ulps, the sign of a zero in min/max, and the selectivity over-estimate if fallback (b) is in use.
- [ ] **Step 2: Run** `cargo test -p pg_bitbm25 every_error_id_has_page`. Expected: PASS.
- [ ] **Step 3: Commit.** `git commit -m "pg: README for the index shape, switches and agents"`

## Milestone C: Oracle and gate (open-search-bench, branch `found-gate-0b`)

Tasks 17 and 18 have no dependency on the engine and can be built at any time. Their server tests run once Task 13 has landed.

### Task 17: The SQL oracle

**Files:**
- Create: `bench/sql_oracle.py`, `tests/test_sql_oracle.py`
- Modify: `bench/run.py` (subcommand `sql-oracle`)

**Interfaces:**
- Produces:
  - `make_table(con, name, seed, rows) -> Spec`. The random table has these columns:
    - `id bigint`;
    - `title`, `body` (text from a 300-word lowercase ASCII vocabulary, 10% NULL, 2% `''`);
    - `tags text[]`;
    - `category text` (keyword, and a `COLLATE "C"` copy `category_c`);
    - `n int4`, `big int8`, `price numeric(12,3)`, `huge numeric(1,-100)`, `tiny numeric(2,5)`;
    - `v float8` (NaN, ±Infinity, ±0, NULL), `at timestamptz` (±infinity), `d date`;
    - `flag bool`, `u uuid`, `during tstzrange` (empty, unbounded);
    - `note text` (uncovered).
    The index is `bitbm25 (title, body, category bitbm25_keyword_ops, category_c bitbm25_keyword_ops, n, big, price, huge, tiny, v, at, d, flag, u, during) WITH (tokenizer = 'whitespace')`.
  - `leaf_rows(con, spec, field, query) -> dict[id, (bool|None, float)]`: the independent leaf oracle, in Python.
    - Terms are whitespace-split and lowercase. TINQL is the subset `a b` (AND) and `a OR b`.
    - A NULL field gives `None`; an empty field gives `False`.
    - BM25 uses per-field `N_f` and `avglen_f` over non-NULL rows of the heap, and `df` per field, with the Lucene idf `ln(1 + (N − df + .5)/(df + .5))`, k1 1.2 and b 0.75, summed in f64 and rounded to f32 with numpy.
  - `oracle_sql(stmt: Stmt) -> str`: rewrites each `field ==> 'q'` into `l<i>.m` and joins a temp table `l<i>(id, m bool, s float8)` loaded from `leaf_rows`. Score is `coalesce(CASE WHEN l1.m THEN l1.s END, 0) + ...` rounded to real.
  - `random_stmt(rng, spec) -> Stmt`: 1–3 leaves and 0–3 filters from the frozen table (including collations, NULL tests, `IN`, range ops), under AND/OR/NOT, plus a residual on `note` half the time. It asks for one of:
    - top-k by score with column tiebreakers;
    - top-k by columns;
    - `count(*)`;
    - an aggregate with or without one group key.
  - `compare(con, stmt)`:
    - match sets are equal;
    - top-k ids are equal up to score ties (relative 1e-6) and the column order is exact;
    - aggregates are equal, with float sums within 4 ulps.
  - `run(dsn, seeds, rows, concurrent: bool)`. With `concurrent`, a writer thread updates and deletes rows while statements run. Only ids, counts and aggregates are compared then. Scores are compared only at quiescent points: after `VACUUM FULL`, or after inserts with no updates or deletes, so the index's rows equal the heap's.

- [ ] **Step 1: Write the failing tests:**
  - `test_leaf_oracle_matches_bench_oracle` (no server): on a 2,000-doc corpus, `leaf_rows` for an OR query equals `bench.oracle.Oracle.scores` on the matching ids, to f32.
  - `test_three_valued_rewrite` (no server): `NOT (body ==> 'a')` rewrites to `NOT l1.m`, and the SQL text is golden.
  - `test_sql_oracle_against_extension` (server, skipped without the container): 20 seeds × 50 statements on 5,000 rows, all equal; plus 2 seeds with `concurrent=True`.
- [ ] **Step 2: Run** `uv run pytest tests/test_sql_oracle.py -k "not against"`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS. The server test runs after Task 13 against a container built from `found-ext-0b`.
- [ ] **Step 5: Commit.** `git commit -m "SQL oracle: independent leaf scores joined into Postgres's own evaluation"`

### Task 18: The paired A/B gate harness

**Files:**
- Create: `bench/gate.py`, `tests/test_gate.py`
- Modify: `bench/run.py` (`gate` subcommand; `run_workload` returns `latencies_ms`), `bench/engines/postgres.py`, `docker-compose.yml` (`image: bench-paradedb-bitbm25:${BITBM25_REF}-${PARADEDB_TAG}`), `README.md`

**Interfaces:**
- Produces:
  - `bench gate <dataset> --baseline <ref> --candidate <ref> [--pairs 5] [--max-pairs 10] [--workloads all]`.
  - **Images:** it checks each ref out into `/Volumes/ExternalData/tmp-gate-<ref>` (a `git worktree add --detach`) and builds the image from the same Dockerfile and ParadeDB tag, `BITBM25_DIR` naming the worktree. "The same container image" in the spec is read as the same Dockerfile and base digest; only the engine checkout differs. Two Postgres installs can't hold one extension name twice on PG17.
  - **Containers:** one side runs at a time, each on its own named volume with the table and index built once, so the 16 GB machine never runs two servers.
  - **Pairs:** pair i runs baseline then candidate for even i, and the reverse for odd i. Each run is an untimed warm-up and then the timed workloads.
  - `machine_ok(prev_swap) -> (bool, swap)`: `memory_pressure -Q` reports normal (free ≥ 20%), and the used figure of `sysctl vm.swapusage` hasn't grown since the previous run. Otherwise the run is discarded and retried, at most 3 times. Then the gate stops "inconclusive: machine".
  - **Workloads:**
    - today's eight: `top10:or`, `top10:and`, `count:or` and `count:and`, at 1 and 8 clients, on clean and `--churn 0.1` heaps;
    - `two-field:order` and `two-field:other`: candidate index `(title, body)` with title the first 8 tokens of each doc, against baseline single-column indexes on the queried field;
    - `sparse`: a second text column non-NULL in 5% of rows; the candidate index is `(body, extra)` and the baseline index is `(extra)`, queried on `extra`;
    - `steady-insert`: a writer inserting 50 rows/s throughout, so the pending list is non-empty;
    - `cold`: the container restarts and the index's cache directory is removed before the run, and every query opens a new connection.
  - `paired_verdict(base: list[Run], cand: list[Run]) -> Verdict`, per workload:
    - `ratios = cand.qps / base.qps` per pair;
    - the mean, and a 95% bootstrap CI over the pair ratios (10,000 resamples, seeded);
    - `p99_ratio`, the pooled candidate p99 over the pooled baseline p99.
    The verdict is:
    - `pass` if mean ≥ 0.98, CI low > 0.95 and `p99_ratio` ≤ 1.10;
    - `fail` if the CI high < 0.98 or `p99_ratio` > 1.10 with mean < 0.98;
    - `more` (straddling) otherwise, which adds pairs up to `--max-pairs`. Still straddling there is `inconclusive`.
  - `size_build_verdict`: for the one-field, positions-off configuration, index plus cache bytes ≤ 1.02 × baseline, and the paired build-time mean ≤ 1.05. Positions-on size and build time are reported beside pg_search's and don't decide anything.
  - **Report:** a markdown table of every workload's mean, CI, p99 ratio and verdict, written to `results/gate-<stamp>.md` and the per-query latencies to JSONL.

- [ ] **Step 1: Write the failing tests** (no server):
  - `test_verdict_pass`: 5 pairs of ratios `[1.0, 0.99, 1.01, 1.0, 0.995]` with equal p99 give `pass`.
  - `test_verdict_fail_mean`: ratios around 0.9 give `fail`.
  - `test_verdict_straddle_then_inconclusive`: ratios `[1.05, 0.93, 1.04, 0.92, 1.0]` give `more`. Ten such pairs give `inconclusive`.
  - `test_p99_fails`: mean 1.0 and p99 ratio 1.2 give `fail`.
  - `test_machine_check_discards`: with `memory_pressure` and `sysctl` stubbed, a growing swap gives `False`.
  - `test_pair_order_alternates`: pair 0 is (base, cand) and pair 1 is (cand, base).
  - `test_size_build`: 1.03 × size fails; 1.01 passes.
- [ ] **Step 2: Run** `uv run pytest tests/test_gate.py`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Paired A/B gate: alternating runs, bootstrap CI, p99, machine checks"`

### Task 19: Run the gate and set the positions default

Run this only after every earlier task passes, with every other code-running session paused, and one benchmark machine-wide.

- [ ] **Step 1:** Run `uv run bench gate paradedb-wikipedia --baseline <0b branch point on main> --candidate found-ext-0b` with positions on (the default).
- [ ] **Step 2:** If every term workload passes, keep positions on. If any fails on qps or p99, set the default `positions = false` in `options.rs`, run again, and write what positions cost (gate terms, positions-on size and build beside pg_search's) in `pg/README.md`.
- [ ] **Step 3:** Any other `fail` or `inconclusive` goes to the user with the report. Never weaken the gate's numbers.
- [ ] **Step 4:** Run `uv run bench sql-oracle` (Task 17) once more on the final build. Expected: all equal.
- [ ] **Step 5: Commit** the report under open-search-bench `results/` and the README ratios: `git commit -m "Gate: foundation extension against the pre-foundation baseline"`.
