# Execution and scale (piece 5) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** pg_bitbm25 scales like its competitors without losing exactness: per-piece instruction
gates and the decisive per-wave wall-clock gate; `EXPLAIN (ANALYZE)` engine counters; heap
fetches through read streams and covered columns returned from the index; `LIMIT` hints below
foreign-key joins; prewarm; cheap pending lists under steady inserts; maintenance options;
parallel scans and builds; partitioned tables with per-partition or global statistics; segments
clustered by a key (`partition_by`); calibrated costs; packages.

**Architecture:**
- *Engine (`src/`).* Accessors only, no format change: counters per block
  (`Search::with_counters`), a cursor's buffered hits, a sized first refill (`cursor_from`), row
  locations and covered values of yielded rows (`with_locations`, `Cursor::values`), per-segment
  key bounds (`Segment::column_bounds`) and segment skipping on the general path.
- *Extension (`pg/`).* New `scale.rs` (GUCs, `prewarm`) and `scale_tests.rs`; the rest are edits to
  0b's planner hook, executor, build and VACUUM: a read stream and a hit queue in `exec.rs`, an
  index-only `custom_scan_tlist`, partial paths with a DSM/DSA shared state, a `ParallelContext`
  build, child planning and a `(tableoid, ctid)` score binding for partitions, and range-routed
  builds, flushes and merges for `partition_by`.
- *open-search-bench.* A native wave-gate driver, the write benchmark, the cost calibration job.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates; Python 3.12 through
`uv run` (numpy is already a dependency; no scipy); Perl TAP.

**Spec:** `docs/superpowers/specs/2026-12-04-execution-scale-design.md` (revision 6, in the
`specs-wave34` worktree). Read it whole before any task; section names in quotes below are its
sections. Also read the foundation's "Gates" (`2026-12-03-parity-foundation-design.md`), the wave-3
plans `2026-12-04-query-shape.md` (rulings 2, 4, 7, 26 and Task 22) and `2026-12-04-functions.md`
(part B), and the ledgers named in "Interfaces assumed". Where code and spec differ, the code wins
for names.

## The parts, and why five

| Part | Holds | Starts | Ships behind | Ends with |
|---|---|---|---|---|
| **G** gates | native wave-gate driver, the wave-3 wall-clock gate | now (open-search-bench only) | nothing to switch | `bench/reports/wave-3.md` |
| **A** one backend | engine counters and cursor accessors; EXPLAIN counters; read streams; index-only output; `LIMIT` hint below joins; pending delta; prewarm | wave 4 (Query shape and Functions B merged) | `enable_read_stream`, `enable_index_only`, `enable_join_limit_hint`, `enable_pending_reuse`, all registered off until D6 | engine + extension instruction gate, review |
| **B** parallelism | maintenance options; `PARALLEL SAFE` markers; parallel row and matcher scans; parallel build | A merged | `bitbm25.max_parallel_workers` (0 until D6), Postgres's `max_parallel_maintenance_workers`; the markers behind R36 if they cost planning | gate (one under a postmaster), TAP 040, review |
| **C** partitions | partitioned tables and their scores; global statistics; `partition_by` (engine bounds, storage, routing, pruning) | B merged | per-partition statistics by default; `partition_by` is opt-in | gate, SQL oracle, Lead, review |
| **D** operations | concurrent builds and a subscriber; write benchmark (and background merge if it calls for it); cost calibration; packaging; the wave-4 gate and every switch's default | C merged | — | `bench/reports/wave-4.md`, final review |

Why: G touches only open-search-bench and is needed a wave earlier (the wave-3 gate is this
piece's, spec §1). A is the single-backend work around `exec.rs`'s fetch loop and the engine
accessors; B reads A's counters, hit queue and `custom_scan_tlist`. B (DSM, workers) and C
(planner rewrites, a storage option) are each about seven tasks with different failure modes, so
each gets its own reviewer gate; C's parallel-build routing and "no partial paths" rules extend B.
Calibration (D4) needs every path of A–C to exist, and the switch defaults need the wave-4
wall-clock run. Every part is shippable on its own: new behaviour is opt-in, switched off until
D6 judges it, or a former error now answered. Parts merge into the wave branch `wave4`, which
merges to `main` only after D6's wave gate (spec §1: "before any wave's branch merges to `main`").

## Global Constraints

- **Branches and worktrees.** bitbm25: `wave4`, cut from `main` once Query shape and Functions part B
  have merged ("W3"); `piece-es-a`, `piece-es-b`, `piece-es-c`, `piece-es-d`, each cut from `wave4`
  after the previous part merged into it, all in `/Volumes/ExternalData/repos/bitbm25-es` (`git
  worktree add`; a part switches branches there). `wave4` merges to `main` after D6. open-search-bench: `es-bench` in `/Volumes/ExternalData/repos/open-search-bench-es`,
  cut from the commit holding wave 3's merged bench branches (`qs-bench`, `fn-bench`); Part G
  starts it. Never commit to `main` of either repository; never push.
- **Environment.** Every command line starts with
  `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-es PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5;`
  (tool calls keep no shell state). `pgrx-es` is an APFS clone (`/bin/cp -cR`) of a pgrx home no
  session uses (ask the parent which), with `base_port = 29500`, `base_testing_port = 33500` in its
  `config.toml` (servers 29517/29518, tests 33517/33518). Use `/bin/rm`, `/bin/mv`, `/bin/cp`,
  `/bin/ls`, `/bin/df`. Everything stays on `/Volumes/ExternalData`. Download nothing.
- **Machine.** 16 GB, falls over under swap: at most three code-running sessions machine-wide; one
  cargo build or `cargo pgrx test` at a time here; `memory_pressure | tail -1` before heavy steps;
  test tables ≤ 50k rows (parallel tests ≤ 30k), engine corpora ≤ 250k docs. Gates and benchmarks
  run only on the parent's go; wall-clock runs take `/Volumes/ExternalData/bench.lock` and use the
  release Postgres (`/Volumes/ExternalData/XDG/pg-bench/18.7`, port 28900) with every other
  code-running session paused and `shared_buffers = 1GB`.
- **Where a test can run.** A `#[pg_test]` runs inside one transaction: no `VACUUM`, no committed
  concurrency, and rows it inserted are never all-visible. Flushes and merges in pg tests go through
  `pending::flush_all` and `vacuum::cleanup` directly (the helper `scale_tests::cleanup(index)`, as
  `vacuum_tests.rs` calls `bulk_delete`); anything that needs the visibility map, `VACUUM` proper or
  another session goes to TAP (`t/040`–`t/046`) or an isolation spec. Parallel builds need
  `ALTER TABLE .. SET (parallel_workers = n)` (small test tables fall under
  `min_parallel_table_scan_size`, so `plan_create_index_workers` would give 0) and
  `maintenance_work_mem ≥ 32 MB × (n + 1)`, and every such test asserts `build::WORKERS_LAUNCHED`.
- **Test commands.** Engine: `cargo test --test execution_scale`, `cargo test --lib <filter>`.
  Extension: `cd pg && cargo pgrx test pg18 <name>`, then `pg17`; TAP and isolation:
  `PGPORT=29518 ./check.sh 18`, `PGPORT=29517 ./check.sh 17`. Python: `uv run --quiet pytest tests/<file>`.
- **File ownership** (spec "File ownership (wave 4)"; this piece is alone in wave 4): `pg/src/build.rs`,
  `scan/exec.rs`, `scan/plan.rs`, `scan/cost.rs`, `scan/matcher.rs`, `pending.rs`, `vacuum.rs`,
  `cache.rs`, `options.rs`, `descriptor.rs`, `am.rs`, `scale.rs` (new; one `mod` line and one
  `scale::register_gucs()` call in `lib.rs`), `scale_tests.rs` (new), `t/040`–`t/046` (new),
  `packaging/` (new); in `sql.rs` the parallel markers, `score_bound_part` and the `_part` twins;
  `view.rs`, `scan/count.rs`, `scan/agg.rs`, `scan/mod.rs`, `scan/shape.rs` (marker only); in `src/`
  the accessors named in each engine task, `segment_keep`'s arms and `search_tree`; open-search-bench
  `bench/gate.py` (`_con`, `_setup`, `_size_build` parameters, G1), `bench/functions.py` and
  `bench/qs_det.py` (`WAVE_SETUP`, `WAVE_WORKLOADS`, G1), `bench/wave.py`, `bench/cloud/setup.sh`, `bench/calibrate.py`,
  `bench/writes.py`, `bench/scale.py`, `bench/reports/`. Named additions outside that list (each a
  ruling): `page/manifest.rs` (R13, C6), `bench/det/pidinstr.c` and `bench/det/backend_ab.py` (B2),
  `inspect.rs`'s `index_info` (R18), `scan/multi_exec.rs`
  counters (A4), `src/column.rs` (C4: bounds, computed lazily), Functions' bound-call markers and `_part` twins (B2, C2), `diag.rs` (`ENGINE_IDS`
  rows), `src/value.rs` (`Value::pg_cmp`, R30), `pg/specs/index_only.spec`, error and function pages,
  `docs/llms.txt`, `docs/functions/internal.md`, `pg/README.md`, `bench/sql_oracle.py`,
  `t/030_lead_compat.pl`, `t/032_lead_shapes.pl`. Existing tests this piece turns around are named
  in the task that turns them.
- **Contract.** `pg/` calls only the engine's public API; a missing capability is added in `src/` by
  this piece's engine tasks.
- **Postgres conventions over TIN, Lead and pg_search fidelity.** Where we differ (option units,
  ties across partitions, NaN's payload), the docs page says so.
- **No silent wrong results** (the user's rule). Every fallback is exact or loudly refused: an
  error id, an EXPLAIN line or a counter. Rows and scores of every parallel, partitioned, clustered,
  index-only, read-stream or pending-delta plan equal the serial, unpartitioned, unclustered,
  heap-fetching, single-pending-segment plan bit for bit; order only up to ties on the query's
  sort keys where Gather Merge or Merge Append combines, and exactly with a unique tie-break key
  (spec "Exactness"). Per-partition statistics: each partition's scores equal its own index's.
- **Speed.** Anything that can cost the default path goes behind a switch or an opt-in option
  (spec "Feature class and switches"); every default must pass the per-wave gate, and one that
  doesn't ships off with its cost in the README. Per-part instruction gates (R1): queries ≤ 1.005,
  builds ≤ 1.03, planning of untouched queries ≤ 1.005; the spec's noise rule.
- **Bounded memory** (spec anti-goal): read-ahead ≤ `effective_io_concurrency` hits and never past
  the cursor's buffered hits; DSM chunk fixed (counters, part counter, a 1 kB threshold buffer,
  DSA pointers); the DSA's variable data = the leader's encoded descriptor + manifest entries +
  statistics bytes + the evaluated values + pending bytes (≤ `bitbm25.parallel_pending_bytes`); a parallel ordered participant holds one cursor per claimed
  part; pending delta ≤ two pending segments; `partition_by` sample 30,000 keys; parallel build
  `maintenance_work_mem / participants`, at least 32 MB each (Postgres's rule).
- **Bounded, interruptible loops; checked conversions.** Every planner or executor loop over
  user-sized input (partitions, manifest entries, pending entries, boundary samples, prewarm reads,
  build files, FK lists) is bounded and calls `check_for_interrupts` (or the engine's interrupt) at
  least every 4,096 iterations or 1 MB read. No `as u16`/`as u32` on a count or index that can
  exceed the type: `u16::try_from(..)` with a loud error.
- **Privacy.** Row-level security and column privileges are never bypassed by counters, prewarm,
  partition statistics or `partition_by` boundaries; they follow `pg_stats`' rule as 0b's
  `cost::stats_visible` encodes it (R18, R19, R20).
- **Goal.** Beat ParadeDB pg_search and PlanetScale TIN on almost every metric; every added
  workload is reported against pg_search where it has the feature.
- **Diagnostics.** Every refusal goes through `diag::Diag` (pg) or `crate::refused` (engine): a
  stable id, a real SQLSTATE, a HINT ending `See bitbm25 error <id>.`, a page
  `pg/docs/errors/<id>.md` with 0b's sections, a row in `inspect.rs`'s `ERROR_PAGES` and a line in
  `docs/llms.txt`; a new engine id gets its `ENGINE_IDS` row. New SQL functions get a page in
  `docs/functions/` (internal ones a line in `internal.md`) and an `llms.txt` line
  (`every_function_has_page`).
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-04-execution-scale/progress.md` in the bitbm25 worktree:
  each task's commit, rulings, every interface found different, every gate number.

## Interfaces assumed from waves 2 and 3

Written against `wave2` = `ed045fb` (`/Volumes/ExternalData/repos/bitbm25-w2`), `piece-query-shape`
at `9d67228` (Tasks 1–13 built; its plan for the rest), `piece-functions` part A `c62a285` (its plan
for part B). Task A0 (and B0, C0, D0 for later merges) checks each name against `main` and ledgers
`Ruling (refresh): <assumed> is <actual>`; a missing capability stops the task and goes to the parent.

1. **0b extension (in `wave2`).**
   - `build.rs`: `build(heap, &PgRelation, *mut IndexInfo, Descriptor) -> (f64, u64)`; private
     `State`, `callback`, `build_scan(heap, index, info, progress, cb, state)`, `prepass`,
     `merge_files(&State, budget) -> Vec<(PathBuf, Segment)>` (loops `merge_plan(.., 0.2)` until
     empty: one segment), `publish(&PgRelation, &PathBuf, &Segment)`; `scratch_dir(tablespace) ->
     TempDir`; statics `CUTS`, `FILES`, `SIZING_PASSES`, `TEST_PREPASS_ROWS`.
   - `am.rs`: `bitbm25_handler` leaves `amcanbuildparallel` and `ambuildphasename` unset,
     `amcanparallel = false`; `open_bitbm25_index(oid) -> PgRelation`.
   - `vacuum.rs`: `bulk_delete` (flush, exclusions, one swap), `cleanup` (flush, `merge_all`,
     recycle), private `merge_all(&PgRelation)` over `merge_plan(&stats, dead_percent_threshold)`,
     `merge(index, desc, parts, budget)`, `budget()`.
   - `view.rs`: `View { generation, incarnation, options, entries: Vec<SegmentEntry>, parts,
     pending: Option<Segment>, pending_at: (PendingPos, PendingPos), desc }`, `open_view`,
     `segment_parts`, the per-backend `PENDING` cache keyed by `(head, tail)`, `PENDING_BUILDS`.
   - `pending.rs`: `read_pending(&PgRelation, &PendingRef) -> Vec<(u64, SchemaId, OwnedRow)>`,
     `flush_all(&PgRelation, &StructureGuard)` (one segment), `maybe_flush`.
   - `cache.rs`: `ensure`, `seed`, `remove(rel, incarnation, chain_id, crc)`, `index_dir`,
     `segment_path`, `sweep`. `inject.rs`: `injection_point(&CStr)` (attached from TAP and isolation
     specs through the `injection_points` extension, `wait` included). `testing.rs`: `open_named`,
     `manifest_of`, `meta_of`.
   - `descriptor.rs`: `VERSION = 4`; `BaseDescriptor { fields, columns, json_columns, order_option,
     tuning, indexes_every_row, json }` and its `fingerprint()` over `encode`; `Descriptor { base,
     order_field, paths }` with `encode`/`decode` (refuses another version and trailing bytes);
     `read_descriptor`, `engine_schema_of`, `fresh`, `publish(&PgRelation, &StructureGuard, &Descriptor)`,
     `extend(&PgRelation, &[PathDesc]) -> Arc<Descriptor>`, test static `PUBLISHES`.
   - `options.rs`: `IndexOptions { params, tuning, max_mutable_segment_size, dead_percent_threshold,
     order_field, positions, gaps }`; `REFUSED = [score_stop_words, initial_segment_count,
     target_segment_count, max_merged_segment_size]` as refused string options (Functions B lifts
     `score_stop_words`); `Raw` layout; `retired` registered with `ShareUpdateExclusiveLock`;
     `is_retired`, `flush_bytes`, `from_relation`.
   - `page/manifest.rs`: `SegmentEntry { chain, rows, format_version, exclusion, excluded,
     exclusion_crc, header_crc, pages }`, `read_manifest(&PgRelation, &Meta)`, private
     `encode`/`decode` of the manifest, `structure_lock`, `swap`, `Delta` (`AddSegment { seg,
     flushed, claims }` adds one segment and moves the pending head in one swap).
     `page/meta.rs`: `Meta.generation`, `PendingRef { head, tail, rows, bytes }`.
   - `scan/plan.rs`: `Mode { Row, Matcher }` (+ Query shape's `Multi`), `Private { index, mode,
     keys, key_names, k, scores, scan_key, agg_note, tree }` with `encode`/`decode`;
     `set_rel_pathlist` (`pub(crate)`; returns unless `RTE_RELATION` and `RELOPT_BASEREL`; raises for `rte->inh`;
     clears `pathlist` and `partial_pathlist`), `filter_only_paths`, `add_path`, `is_score_of`,
     `supported_pathkeys` (walks `ec_members` only), `limit_hint` (`BMS_SINGLETON` of
     `all_baserels`), `bind_scores`, `check_built_with`, `plan_custom_path`, `create_state`
     (`TTSOpsBufferHeapTuple`), `explain`, `NEXT_KEY`.
   - `scan/exec.rs`: `EXEC_METHODS` (DSM and shutdown callbacks `None`), `ScanState`, private
     `Mode { Ordered(Cursor), Sorted(..), Matcher(..) }` (+ `Multi`), `HostThreshold`, `Inner`
     (`fetch`, `threshold`, `accepted`, `last`, `above`, `values`, …), `SCANS`, `nearest`, `start`
     (`bounded` only for column keys), `next` (`index_fetch_tuple` per row), `exec` (raises the
     threshold after `ExecScan`'s quals), `recheck`, `score_bound`, `leaf`, `engine_pred`, `plain`.
   - `scan/cost.rs`: `Estimate { matches, segments, heap_pages, postings, posting_blocks }`,
     `c_segment()` (1000 × `cpu_operator_cost`), `c_block()` (64 ×), `c_row()`
     (`cpu_index_tuple_cost`), `row_scan`, `count`, `matcher`, private `stats_visible`.
   - `scan/count.rs`: `HeapVisibility`, `read_vm`, the generation re-read after a count.
   - `scan/agg.rs` (Covering): private `datum_of(ty, &Value)` and `value_datum`.
   - `scan/mod.rs`: `cached`, `bitbm25_function(name, args, need_usage)`, `score_function`,
     `score_bound_function`, `leaf_function`.
   - `sql.rs`: `bitbm25_match`, `bitbm25_match_array`, `score`, `score_bound`, `leaf` all
     `parallel_unsafe`; `cache_bytes` `REVOKE`d from `PUBLIC`.
   - `lib.rs`: `_PG_init` defines every GUC, then `MarkGUCPrefixReserved("bitbm25")`.
   - Covering's second merge (wide-numeric adoption, review fixes) lands before W3: if a covered
     column can now hold `Value::WideNumeric`, A6's index-only output takes it (A0 checks).
2. **Engine (0a + wave 2).** `Search::{new, in_schema, with_stats, stats, order, cursor, bounded,
   count, aggregate, for_each, interrupt}`, `SharedThreshold`, `SortTuple { keys, id }` with
   `to_bytes`/`from_bytes`, `SortValue`, `CollectionStats::{add, to_bytes, from_bytes}`,
   `merge_plan`, `SegmentStats::new`, `Merge::{in_schema, memory, scratch, interrupt, write_to}`,
   `Segment::{open, from_bytes, info, rows, id}`, `Builder::{write_to, finish, memory_bytes}`,
   `Cursor::{tuple, leaves}` (a plain cursor starts at `k = 0` → 10 and doubles; `by_tuple` cursors
   grow ×8 unbounded), private `search_tree` (passes `keep: None`), `scan::segment_keep` (a `Cmp`
   arm only), `ColumnData::range()` (`None` with any NULL), `ColumnData::value(row)`, `Filter`,
   `diagnostic`.
3. **Functions part A (`c62a285`).** `functions::require_select(&PgRelation, &[i16])`;
   `inspect.rs` (`index_info`, `cache_bytes`, `ERROR_PAGES`, `explain_error_pages`);
   `functions_tests.rs::every_function_has_page`; `docs/functions/`, `internal.md`, `llms.txt`;
   `Diag::notice`; `highlight_bound` and the snippet `_bound` twins already `PARALLEL SAFE`.
4. **Functions part B (planned).** `score(tid, dense_ratio, k1, b, term_add, term_replace)`;
   `score_variant_bound(tid, int8, int4)`, `max_score(tid)`, `max_score_bound(tid, int8)`,
   `explain_score(tid)`, `explain_score_bound(tid, int8, int4)`, all `STABLE PARALLEL UNSAFE`;
   `Private.variants: Vec<Variant>`; the per-row variant store beside `above`; `max_score`
   computed once per execution; `bind_scores` replacing arguments; `is_score_of` accepting them.
5. **Query shape (planned; Tasks 14–22).** `scan/shape.rs`: `match_bound` (two overloads,
   `parallel_safe` per its plan), `bind_matches`; `scan/multi.rs`, `scan/multi_exec.rs`
   (`MULTI_PATH_METHODS`, `Merge`); `plan::Mode::Multi = 2`, `Private.multi`; `exec::Mode::Multi`;
   `Inner.view: Option<View>` reused across rescans and `VIEW_OPENS`; parameterized paths
   (`param_info`); `pred::build(.., extra)`; `cost::c_probe()` and `C_PROBE`; `LAST_PATHS`;
   `Batches::new(heap, estate, sources: Vec<BatchSource>, contributions)`; `bench/det/ab.py`'s
   `STDIN=` (commit `1594cb9`); open-search-bench `bench/qs_det.py` (`setup`, `sql`, `check`).
6. **open-search-bench.** `bench/gate.py` (`wave2-bench`): `paired_verdict`, `bca_ci`,
   `machine_ok`, `pair_order`, `_setup`, `_timed`, `_steady`, `_cold`, `JUDGED`, `PREPARE`,
   `MEASURED`, docker sides; `bench/functions.py` (`OURS`, `PG_SEARCH`, `timed`); `bench/sql_oracle.py`
   (Query shape's version). The Functions A15 gate script `/Volumes/ExternalData/gate-fn/gate.sh` and
   `engine-reps.sh` are the procedure templates.

## Rulings (where this plan pins or departs from the spec)

1. **Gate thresholds.** Queries ≤ 1.005 (the spec's, stricter than the parent's 1.010), builds
   ≤ 1.03 (the parent's, stricter than the spec's 1.05), planning of untouched queries ≤ 1.005.
   Noise rule (spec §1): a side whose runs spread more than 0.5% reruns to ten pairs; still spread,
   or a median past the threshold by less than the spread, is "inconclusive" and goes to the user.
   Every part's gate judges against W3, the wave's branch point (spec §1), never against the previous
   part, so four parts can't compound past the threshold.
2. **The per-piece gate is `bench/det`**, not the spec's `scripts/engine-instr.py --bench-v2` and
   `bench/gate.py --instr`, which wave 3 never built: engine binaries under `ab.py` with
   `REPS=60` and the segment open subtracted (each workload billions of instructions), and the
   extension in `postgres --single` under `STDIN=` with each workload's own first statement
   subtracted (Query shape ruling 2, its Task 22). No Linux host exists for `perf stat`. Cost if
   wrong: none (fixed seeds are tighter than the spec's medians).
3. **Switch defaults.** Every new switch is registered **off** (and `max_parallel_workers` 0) until
   D6 sets its default, so no part merges an unjudged default. A part's instruction gate judges two
   configurations: every switch off (the code's presence), which must pass, and every switch on,
   which is recorded. D6 turns a switch on when the wave gate's judged set passes with it and its
   own workload gains (wall clock sees cold reads and I/O waits that instructions can't). A switch
   whose "on" failed the instruction gate (> 1.005) ships off unless the user chooses otherwise (open
   item 5). Exempt: `bitbm25.enable_parallel_build`, registered on because the spec makes parallel
   builds Postgres's default (`max_parallel_maintenance_workers`); it is the off mechanism if D6's
   size/build check fails them.
4. **The wave gate runs natively** (the parent's direction): release builds of each side started in
   turn on port 28900 under `bench.lock`, marked "laptop"; the spec's container image is for a
   dedicated host (`bench/cloud/setup.sh`, written in G1, not run). pg_search rows need ParadeDB,
   which only runs in Docker here: open item 1.
5. **Part order** as in the table above.
6. **Scores cross processes through the scan's projection.** In a parallel plan the bound calls go
   into `rel->reltarget` (single-relation queries only, spec §3) and are evaluated by the scan
   node's projection in the participant, where `SCANS` holds that participant's scan; Postgres's
   setrefs turn every upper reference into a Var of the Gather's output. That holds only where the
   call survives into the scan/join target. `make_group_input_target` flattens every column that is
   not a grouping key, `make_window_input_target` every column that is not a window partition or
   order key, and `make_sort_input_target` postpones volatile, set-returning or expensive columns
   above the sort; each would leave the call to run above Gather, in the leader. So a relation with
   bound calls gets no partial paths when the query has aggregates, `GROUP BY`, grouping sets,
   `HAVING` or window functions, or when a target entry holding a bound call is volatile,
   set-returning or costs more than 10 × `cpu_operator_cost` (B2). The spec's
   `custom_scan_tlist` and virtual slot are needed only for index-only output (A6), where the scan
   fills the bound values itself. Same effect, less code; a call evaluated anywhere else still
   raises 0b's `score-unbound`.
7. **No upgrade script.** `0.1.0` has never been released (no `pg_bitbm25--*--*.sql` exists);
   packaging (D5) releases it as the first version. An installed development build keeps
   `PARALLEL UNSAFE` markers until `DROP EXTENSION`/`CREATE EXTENSION`, which only means serial
   plans; a missing `score_bound_part` makes partitioned scores raise `query-unsupported` naming the
   reinstall. Cost if wrong: none for correctness.
8. **Index-only output takes `score_bound` only.** A relation whose plan holds Functions' bound
   calls (`score_variant_bound`, `explain_score_bound`, `max_score_bound`) fetches the heap: those
   are computed from the row, which the virtual slot can't give back.
9. **The generation is re-read once per batch of visibility bits**, not once per row: the scan
   reads the all-visible bits of its queued hits, then `meta.generation`; equal to its view's, every
   bit read before it is safe (VACUUM publishes exclusions before it sets a bit). This keeps the
   spec's order (bit, then generation) at one metapage read per batch.
10. **Locations, not a forced general path, give `Cursor::values`.** `Search::with_locations()`
    makes both the one-leaf path and `rank_tree` record each row that enters a top-k (an
    `Option` branch at insertion, as `truths` does); `for_each_at` does the same for unscored
    scans. Off, nothing changes. (Query shape's ruling 7 forced the general path; here the
    default and index-only paths stay on the fast one.)
11. **EXPLAIN lines added:** `Output From Index: <cols>` (planned index-only), `Join Limit Hint: k`,
    the counters (A4), `Heap Fetches`, `Partition Statistics: global` (under `ANALYZE`),
    `Engine Counters: hidden (row-level security)`, `Worker Engine Counters: not collected`.
12. **Pending delta = one base and one growing delta.** The base is built once per generation; each
    later scan whose tail moved rebuilds only the delta, from the base's tail to the current one;
    when the delta's rows exceed the base's, the base is rebuilt from all entries (amortized O(1)
    per row). Two parts at most.
13. **Workers read the leader's view from the query's DSA area.** `page/manifest.rs` gains
    `entries_to_bytes(&[SegmentEntry]) -> Vec<u8>` and `entries_from_bytes(&[u8]) -> Vec<SegmentEntry>`
    (the manifest's own entry encoding); `view::open_entries` opens exactly those. Variable data
    (entries, statistics, pending bytes) lives in `estate->es_query_dsa`, sized by what it holds,
    not by an estimate made before anything is built; the fixed DSM chunk holds counters, the part
    counter, the threshold buffer and DSA pointers. Partial paths are never parameterized and the
    snapshot is the query's, so `ReInitializeDSMCustomScan` (which Postgres runs before the leader's
    own rescan) keeps the view (descriptor, entries, pending part) and resets the part counter, the
    threshold (counters keep summing); only initplan parameters can change a query text across a
    Gather's rescans, so it recomputes the statistics when the evaluated values changed. The pending list is one part in the DSA whatever A8's cache holds: bytes built by the
    leader from the entries between its view's head and tail, or that range for the claimant.
14. **`max_score` stays serial** (no partial paths for a relation whose query uses it) and is
    refused over a partitioned parent (`query-unsupported`): it is a whole-relation computation each
    participant would repeat, and under per-partition statistics a max across partitions compares
    scores of different collections.
15. **The parallel build's results area is the scratch directory.** Participants name files
    `p<participant>-<n>.seg`; the leader lists the directory after `WaitForParallelWorkersToFinish`
    (any worker error aborts the build first). Per-participant counters (rows, heap tuples) and the
    restart flag live in the DSM.
16. **A worker that meets an undiscovered jsonb path sets the restart flag and skips every later
    row** (the callback returns at once; other participants see the flag and do the same), since a
    parallel worker can't publish a descriptor; the leader then restarts serially (spec §2).
17. **Descriptor version 5 only for `partition_by` indexes.** `BaseDescriptor::encode` appends the
    `partition_by` column list only when it is non-empty, and `Descriptor::encode` writes version 5
    (with the cuts and range count after the paths) only then; version-4 descriptors decode as
    today. Every existing index keeps its bytes and fingerprint, so pending entries and
    `check_built_with` never see a change. Test `descriptor_v4_unchanged` pins it.
18. **`index_info` reports ranges by `pg_stats`' rule.** Rows per range always (counts, like
    `reltuples`); the cut values only for a caller who may see the key columns' statistics
    (`cost::may_see_stats`, `stats_visible`'s rule): they come from rows.
19. **Engine counters follow `stats_visible`'s rule** (`cost::may_see_stats`). Under `EXPLAIN ANALYZE` a caller who may not see the
    scan's statistics (row-level security on, or no `SELECT` on a column the tree reads) gets
    `Engine Counters: hidden (row-level security)` instead of the row and block counters; heap
    counters (`Heap Fetches`, `Heap Pages`) show as Postgres's own do.
20. **`prewarm` privileges are `cache_bytes`' (Functions A12):** `EXECUTE` revoked from `PUBLIC`, and
    `require_select` over every key column. `VOLATILE PARALLEL UNSAFE`.
21. **`initial_segment_count` stays refused**, its HINT naming `target_segment_count` (which sets the
    build's segment count too); one name per setting is Postgres's way.
22. **Option units follow Postgres.** `target_segment_count` int 1–4096, default −1 (unset);
    `max_merged_segment_size` int in kB (`gin_pending_list_limit`'s convention: its default −1 lies
    outside its range, meaning unset), 64–`INT_MAX`, default −1; both `ShareUpdateExclusiveLock`, outside the descriptor. The spec and TIN give
    bytes, and 0b's `max_mutable_segment_size` is bytes, but an int reloption in bytes stops at 2 GB,
    below the segments a merge should be allowed to write; the docs map TIN's bytes by /1024.
23. **NNLS by subset enumeration** with `numpy.linalg.lstsq` over the ≤ 5 columns of each path's
    fit (numpy is a dependency, scipy isn't).
24. **Packaging smoke-tests what this Mac can run** (`cargo pgrx package` for 17 and 18 on arm64
    macOS, installed into fresh clusters); the Linux, x86-64 and Docker artifacts run in a CI
    workflow written here and run after the user pushes (open item 3).
25. **`ScanCounters.searches`** (ranked passes: a cursor's refills, 1 for a count) is added to the
    spec's counters: the join test's "one search" reads it; EXPLAIN shows `Searches`.
26. **Builds end with T segments.** With `target_segment_count = T`, every participant also cuts a
    file each `ceil(estimated tuples / T / participants)` rows (`table_relation_estimate_size`, the
    planner's estimate), so a build makes at least about T files; the files are then dealt into T
    groups of consecutive files with equal total rows (± one file), each merged to one segment. An
    estimate far too high can still leave fewer files than T: one segment per file, recorded in the
    build NOTICE. `merge_all` skips a group whose merge would leave fewer than T segments.
27. **`max_merged_segment_size` bounds inputs.** A merge group whose inputs' bytes sum past the cap is
    split into consecutive sub-groups under it; a single input larger than the cap stays alone.
28. **The FK test reads `pg_constraint`.** `ForeignKeyOptInfo` has no constraint oid, so the hint
    matches it to `RelationGetFKeyList(con_rel)`'s entry with the same relations and keys and reads
    `convalidated` and `condeferrable` from the `CONSTROID` syscache (and `conenforced` on 18).
29. **`partition_statistics = global` applies to declarative partitioning.** Over a traditional
    inheritance parent it raises `query-unsupported` ("global partition statistics over an
    inheritance parent"): such children have no partitioned index to sum over. Global statistics
    are read at execution start (a cached plan follows `SET`); planning uses the GUC only to
    withhold partial paths. Per-execution cache: keyed by `(es_query_cxt, top parent oid, the
    sorted (field, term) set the predicate scores)`, so two searches of one parent in a statement and
    a rescan with a new query text each get their own sums; freed by a reset callback on
    `es_query_cxt`.
30. **Range routing compares with the engine's Postgres order:** `Value::pg_cmp(&self, &Value) ->
    Option<Ordering>` (public wrapper of the crate-private `pg_cmp`), valid for every `partition_by`
    kind (keyword only under `C`/`POSIX`, NaN greatest).
31. **Multi-column `partition_by` groups merges by the first column**: a segment's merge group is
    the set of adjacent ranges whose cuts' first values cover its first column's bounds (spec
    "Left to the builder"); results are exact whatever the grouping.
32. **`parallel-build-restarted` is logged with `pgrx::log!`** as `bitbm25 parallel-build-restarted:
    <paths>`; its page says it is informational.
33. **`bitbm25.max_parallel_workers` is int −1..1024**, −1 meaning "Postgres's
    `max_parallel_workers_per_gather`"; registered 0 (off) until D6 sets −1 if the 8-client
    workloads pass with it.
34. **The section-7 nested loop needs no cost change in Part A**: 0b's ordered path already has
    startup = search and run = heap fetches, so `get_cheapest_fractional_path` prefers it for a small
    `LIMIT`; D4 refits the constants and its plan-choice tests keep that true.
35. **Index-only keyword datums are built from the stored bytes** (`cstring_to_text_with_len`), never
    through `String::from_utf8_lossy` as `agg.rs`'s aggregate path does: a `SQL_ASCII` database can
    hold bytes that aren't UTF-8, and a lossy copy would differ from the heap.
36. **The `PARALLEL SAFE` markers are judged at Postgres's default settings.** They change planning
    for every `==>` query once `max_parallel_workers_per_gather > 0` (`parallelModeOK`, the hazard
    walk, `consider_parallel`, partial paths of joined relations), which `postgres --single` and the
    workers-0 gates can't see. B2 counts planning instructions in a backend under a postmaster at the
    default 2. Over 1.005, B2 stops and the choice goes to the user (open item 4).
37. **Partition children are planned only under a table parent.** A child is planned when its top
    parent's RTE is `RTE_RELATION` (a partitioned table or an inheritance parent, where each table
    appears once). Flattened `UNION ALL` arms are member relations too, but one table can stand in two
    arms, where `(K, tableoid)` can't tell the scans apart; they keep W3's behaviour (`==>` there
    raises `operator-without-index`; the docs page gives the `OFFSET 0` rewrite).
38. **`bitbm25.background_merge` is `Suset`**, not the spec's execution class: its worker connects as
    the index's owner (merging needs ownership, as VACUUM), so letting any role trigger it would let
    that role spend the owner's maintenance work. Its default comes from D2's write benchmark rerun
    with it on (D3), not from `bench/wave.py`.
39. **G2 gates the wave-3 merge candidate** when the parent has a branch holding Query shape and
    Functions B before it merges to `main` (spec §1); if wave 3 has already merged, G2 gates `main`
    right after and the ledger says so (the merge order is the parent's).


## Open for the user

1. **pg_search rows of the wave gates.** ParadeDB runs only in Docker here (an 8 GB VM; the
   laptop went down under such loads). *Recommendation:* start Docker once, for the wave-4 report's
   pg_search rows only (`bench/wave.py --pg-search-docker`), after the judged runs, with other
   sessions paused; the wave-3 report marks them "not run".
2. **A dedicated Linux host for the wave gate.** The spec prefers one; none exists, so runs are
   marked "laptop". *Recommendation:* not now; `bench/cloud/setup.sh` is ready if one appears.
3. **CI for the packages.** The x86-64, Linux, PGDG and Docker smoke tests need a CI host, which
   means pushing. *Recommendation:* GitHub Actions on push, with the workflow D5 writes; publishing
   to PGDG, Homebrew, PGXN and Docker Hub stays the user's release step.

4. **If the `PARALLEL SAFE` markers cost more than 0.5% of planning at Postgres's default settings**
   (B2 Step 5; R36). Either (a) accept it: the markers ship `SAFE`, parallel scans work with Postgres's
   defaults and `bitbm25.max_parallel_workers`; or (b) ship them `UNSAFE` with a superuser opt-in,
   `bitbm25.parallel_markers(on boolean)` running `ALTER FUNCTION .. PARALLEL SAFE|UNSAFE`, per
   database (a dump and restore recreates them `UNSAFE`). Either way the markers also let Postgres put a
   Gather over *other* relations of a `==>` join at default settings, even with
   `bitbm25.max_parallel_workers = 0` (B2 pins such a plan; D6 times it; the README states it).
   *Recommendation:* (a) if the measured cost is under 2% and D6's wall-clock planning-heavy and join
   workloads pass; else (b).
5. **If a switch's "on" costs more than 0.5% of warm query instructions but wins wall clock** (R3, D6):
   ship it on (the README states both numbers) or off. *Recommendation:* on only when its own workload
   gains at least 10% wall clock and no judged workload fails the wave gate; else off. Asked only if
   it happens.

## Review Focus

1. **Index-only values that differ from the heap.** A row VACUUM removed after the view was opened
   (the generation rule), HOT-updated rows, pending rows on all-visible pages, keyword bytes,
   `-0.0`, NaN, numeric scale, a column an older segment lacks (NULL). Tests: `values_across_parts`
   (A2), `index_only_values_exact`, `index_only_equals_heap`, `index_only_hot_updated`,
   `index_only_pending_rows`, `keyword_bytes_exact` and isolation `index_only.spec` (A6).
2. **A parallel threshold raised from a row Postgres rejected**, and ties at a `LIMIT` cut. Rows
   hidden by row-level security or failed quals never count toward k; with a unique tie-break key
   the order equals serial. Tests: `parallel_threshold_from_accepted_only`, `parallel_equals_serial`
   (B3).
3. **Partition scores wherever a score can stand**: select list, `ORDER BY` only, a window or
   aggregate over the parent, an outer query level, intermediate partitioned parents, a pruned
   child, equal ctids in two partitions, Postgres 17's `ec_members` and 18's `ec_childmembers`.
   Tests: `partition_scores_everywhere`, `equal_ctids_across_partitions` (C2).
4. **`partition_by` keys at the edges**: NULL keys, NaN, keys past the outer cuts after the build,
   `IN` lists holding NULL, prefixes under `C`, all-NULL segments; no flush or merge mixes ranges.
   Tests: `segment_keep_arms` (C4), `partition_by_edges` (C5), `merges_never_span_ranges` (C6).
5. **Views shared across processes and across a flush**: a worker's parts are the leader's even if a
   flush or merge commits mid-query; a pending delta built over a tail a flush has since moved.
   Tests: `parallel_view_is_leaders` (t/040, B6), `pending_delta_across_flush` (A8).

---

## Files

Engine (`src/`): `lib.rs` (A1, A2, C4), `scan.rs` (A1, C4), `value.rs` (C5: `Value::pg_cmp`);
`tests/execution_scale.rs` (new: A1, A2, C4).

Extension (`pg/`): `src/scale.rs` (new: A5–A9, B2, B3, B5, C3, D3, D4, D6), `src/scale_tests.rs` (new: A4–A9, B1–B5,
C1–C6), `src/lib.rs` (`mod scale;`, `scale::register_gucs()`, `#[cfg] mod scale_tests;`),
`src/scan/exec.rs` (A4–A8, B2, B3, B4, C2, C3), `src/scan/plan.rs` (A4, A6, A7, B2, C1, C2, C3, C6),
`src/scan/cost.rs` (A4, B2, C6, D4), `src/scan/matcher.rs` (B4), `src/scan/count.rs` and `agg.rs`
(A4), `src/scan/multi_exec.rs` (A4), `src/scan/mod.rs` (C2), `src/scan/shape.rs` (B2), `src/view.rs`
(A4, A8, B3), `src/cache.rs` (A4, A9), `src/build.rs` (B1, B5, C5), `src/am.rs` (B5), `src/vacuum.rs` (B1,
C6, D3), `src/pending.rs` (B3, C6, D3), `src/options.rs` (B1, C5), `src/descriptor.rs` (C5),
`src/inspect.rs` (C5), `src/sql.rs` (A9, B2, C2), `src/diag.rs` (A2), `specs/index_only.spec` +
`expected/index_only.out` (A6), `t/040_parallel.pl` (B6), `t/041_logical_subscriber.pl`,
`t/042_concurrently.pl` (D1), `t/043_prewarm.pl` (A9), `t/044_index_only.pl` (A6),
`t/045_partitions.pl` (C2, C6), `t/046_background_merge.pl` (D3, if built), `src/page/manifest.rs` (B3, C6),
bitbm25 `bench/det/pidinstr.c`, `bench/det/backend_ab.py` (B2), `docs/errors/*`, `docs/functions/*`,
`docs/llms.txt`, `README.md`, `packaging/` (D5).

open-search-bench (`es-bench`): `bench/wave.py`, `tests/test_wave.py`, `bench/cloud/setup.sh`,
`bench/gate.py` (G1); `bench/reports/wave-3.md` (G2), `wave-4.md` (D6); `bench/scale.py` (A10, B6, C8:
this piece's workloads); `bench/sql_oracle.py` and its tests (C7); `bench/writes.py` (D2);
`bench/calibrate.py`, `tests/test_calibrate.py` (D4).

---

# Part G: the gates (open-search-bench only; runs at the end of wave 3)

### Task G1: The native wave-gate driver

**Files:**
- Create: `bench/wave.py`, `tests/test_wave.py`, `bench/cloud/setup.sh`
- Modify: `bench/functions.py` and `bench/qs_det.py` (a `WAVE_WORKLOADS` list and a `WAVE_SETUP`
  each, from their reported workloads and tables: named additions), `bench/gate.py`
  (`_con(dsn: str | None = None)`; `_size_build(side, cfg, post_foundation: bool | None = None)`;
  `_setup(side, docs, cfg, pg_search: bool = True, post_foundation: bool | None = None)`: its pg_search tables only when `pg_search`; the two-field and sparse tables when
  `post_foundation`, which defaults to `side == "candidate"`, so the docker gate is unchanged)

**Interfaces:**
```python
# bench/wave.py
@dataclasses.dataclass
class Side:
    name: str          # "pre" (pre-foundation), "prev" (previous wave), "head"
    pg: pathlib.Path   # a copy of /Volumes/ExternalData/XDG/pg-bench/18.7 with this side's pg_bitbm25
    data: pathlib.Path
    commit: str
def install(side: Side, worktree: pathlib.Path) -> None      # cargo pgrx install --release --pg-config <pg>/bin/pg_config
def start(side: Side) -> str                                 # pg_ctl start on 28900 (shared_buffers=1GB, fsync=off); returns the DSN
def stop(side: Side) -> None
def judged_names(clients: list[int], extra: list[tuple[str, str]]) -> list[str]
    # f"{table}:{mode}:{kind}:c{c}:{prep}", steady, cold, two-field, sparse, then each extra (module) workload
def report(n: int, verdicts: dict, facts: dict, path: pathlib.Path) -> None
# each module: WAVE_SETUP(con, docs, side: str) -> None builds its tables on that side (idempotent);
# WAVE_WORKLOADS: list[tuple[str, str]]; optional COLD_WORKLOADS, PG_SEARCH
def main(argv: list[str]) -> int
```
`uv run python -m bench.wave <n> --dataset <name> --side pre=<pg>:<data>:<commit> --side prev=… --side
head=… [--pairs 5] [--max-pairs 10] [--min-seconds 10] [--modules bench.functions,bench.qs_det,bench.scale]
[--pg-search-docker]`. It holds `fcntl.flock` on `/Volumes/ExternalData/bench.lock` for the whole
run, stops the shared server on 28900 first (and restarts it at the end), and runs each pair as
`head` against each baseline in alternating order (`gate.pair_order`). Judged (spec §1): today's
eight (`top10`/`count` × `or`/`and` × clean/churned) at 1 and 8 clients, prepared and plain
(`gate.PREPARE`), steady insert and `cold:restart` against both baselines; two-field
(`order`, `other`) and sparse judged against `prev`, reported against `pre` (0b's ruling R4); each
`--modules` module's `WAVE_WORKLOADS: list[tuple[str, str]]` (name, SQL with `%s` for a query)
judged against `prev` where `prev` can run it and reported against `pre`. Each side runs
`gate._setup(.., pg_search=False, post_foundation=side != "pre")` and every module's `WAVE_SETUP`
first. A setup or workload that fails on `head` fails the gate; one that fails on `pre` or `prev` makes
that comparison "reported (baseline can't run it)", with the error in the report
and, with `--pg-search-docker`, against the module's `PG_SEARCH` counterpart; a module's
`COLD_WORKLOADS: list[tuple[str, str]]` (name, setup SQL run after `gate._restart_cold`, before
timing, e.g. a `prewarm`) are judged like `cold:restart`; cold runs use the driver's own
`restart_cold(side, remove_cache)` (`pg_ctl stop`, the data directory's `bitbm25_cache` removed when
asked, `pg_ctl start`), not `gate._restart_cold`, which is docker's. Also judged, as spec §1 keeps
the foundation's rules: the size and build check (`gate.size_build_verdict` over `gate._size_build`
run natively) at Postgres's default `max_parallel_maintenance_workers = 2`, against `prev` and `pre`;
`gate.MEASURED`'s wave-2 workloads (`filter-top10`, `sort-col`, `agg-group`) against `prev`; and a
module's `BUILD_WORKLOADS: list[tuple[str, str]]` (name, a `CREATE INDEX` statement over its own
table) timed per pair, judged against `prev` where it runs. Verdicts through `gate.paired_verdict` (mean ≥ 0.98, 95% BCa lower bound > 0.95, p99 ≤
1.10; straddling → more pairs to `--max-pairs`, then `inconclusive`); `gate.machine_ok` discards a
run under memory-pressure level 4 or swap growth. `bench/cloud/setup.sh` follows
`lab/vec/cloud/setup.sh`: Postgres 17.x and 18.x release builds, pg_search at the measured version,
the corpus; written, not run (R4).

- [ ] **Step 1: Write the failing tests** (`tests/test_wave.py`, no database):
  - `test_judged_names`: `judged_names([1, 8], [])` holds 42 names: 32 term workloads (2 tables × 2
    modes × 2 kinds × 2 client counts × 2 prepare modes), `steady:top10`, `steady:count`,
    `cold:restart`, `two-field:order`, `two-field:other`, `sparse`, `filter-top10`, `sort-col`,
    `agg-group`, `size-build`; with one module workload, 43.
  - `test_failure_attribution`: a fake runner whose workload raises on `head` → the gate's verdict is
    `fail`; raising only on `prev` → that row reads `reported (baseline can't run it)` with the error.
  - `test_report_lines`: a synthetic verdict dict → the markdown has one row per workload with
    `ratio`, `95% CI`, `p99`, `verdict`, a header naming the machine `laptop`, the dataset and the
    three commits, and a pg_search column reading `not run` when absent.
  - `test_verdict_rules` (through `gate.paired_verdict`): ten pairs at 1.00 → `pass`; mean 0.97 →
    `fail`; an interval straddling 0.95 after 5 pairs → `more`, after 10 → `inconclusive`.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_wave.py -q` → fails (no module).
- [ ] **Step 3: Implement** `bench/wave.py`, the two `gate.py` parameters and `bench/cloud/setup.sh`.
- [ ] **Step 4: Run** the tests → pass; `uv run --quiet pytest tests/test_gate.py -q` (the docker gate's
  own tests) → pass unchanged.
- [ ] **Step 5: Smoke** on the parent's go: `--dataset synthetic-10000 --pairs 1 --min-seconds 1` with
  `prev` and `head` both at W3's commit → a report whose rows all read ratio ≈ 1 (not a verdict).
- [ ] **Step 6: Commit** `bench: native wave gate (wave.py), cloud setup script`.

### Task G2: The wave-3 wall-clock gate

- [ ] **Step 1: Ask the parent** before running (it pauses every other code-running session).
- [ ] **Step 2: Sides.** `pre`: bitbm25 `main` before the foundation merged (the baseline of 0b's
  confirming gate, `results/gate-20261205-143807.md`); `prev`: `main` at the wave-2 merge; `head`:
  `main` at W3. Each a copy of the release 18.7 install under `/Volumes/ExternalData/gate-wave3/`.
- [ ] **Step 3: Run** `uv run python -m bench.wave 3 --dataset synthetic-500000 --side … --modules
  bench.functions,bench.qs_det` (0b's confirming dataset) → `bench/reports/wave-3.md`.
- [ ] **Step 4:** Report every `fail` and `inconclusive` to the parent (inconclusive goes to the user,
  as the foundation's rule says). Commit `bench: wave-3 gate report`.

---

# Part A: one backend

### Task A0: Pre-flight (the refresh pass)

- [ ] **Step 1:** When the parent reports W3 merged, cut `wave4` from `main` and `piece-es-a` from
  `wave4` into `/Volumes/ExternalData/repos/bitbm25-es`; make `pgrx-es` (Global Constraints). Record W3's hash in
  the ledger: Part A's gate baseline.
- [ ] **Step 2:** Check every item of "Interfaces assumed" against the merged code (`grep` the names).
  Ledger each difference as `Ruling (refresh): <assumed> is <actual>` and use the actual name. In
  particular: Functions B's bound-call names and markers; Query shape's `Mode::Multi`, `Inner.view`,
  `match_bound`'s marker; whether Covering's second merge put `WideNumeric` in covered columns.
- [ ] **Step 3: Baseline suites** at W3: `cargo test` and `cargo test --features oracle` → ok;
  `cd pg && PGPORT=29518 ./check.sh 18` and `PGPORT=29517 ./check.sh 17` → all pass (030/032/033
  skipped without `LEAD_PORT`). Ledger the counts.
- [ ] **Step 4: Commit** the ledger: `ledger: execution and scale pre-flight at <hash>`.

### Task A1 (engine): Counters

**Files:**
- Modify: `src/lib.rs` (`ScanCounters`, `Search::with_counters`, `Search::counters`,
  `Cursor::counters`), `src/scan.rs` (the counts in `run`, `rank_tree` and `segment_keep`'s caller)
- Create: `tests/execution_scale.rs`

**Interfaces:**
```rust
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCounters {
    pub segments: u64,                 // segment visits: a pass reading 3 segments adds 3
    pub segments_pruned: u64,          // segments skipped because their filters settle FALSE or UNKNOWN
    pub blocks_scored: u64,
    pub blocks_skipped_by_bound: u64,
    pub blocks_skipped_by_filter: u64,
    pub rows_scored: u64,
    pub searches: u64,                 // ranked passes (R25)
}
impl Search {
    pub fn with_counters(self) -> Search;      // off by default: 0a's code with one Option branch per block
    pub fn counters(&self) -> ScanCounters;    // after count / aggregate / for_each
}
impl Cursor { pub fn counters(&self) -> ScanCounters; }
```
Counted per block and per segment, never per row: `rows_scored` adds a block's scored-row count.
The cells are `AtomicU64` (Relaxed) in an `Arc` the search and its cursor share (`Search` is
`Send + Sync`).

- [ ] **Step 1: Write the failing tests** (`tests/execution_scale.rs`; helper `seg(rows: &[(&str,
  Option<i64>)]) -> Segment` builds one segment with a text field and an `Int` column `n`):
  - `counters_off_by_default`: a cursor without `with_counters` pulling 10 rows → `counters() ==
    ScanCounters::default()`.
  - `counters_count_blocks`: 128 rows, ids 0–63 `"a a a"`, 64–127 `"a b c"` (equal lengths keep
    insertion order), `Search::new(parts, Query::Term("a")).with_counters().cursor()` pulling 10 →
    `searches == 1`, `segments == 1`, `blocks_scored + blocks_skipped_by_bound == 2`,
    `rows_scored == 64 * blocks_scored`.
  - `counters_segments_pruned`: two segments, `n` 0–9 and 10–19, all `"a"`; `Pred::And[Leaf a,
    Filter n >= 10]` → `count(&mut AllVisible) == 10`, `segments_pruned == 1`, `segments == 1`.
  - `counters_blocks_skipped_by_filter`: one segment, rows 0–63 `n = 0`, 64–127 `n = 1`, all `"a"`;
    `Pred::And[Leaf a, Filter n = 1]` count → `blocks_skipped_by_filter == 1`.
  - `counters_after_count_and_aggregate`: `Search::counters()` after `count` → `searches == 1`; after
    `aggregate` of `count(*)` → `searches == 1`.
  - `counters_leave_answers`: 50 random queries (`oracle::corpus(5000)`, seed 7) give identical hits
    with and without `with_counters`.
- [ ] **Step 2: Run** `cargo test --test execution_scale` → fails (no `with_counters`).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test execution_scale` and `cargo test --lib` → pass.
- [ ] **Step 5: Commit** `engine: scan counters per block (with_counters)`.

### Task A2 (engine): Cursor accessors: buffered hits, a sized first refill, locations and values

**Files:** Modify `src/lib.rs`, `src/scan.rs` (location recording at top-k insertion),
`tests/execution_scale.rs`, `pg/src/diag.rs` (`ENGINE_IDS`: `values-without-locations` →
`internal`, `XX000`); Create `pg/docs/errors/values-without-locations.md` (an internal error: "report
it"), its `ERROR_PAGES` row and `llms.txt` line.

**Interfaces:**
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRef { /* part: u32, row: u32 — opaque */ }
impl Search {
    pub fn cursor_from(self, first: usize) -> Cursor;   // first refill of `first` rows, then doubling
    pub fn with_locations(self) -> Search;              // R10
    pub fn values_at(&self, at: RowRef, cols: &[u16]) -> io::Result<Vec<Value<'static>>>;
    pub fn for_each_at(&self, f: impl FnMut(u64, RowRef) -> ControlFlow<()>) -> io::Result<()>;
}
impl Cursor {
    pub fn buffered(&self) -> usize;                    // hits of the current refill not yet yielded; never refills
    pub fn row_ref(&self) -> Option<RowRef>;            // the last yielded row's, with locations
    pub fn values_at(&self, at: RowRef, cols: &[u16]) -> io::Result<Vec<Value<'static>>>;  // any row the cursor yielded (its own search's parts)
    pub fn values(&self, cols: &[u16]) -> io::Result<Vec<Value<'static>>>;  // spec: the last yielded row's covered values
}
```
`values` and `values_at` read Covering's `ColumnData::value(row)`; a column the part lacks reads
`Value::Null`; a cursor built without `with_locations` → `InvalidInput`,
`refused("values-without-locations", ..)`.

- [ ] **Step 1: Write the failing tests:**
  - `buffered_never_refills`: 1,000 matches, `with_counters().cursor()`, 3 `next()` → `buffered() == 7`,
    `counters().searches == 1`.
  - `cursor_from_first_refill`: pulling 100 rows: `cursor()` → `searches == 5`; `cursor_from(100)` →
    `searches == 1`, the same 100 (id, score bits); pulling 101 from `cursor_from(100)` → `searches == 2`.
    The same for a column-ordered (`by_tuple`) cursor: `cursor_from(100)` pulling 100 → `searches == 1`.
  - `values_equal_rows`: a schema with `Int`, `Keyword`, `Float`, `Numeric` (scale 2), `Bool`, `Date`,
    `Time`, `Uuid` columns; rows holding NULL, `-0.0` and NaN; `with_locations().cursor()` → each
    yielded row's `values(&[0..8])` equals what was added (`-0.0` by bits; NaN as the canonical NaN).
  - `values_across_parts`: two parts, the older without column 1 → its rows read `Value::Null` there.
  - `values_without_locations_refused`: `cursor().values(&[0])` → `Err`, `diagnostic(..)` id
    `values-without-locations`.
  - `for_each_at_locations`: every match once, and `values_at` equal to the cursor's values for the
    same id.
  - `locations_leave_answers`: 50 random queries give identical hits with and without
    `with_locations`, one-leaf and general path.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** `cargo test --test
  execution_scale`, `cargo test --lib`, and `cd pg && cargo pgrx test pg18 engine_ids_mapped` → pass.
- [ ] **Step 5: Commit** `engine: buffered, cursor_from, row locations and covered values`.

### Task A3: The engine instruction gate (Part A's engine half)

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2:** Follow `/Volumes/ExternalData/gate-fn/gate.sh`'s engine half and `engine-reps.sh`
  in `/Volumes/ExternalData/gate-es/`: `bench` and `bench_v2` release binaries at W3 and at head
  (copied aside), `sh bench/det/build.sh`, the 250k-doc segment from
  `/Volumes/ExternalData/gate-0a/corpus.txt`, query files per kind and an empty one.
- [ ] **Step 3: Judged:** `python3 bench/det/ab.py 6 'REPS=60 MODE=<m> WARM=0 <base> run <seg> q-<k>.tsv
  /dev/null' '… <head> …' 'MODE=<m> WARM=0 <base> run <seg> q-empty.tsv /dev/null' '… <head> …'` for
  k ∈ {or, and, phrase}, m ∈ {top10, count} → median ratio ≤ 1.005; `bench_v2`'s workloads present
  at both revisions (`ONLY=<name> LOOP=<n>` with `n` making each run ≥ 2G instructions) → ≤ 1.005;
  build 250k → ≤ 1.03. Noise rule (R1).
- [ ] **Step 4:** Ledger every ratio; a failure is fixed before Part A goes on. Commit the ledger.

### Task A4 (pg): EXPLAIN counters

**Files:** Modify `pg/src/scan/exec.rs` (`Inner.counters: Option<HostCounters>`; `with_counters` when
`(*node).ss.ps.instrument` is non-null), `scan/plan.rs` (`explain`), `scan/count.rs`, `scan/agg.rs`,
`scan/multi_exec.rs` (`Probes`, rows per source), `view.rs` (`forget`, tests only), `cache.rs` (per-backend `MAPPED` and `BUILT`
counters, read before and after a scan), `scan/cost.rs` (`may_see_stats`: `stats_visible`'s rule
without a `PlannerInfo`, for EXPLAIN and `index_info`);
Create `pg/src/scale_tests.rs` (+ `#[cfg] mod` line in `lib.rs`).

**Interfaces:**
```rust
// exec.rs
#[derive(Default)]
pub(crate) struct HostCounters { pub(crate) heap_fetches: u64, pub(crate) heap_pages: u64, pub(crate) cache_mapped: u64, pub(crate) cache_built: u64, pub(crate) pending_rows: u64, pub(crate) engine: bitbm25::ScanCounters }
pub(crate) unsafe fn explain_counters(es: *mut pg_sys::ExplainState, c: &HostCounters, visible: bool);
// cost.rs: no security quals, row-level security not enabled for the user, and SELECT on the table
// or on every column in `attnos` (examine_variable's acl_ok, as stats_visible)
pub(crate) unsafe fn may_see_stats(heap: pg_sys::Oid, attnos: &[i16]) -> bool;
#[cfg(any(test, feature = "pg_test"))] pub(crate) static COUNTED_SEARCHES: AtomicU64;
// scale_tests.rs: VACUUM's index cleanup for a pg test (flush, merges, recycling), as
// vacuum_tests.rs calls bulk_delete
fn cleanup(index: &str);   // vacuum::cleanup(&mut IndexVacuumInfo { index: open_named(index).as_ptr(), .. }, null)
// view.rs, tests only: forget this backend's mapped segments, exclusions and pending cache of `index`
#[cfg(any(test, feature = "pg_test"))] pub(crate) fn forget(index: &PgRelation);
```
Properties, all `ExplainPropertyInteger` with no unit: `Segments`, `Segments Pruned`, `Blocks
Scored`, `Blocks Skipped By Bound`, `Blocks Skipped By Filter`, `Rows Scored`, `Searches`, `Heap
Fetches`, `Heap Pages` (distinct heap blocks read), `Cache Files Mapped`, `Cache Files Built`,
`Pending Rows Searched`; multi-source scans add `Probes` and per source `Rows` beside its
`Source:` line. Only under `ANALYZE` on an instrumented node; `visible` is `may_see_stats` for the
scan's relation and the columns its tree reads (R19).

- [ ] **Step 1: Write the failing tests** (`scale_tests.rs`; `t (id int, body text)` 2,000 rows,
  words `w0`–`w99`, index on `body`):
  - `explain_counters_every_format`: `EXPLAIN (ANALYZE, FORMAT JSON) SELECT id FROM t WHERE body ==>
    'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10` → the scan node holds every property above as a
    JSON integer, `"Heap Fetches": 10`, `"Searches": 1`; `FORMAT TEXT` holds `Heap Fetches: 10`;
    `XML` and `YAML` hold the same values.
  - `counters_only_when_instrumented`: `COUNTED_SEARCHES` is unchanged by the SELECT and by `EXPLAIN`
    without `ANALYZE`, +1 by `EXPLAIN ANALYZE`.
  - `count_and_aggregate_counters`: `EXPLAIN ANALYZE SELECT count(*) FROM t WHERE body ==> 'w1'` →
    `Custom Scan (bitbm25 count)` shows `Segments` and `Rows Scored` > 0; the aggregate scan the same.
  - `pending_rows_searched`: 30 rows inserted after the build → `Pending Rows Searched: 30`.
  - `cache_files_counters`: after `scale_tests::cleanup("t_idx")` (a flush and a merge: a new
    segment) and `view::forget(&open_named("t_idx"))` (a test-only drop of this backend's mapped segments and
    exclusions of the index, since `merge_all`'s own `open_view` mapped the new one), the next scan
    shows `Cache Files Mapped` equal to the index's segment count, the one after `0`; after
    `view::forget(..)` and `cache::remove` of one segment's file → `Cache Files Built: 1`.
  - `counters_hidden_under_rls`: a role under a policy on `t` → `Engine Counters: hidden (row-level
    security)` and no `Rows Scored`; `Heap Fetches` shown. A role with `SELECT` on `id` only (no
    `body`) → hidden too.
  - `multi_source_counters`: Query shape's two-index table (`ix_t (title)`, `ix_b (body)`), `title
    ==> 'x' AND body ==> 'y'` forced intersect → `Probes` and each source's `Rows`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 explain_counters` → fails.
- [ ] **Step 3: Implement.** **Step 4: Run** the tests on 18 then 17; `PGPORT=29518 ./check.sh 18` → pass.
- [ ] **Step 5: Commit** `pg: engine and heap counters in EXPLAIN ANALYZE`.

### Task A5 (pg): Read streams

**Files:** Create `pg/src/scale.rs` (`register_gucs`, `ENABLE_READ_STREAM`); modify `pg/src/lib.rs`
(`mod scale;`, `scale::register_gucs()` before `MarkGUCPrefixReserved`), `scan/exec.rs`.

**Interfaces:**
```rust
// scale.rs
pub(crate) static ENABLE_READ_STREAM: pgrx::GucSetting<bool>;     // bitbm25.enable_read_stream, Userset, off until D6 (R3)
pub(crate) fn register_gucs();
// exec.rs
struct Queued { id: u64, score: f32, tuple: Option<bitbm25::SortTuple>, leaves: Vec<Truth>, at: Option<bitbm25::RowRef> }
struct HeapStream { stream: *mut pg_sys::ReadStream, queue: std::collections::VecDeque<Queued>, window: usize, buf: pg_sys::Buffer }
// Inner gains `stream: Option<HeapStream>` (None: 0b's index_fetch_tuple path)
```
Spec §6: `read_stream_begin_relation(READ_STREAM_DEFAULT, NULL, heap, MAIN_FORKNUM, callback, ..,
size_of::<u32>())` per execution; the callback yields the block of the next queued hit and records
its queue slot as per-buffer data. `Mode::Sorted`: the callback walks the sorted ids. Ordered
modes: the callback pulls hits from the cursor while `queue.len() < window` and
`cursor.buffered() > 0` (so read-ahead never forces a refill); `window` starts at 1 and doubles to
`effective_io_concurrency` (≥ 1). When the stream returns `InvalidBuffer` and the queue is empty,
the scan itself calls `cursor.next()` (which may refill), queues that hit, `read_stream_reset`s and
goes on; a `None` from the cursor ends the scan. Consecutive hits on one block take one buffer (the
callback yields the block once and the scan keeps the pin, as heapam's `xs_cbuf`, so the pin count
never blocks `heap_page_prune_opt`'s cleanup lock). Each buffer: `heap_page_prune_opt` on a new block, `LockBuffer(SHARE)`,
`heap_hot_search_buffer` under the snapshot (its predicate locking included), then
`ExecStoreBufferHeapTuple`. The row's score, tuple and leaves come from its `Queued` entry (the
threshold and `leaf()` read the accepted row's). The matcher keeps 0b's `tuple_fetch_row_version`.
`effective_io_concurrency = 0`: `window` stays 1.

- [ ] **Step 1: Write the failing tests** (`t` 2,000 rows; 500 rows HOT-updated on a non-indexed
  column; 100 deleted, not vacuumed):
  - `read_stream_equals_fetch`: unordered, `ORDER BY score DESC` with `LIMIT 10` and without,
    `ORDER BY` a covered `n` then `id`, a query with a leaf in the quals (`body ==> 'w1' OR body ==>
    'w2' AND id > 5`), 20 queries each → ids, scores (bits) and order equal with
    `bitbm25.enable_read_stream` on and off; an ordered query pulling 500 rows (several refills and
    stream resets) too.
  - `read_stream_heap_pages`: unordered, `EXPLAIN ANALYZE` `Heap Pages` equals
    `SELECT count(DISTINCT (ctid::text::point)[0]) FROM t WHERE body ==> 'w1'` computed through the
    switch-off plan.
  - `read_ahead_within_buffered`: `ORDER BY score DESC LIMIT 10` → `Searches: 1` with the switch on.
  - `read_stream_io_concurrency_zero`: `SET effective_io_concurrency = 0` → rows equal.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.**
- [ ] **Step 4: Run** the tests on 18 and 17 (on macOS, Postgres 17 forces `effective_io_concurrency = 0`
  without `posix_fadvise`, so look-ahead past a window of 1 is exercised on 18 only; ledger it);
  `./check.sh 18`, then again with
  `PGOPTIONS='-c bitbm25.enable_read_stream=on'` (its `serializable` and `epq` specs must pass with the
  stream on) → pass. From A6 on, the second run sets every `enable_*` switch built so far.
- [ ] **Step 5: Commit** `pg: heap fetches through a read stream (bitbm25.enable_read_stream)`.

### Task A6 (pg): Index-only output

**Files:** Modify `pg/src/scan/plan.rs` (`plan_custom_path`, `create_state`, `explain`,
`Private.index_only`), `scan/exec.rs`, `scan/agg.rs` (`datum_of` → `pub(crate)`; keyword from bytes,
R35), `scale.rs` (`ENABLE_INDEX_ONLY`); Create `pg/t/044_index_only.pl`, `pg/specs/index_only.spec`,
`pg/expected/index_only.out`.

**Interfaces:**
```rust
// plan.rs
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IndexOut { Column { attno: i16, col: u16, ty: pg_sys::Oid }, Score { key: i64 } }  // encode/decode in Private
pub(crate) struct Private { /* .. */ pub(crate) index_only: Vec<IndexOut> }  // empty: heap tuple slot as 0b
// scale.rs
pub(crate) static ENABLE_INDEX_ONLY: pgrx::GucSetting<bool>;   // bitbm25.enable_index_only, Userset, off until D6 (R3)
#[cfg(any(test, feature = "pg_test"))] pub(crate) static TEST_ALL_VISIBLE: AtomicBool;  // pg tests: every page reads all-visible
```
`plan_custom_path` plans index-only output when `enable_indexonlyscan` and
`bitbm25.enable_index_only` are on, `root->rowMarks` is empty, the relation is not in
`root->all_result_relids`, the mode is `Row` (one index; multi-source plans fetch the heap), every Var of `tlist` and of the quals left after
`rewrite_leaves` is a covered column whose stored value is the heap's (spec §6's kinds; not arrays,
not text fields, not `ctid` outside `score_bound`), every bound call is `score_bound` (R8), and no
leaf can reach `evaluate_leaf` (every leaf implied, or in the engine's tree with no impure typed
jsonb filter: `in_tree` leaves only, so `leaf()` always reads stored truths; at planning that means
no typed jsonb filter at all, impurity being known only at execution). In such a plan each
leaf's key expression in `custom_exprs` becomes a NULL `Const` of its type (`values()` skips keys;
`set_customscan_references` resolves `custom_exprs` against `custom_scan_tlist`, where `body` is not).
Then
`custom_scan_tlist` = the needed Vars then each `score_bound(ctid, K)`, `Private.index_only` describes
them, `create_state` picks `TTSOpsVirtual`, and EXPLAIN shows `Output From Index: <names>`.
Execution: the scan opens its search `with_locations`; per hit, the queued hits' all-visible bits
(`visibilitymap_get_status` with a kept VM buffer), then `meta.generation` once per batch (R9; with
the read stream off the batch is one hit: its bit, then the generation): equal
→ values read by the emitted hit's own location, `Cursor::values_at(queued.at, cols)` (never
`Cursor::values`, which with A5's queue is the newest pulled hit's; `Search::values_at` in
`Mode::Sorted`), pending rows from the pending part, into the virtual slot
through `datum_of`, `tts_tableOid` set, no fetch (the stream's callback yields no block for such
a hit; `Mode::Sorted` takes locations from `for_each_at` or `Cursor::row_ref`); else (bit clear, or the generation moved — then for
the rest of the execution) fetch the heap tuple (A5's path) into a heap slot and copy the needed
columns. `Heap Fetches` counts fetches.

- [ ] **Step 1: Write the failing tests.** In `scale_tests.rs` (one transaction, R-"Where a test can
  run"): `index_only_values_exact` (the table below, `TEST_ALL_VISIBLE` on, so every value comes
  from the index: each column's text output and `k::bytea` equal the same query with
  `bitbm25.enable_index_only = off`), `index_only_leaf_in_quals` (`body ==> 'w1' OR body ==> 'w2'`
  plans index-only and equals the heap; a same-row query text `body ==> q` doesn't plan it),
  `index_only_read_ahead` (Postgres 18, `TEST_ALL_VISIBLE`, `bitbm25.enable_read_stream = on`,
  `effective_io_concurrency = 16`, an ordered query pulling 200 rows, several windows: every row's
  covered values equal the heap's for that row), and
  `index_only_not_planned` below. In `t/044_index_only.pl` (a real `VACUUM`):
  - `index_only_equals_heap`: `c (id int, i2 int2, i8 int8, f4 float4, f8 float8, n numeric(10,2), b
    bool, d date, ts timestamp, tz timestamptz, u uuid, k text COLLATE "C", v varchar, r int4range,
    x int,
    body text)` (`k` and `v` indexed with `bitbm25_keyword_ops`), 5,000 rows holding NULLs, `-0.0`, `'NaN'`, `'Infinity'`; bitbm25 on `(body, id, i2,
    …, r)`; `VACUUM`. For `SELECT id, i2, …, r FROM c WHERE body ==> 'w1' ORDER BY
    bitbm25.score(ctid) DESC LIMIT 50` and the unordered form: each column's text output equals the
    same query under `SET enable_indexonlyscan = off`; `EXPLAIN` shows `Output From Index:`;
    `EXPLAIN ANALYZE` shows `Heap Fetches: 0` (`SET bitbm25.enable_index_only = on` throughout).
  - `index_only_hot_updated`: 200 rows HOT-updated on an unindexed column `x` (`fillfactor = 50`; a
    covered column's update is never HOT, bitbm25 not being `amsummarizing`), `VACUUM` → the index's
    chain-root entries give the covered values, equal the heap's, `Heap Fetches: 0`.
  - `index_only_heap_fallback`: after `UPDATE c SET i2 = i2 + 1 WHERE id < 50` (pages not
    all-visible) → values equal the heap's, `Heap Fetches` ≥ 1.
  - `index_only_pending_rows`: rows inserted after the build, then `VACUUM (INDEX_CLEANUP OFF) c`
    (pages all-visible, rows still pending) → values equal, `Heap Fetches: 0`.
  - `keyword_bytes_exact`: `k` holding `'naïve'`, `'日本'`, `''` → `k::bytea` equal to the heap's.
  - `index_only_not_planned`: no `Output From Index` for `SELECT ctid`, `FOR UPDATE`, `UPDATE c SET
    i2 = 0 WHERE body ==> 'w1'`, a `text` column, an array column, `bitbm25.score(ctid, k1 => 2)`
    (Functions' variant), `SET bitbm25.enable_index_only = off`, `SET enable_indexonlyscan = off`.
  - Isolation `index_only.spec` (the generation rule; `bitbm25.enable_index_only = on`): R's heap
    page holds none of the first 10 matches (no pin of s1's on it); s2 deletes row R (the 50th-best
    match of `w1`, past any read-ahead batch) and commits; s1 `BEGIN; DECLARE c CURSOR FOR SELECT id, i2 FROM c WHERE
    body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC; FETCH 1` (its view opened at generation g0, R
    still in it; R is dead to s1's snapshot too); s2 `VACUUM (INDEX_CLEANUP ON) c` (a plain VACUUM of
    one dead row may bypass the index; this one calls `ambulkdelete`: exclusions published, R's line
    pointer freed, R's page marked all-visible); s1 `FETCH ALL` → R absent (its bit is set, but the generation
    moved, so it is fetched and not found); `expected/index_only.out` pins the rows. Without R9's
    re-read R would come back from the index.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.**
- [ ] **Step 4: Run** on 18 and 17; `./check.sh 18` and `17` (t/044 and the spec included) → pass.
- [ ] **Step 5: Commit** `pg: covered columns returned from the index on all-visible pages`.

### Task A7 (pg): `LIMIT` hint below foreign-key joins

**Files:** Modify `pg/src/scan/plan.rs` (`join_limit_hint`, `Private.k_hint`, EXPLAIN), `scan/exec.rs`
(`cursor_from`), `scale.rs` (`ENABLE_JOIN_LIMIT_HINT`).

**Interfaces:**
```rust
// plan.rs
pub(crate) struct Private { /* .. */ pub(crate) k_hint: i64 }   // -1: none; encoded
/// LIMIT + OFFSET when every limit_hint condition but the single relation holds and every other
/// base relation joins `rel` by an inner join on a validated, non-deferrable foreign key fully
/// matched by the join's quals (nmatched_ec + nmatched_rcols == nkeys, the join clauses exactly
/// those equalities), from NOT NULL columns of `rel` to the other relation's key, and the other
/// relation has an empty baserestrictinfo and no row-level security (R28). Else -1.
unsafe fn join_limit_hint(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, pathkeys: &*mut pg_sys::List) -> i64;
// scale.rs
pub(crate) static ENABLE_JOIN_LIMIT_HINT: pgrx::GucSetting<bool>;   // bitbm25.enable_join_limit_hint, Userset, off until D6 (R3)
```
The hint only sizes the ordered cursor's first refill (`Search::cursor_from(k_hint)`); `k` stays −1,
so no threshold is ever raised below a join (spec §7, call 10). EXPLAIN: `Join Limit Hint: k`.

- [ ] **Step 1: Write the failing tests** (`authors (id int PRIMARY KEY, name text)` 200 rows,
  `posts (id int, author_id int NOT NULL REFERENCES authors, body text)` 5,000 rows, bitbm25 on
  `posts (body, id, author_id)`; `ANALYZE`; tests `SET bitbm25.enable_join_limit_hint = on`):
  - `join_hint_applies`: `SELECT p.id, a.name FROM posts p JOIN authors a ON a.id = p.author_id
    WHERE p.body ==> 'w1' ORDER BY bitbm25.score(p.ctid) DESC LIMIT 10` → `Join Limit Hint: 10`;
    rows equal the switch-off plan's.
  - `join_hint_refused`: no hint line for each of: `LEFT JOIN`; a nullable FK column; a `NOT VALID`
    FK; a `DEFERRABLE` FK; `AND a.name <> 'x'`; row-level security on `authors`; `FETCH FIRST 10 ROWS
    WITH TIES`; `FOR UPDATE`; `DISTINCT`; `GROUP BY`; a window function; `generate_series` in the
    target list; the clause `p.author_id = a.id + 0`; `ORDER BY bitbm25.score(p.ctid) +
    bitbm25.score(a.ctid)` (an index on `authors (name)`, `a.name ==> 'x'`: the sort stays above the join).
  - `join_hint_violated_fk`: `SET session_replication_role = replica`, 20 posts holding the best
    matches inserted with `author_id = 99999`, `RESET` → rows equal the switch-off plan's;
    `EXPLAIN ANALYZE` shows `Searches` ≥ 2 (the cursor refilled).
  - `join_hint_nested_loop_stops`: `SET enable_hashjoin = off, enable_mergejoin = off` → `EXPLAIN
    ANALYZE` shows a `Nested Loop` over the ordered scan, its `Heap Fetches` ≤ 20 and `Searches: 1`.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17 → pass.
- [ ] **Step 5: Commit** `pg: LIMIT below foreign-key joins as a refill hint`.

### Task A8 (pg): Pending delta reuse

**Files:** Modify `pg/src/view.rs` (the `PENDING` cache becomes `PendingCache`; `View.pending:
Vec<Segment>`, at most two), `scan/exec.rs` and `scan/count.rs` (`all_parts` unchanged in shape),
`scale.rs` (`ENABLE_PENDING_REUSE`).

**Interfaces:**
```rust
// view.rs (R12)
struct PendingCache { generation: u64, head: PendingPos, base_tail: PendingPos, base: Segment, base_rows: u64, delta: Option<(PendingPos, Segment, u64)> }
pub(crate) struct View { /* .. */ pub(crate) pending: Vec<Segment>, pub(crate) pending_at: (PendingPos, PendingPos) }
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PENDING_DELTA_BUILDS: AtomicU64;
// scale.rs
pub(crate) static ENABLE_PENDING_REUSE: pgrx::GucSetting<bool>;   // bitbm25.enable_pending_reuse, Userset, off until D6 (R3)
```
Key `(relfilelocator, incarnation)`; reuse only when `meta.generation` and the head are the cache's
and `base_tail` lies on the list between head and tail (entries are only appended there); the delta
reads `read_pending(rel, &PendingRef { head: base_tail, tail, .. })`.

- [ ] **Step 1: Write the failing tests** (`max_mutable_segment_size = 67108864` (bytes: int
  reloptions take no units), so nothing flushes on its own; `SET bitbm25.enable_pending_reuse = on`):
  - `pending_delta_equals_fresh`: after each of five batches of 50 inserts, 20 queries' (id, score
    bits), each `ORDER BY bitbm25.score(ctid) DESC, id` with no `LIMIT` (ctids differ in the copy, so a
    cut inside a tie could differ), equal a freshly built index over a copy of the table (`CREATE TABLE c2 AS ..; CREATE INDEX
    ..`). Per batch (R12), `PENDING_BUILDS` rises by 1, 0, 1, 0, 0 and `PENDING_DELTA_BUILDS` by 0, 1,
    0, 1, 1 (batch 3's delta of 100 rows would exceed the 50-row base, so the base is rebuilt at 150).
  - `pending_delta_across_flush`: a flush (`pending::flush_all` under `structure_lock`, which moves the
    generation) between two batches → `PENDING_BUILDS` +1, rows equal the fresh index.
  - `pending_reuse_off`: switch off → `PENDING_DELTA_BUILDS` never rises; rows equal.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17;
  `./check.sh 18` (t/009 pending) → pass.
- [ ] **Step 5: Commit** `pg: pending list searched as base plus delta (bitbm25.enable_pending_reuse)`.

### Task A9 (pg): Prewarm

**Files:** Modify `pg/src/scale.rs` (`prewarm`), `pg/src/sql.rs` (`REVOKE EXECUTE .. prewarm ..
FROM PUBLIC` in the finalize block), `pg/src/cache.rs` (`read_through(path) -> io::Result<u64>`);
Create `pg/t/043_prewarm.pl`, `pg/docs/functions/prewarm.md`; `docs/llms.txt` line.

**Interfaces:**
```rust
// scale.rs, schema bitbm25: VOLATILE PARALLEL UNSAFE (R20)
#[pg_extern(volatile, parallel_unsafe)]
fn prewarm(index: pgrx::PgRelation, mode: default!(&str, "'cache'")) -> i64;
// cache.rs: posix_fadvise(WILLNEED) where the platform has it (not macOS), then a read pass in
// 1 MB chunks with check_for_interrupts between; returns bytes read
pub(crate) fn read_through(path: &std::path::Path) -> std::io::Result<u64>;
```
`cache`: every segment's cache file `cache::ensure`d (missing ones built) and read through;
`all`: also every block of the index's main fork through `ReadBufferExtended` (as `pg_prewarm`),
`BLCKSZ` bytes each. Returns bytes read. `mode` neither → 0b's `invalid-input`.

- [ ] **Step 1: Write the failing tests:**
  - `prewarm_returns_bytes`: after a build, 200 inserts and `scale_tests::cleanup` (a flush and a
    merge): `prewarm(idx) = cache_bytes(idx)`;
    `prewarm(idx, 'all') = cache_bytes(idx) + pg_relation_size(idx)`; with one cache file removed,
    `prewarm(idx)` returns the same and the file exists again.
  - `prewarm_refusals`: `mode => 'x'` → 22023 `invalid-input`; a btree index → `not-a-bitbm25-index`;
    a role without `EXECUTE` → 42501; a granted role without `SELECT` → `permission-denied`.
  - `t/043_prewarm.pl`: primary with a 20,000-row index; stop, remove the data directory's
    `bitbm25_cache`, start; without `prewarm` the first top 10's `EXPLAIN ANALYZE` shows `Cache Files
    Built` ≥ 1; again stop, remove, start, `prewarm`, then the top 10 shows `Cache Files Built: 0` and
    `Cache Files Mapped` ≥ 1; a streaming standby runs `prewarm` and returns the same bytes.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17 and
  `./check.sh 18` → pass; `every_function_has_page` → pass.
- [ ] **Step 5: Commit** `pg: bitbm25.prewarm`.

### Task A10: Part A's extension gate, README and review

**Files:** Create `bench/scale.py` (open-search-bench: `det-setup`, `det-sql`, `WAVE_SETUP`, `WAVE_WORKLOADS`
(covered-only output, the FK join top 10), `COLD_WORKLOADS` (`cold_prewarm`: `SELECT
bitbm25.prewarm('docs_bb_idx')` after the restart), `PG_SEARCH`); modify `pg/README.md` ("## Execution and scale": counters, read streams, index-only
output, the join hint, pending reuse, prewarm with a `pg_cron` job and a startup script example),
`docs/llms.txt` (the section).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Extension instruction gate** (Query shape's Task 22 procedure, `gate-fn/gate.sh`'s
  extension half): two copies of release 18.7 with W3's and head's `cargo pgrx install --release`,
  `max_parallel_workers_per_gather = 0`, `max_parallel_maintenance_workers = 0`, `default_statistics_target
  = 400`; `bench/scale.py det-setup` (clean, churned, `two_field`, `sparse_t` at 100,000 docs, plus
  `covered (id, price int, body)` and `posts`/`authors` with an FK) and `det-sql` (1,000-statement
  workload files, each with its `.open.sql`; 5,000-statement `plan-*.sql`). Judged with the four
  `enable_*` switches off (R3: presence); recorded with them on: top 10 and count ×
  OR and AND × clean and churned, two-field, sparse → ≤ 1.005; their planning → ≤ 1.005; `REINDEX` →
  ≤ 1.03. Reported (head, switches on vs off): covered-only output (`SELECT id, price .. ORDER BY
  score LIMIT 10`, all-visible), `posts JOIN authors` top 10.
- [ ] **Step 3:** Each switch's "on" ratios are ledgered for D6 (R3); a failure with every switch off
  is fixed now. Ledger every ratio.
- [ ] **Step 4: Whole-part review** by a fresh reviewer against spec §§6–8 (counters, heap access,
  prewarm), §7 and §9's pending reuse; fix blocking findings; all suites green on 18 and 17.
- [ ] **Step 5: Commit** (both repositories) `execution and scale A: gate, README, review fixes`.
- [ ] **Step 6:** On the parent's go, merge `piece-es-a` into `wave4` (and `es-bench` stays one branch);
  suites green on the merge.

---

# Part B: parallelism

### Task B0: Refresh

- [ ] Cut `piece-es-b` from `wave4` after Part A merged into it; re-check Part A's names and Functions B's
  bound calls; suites green; ledger; commit `ledger: part B pre-flight`.

### Task B1 (pg): Maintenance options

**Files:** Modify `pg/src/options.rs` (`target_segment_count`, `max_merged_segment_size` leave
`REFUSED`; `IndexOptions` fields; `initial_segment_count`'s HINT), `pg/src/build.rs` (`merge_files`
with target and cap), `pg/src/vacuum.rs` (`merge_all` keeps ≥ T and caps sizes),
`pg/docs/errors/option-unsupported.md` (the HINT), `pg/src/options_tests.rs` (the refusals of the two
options turn into acceptance).

**Interfaces:**
```rust
pub(crate) struct IndexOptions { /* .. */ pub(crate) target_segment_count: Option<u32>, pub(crate) max_merged_segment_kb: Option<u64> }  // R22; −1 → None
fn merge_files(state: &State, budget: usize, target: Option<u32>, cap_bytes: Option<u64>) -> Vec<(PathBuf, Segment)>;  // R26, R27
// State gains `cut_rows: Option<u64>` (R26's row cut) beside the memory cut
```

- [ ] **Step 1: Write the failing tests** (`scale_tests.rs`):
  - `maintenance_options_without_reindex`: `ALTER INDEX i SET (target_segment_count = 4,
    max_merged_segment_size = 1024)` then a query → no `reindex-required`;
    `pg_class.reloptions` holds both.
  - `build_into_target_segments`: 20,000 rows, `ANALYZE`, `WITH (target_segment_count = 4)` →
    `(bitbm25.index_info(i)->'segments'->>'count')::int = 4` both with `maintenance_work_mem = '1MB'` (memory cuts:
    many files) and `'64MB'` (R26's row cuts: about 4 files).
  - `merges_keep_target`: T = 4, ten `pending::flush_all`s, `scale_tests::cleanup` → ≥ 4 segments.
  - `merged_size_capped`: `max_merged_segment_size = 64` (kB, the minimum), flushes of ~40 kB,
    `scale_tests::cleanup` → no segment written by a merge over 64 kB (`index_info` bytes); `= 63`
    → 22023 (Postgres's reloption range error).
  - `options_leave_answers`: 20 queries' (id, score bits) equal an index without the options.
  - `initial_segment_count_hint`: `WITH (initial_segment_count = 4)` → `option-unsupported` whose
    HINT names `target_segment_count`.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18, 17, `./check.sh 18` → pass.
- [ ] **Step 5: Commit** `pg: target_segment_count and max_merged_segment_size`.

### Task B2 (pg): Parallel-safe markers and partial paths (planning)

**Files:** Modify `pg/src/sql.rs` (`bitbm25_match`, `bitbm25_match_array`, `score` (Functions B's
six-argument form), `score_bound`, `leaf` → `parallel_safe`), Functions' declarations of `score_variant_bound`, `max_score`,
`max_score_bound`, `explain_score`, `explain_score_bound` → `parallel_safe`, `scan/shape.rs`
(`match_bound` → `parallel_safe` if A0 found it otherwise), `scan/plan.rs` (partial paths, bound calls
into `reltarget`), `scan/cost.rs` (`partial_row_scan`, `partial_matcher`), `scale.rs`
(`MAX_PARALLEL_WORKERS`, `PARALLEL_MIN_MATCHES`), `scan/exec.rs` (the interim refusal); Create bitbm25 `bench/det/pidinstr.c` (`pidinstr
<pid>` prints `ri_instructions` from `proc_pid_rusage`; built by `bench/det/build.sh`) and
`bench/det/backend_ab.py` (R36's planning gate under a postmaster).

**Interfaces:**
```rust
// scale.rs
pub(crate) static MAX_PARALLEL_WORKERS: pgrx::GucSetting<i32>;   // bitbm25.max_parallel_workers, -1..1024, 0 until D6 (R33)
pub(crate) static PARALLEL_MIN_MATCHES: pgrx::GucSetting<i32>;   // bitbm25.parallel_min_matches, 0..INT_MAX, 100000
pub(crate) fn worker_cap() -> i32;   // min(max_parallel_workers_per_gather, MAX_PARALLEL_WORKERS or the former when -1)
// cost.rs: Postgres's divisor (workers + max(0, 1 − 0.3·workers) with leader participation)
pub(crate) fn partial_row_scan(e: &Estimate, ordered: bool, workers: i32) -> (f64, f64, f64 /* rows */);
pub(crate) unsafe fn partial_matcher(rel: *mut pg_sys::RelOptInfo, workers: i32) -> (f64, f64, f64);
// plan.rs
unsafe fn add_partial_paths(root, rel, base: &Private, built: &Built, est: &Estimate, ordered: Option<(Vec<SortKey>, Vec<String>, *mut pg_sys::List)>);
/// R6: the query has aggregates, GROUP BY, grouping sets, HAVING or window functions, or a target
/// entry holding one of `keys`' bound calls is volatile, set-returning or costs more than
/// 10 × cpu_operator_cost (make_sort_input_target would postpone it).
unsafe fn bound_call_flattened(root: *mut pg_sys::PlannerInfo, keys: &[i64]) -> bool;
```
```python
# bench/det/backend_ab.py REPS 'A <pg-dir> <data-dir> <port>' 'B …' <workload.sql> <open.sql>
# Starts each side's postmaster under target/det/measure (no ASLR, fixed seeds; backends fork from
# it), connects once per run, reads pidinstr(pg_backend_pid()) before and after the file's
# statements, subtracts the open file's count, alternates sides; prints medians as ab.py does.
```
Offered (spec §3) for a single-index `Row` or `Matcher` scan when `(*rel).consider_parallel`,
`est.matches ≥ PARALLEL_MIN_MATCHES` (matcher: `rel->tuples`), `worker_cap() > 0`; never for count
and aggregate modes, `Mode::Multi`, parameterized paths, `max_score` (R14), a relation with bound
calls in a query R6 names (`bound_call_flattened`), filter-only paths beside a plain plan, or (from C1) partition children with scores or global statistics. Workers: row scan
`min(est.segments − 1, worker_cap())` (none below 1); matcher `compute_parallel_worker(rel,
rel->pages, -1, max_parallel_workers_per_gather)` capped by `worker_cap()`. Non-partial bitbm25 paths
keep `parallel_safe = false` (0b's palloc0), so a whole scan never runs under a Gather in a join,
where its scores would be read in the leader. Bound calls: when the
relation has any and `bms_membership(root->all_baserels) == BMS_SINGLETON`, each goes into
`rel->reltarget` with `add_column_to_pathtarget` (R6), only when a partial path is actually added
(a serial-only plan keeps 0b's target); a relation with bound calls in a join gets no
partial paths. Until B3, executing a parallel-aware scan raises 0b's `query-unsupported` (in
`exec.rs`'s `begin`, listed in this task's files)
(`max_parallel_workers` stays 0, so only tests that set it plan one).

- [ ] **Step 1: Write the failing tests** (helper `force_parallel(w)`: `max_parallel_workers_per_gather
  = w`, `parallel_setup_cost = 0`, `parallel_tuple_cost = 0`, `min_parallel_table_scan_size = 0`,
  `bitbm25.max_parallel_workers = w`, `bitbm25.parallel_min_matches = 0`; table 20,000 rows,
  `target_segment_count = 8`):
  - `functions_parallel_safe`: `proparallel = 's'` for `bitbm25_match`, `bitbm25_match_array`, both
    `match_bound`s, the six-argument `score`, `score_bound`, `leaf`, `score_variant_bound`, `max_score`,
    `max_score_bound`, `explain_score`, `explain_score_bound`, `highlight_bound`.
  - `partial_paths_offered`: `force_parallel(4)`, `EXPLAIN (COSTS OFF)` of the unordered and the
    `ORDER BY score DESC LIMIT 10` query → `Gather` / `Gather Merge` over `Parallel Custom Scan
    (bitbm25)`, `Workers Planned: 4`; the matcher tree `body ==> 'w1' OR note = 'x'` → `Parallel
    Custom Scan (bitbm25)` with `Mode: matcher`.
  - `partial_paths_withheld`: no `Parallel Custom Scan` for: `count(*)` taking the count scan; Query
    shape's two-index table; a `LATERAL` parameterized scan; `bitbm25.max_score(ctid)`; matches
    below `parallel_min_matches`; `bitbm25.max_parallel_workers = 0`; a one-segment index; `posts p
    JOIN authors a .. ORDER BY bitbm25.score(p.ctid)`; `array_agg(id ORDER BY bitbm25.score(ctid))`,
    `percentile_cont(0.5) WITHIN GROUP (ORDER BY bitbm25.score(ctid))`, `count(DISTINCT
    bitbm25.score(ctid))`, `sum(bitbm25.score(ctid)) OVER ()`, `.. GROUP BY n HAVING
    max(bitbm25.score(ctid)) > 1`, the pagination query `SELECT id, bitbm25.score(ctid) s, count(*)
    OVER () FROM t WHERE body ==> 'w1' ORDER BY s DESC LIMIT 10`, `SELECT id, bitbm25.score(ctid) FROM
    t WHERE body ==> 'w1' GROUP BY id` (a primary key), `SELECT bitbm25.score(ctid) + random() ..
    ORDER BY 1` — each also run and equal to the serial answer.
  - `plain_plans_unchanged`: at Postgres's default `max_parallel_workers_per_gather = 2` (with
    `bitbm25.max_parallel_workers = 0`, the registered default), `EXPLAIN (COSTS OFF)` of the default
    top 10, count and filter queries on one table equals W3's text (pinned strings); the same for a
    `posts JOIN authors` top 10 and a `posts JOIN big ON big.post_id = posts.id WHERE posts.body ==> 'w1'`
    with `big` an unindexed 200,000-row table (where Postgres may now plan a Gather over `big`), whose
    W3 texts are pinned too (a changed join plan is ledgered and goes to D6's join workloads and open
    item 4, not silently accepted).
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18, 17 → pass.
- [ ] **Step 5: Planning under a postmaster** (R36, parent's go): `bench/det/backend_ab.py 6` with the
  W3 install against this commit's, both at the default `max_parallel_workers_per_gather =
  2` and `bitbm25.max_parallel_workers = 0`, over A10's `plan-*.sql` files and a `posts JOIN authors`
  EXPLAIN file (5,000 statements each) → ≤ 1.005. Over it, stop: the choice is the user's (open item
  4); apply their answer before going on.
- [ ] **Step 6: Commit** `pg: parallel-safe markers and partial paths (planning)`.

### Task B3 (pg): Parallel row-scan execution

**Files:** Modify `pg/src/scan/exec.rs` (`EXEC_METHODS`' DSM and shutdown callbacks, `Parallel`
state, part claiming, the ordered merge, the shared threshold), `pg/src/view.rs` (`open_entries`),
`pg/src/page/manifest.rs` (R13), `scale.rs` (`PARALLEL_PENDING_BYTES`).

**Interfaces:**
```rust
// scale.rs
pub(crate) static PARALLEL_PENDING_BYTES: pgrx::GucSetting<i32>;   // bitbm25.parallel_pending_bytes, bytes, 64MB, 0..(1 GB − 1) (dsa_allocate's limit without DSA_ALLOC_HUGE), Userset
// manifest.rs (R13)
pub(crate) fn entries_to_bytes(e: &[SegmentEntry]) -> Vec<u8>;
pub(crate) fn entries_from_bytes(b: &[u8]) -> Vec<SegmentEntry>;
// view.rs: the leader's parts and exclusions, never the metapage; pending from bytes or entries
pub(crate) fn open_entries(rel: &PgRelation, incarnation: u64, generation: u64, desc: Arc<Descriptor>, entries: Vec<SegmentEntry>, pending: PendingSource) -> View;
// pending.rs: the entries between r's head and tail decoded under `desc` (the leader's), not the current metapage's
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Descriptor) -> Vec<(u64, bitbm25::SchemaId, OwnedRow)>;
pub(crate) enum PendingSource { None, Bytes(Vec<u8>), Entries(PendingRef) }
// exec.rs: the fixed chunk (shm_toc), repr(C)
#[repr(C)] struct Shared {   // these fields at least; the layout is the builder's (spec "Left to the builder")
    parts_next: AtomicU32, launched_done: AtomicU32,
    lock: AtomicU32, threshold_len: u32, threshold: [u8; 1024],   // SortTuple::to_bytes; too long: unused
    desc: (pg_sys::dsa_pointer, u64),   // the leader's Descriptor::encode: workers never read the metapage's
    entries: (pg_sys::dsa_pointer, u64), stats: (pg_sys::dsa_pointer, u64), pending: (pg_sys::dsa_pointer, u64),
    values: (pg_sys::dsa_pointer, u64), // the evaluated custom_exprs the statistics were computed for, encoded
    pending_ref: [u8; 40],   // PendingRef (head, tail) when the pending part is built by its claimant
    counters: [AtomicU64; 12],
}
struct DsmThreshold(*mut Shared);   // impl SharedThreshold: get() parses the buffer under the lock
```
Spec §3 "Shared state" and "Work": `EstimateDSMCustomScan` returns `size_of::<Shared>()`;
`InitializeDSMCustomScan` (leader) opens its view, evaluates its values, builds its predicate,
computes `Search::stats` over every part, and writes its descriptor (`Descriptor::encode`: a
concurrent insert may publish a newer one, which workers must not read), entries, statistics and the
pending list as one part (built under that descriptor, `read_pending_under`) (R13: bytes from `Builder::write_to` over the entries between the view's head and tail when
they fit `parallel_pending_bytes`, else that `PendingRef`) into `es_query_dsa`;
`ReInitializeDSMCustomScan` resets `parts_next`, the threshold and `launched_done`, keeps the counters
summing across rescans (EXPLAIN ANALYZE reports the whole execution, as Postgres's own counters do), and
keeps the descriptor, entries and pending part (R13); it evaluates `custom_exprs` again (initplan
parameters a Gather re-sends before this call can change a query text) and, when the encoded values
differ byte for byte from `values`, computes the statistics again into a fresh DSA chunk and frees the
old one;
`InitializeWorkerCustomScan` attaches. Every participant claims part indexes from
`parts_next` until exhausted; each part is searched by `Search::in_schema(schema, vec![part],
pred)?.with_stats(shared)` (`.order(keys)`, `bounded(k, DsmThreshold)` when `k > 0`, score-only orders
included). Unordered: a part's matches sorted by id, emitted, then the next claim. Ordered: each
claimed part's cursor is started (first refill) before the next claim; after the counter is
exhausted the participant merges its cursors by full `SortTuple` (a heap of heads). Threshold: after
`ExecScan`'s quals pass, the id joins the participant's `accepted`; at the k-th distinct one the
buffer takes that row's tuple if it sorts before the stored one (spec §3; exec.rs's serial rule).
A parallel-aware node can run without its shared state: Gather runs no `InitializeDSMCustomScan` when
`es_use_parallel_mode` is off (a row-limited execution on 18, e.g. PL/pgSQL `SELECT .. INTO` or an SPI
call with a count; an extended-protocol row limit on 17). With no `Shared`, the scan runs serially:
its own view, every part, a local `HostThreshold`, and the matcher over `table_beginscan` (B4). The
leader keeps its own `dsa_area*` from `InitializeDSMCustomScan` (`es_query_dsa` is set only during
those calls). That area can itself be NULL: Postgres falls back to a context with no DSM segment and
no workers (interrupts held, no session DSM, segments exhausted), as `nodeBitmapHeapscan.c` checks
("If there's no DSA, there are no workers"). `InitializeDSMCustomScan` and `ReInitializeDSMCustomScan`
then write nothing and the scan runs serially as above; B4's matcher the same. A test hook
`TEST_NO_DSA` forces that branch. Wait injection point `bitbm25-parallel-after-dsm` after the leader wrote the DSA (t/040).
Counters: each participant adds its `HostCounters` into `counters` at its end and bumps
`launched_done`; the leader's `ShutdownCustomScan` copies the sums when `launched_done` equals the
participants that ran, else EXPLAIN says `Worker Engine Counters: not collected`.

- [ ] **Step 1: Write the failing tests** (`force_parallel`; 20,000 rows, `target_segment_count = 8`,
  500 pending rows; compared statements run with no row limit, `client.select(q, None, ..)`; helper
  `workers_launched(sql) -> i64` reads `Workers Launched` from `EXPLAIN (ANALYZE, FORMAT JSON)`, and
  every test below asserts it ≥ 1 for one of its statements):
  - `parallel_equals_serial`: 30 queries × {unordered; `ORDER BY score DESC LIMIT 10`; `LIMIT 100`;
    `ORDER BY n, id LIMIT 50` (a covered `n`); `ORDER BY score DESC, id`} × workers {1, 3, 7} ×
    `parallel_leader_participation` {on, off} → as sets of (id, score bits) equal the serial plan's;
    in order where the `ORDER BY` ends in `id`.
  - `parallel_scores_above_gather_merge`: `SELECT id, s FROM (SELECT id, bitbm25.score(ctid) s FROM t
    WHERE body ==> 'w1' ORDER BY s DESC LIMIT 20) q ORDER BY id`; `SELECT id, bitbm25.score(ctid) * 2
    FROM t WHERE body ==> 'w1'`; `rank() OVER (ORDER BY s DESC)` over the first query's subquery →
    plan `Parallel Custom Scan` and equal serial.
  - `parallel_threshold_from_accepted_only`: a role under `USING (id % 7 <> 0)` where the 20 best
    rows of `w1` have `id % 7 = 0` → `LIMIT 10` equals serial.
  - `parallel_pending_from_entries`: `SET bitbm25.parallel_pending_bytes = 0` → equal.
  - `parallel_rescan_new_text`: `SELECT o.id, (SELECT array_agg(id) FROM (SELECT id FROM t WHERE body
    ==> (SELECT q FROM qs WHERE qs.id = o.qid) ORDER BY bitbm25.score(ctid) DESC LIMIT 5) x) FROM o`
    (three rows of `o`, three texts with disjoint terms) under `force_parallel(4)` → equal serial; the
    matcher form too (B4).
  - `parallel_rescan`: `SELECT g, q.id FROM generate_series(1, 3) g, (SELECT id FROM t WHERE body ==>
    'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 5) q` under `SET enable_material = off,
    enable_hashjoin = off, enable_mergejoin = off` → equal serial (`ReInitializeDSM` runs).
  - `parallel_counters`: `EXPLAIN ANALYZE` of an unordered query with no score and no `LIMIT` (the
    `for_each` path; workers run to the end) → `Segments` and `Rows Scored` equal the serial plan's.
  - `parallel_no_dsa`: `TEST_NO_DSA` on, `force_parallel(4)` → the row scan and the matcher equal serial.
  - `parallel_plan_without_dsm`: under `force_parallel(4)`, a PL/pgSQL function doing `SELECT
    array_agg(id ORDER BY id) INTO r FROM (..parallel top 10..)` and `client.select(q, Some(5), ..)` →
    equal serial (on 18 these run the parallel-aware node with no DSM).
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17 → pass.
- [ ] **Step 5: Commit** `pg: parallel row scans (parts claimed, shared statistics and threshold)`.

### Task B4 (pg): Parallel matcher scan

**Files:** Modify `pg/src/scan/matcher.rs` (`Batches` over a `ParallelTableScanDesc`), `scan/exec.rs`
(the matcher's DSM: `table_parallelscan_estimate`, `_initialize`, `_reinitialize`, the statistics
from the DSA).

**Interfaces:**
```rust
// matcher.rs: as Query shape's `new`, with the scan given
pub(crate) unsafe fn new_parallel(heap: pg_sys::Relation, estate: *mut pg_sys::EState, pscan: pg_sys::ParallelTableScanDesc, sources: Vec<BatchSource>, contributions: bool) -> Batches;
```
- [ ] **Step 1: Write the failing test** `parallel_matcher_equals_serial`: `body ==> 'w1' OR note =
  'x'` (note uncovered), 20,000 rows, `force_parallel(3)` → `Parallel Custom Scan (bitbm25)`, `Mode:
  matcher`, `workers_launched` ≥ 1; rows and scores (bits) equal serial; with
  `parallel_leader_participation = off` too; and through `client.select(q, Some(5), ..)` (no DSM: a
  serial `table_beginscan`).
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17 → pass.
- [ ] **Step 5: Commit** `pg: parallel matcher scans over Postgres's parallel heap scan`.

### Task B5 (pg): Parallel build

**Files:** Modify `pg/src/am.rs` (`amcanbuildparallel = true`, `ambuildphasename`), `pg/src/build.rs`
(`ParallelContext`, `bitbm25_parallel_build_main`, progress, the summary NOTICE, the restart, two
injection points), `scale.rs` (`BUILD_SUMMARY_MIN_DURATION`); Create
`pg/docs/errors/parallel-build-restarted.md`.

**Interfaces:**
```rust
// build.rs
#[repr(C)] struct BuildShared {
    heap: pg_sys::Oid, index: pg_sys::Oid, concurrent: bool, budget: u64,   // maintenance_work_mem / participants, ≥ 32 MB
    restart: AtomicU32, participants: u32,
    broken_hot_chain: AtomicBool,   // any participant's ii_BrokenHotChain; the leader ORs it into (*info).ii_BrokenHotChain
    desc_len: u32, scratch_len: u32, paths_len: u32,  // descriptor bytes, scratch path, reported jsonb paths follow (R16)
}   // then (rows, heap_tuples) AtomicU64 slots for nworkers + 1 participants; the layout is the builder's
#[no_mangle] #[pg_guard]
pub unsafe extern "C-unwind" fn bitbm25_parallel_build_main(seg: *mut pg_sys::dsm_segment, toc: *mut pg_sys::shm_toc);
// progress: PROGRESS_CREATEIDX_SUBPHASE 2 scanning table, 3 merging segments, 4 publishing segments
#[pg_guard] unsafe extern "C-unwind" fn ambuildphasename(phase: i64) -> *mut std::ffi::c_char;
#[cfg(any(test, feature = "pg_test"))] pub(crate) static WORKERS_LAUNCHED: AtomicU64;  // pcxt->nworkers_launched of the last build
#[cfg(any(test, feature = "pg_test"))] pub(crate) static RESTARTS: AtomicU64;
// scale.rs
pub(crate) static BUILD_SUMMARY_MIN_DURATION: pgrx::GucSetting<i32>;   // bitbm25.build_summary_min_duration, ms, -1..INT_MAX, 60000
pub(crate) static ENABLE_PARALLEL_BUILD: pgrx::GucSetting<bool>;   // bitbm25.enable_parallel_build, Userset, on (the spec's default,
// Postgres's max_parallel_maintenance_workers deciding); off: ambuild ignores ii_ParallelWorkers and builds serially —
// the mechanism by which D6 ships parallel builds off if the size/build check fails them
```
Spec §2 throughout: the pre-pass (R2 sizing, jsonb discovery) serially first; a positive
`(*info).ii_ParallelWorkers` creates `CreateParallelContext("pg_bitbm25",
"bitbm25_parallel_build_main", n)` with the table's `ParallelTableScanDesc` (the build's snapshot:
`SnapshotAny`, or a registered MVCC snapshot under `CREATE INDEX CONCURRENTLY`, as
`_bt_begin_parallel`); every participant runs the build callback over `table_beginscan_parallel`,
cutting `p<participant>-<n>.seg` files at its budget in the leader's scratch directory (R15); the
leader merges with `merge_files(target, cap)` and publishes once. Restart (R16): the leader deletes
the scratch files, publishes the reported paths (`descriptor::extend`), logs
`parallel-build-restarted` (R32) and runs 0b's serial `build`. The leader calls
`WaitForParallelWorkersToFinish`, `DestroyParallelContext` and `ExitParallelMode` before it merges,
publishes, extends the descriptor or restarts; workers write into the leader's directory by path and
never own a `TempDir` (its `Drop` deletes the directory). The leader participates as a scanner, so it
sets and obeys the restart flag too; with no worker launched it runs the serial build instead (as
`_bt_begin_parallel`); under CIC it unregisters the snapshot it registered. Every participant's
`ii_BrokenHotChain` reaches the leader's `IndexInfo` (Postgres then sets `indcheckxmin`), as
nbtsort's shared flag does. Order: the leader publishes the pre-pass descriptor before launching
workers (0b's order); on a restart `descriptor::extend` publishes the reported paths and 0b's serial
`build` runs with the descriptor `extend` returned, so its own pre-pass only adds paths. Injection
points `bitbm25-parallel-build-after-prepass` (a wait point for t/040),
`bitbm25-parallel-build-before-publish` and `bitbm25-parallel-build-restart`. A build of at least
`build_summary_min_duration` ends with `NOTICE: bitbm25 build: <rows> rows, <segments> segments,
<bytes> bytes, <workers> workers, <seconds> s`.

- [ ] **Step 1: Write the failing tests:**
  - `parallel_build_equals_serial`: `b (id int, title text, body text, n int, meta jsonb)` 30,000
    rows, `ALTER TABLE b SET (parallel_workers = 2)`, bitbm25 on `(title, body, n, meta)`; built with
    `SET max_parallel_maintenance_workers = 2, maintenance_work_mem = '96MB'` (`WORKERS_LAUNCHED ==
    2`) and a copy with `max_parallel_maintenance_workers = 0` → 40 queries (OR, AND, phrase, `n`
    filters, `meta` paths) give equal (id, score bits); the NOTICE under `build_summary_min_duration =
    0` reads `2 workers`.
  - `parallel_build_target_count`: the same table, `target_segment_count = 3` → 3 segments,
    `WORKERS_LAUNCHED == 2`.
  - `parallel_build_restart`: `TEST_PREPASS_ROWS = 100` and rows past 100 bringing new jsonb paths →
    `WORKERS_LAUNCHED == 2`, `RESTARTS` +1, the published descriptor's path set equal to the serial
    build's, queries equal the serial build's.
  - `build_summary_default_quiet`: default setting → no NOTICE for a sub-second build.
  - `phase_names`: `pg_indexam_progress_phasename((SELECT oid FROM pg_am WHERE amname = 'bitbm25'),
    n)` for n = 2, 3, 4 → `scanning table`, `merging segments`, `publishing segments`.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17 → pass.
- [ ] **Step 5: Commit** `pg: parallel index builds`.

### Task B6: TAP 040, Part B's gate and review

**Files:** Create `pg/t/040_parallel.pl`; modify `bench/scale.py` (`WAVE_SETUP` of a 5M-row table and
of a copy indexed with `target_segment_count = 8`; `WAVE_WORKLOADS`: parallel top 10 and count with 4
workers vs serial at 5M rows, today's top 10 and count on the `target_segment_count = 8` copy;
`BUILD_WORKLOADS`: `CREATE INDEX` with 1, 2, 4 workers), `pg/README.md`.

- [ ] **Step 1: `t/040_parallel.pl`** (every table `SET (parallel_workers = 2)`, `maintenance_work_mem =
  '96MB'`, `bitbm25.build_summary_min_duration = 0`; each build asserts `2 workers` in its NOTICE,
  which reports launched workers):
  - (a) parallel scans (`force_parallel(4)`) while two sessions insert and one runs `VACUUM` in a loop
    for 30 s: every query's rows equal the serial plan's under the same snapshot (`REPEATABLE READ`,
    both plans in one transaction), and `EXPLAIN ANALYZE` shows `Workers Launched` ≥ 1;
  - (b) `parallel_view_is_leaders`: the wait point `bitbm25-parallel-after-dsm` (B3) holds the leader
    after it wrote the DSA; a flush, a merge and an insert of a row with a new jsonb key (a new
    descriptor) commit meanwhile; the query (with a leaf on that key and pending rows) returns the rows
    of the view it wrote, with no `stats-missing-term`;
  - (c) a crash at `bitbm25-parallel-build-before-publish` during `CREATE INDEX` → after restart the
    index is absent; during `CREATE INDEX CONCURRENTLY` → left `indisvalid = false`, dropped and
    rebuilt; a crash at `bitbm25-parallel-build-restart` → the same two outcomes; a build without a
    crash → whole (`verify`);
  - (d) the restart under `CREATE INDEX CONCURRENTLY`: a session inserts a row with a new jsonb key
    while the wait point `bitbm25-parallel-build-after-prepass` (B5) holds the build after its
    pre-pass → `parallel-build-restarted` in the server log, the index valid, 30 queries equal a
    serial build's;
  - (e) a table with a bitbm25 index `old_idx (body)` and an unindexed column `x`; a `REPEATABLE
    READ` session opens its snapshot; HOT updates of `x` (no indexed column changes); then a parallel
    `CREATE INDEX new_idx ON .. (body, x)`, whose scan meets those broken chains →
    `pg_index.indcheckxmin` true for `new_idx`, and the old session's query plans with `old_idx` and
    answers as before.
- [ ] **Step 2: Run** `./check.sh 18` and `17` → pass.
- [ ] **Step 3: Gate** (parent's go), as A10: judged with `max_parallel_*` 0 (the presence of the
  markers, partial-path code and the build's `amcanbuildparallel` path) → queries and planning ≤
  1.005, `REINDEX` ≤ 1.03; reported (instructions): today's workloads on an index with
  `target_segment_count = 8` against one without (spec §9: what 8 segments cost today's serial
  queries; the README states it beside D6's parallel gain). Builds with workers are wall clock only
  (a participant's instructions can't be counted from the leader): D6 judges them.
- [ ] **Step 4: Review** by a fresh reviewer (spec §§2, 3, 9's maintenance options); fix blocking
  findings. **Step 5: Commit** `execution and scale B: TAP, gate, review fixes`. **Step 6:** On the
  parent's go, merge `piece-es-b` into `wave4`; suites green on the merge.

---

# Part C: partitions and `partition_by`

### Task C0: Refresh

- [ ] Cut `piece-es-c` from `wave4` after Part B merged into it; re-check B's names; suites green; ledger. Pin the
  descriptor fingerprint of `CREATE INDEX ON t USING bitbm25 (body)` (default options) for C5's
  `descriptor_v4_unchanged`. Commit `ledger: part C pre-flight`.

### Task C1 (pg): Partitioned tables: planning the children

**Files:** Modify `pg/src/scan/plan.rs` (`set_rel_pathlist`: children planned, parents passed,
dummy children skipped; `operator-without-index` names the partition; partial paths withheld per
spec §4), `pg/docs/errors/operator-without-index.md` (the partition case),
`pg/docs/errors/query-unsupported.md` (the retired partitioned-table case).

**Interfaces:**
```rust
/// The top parent's relid of an append-relation child (walking append_rel_array's parent_relid);
/// None for a base relation.
pub(crate) unsafe fn top_parent(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Option<pg_sys::Index>;
```
The hook plans `RELOPT_OTHER_MEMBER_REL` children whose top parent's RTE is `RTE_RELATION` (R37)
with their own indexes, returns at once for every `rte->inh` parent and for `IS_DUMMY_REL`
children; 0b's "partitioned table or inheritance parent" refusal goes. Children also get 0b's
filter-only paths (they compete on cost, as for base relations). Children get no partial paths when the query binds scores (C2) or
`partition_statistics = global` (C3).

- [ ] **Step 1: Write the failing tests** (`docs_p (id int, tenant int, body text) PARTITION BY RANGE
  (id)`, four partitions of 2,500 rows and a default one; `CREATE INDEX ON docs_p USING bitbm25
  (body)`):
  - `partitions_plan_children`: `WHERE body ==> 'w1'` → `Append` over five `Custom Scan (bitbm25)`;
    rows equal the union of each partition queried alone.
  - `partition_pruning`: `AND id < 2000` → one child scan; `AND id < 0` → no error, 0 rows.
  - `intermediate_partitioned`: one partition itself `PARTITION BY LIST (tenant)` → leaf scans.
  - `inheritance_parent`: `CREATE TABLE c1 () INHERITS (base)` ×2, bitbm25 indexes on `base` (the
    parent is its own member) and on each child → `Append`, rows equal; without the index on `base` →
    `operator-without-index` naming `base`.
  - `union_all_arms_unchanged` (R37): `SELECT id FROM t WHERE body ==> 'w1' UNION ALL SELECT id FROM t
    WHERE body ==> 'w2'` behaves as at W3 (`operator-without-index`); with `OFFSET 0` in each arm it
    returns both arms' rows.
  - `children_filter_only_paths`: a partitioned table with a covered `n` and no `==>`: `WHERE n = 5`
    offers the filter-only path per child (`LAST_PATHS`), rows equal.
  - `unindexed_partition_raises`: `CREATE INDEX ON ONLY docs_p ..` then indexes on three of four
    partitions → `operator-without-index` naming the fourth.
  - `count_over_partitions`: `count(*)` → `Aggregate` over `Append`, exact.
  - `plan_tests.rs`'s 0b test of the refused partitioned table turns into
    `partitioned_table_planned` (the same statement returns rows).
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18, 17 → pass.
- [ ] **Step 5: Commit** `pg: ==> over partitioned tables and inheritance children`.

### Task C2 (pg): Scores over partitions

**Files:** Create `pg/t/045_partitions.pl` (its first case; C6 adds the crash case); modify `pg/src/sql.rs` (`score_bound_part`, `score_variant_bound_part`,
`explain_score_bound_part`), `pg/src/scan/mod.rs` (their lookups), `pg/src/scan/plan.rs`
(`bind_scores_part`, `is_score_of`, `supported_pathkeys` over child members), `pg/src/scan/exec.rs`
(lookup by K and `tableoid`), `pg/docs/functions/internal.md`.

**Interfaces:**
```rust
// sql.rs, schema bitbm25, STABLE PARALLEL SAFE, internal
fn score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64) -> Option<f32>;
fn score_variant_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> Option<f32>;
fn explain_score_bound_part(tid: pg_sys::ItemPointerData, rel: pg_sys::Oid, k: i64, v: i32) -> pgrx::JsonB;
// plan.rs: at the first child's hook (an existing binding's K is reused, as 0b's bind_scores does):
// every score call whose ctid names the top parent or any of its children, in processed_tlist,
// the equivalence classes (ec_members; on 18 also ec_childmembers), PlaceHolderVars, append-rel
// translations and the base lists 0b walks, becomes score_bound_part(ctid, tableoid, K) with that
// relation's own Vars; adds the tableoid Var (attr_needed) to the top parent's, every intermediate
// parent's and every child's reltarget.
unsafe fn bind_scores_part(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, top: pg_sys::Index) -> Vec<i64>;
```
`exec::score_bound_part` finds, among the nearest scans registered with K, the one whose heap's oid
is `tableoid`. `max_score` over a partitioned parent → `query-unsupported` (R14).

- [ ] **Step 1: Write the failing tests** (C1's `docs_p`):
  - `partition_top_k_merge_append`: `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` → `Limit` over
    `Merge Append` over the children's ordered scans, each with `Limit Hint: 10`; rows and scores
    equal the top 10 of the union of each partition's own query.
  - `partition_scores_everywhere`: the score in the select list; only in `ORDER BY`; `rank() OVER
    (ORDER BY bitbm25.score(ctid) DESC)`; `max(bitbm25.score(ctid))` grouped by `tenant`; an outer
    level `SELECT * FROM (SELECT id, bitbm25.score(ctid) s FROM docs_p WHERE body ==> 'w1') q WHERE s
    > 0`; under an intermediate partitioned table → each row's score equals its partition's own query
    (bits). Each statement raised under 0b's binding (recorded in the test's comment).
  - `equal_ctids_across_partitions`: two partitions' rows at ctid `(0,1)` with different scores →
    each row its own.
  - `variant_scores_over_partitions`: `bitbm25.score(ctid, k1 => 2)` → `score_variant_bound_part`,
    equal to each partition's own variant.
  - `max_score_over_partitions_refused`: `query-unsupported`.
  - `score_bound_part_missing` (R7, in `t/045_partitions.pl`: a fresh session, since `scan/mod.rs`'s
    `cached` keeps function oids per backend): `ALTER EXTENSION pg_bitbm25 DROP FUNCTION
    bitbm25.score_bound_part(tid, oid, bigint); DROP FUNCTION ..` → a scored partitioned query in a new
    session raises `query-unsupported` whose HINT says to recreate the extension.
  - `highlight_over_partitions`: Functions' rule stands (its final review M4: partitioned indexes are
    skipped): `bitbm25.highlight(body, query => 'w1')` over `docs_p` marks as standalone; with no
    `query`, `highlight-no-query`, never `not-a-bitbm25-index`.
  - `no_partial_paths_for_scored_children`: `force_parallel(4)` with a score → no `Parallel Custom
    Scan`; without a score → `Parallel Append` over parallel children.
- [ ] **Step 2: Run** → fails. **Step 3: Implement** (`#[cfg(feature = "pg18")]` for
  `ec_childmembers`). **Step 4: Run** on 18 **and** 17 → pass.
- [ ] **Step 5: Commit** `pg: scores over partitions bound by (tableoid, ctid)`.

### Task C3 (pg): Global partition statistics

**Files:** Modify `pg/src/scale.rs` (`PARTITION_STATISTICS`, the per-execution cache),
`pg/src/scan/exec.rs` (`with_stats` over the sum), `scan/plan.rs` (EXPLAIN line); Create
`pg/docs/errors/partition-statistics-mismatch.md`.

**Interfaces:**
```rust
#[derive(Clone, Copy, PartialEq, Eq, pgrx::PostgresGucEnum)]
pub(crate) enum PartitionStatistics { Partition, Global }
pub(crate) static PARTITION_STATISTICS: pgrx::GucSetting<PartitionStatistics>;  // bitbm25.partition_statistics, Userset, partition
/// Every leaf partition's index statistics for `pred`'s scored fields, summed (pruned partitions
/// included). The leaves are listed from the table (`find_all_inheritors` on the top parent), and each
/// must have a valid bitbm25 index attached under the scanned index's top partitioned index (found
/// through `pg_inherits` of the indexes), opened AccessShareLock; a leaf without one — a foreign-table
/// partition, which Postgres's partitioned indexes skip, or one left out after CREATE INDEX ON ONLY —
/// raises query-unsupported naming it, pruned or not, never a smaller sum;
/// fields matched by (index column, jsonb path); different analyzers, k1 or b →
/// partition-statistics-mismatch. Once per (es_query_cxt, top parent, scored (field, term) set) (R29).
pub(crate) unsafe fn global_stats(estate: *mut pg_sys::EState, top_parent: pg_sys::Oid, index: &PgRelation, pred: &bitbm25::Pred) -> bitbm25::CollectionStats;
/// Each field of `from` (the scan's own index) as the same (index column, jsonb path) field of `to`
/// (another partition's index), None where `to` lacks it: `pred` is rewritten into `to`'s numbering
/// (`Pred` leaves' `field`) to read its statistics, and the result mapped back before summing.
pub(crate) fn field_map(from: &crate::descriptor::Descriptor, to: &crate::descriptor::Descriptor) -> Vec<Option<u16>>;
#[cfg(any(test, feature = "pg_test"))] pub(crate) static GLOBAL_STATS_GATHERS: AtomicU64;
```
Spec §4 "Statistics"; an inheritance parent under `global` → `query-unsupported` (R29), and so is a
child whose bitbm25 index is not attached to a partitioned index of the top parent (HINT: `CREATE
INDEX ON <parent> ..`, or `ALTER INDEX <parent index> ATTACH PARTITION ..`); EXPLAIN ANALYZE shows
`Partition Statistics: global`.

- [ ] **Step 1: Write the failing tests:**
  - `global_equals_one_index`: `SET bitbm25.partition_statistics = global` → every row's score (bits)
    equals a non-partitioned copy with one index; with `AND id < 2000` (pruned) the same scores.
  - `global_mismatch_error`: one partition's index made with `k1 = 1.5` → 22023
    `partition-statistics-mismatch`, DETAIL naming both indexes and `k1`.
  - `global_follows_set`: a prepared statement under `force_generic_plan`, executed under `partition`
    then after `SET .. global` → scores change accordingly.
  - `global_once_per_execution`: `GLOBAL_STATS_GATHERS` +1 for a five-child query.
  - `global_two_searches_one_statement`: `(SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==>
    'w1' OFFSET 0) UNION ALL (SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w2 w3' OFFSET
    0)` and a `LATERAL` over three query texts → each score equals the one-index copy's;
    `GLOBAL_STATS_GATHERS` +2 and +3.
  - `global_field_numbering`: two partitions whose indexes discovered the same jsonb paths in
    different orders → global scores equal the one-index copy's.
  - `global_inheritance_refused`: C1's inheritance parent → `query-unsupported`; a partition whose index
    was made on it alone (`CREATE INDEX ON ONLY` the parent, never attached) → `query-unsupported`.
  - `global_unindexed_leaf_refused`: under `global`, (a) a foreign-table partition (`CREATE FOREIGN DATA
    WRAPPER dummy; CREATE SERVER s FOREIGN DATA WRAPPER dummy; CREATE FOREIGN TABLE .. PARTITION OF
    docs_p ..`) pruned by the `WHERE`, and (b) after `CREATE INDEX ON ONLY` with all but one partition's
    index attached, that partition pruned → each raises `query-unsupported` naming the partition.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18, 17 → pass.
- [ ] **Step 5: Commit** `pg: bitbm25.partition_statistics = global`.

### Task C4 (engine): Segment key bounds and segment skipping

**Files:** Modify `src/lib.rs` (`ColumnBounds`, `Segment::column_bounds`, `search_tree`), `src/scan.rs`
(`segment_keep`'s `IsNull`, `In`, `Prefix` arms and NULL-only columns), `src/column.rs` (bounds over
non-NULL values, computed on first use in a `OnceLock`, as `ColumnData::range`: no work at open),
`tests/execution_scale.rs`.

**Interfaces:**
```rust
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnBounds { pub min_max: Option<(Value<'static>, Value<'static>)>, pub nulls: bool }
impl Segment { pub fn column_bounds(&self, col: u16) -> ColumnBounds; }  // a column the segment lacks: {None, true}
```
`segment_keep` (spec §5 "Queries"): `IsNull` FALSE for a segment with no NULL key, TRUE for one whose
keys are all NULL (every comparison here through `pg_cmp`, so NaN sorts greatest, as Postgres's
order); `In` FALSE when every listed value lies outside `[min, max]` (a NULL in the list
lies outside), else unsettled; `Prefix` FALSE when no key with that prefix can lie in `[min, max]`
(bytewise); a NULL-only column settles `IsNull` TRUE and every comparison UNKNOWN (the segment
skipped). `search_tree` applies `segment_keep` to the plan root's top-level `And` filters and skips
a segment that settles FALSE or UNKNOWN (statistics are gathered before, from every segment);
`ScanCounters.segments_pruned` counts it.

- [ ] **Step 1: Write the failing tests:**
  - `column_bounds_cases`: `n` values {3, 7, NULL} → `{Some((3, 7)), true}`; all NULL → `{None,
    true}`; none NULL → `{Some, false}`; a lacking column → `{None, true}`; floats {1.0, NaN} → max
    NaN; keywords by bytes.
  - `segment_keep_arms`: on keys [10, 20]: `IsNull` pruned; `In [1, 2, 3]` pruned; `In [NULL, 1]`
    pruned; `In [1, 15]` kept; on keywords ["ac", "az"]: `Prefix "ab"` pruned, `Prefix "a"` kept,
    `Prefix ""` kept; an all-NULL segment: `IsNull` kept whole (no block test), `n = 5` pruned; a
    float segment [1.0, NaN]: `In [NaN]` kept, `In [2.0]` kept, `In [5.0e300]` kept (all inside
    [1.0, NaN] in Postgres's order).
  - `search_tree_skips_segments`: `Pred::And[Or[Leaf a, Leaf b], Filter n >= 10]` (the general path)
    over segments with `n` in 0–9 and 10–19 → `segments_pruned == 1`; hits equal
    `oracle::check_ranking_mass`'s reference for the same rows.
  - `pruning_leaves_answers`: 200 random `Pred`s with filters over 3 segments → hits equal with
    pruning and with a build of one segment.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** `cargo test` → pass.
- [ ] **Step 5: Commit** `engine: segment key bounds; IsNull, In and Prefix settle segments; the general path skips them`.

### Task C5 (pg): `partition_by`: option, descriptor, boundaries, routed builds

**Files:** Modify `pg/src/inspect.rs` (`index_info`'s `partition_by` key, R18: moved here from C6 so
C5's tests can read it), `pg/src/options.rs` (`partition_by` string option, `AccessExclusiveLock`),
`pg/src/descriptor.rs` (R17), `pg/src/build.rs` (boundaries; per-range builders in the serial and
parallel builds), `src/value.rs` (`Value::pg_cmp`, R30); Create `pg/docs/errors/partition-by-invalid.md`.

**Interfaces:**
```rust
// descriptor.rs
pub(crate) struct BaseDescriptor { /* .. */ pub(crate) partition_by: Vec<i16> }   // index columns; encoded only when non-empty
pub(crate) struct Descriptor { /* .. */ pub(crate) ranges: Option<Ranges> }       // outside the fingerprint
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ranges { pub(crate) cuts: Vec<Vec<bitbm25::Value<'static>>>, pub(crate) count: u16 }   // count: non-NULL ranges (cuts + 1); NULL keys form one more range, last
impl Ranges { pub(crate) fn range_of(&self, key: &[bitbm25::Value]) -> u16; }   // binary search by pg_cmp; any NULL → the last range
// build.rs
fn boundaries(heap: pg_sys::Relation, index: &PgRelation, desc: &Descriptor, sample: &[Vec<bitbm25::Value<'static>>]) -> Ranges;
#[cfg(any(test, feature = "pg_test"))] pub(crate) static BOUNDARY_SOURCE: std::sync::Mutex<&'static str>;  // "statistics" | "sample"
// src/value.rs
impl Value<'_> { pub fn pg_cmp(&self, other: &Value) -> Option<std::cmp::Ordering>; }
```
Spec §5 "Options", "Boundaries", "Writes". Version 5 descriptors store each cut as
`SortTuple::to_bytes` of its key values. Range count = `target_segment_count`, else `max(8, 2 ×
max_parallel_workers_per_gather)` at build, recorded in `ranges.count`; duplicate cuts merge (fewer
ranges, recorded). Cuts: one plain heap column with `ANALYZE` statistics → equal-frequency over the
MCVs and histogram together (`get_attstatsslot`; each histogram bin carries an equal share of the
non-MCV, non-NULL mass); else a reservoir sample of 30,000 keys taken in the pre-pass, which a
`partition_by` index without usable statistics always runs (0b skips it for one text field and no
jsonb). The cut rule
over a key distribution with R ranges: cut i (i = 1..R−1) is the smallest key k whose mass strictly
below k is at least i/R of the non-NULL mass; a cut equal to the previous one is dropped. So a key
holding more than 1/R of the rows stays whole in one range; a key equal to a cut belongs to the
range above it. Builds route rows to one builder per range (`budget / ranges` each), merge each range's
files apart (`merge_files` per range, `max_merged_segment_size` splitting inside a range); the
parallel build's participants route too, each with `budget / ranges` per range builder, naming files
`p<participant>-r<range>-<n>.seg` so the leader merges range by range, never across ranges.

- [ ] **Step 1: Write the failing tests:**
  - `partition_by_invalid`: a text field, a `text[]` column, a jsonb column, a keyword under the
    database's default (non-`C`) collation (HINT about collation), an unknown name → 22023
    `partition-by-invalid`, DETAIL naming column and kind.
  - `partition_by_boundaries`: `tenant int`, tenant 1 holding 8,000 of 20,000 rows, tenants 2–101
    120 rows each; no `ANALYZE` (`BOUNDARY_SOURCE = "sample"`; 30,000 ≥ 20,000, so the sample is every
    row) and `WITH (partition_by = 'tenant', target_segment_count = 4)` → cuts `[2, 19, 61]`, rows per
    range `[8000, 2040, 5040, 4920]` (`index_info`). After `ANALYZE` and `REINDEX` →
    `"statistics"`, tenant 1 alone in range 0, each other cut within one tenant of `19` and `61`, every
    row in exactly one range.
  - `partition_by_edges`: NULL keys in the last range, its segments holding only NULLs; float keys
    with NaN in the top range; after the build, `tenant = 10^6` routes to the last non-NULL range and
    `-5` to the first.
  - `partition_by_one_segment_per_range`: `(index_info(i)->'segments'->>'count')::int` = ranges; with `max_merged_segment_size` below a
    range's size → several segments, each within the range (`column_bounds` inside its cuts).
  - `partition_by_equals_unclustered`: 40 queries with and without `tenant` filters → (id, score bits)
    equal an index without `partition_by`; also for a parallel build (`parallel_workers = 2` on the
    table, `max_parallel_maintenance_workers = 2`, `WORKERS_LAUNCHED == 2`).
  - `partition_by_default_ranges`: no `target_segment_count`, `max_parallel_workers_per_gather = 2` →
    8 ranges recorded.
  - `partition_by_fingerprint`: `ALTER INDEX .. SET (partition_by = 'other')` → `reindex-required`;
    `ALTER INDEX .. SET (target_segment_count = 2)` → no error, ranges unchanged until `REINDEX`.
  - `descriptor_v4_unchanged`: C0's pinned fingerprint equals the default index's now; its
    descriptor's first four bytes read version 4.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18 and 17; `cargo test` → pass.
- [ ] **Step 5: Commit** `pg: partition_by: ranges chosen at build, rows routed per range`.

### Task C6 (pg): `partition_by`: flushes, merges, pruning estimates, `index_info`

**Files:** Modify `pg/src/pending.rs` (`flush_all` writes one segment per range its rows touch, in one
swap), `pg/src/page/manifest.rs` (`Delta::AddSegments`), `pg/t/045_partitions.pl` (the crash case);
`pg/src/vacuum.rs` (`merge_all` groups by range first, R31), `pg/src/scan/cost.rs` (`Estimate` over
matching segments) and `estimate`'s callers (`scan/plan.rs`'s two, Query shape's `scan/multi.rs`).

**Interfaces:**
```rust
// vacuum.rs: a segment's range (or range group, R31) from column_bounds of the first key column;
// a segment whose bounds span groups stays alone
fn range_group(r: &crate::descriptor::Ranges, seg: &bitbm25::Segment, first_col: u16) -> Option<u16>;
// manifest.rs: every range's segment and the moved pending head in one swap (one WAL record set),
// so a crash leaves all of them published with the head moved, or none
Delta::AddSegments { segs: Vec<SegmentEntry>, flushed: Option<Flushed>, claims: Vec<Claim> }
// pending.rs: injection point bitbm25-flush-ranges-before-swap
// cost.rs: segments whose key bounds can match the pushed key filters (the tree's top-level filters
// on key columns whose values are planning-time constants; bounds from the cached view's segments;
// only when stats_visible holds for the key columns, as leaf_estimate's statistics, else no pruning);
// postings and posting_blocks scaled by those segments' share of rows; callers without partition_by pass &[]
pub(crate) unsafe fn estimate(root, rel, index, restrictions, key_filters: &[bitbm25::Filter]) -> Estimate;
```
(C5 added `index_info`'s `"partition_by": {"columns": [..], "ranges": [{"lower": .., "upper": ..,
"rows": n}, ..]}`, `lower`/`upper` null unless `may_see_stats` over the key columns, R18.)

- [ ] **Step 1: Write the failing tests:**
  - `flush_per_range`: 1,000 inserts over 3 ranges, `pending::flush_all` → 3 new segments added in
    one swap (`meta.generation` +1), each within one range.
  - `merges_never_span_ranges`: 20 flushes, `scale_tests::cleanup` → every segment within one range;
    queries equal.
  - `t/045_partitions.pl`: a crash at `bitbm25-flush-ranges-before-swap` → after restart every
    row is counted once (`count(*)` through the index equals the heap's; no row both pending and in
    a segment), `verify` passes.
  - `segments_pruned_explain`: 8 ranges, `tenant = 5 AND body ==> 'w1'` → `EXPLAIN ANALYZE`
    `Segments Pruned: 7`.
  - `estimate_counts_matching_segments`: the same query's estimated startup cost below the
    unclustered index's; 0b's `filter_only_path_competes` and `join_order_uses_estimate` pass.
  - `index_info_ranges`: the ranges with rows; under row-level security `lower`/`upper` are null and
    `rows` present.
- [ ] **Step 2: Run** → fails. **Step 3: Implement.** **Step 4: Run** on 18, 17; `./check.sh 18` →
  pass.
- [ ] **Step 5: Commit** `pg: partition_by: per-range flushes and merges, pruned estimates, index_info`.

### Task C7: The SQL oracle and Lead under partitions, `partition_by` and parallel workers

**Files:** open-search-bench `bench/sql_oracle.py` (`--layout plain|partitioned|partitioned-global|partition_by|parallel`),
`tests/test_sql_oracle.py`; bitbm25 `pg/t/030_lead_compat.pl`, `pg/t/032_lead_shapes.pl`
(`LEAD_LAYOUT=parallel|partitioned`).

- [ ] **Step 1:** The oracle's `make_table` builds each layout (4 partitions by `id` range; or
  `partition_by` a covered int; or `parallel`: `parallel_workers = 2` on the table, built with
  `max_parallel_maintenance_workers = 2` (two workers asserted from the build NOTICE) and queried with
  forced workers); every layout also runs once with every `enable_*` switch on; its reference scores per partition under
  `partitioned` (each partition's rows alone) and over all rows otherwise. Test: 300 random statements
  per layout, results equal (`compare`).
- [ ] **Step 2:** t/030 and t/032 run once with `LEAD_LAYOUT=parallel` (forced workers) and once with
  `partitioned` (Lead's tables copied into 4 partitions each, per-partition statistics as TIN's) →
  rows equal Lead's. Run where `LEAD_PORT` is available; else ledger "not run".
- [ ] **Step 3: Commit** (both) `oracle and Lead: partitioned, partition_by and parallel layouts`.

### Task C8: Part C's gates and review

- [ ] **Step 1:** Engine gate (A3's procedure): `segment_keep`'s new arms and `search_tree`'s check →
  ≤ 1.005; build ≤ 1.03.
- [ ] **Step 2:** Extension gate (A10's procedure): the judged set → ≤ 1.005, planning ≤ 1.005 (the
  hook's early returns for non-partitioned tables), `REINDEX` ≤ 1.03. Reported (instructions, head):
  `partition_by = 'tenant'` with `tenant = $1` at 1% and 10% (top 10, count); a 10% range filter on a
  `partition_by` timestamp vs an unclustered column (0a's 1.87x case); a 16-partition table top 10
  with and without pruning, both statistics modes. `bench/scale.py` gains them as `WAVE_WORKLOADS` and
  `PG_SEARCH` (`partition_by` and the same partitioned table).
- [ ] **Step 3: Review** (spec §§4, 5) by a fresh reviewer; fix blocking findings; README sections
  "Partitioned tables" and "partition_by" (ties across partitions in Merge Append's order; the
  1.87x case on non-key columns). **Step 4: Commit** `execution and scale C: gates, README, review fixes`.
  **Step 5:** On the parent's go, merge `piece-es-c` into `wave4`; suites green on the merge.

---

# Part D: operations and release

### Task D0: Refresh

- [ ] Cut `piece-es-d` from `wave4` after Part C merged into it; suites green; ledger; commit.

### Task D1: Concurrent builds and a logical subscriber

**Files:** Create `pg/t/041_logical_subscriber.pl`, `pg/t/042_concurrently.pl`; modify `pg/README.md`
("Rebuilding without downtime": `CREATE INDEX CONCURRENTLY` a new index, `ALTER INDEX old SET
(retired = true)`, `DROP INDEX CONCURRENTLY old`).

- [ ] **Step 1: `t/042`:** `CREATE INDEX CONCURRENTLY` and `REINDEX INDEX CONCURRENTLY` (with
  `max_parallel_maintenance_workers` 0 and 2, the table `SET (parallel_workers = 2)`,
  `bitbm25.build_summary_min_duration = 0` and the NOTICE asserting `0 workers` and `2 workers`) while two sessions insert, update and delete for 20 s →
  the index is valid, `verify` passes, and 50 queries equal a fresh index built after the writes; then
  the `retired` switchover: two indexes, retire the old, plans use the new one, drop the old.
- [ ] **Step 2: `t/041`:** publisher and subscriber clusters, the subscriber's table with a bitbm25
  index; inserts, updates and deletes replicated; after `VACUUM` on the subscriber, 50 queries equal
  the publisher's.
- [ ] **Step 3: Run** `./check.sh 18` and `17` → pass. **Step 4: Commit** `pg: TAP for concurrent
  builds, the retired switchover and a logical subscriber`.

### Task D2: The write benchmark

**Files:** Create `bench/writes.py` (open-search-bench).

**Interfaces:**
```python
def run(dsn: str, minutes: int = 30, writers: int = 8, rate: int = 200, readers: int = 8) -> dict
# -> {"insert_p50_ms", "insert_p99_ms", "insert_p99_at_flush_ms", "query_p50_ms", "query_p99_ms",
#     "reference_query_p99_ms", "query_p99_degradation", "debt_max", "flushes": n}
# reference: the same readers, data and duration with no writers, run first;
# query_p99_degradation = query_p99_ms / reference_query_p99_ms − 1;
# debt (sampled every 10 s): the largest excluded fraction of any segment (excluded / rows, from
# bitbm25.index_info), the unit dead_percent_threshold is in
```
- [ ] **Step 1:** Unit test `test_writes_summary` (synthetic latencies → the dict's fields).
- [ ] **Step 2: Run** on the parent's go (release server, `bench.lock`, sessions paused): 8 writers at
  a steady rate, 8 query clients, 30 minutes, VACUUM-only merging; ledger the dict.
- [ ] **Step 3: Decide** (spec §9): `insert_p99_at_flush_ms > 10 × insert_p50_ms`, or
  `query_p99_degradation > 0.10` in a window where `debt_max > dead_percent_threshold` → do D3; else README records the
  numbers and that VACUUM-driven merging suffices, and D3 is skipped. Commit `bench: write benchmark`.

### Task D3 (only if D2 calls for it): Background merging

**Files:** Modify `pg/src/vacuum.rs` (`merge_all` callable by a worker), `pg/src/pending.rs` and
`vacuum.rs` (register after a flush or VACUUM that leaves `merge_plan` non-empty), `scale.rs`
(`BACKGROUND_MERGE`, `bitbm25_merge_worker_main`).

**Interfaces:**
```rust
pub(crate) static BACKGROUND_MERGE: pgrx::GucSetting<bool>;   // bitbm25.background_merge, Suset, off; default by this task's rerun (R38)
// bgw_extra: database oid, the index's owner (relowner) as the user, the index oid.
// BackgroundWorkerInitializeConnectionByOid(db, owner, BGWORKER_BYPASS_ROLELOGINCHECK) (a NOLOGIN
// owner is common); ConditionalLockRelationOid(heap,
// ShareUpdateExclusiveLock) — what VACUUM takes: one merger per table and no concurrent DROP or
// VACUUM; busy → exit, VACUUM will merge — then the index RowExclusiveLock, as VACUUM's index side
#[no_mangle] #[pg_guard] pub unsafe extern "C-unwind" fn bitbm25_merge_worker_main(arg: pg_sys::Datum);
```
`RegisterDynamicBackgroundWorker` with library `pg_bitbm25` (no preload); exhausted
`max_worker_processes` leaves the merge to VACUUM; never on a standby. TIN's
`tin.index_maintenance_mode` mapped in the docs (spec §9).
- [ ] Tests in `pg/t/046_background_merge.pl` (TAP: the worker needs committed tables):
  `background_merge_runs` (a flush leaving a mergeable group → the worker merges it within 10 s;
  segment count falls; queries equal), `background_merge_one_per_index` (two triggers, one worker),
  `background_merge_off_by_switch`, `background_merge_busy_table` (a VACUUM holding the table's lock →
  the worker exits, VACUUM merges). Run, implement, run.
- [ ] **Default** (R38, parent's go): D2's benchmark rerun with `bitbm25.background_merge = on`; on by
  default when D2's decision rule no longer fires and query p99 is no worse than the VACUUM-only run's,
  else off with both runs' numbers in the README. Commit `pg: background merging`.

### Task D4: Cost calibration

**Files:** Create `bench/calibrate.py`, `tests/test_calibrate.py` (open-search-bench); modify
`pg/src/scan/cost.rs` (constants with the run's date and machine in a comment), `scale.rs`
(`parallel_min_matches`'s default).

**Interfaces:**
```python
def nnls(X: "np.ndarray", y: "np.ndarray") -> "np.ndarray"   # R23: lstsq on every non-negative column subset, best feasible
def fit(rows: list[dict], path: str) -> dict[str, float]     # constants in units of cpu_operator_cost, 2 significant digits
```
Per path kind (row unordered, row ordered, count, matcher, multi probe, parallel row), runs over the
gate corpus at 8 selectivities record the estimate's components (`EXPLAIN (ANALYZE, FORMAT JSON)`:
segments, blocks, matches, heap pages, probes) and the measured time; the fit gives `c_segment`,
`c_block`, `c_row`, `C_PROBE`, the matcher's per-row cost and `parallel_min_matches` (where the
parallel path's measured time crosses the serial one's). Units: in the same run, Postgres's own
sequential scan and btree index scan over the corpus table are timed against their EXPLAIN total
costs; a least-squares fit gives milliseconds per cost unit, every measured time is divided by it
(so our constants are on the scale the planner compares with its own paths), and the factor is
ledgered beside the constants.
- [ ] **Step 1:** `test_nnls` (a known non-negative solution recovered; a negative least-squares
  coefficient clamped to 0 with the rest refitted), `test_fit_rounding` (2 significant digits) and
  `test_cost_unit` (synthetic Postgres timings at 2 ms per unit → constants divided by 2).
- [ ] **Step 2: Run** the job on the parent's go (release server, `bench.lock`); write the constants.
- [ ] **Step 3:** `filter_only_path_competes`, `join_order_uses_estimate`, B2's and C6's plan-choice
  tests, A7's `join_hint_nested_loop_stops` → pass; the extension gate (A10's) → judged ≤ 1.005.
- [ ] **Step 4: Commit** (both) `cost: calibrated constants`.

### Task D5: Packaging

**Files:** Create `packaging/build.sh` (`cargo pgrx package` per version
and arch into `packaging/out/<pg>-<arch>/`), `packaging/debian/` (`control`, `rules` with
`pg_buildext`, `changelog`, `source/format`), `packaging/rpm/pg_bitbm25.spec`,
`packaging/homebrew/pg_bitbm25.rb`, `META.json`, `packaging/docker/Dockerfile` (`ARG PG=18`, `FROM
postgres:${PG}`, the files copied in), `packaging/smoke.sh <pg_config>` (initdb a fresh cluster,
`CREATE EXTENSION pg_bitbm25`, create an index, run a query), `.github/workflows/package.yml` (17
and 18 × x86-64 and arm64; build, smoke, artifacts).
- [ ] **Step 1:** `sh packaging/build.sh 18` and `17` on this Mac (pgrx's installs) → the `.so`/`.dylib`,
  `.control` and SQL files; `sh packaging/smoke.sh <each pg_config>` → the query returns its row.
- [ ] **Step 2:** `perl -c` nothing; `ruby -c packaging/homebrew/pg_bitbm25.rb` → Syntax OK;
  `python3 -m json.tool META.json` → valid; `rpmspec` absent (CI checks it).
- [ ] **Step 3:** README "Installing" (each artifact; no preload, no settings). Commit `packaging`.

### Task D6: The wave-4 gate, switch defaults, final review

**Files:** Modify `pg/src/scale.rs` (defaults), `pg/README.md`, open-search-bench `bench/wave.py` (the
marker assertion and `--side-options` for head-against-head runs), `bench/reports/wave-4.md`.

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2:** Each side's database is created fresh (`CREATE EXTENSION pg_bitbm25` from that side's
  install, R7), and the driver asserts `proparallel = 's'` on the head side's `==>` functions (or runs
  `bitbm25.parallel_markers(true)` under R36) before any parallel workload. `bench.wave 4` with sides
  `pre`, `prev` = W3, `head` = Part D's head, `--modules
  bench.functions,bench.qs_det,bench.scale`, run twice: every switch off, then every candidate default
  on (`bitbm25.enable_parallel_build` included). A failure in the second run is attributed by head-against-head runs of `wave.py` (`prev` and
  `head` both this commit, the switch off on one side, on on the other) over that switch's own
  workloads and the failed ones, one switch at a time. Defaults: `bitbm25.max_parallel_workers =
  -1` if the 8-client workloads pass with it, else 0 and the README states the trade (spec §3); each
  `enable_*` on if the judged set passes with it and its own workload gains, else off with its cost in
  the README; `background_merge` (registered off) from D3's rerun of D2's benchmark (R38), not here.
- [ ] **Step 3:** With Docker started by the user (open item 1): `--pg-search-docker` fills the
  pg_search column. `bench/reports/wave-4.md`.
- [ ] **Step 4:** Set the defaults in `scale.rs`; the instruction gates (A10's) once more at the
  defaults → ≤ 1.005, except a switch the user chose to ship on despite its instruction cost (open item
  5), whose ratio the README states beside its wall-clock gain.
- [ ] **Step 5: Final review** of the whole piece by a fresh reviewer against the spec; fix blocking
  findings; suites green on 18 and 17; commit `execution and scale D: wave-4 gate, defaults, review fixes`.

---

## Spec coverage (self-review)

| Spec section | Tasks |
|---|---|
| §1 gates (per-piece, per-wave, reports, cloud setup) | G1, G2, A3, A10, B6, C8, D6 (R1–R4) |
| §2 parallel build (DSM, budget, merge target, CIC restart, crash points, progress, summary) | B1, B5, B6 |
| §3 parallel scan (markers, partial paths, shared state, work, scores across processes, results) | B2, B3, B4, B6 |
| §4 partitioned tables (children, scores, statistics, ties, shapes TIN refuses, counts) | C1, C2, C3, C7 |
| §5 `partition_by` (options, boundaries, writes, queries, parallel, exactness) | C4, C5, C6, C7 |
| §6 heap access (read streams, index-only output, the generation rule) | A2, A5, A6 |
| §7 top-k over joins | A2, A7, D4 |
| §8 counters, costs, prewarm | A1, A4, A9, D4 |
| §9 pending delta, background merge, maintenance options, concurrent builds, subscriber | A8, D2, D3, B1, D1 |
| §10 packaging | D5 (R24) |
| Upgrades | R7 |
| Storage and format | C5 (R17) |
| Feature class and switches | A5–A8, B2, C3, D3, D6 |
| Errors (three ids) | B5, C3, C5 |
| Speed risks and gate workloads | A10, B6, C8, D6 |
| Tests (`scale_tests.rs`, TAP 040–043, SQL oracle, Lead) | A4–C6, B6, D1, A9, C7 |

## Review log

Adversarial reviews by fresh Opus subagents, each given the plan, the spec, the wave-2 code, the
wave-3 plans and Postgres 18's sources, asked for blocking and minor findings and a verdict.

- **Self-review (author).** Coverage table above. Fixed before review: the index-only isolation test
  needed R to rank past the first read-ahead batch; the parallel build's per-participant slots sized
  by `nworkers + 1`, not a fixed 64; multi-source plans excluded from index-only output; the stream
  callback skips blocks of hits answered from the index; `may_see_stats` (an executor-time
  `stats_visible`) for EXPLAIN and `index_info`; `estimate` takes the key filters; per-range file
  names in the parallel build; the pending-delta counts pinned per batch; the CIC restart in TAP.
- **Round 1: NOT ALIGNED, 8 blocking, 16 minor.** All fixed:
  (1) pg tests can't `VACUUM` or see all-visible pages: flushes and merges go through
  `flush_all`/`cleanup` (`scale_tests::cleanup`), the visibility-map tests move to `t/044_index_only.pl`
  and the isolation spec, a test hook `TEST_ALL_VISIBLE` checks index values in one transaction;
  (2) small test tables got zero build workers: `parallel_workers = 2` on every parallel-build table,
  `WORKERS_LAUNCHED` asserted; (3) `set_customscan_references` resolves `custom_exprs` against the
  index-only tlist: leaf keys become NULL Consts and index-only output requires every leaf
  answerable from stored truths; (4) bound calls inside Aggref/WindowFunc arguments or `HAVING` are
  flattened to Vars and would run above Gather: such queries get no partial paths (R6,
  `bound_call_flattened`), five shapes tested; (5) `UNION ALL` arms are member relations too and one
  table can stand in two: children are planned only under a table parent (R37); (6) a per-range
  flush must be one swap: `Delta::AddSegments`, a crash test (t/045); (7) the markers' planning cost
  is invisible to single-user and workers-0 gates: `bench/det/backend_ab.py` counts a backend under a
  postmaster at the default 2 workers, with R36's fallback; (8) the wave gate judges two-field,
  sparse and every module's workloads `prev` can run. Minors: `VACUUM (INDEX_CLEANUP ON)` and R off
  pinned pages (1); 64 kB minimum and the unit's reason (2); R26's row cuts so a build reaches T
  segments (3); `ReInitializeDSM` resets only shared state, the rescan fallback dropped (4); an
  unordered counters test (5); one pending part in the DSA (6); the six-argument `score` marked (7);
  parallel-context teardown before publishing, no `TempDir` in workers (8); every switch registered
  off until D6, parts merging into `wave4` (9); a stated cut rule with pinned cuts and rows (10);
  fresh extensions and a marker check per wave-gate side (11); the inheritance parent's own index and
  children's filter-only paths (12); the stream loop pulls its own refill (13); an unattached child
  index refused under `global` (14); `ambuildphasename` and the missing helper names (15); the cold
  run after `prewarm` (16).
- **Round 2: NOT ALIGNED, 5 blocking, 16 minor.** All fixed: (1) Postgres flattens a score call to
  `ctid` in far more places than Aggref arguments (every non-grouping column of an aggregate query,
  every non-key column of a window query, postponed sort columns), so R6 now withholds partial paths
  for any query with aggregates, grouping, `HAVING` or window functions, or a volatile, set-returning
  or expensive target entry holding a bound call; the pagination `count(*) OVER ()` query and
  `GROUP BY id` added; (2) the global-statistics cache is keyed by the scored (field, term) set too,
  with `field_map` remapping jsonb-path field numbers, tests for two searches in one statement and a
  `LATERAL` over three texts; (3) the parallel build carries `ii_BrokenHotChain` back to the leader
  (`indcheckxmin`), a t/040 case with an old `REPEATABLE READ` session; (4) the wave gate builds each
  module's tables (`WAVE_SETUP`), builds two-field and sparse on every post-foundation side
  (`post_foundation`), and fails on a head-side error instead of calling it "baseline can't run it";
  (5) D2's reference run and debt unit, D4's milliseconds-per-cost-unit conversion from Postgres's own
  scans. Minors: parts cut from `wave4` (1); every gate judged against W3 (2); D6's exception for a
  switch R3 turned on (3); `check.sh` and the oracle rerun with the switches on (4); index-only
  without the stream is a batch of one (5); t/043 removes the cache first (6); the pruning estimate
  behind `stats_visible` (7); bounds computed lazily (8); highlight over partitions pinned (9);
  `field_map` (10); the leader obeys the restart flag, zero launched workers fall back, the CIC
  snapshot unregistered (11); A8 compares whole ordered results (12); D3's user, locks and `Suset`
  (13); one buffer for consecutive hits on a block (14); `parallel_pending_bytes` below 1 GB (15);
  D6 runs one switch at a time (16).
- **Round 3: NOT ALIGNED, 4 blocking, 16 minor.** All fixed: (1) a parallel-aware scan can run with no
  DSM (Gather skips `InitializeDSMCustomScan` for row-limited executions on 18, e.g. PL/pgSQL `SELECT
  .. INTO`): the scan then runs serially, the leader keeps its own `dsa_area*`, test
  `parallel_plan_without_dsm`; (2) every parallel scan test asserts `Workers Launched` ≥ 1 and runs its
  compared statements with no row limit; (3) the wave gate judges the size/build rule at Postgres's
  default maintenance workers, the wave-2 `MEASURED` workloads, and modules' `BUILD_WORKLOADS`, so the
  default-on parallel build is gated; (4) `cache_files_counters` needs a test-only `view::forget`
  (`merge_all`'s own view maps the new segment). Minors: `index_info`'s `partition_by` key moved to C5
  and the cut-equality rule stated (1); `max_mutable_segment_size` in bytes (2); the `segments->>'count'`
  path and R22's −1 defaults (3); the build NOTICE at `build_summary_min_duration = 0` reporting
  launched workers, asserted in t/040, C7 and t/042 (4); the two wait points owned by B3 and B5, t/040
  restructured (5); the restart's publish order stated and the path set pinned instead of a count
  (6); native cold restarts and `bench/scale.py`'s `WAVE_SETUP` (7); an unscored counters query (8);
  non-partial paths stay parallel-unsafe (9); Review Focus tests aligned, `index_only_hot_updated`
  added (10); R36's fallback is now open item 4, and C2 tests R7's reinstall error (11); the
  `target_segment_count = 8` measurement (12); D3 in TAP, R38 for `Suset` and its default from D2
  (13); D6 runs the full gate twice and attributes failures head-against-head (14); file lists (15);
  R39 for G2's timing (16).
- **Round 4 (an implementer's walk): NOT ALIGNED, 3 blocking, 13 minor.** All fixed: (1) workers read
  the descriptor from the metapage, so a concurrent insert that discovers a jsonb path could make a
  worker search a leaf the leader's statistics lack: the DSA carries the leader's encoded descriptor,
  `open_entries` and `read_pending_under` use it, t/040(b) inserts a new key while the leader waits;
  (2) initplan parameters can change a query text across a Gather's rescans: `ReInitializeDSM`
  re-evaluates `custom_exprs` and recomputes the statistics when they changed, test
  `parallel_rescan_new_text`; (3) with the hit queue, `Cursor::values` is the newest pulled hit's, not
  the emitted one's: `Cursor::values_at(RowRef)` and values read by the queued hit's location, test
  `index_only_read_ahead` on 18. Minors: bound calls enter `reltarget` only with a partial path (1);
  `root->rowMarks`/`all_result_relids` and "no typed jsonb filter" at planning (2); the HOT test on an
  unindexed column, keyword opclasses in t/044 (3); the missing-function test in a fresh TAP session
  after `ALTER EXTENSION .. DROP` (4); the interim refusal is `query-unsupported` in `exec.rs` (5); file
  lists (6); `partition_by` forces the pre-pass when it samples (7); `background_merge`'s default from
  D3 only (8); `bitbm25.enable_parallel_build` as the off mechanism (9); `_size_build`'s side mapping
  (10); `BGWORKER_BYPASS_ROLELOGINCHECK` (11); B6(e) rebuilt around an existing index and an
  unindexed column (12); read-ahead exercised on 18 only, ledgered (13).
- **Round 5 (the last): NOT ALIGNED, 2 blocking, 12 minor.** Both blocking fixed: (1) global statistics
  could silently drop a partition with no attached index (a foreign-table partition, or one left out
  after `CREATE INDEX ON ONLY`) when pruned: `global_stats` lists leaves from the table and refuses any
  leaf without an attached index, test `global_unindexed_leaf_refused`; (2) Postgres can run the DSM
  callbacks with a NULL `es_query_dsa` (no segment, no workers): the scan then writes nothing and runs
  serially, test hook `TEST_NO_DSA`. Minors taken: R3 exempts `enable_parallel_build` (1); a switch
  shipping on over the instruction gate is the user's call (open item 5) (2); open item 4 states that
  the markers let Postgres parallelize other relations of `==>` joins, B2 pins such a join (3); rescan
  values compared byte for byte, not hashed (4); file lists (5); the `values-without-locations` page (6);
  D3's default step (7); the descriptor in the memory bound (8); `view::forget`'s argument (9); merge
  steps into `wave4` (10); NaN through `pg_cmp` in `segment_keep`, tested (11); counters summed across
  rescans (12).
- **Stopped at the round cap.** Blocking per round: 8 → 5 → 4 → 3 → 2, each round in a new area
  (test placement and Postgres mechanisms; flattened score targets, global-statistics keys, the wave
  gate's setup; the no-DSM executions; workers' descriptors and rescans; unattached partitions and a
  NULL DSA), every one fixed. Round 5 found the rest consistent (names, GUCs, branches, test files,
  R-numbers) and checked the threshold, index-only, pending-delta, routing and partition-binding
  mechanisms against Postgres 18 and the wave-2 code without finding a silent wrong result. Verdict
  after the fixes: aligned by the author; no sixth round.

## Lead decisions (2026-12-06, after round 5)

These override the plan text where they differ. Builders ledger each one they apply as
`Ruling (lead N)`.

1. **No branch here ever touches `main`.** The user merges into `main`, at the very end. Wherever
   the plan says `main`, read the lead's integration branches:
   - "W3" is the head of `wave3` (= `wave2` + Covering's second merge + Query shape + Functions
     parts A and B). `wave4` is cut from `wave3`; `piece-es-*` from `wave4` as written.
   - "`wave4` merges to `main` after D6" becomes "`wave4` is final after D6; the lead asks the user
     to merge". Nothing is pushed.
   - Gate sides: `pre` = `main` at `741d794` (before the foundation; unchanged since). For wave 3
     (G2), `prev` = the final `wave2` head and `head` = the `wave3` head. The lead names the exact
     hashes at the go.
2. **The bench lock is a directory.** `/Volumes/ExternalData/bench.lock` is taken with an atomic
   `mkdir` and released with `rmdir`. Every session and `lab/vec/pg.sh` already use it that way. So
   `bench/wave.py` uses `os.mkdir` (an existing lock waits, or aborts with a clear message) and
   `os.rmdir` in a `finally` block, never `fcntl.flock`: a regular file there would block every other
   session forever. The lead also holds `/Volumes/ExternalData/quiet.lock` during judged runs (other
   sessions wait while it exists). `wave.py` refuses to start a judged run (any `--pairs` above 1)
   unless `quiet.lock` exists, and says so.
3. **G1 runs now; G2 waits for the lead's go.** G1 adds `--clients` (default `1,8`) and allows an
   empty `--modules`. That lets the lead run the wave-2 gate with the same driver: sides `pre` =
   `741d794`, `prev` = `found-ext-0b` `348c6ff`, `head` = the final `wave2`. Wave 1 had inconclusive
   rows at 4 clients, so that rerun uses `--clients 1,4,8`. Name `judged_names`' count in
   `test_judged_names` in terms of the client list so the test still pins 42 for `[1, 8]`.
4. **Open item 1 (Docker for pg_search rows): accepted, with a condition.** The run uses only
   images already on this machine. If `paradedb/paradedb` (or Lead's `planetscale/lead:1.0.6-pg18`)
   isn't local, the report reads "not run", and the lead asks the user before any pull. The same
   Docker window runs the Lead TAP tests (`t/030`, `t/031`, `t/032`, `t/033` with `LEAD_PORT`).
   Docker is stopped afterwards.
5. **Open item 2 (a Linux host): not now**, as recommended.
6. **Open item 3 (CI): settled without pushing.** D5 writes the workflow and smoke-tests arm64 on
   this Mac; nothing is pushed. When the lead asks the user to merge, it also asks whether to push
   for CI. Publishing stays the user's release step.
7. **Open item 4 (markers over 0.5% of planning): the recommendation stands.** If the markers cost
   less than 2% of planning instructions and D6's wall-clock planning-heavy and join workloads pass,
   ship them `SAFE` (a). Otherwise use (b). The wall-clock wave gate is the decisive one (spec §1).
   The README states the measured ratio either way. This is the lead's call under the user's standing
   rule (speed holds, or the feature goes behind a switch), not a user question.
8. **Open item 5 (a switch that wins wall clock but costs instructions): the recommendation stands.**
   Turn it on only with at least a 10% wall-clock gain on its own workload and no failed judged
   workload. The README states both numbers. Not a user question.
9. **The round-5 fixes were never re-reviewed.** Task C0 re-checks
   `global_unindexed_leaf_refused` (a foreign-table partition, and `CREATE INDEX ON ONLY` with one
   leaf left unattached, both pruned and unpruned). Task B0 re-checks the `TEST_NO_DSA` path: rows
   and scores are bit for bit the serial plan's, and EXPLAIN shows no "Workers Launched". Each gets
   its own ledger line.
10. **Pgrx homes.** Part A clones `pgrx-an` (free since Functions part A ended) to `pgrx-es`, unless
    Functions part B is using it at that point. In that case, ask the lead.

## Lead decisions (2026-12-06, evening)

11. **W3 and pgrx-es.** Part A started from `wave3` at `3b47af0`. `wave3` then gained functions-b2
    (`c045cc2`), functions-b3 (`f22e3ba`) and Query shape's `qs-pricing` (heap-order batches for the
    ordered scans; priced as Postgres prices an index scan under a Limit). Each part merges the
    newer `wave3` (merge, never rebase), and its gate baseline is the `wave3` commit it last merged.
    `pgrx-es` was cloned from `pgrx-w2`: `pgrx-an` was in use by Functions.
12. **D4 owns ruling 23's open losses.** `qs-pricing` left these, measured with
    `/Volumes/ExternalData/gate-qs/pricing.py` (matrices main/mid/limits, logs
    `/Volumes/ExternalData/qs-logs/pricing-j3*.jsonl`):
    - generic (prepared) windows `count(*) OVER ()` at LIMIT 1000–5000: Sort over WindowAgg is
      chosen, 1.16–16.9× slower (rv500k, 496k matches, L5000: 255 against 15 ms);
    - generic prepared column sorts at LIMIT ≥ 0.5% of rows on broad queries: 2.5–4× slower;
    - `ag`-sized windows: about 2× slower; rpc 1.1 pushed sorts of 7.7k matches: 1.22–1.58×.

    The causes as found:
    1. the generic `==> $1` estimate at Postgres's 0.5% default against the custom plans' cost;
    2. the window count's second search priced at every index page as a posting block
       (`posting_blocks`);
    3. `random_page_cost = 4` pricing a cached heap as reads.

    D4's acceptance adds: across those matrices at `random_page_cost` 4 and 1.1, no default plan
    runs more than 1.1× the best timed plan on any case above 0.1 ms. The three `enable_sort` pins
    in `covering_tests` (`sorted_fenced`, `window_rescanned_per_outer_row`) and `facets_beside_top_k`
    are removed once the costing picks the faster plan unpinned.

13. **One decisive wall-clock gate, after wave 4 (the user's choice, 2026-12-07).** G2 (wave3
    d1947c7 against `pre` 741d794 and `prev` 348c6ff, synthetic-500000, clients 1, 4, 8, five
    pairs; `bench/reports/wave-3.md` in open-search-bench-es) is discarded under §1's machine rule:
    memory pressure sat at "warn" with about 9 GB of swap held by the user's own applications, one
    session grew swap, and the intervals are wide. It is not rerun. The decisive gate runs once
    after wave 4, covering waves 2–4 against both baselines, on a machine the user frees or a
    dedicated host, before anything merges to `main`; the per-piece instruction gates stay the
    regression check until then. G2's readings carried into that gate:
    - against `prev`: churned-heap queries at one client about 1.5–2% slower with tight intervals
      (e.g. `churned:count:or:c1:plain` 0.979 [0.971, 0.986]); to be bisected with instruction
      counts on branch `perf-churn` (from d1947c7);
    - against `pre`, from wave 1 (equal against `prev`): churned 8-client rows 5–8% slower
      (`churned:count:or:c8:prep` 0.919 [0.864, 0.965]) and index plus cache bytes 59.2 MB → 111.3 MB;
      both go to the user with the decisive gate.
    The harness gained `bench.wave --resume N` (rebuilds the completed pairs from the raw-runs log)
    and a ten-minute wait at memory pressure level 4 before it stops (es-bench 215a07f).

14. **Part B's build half runs beside Part A (2026-12-07).** B1 (maintenance options) and B5
    (parallel build) touch the build path only (`options.rs`, `build.rs`, `vacuum.rs`, `am.rs`, the
    new `scale.rs`), not Part A's scan path, so they start now on `piece-es-b` cut from `wave3`
    d1947c7 (worktree `bitbm25-esb`, PGRX_HOME pgrx-w2), gated alone against d1947c7 with
    `max_parallel_*` 0 (queries and planning ≤ 1.005, builds ≤ 1.03). B0's refresh becomes the merge
    of Part A into `piece-es-b` once A has merged into `wave4`; B2–B4 (scan parallelism) wait for it
    as planned, and B6 gates and reviews all of B. Part A's `wave4` merge brings `wave4` up to `wave3`
    first.

15. **D1 and D2's harness move up to `piece-es-b` while B waits on A (2026-12-08).** B1 and B5 passed
    their instruction gate against d1947c7 (piece-es-b 3da8c3c: build 1.0017, planning ≤ 1.0046,
    queries ≤ 1.0027 except `qs-probe-lt-top10-off` 1.0057, ruled noise after a 10-pair rerun with a
    ±5% pair spread; perf-churn's r9 showed the qs-probe subtracted counts are noise-dominated at
    this size). B2–B4 still wait for Part A. Meanwhile `piece-es-b` takes D1 (TAP `t/041`, `t/042`,
    the README's "Rebuilding without downtime"); it needs only B5's build NOTICE and the existing
    `retired` option, and touches no file Part A changes. D2's `bench/writes.py` and its unit test
    are written now in open-search-bench-es (`es-bench`); its 30-minute run (Step 2) and the D3 decision
    stay in Part D on the parent's go, against the code D3 would change.

16. **D5 and D4's harness move up to `piece-es-b` while B still waits on A (2026-12-08).** D1 landed
    (piece-es-b b504db8: t/041 23 assertions, t/042 29; `./check.sh 18` and `17` TAP 463/463) and
    D2's harness (es-bench 5d645df, `tests/test_writes.py` 4/4). D5 (packaging) touches no file Part A
    changes except a new README section, so it runs now on `piece-es-b`: release packages build with
    `icu jieba chinese-convert lindera-ja lindera-ko` and never `lindera-zh`, `pg_test` or
    `injection_points`, offline (`CARGO_NET_OFFLINE=true`, `LINDERA_CACHE` at the analysis piece's
    `/Volumes/ExternalData/XDG/lindera-cache-an`); a build that wants the network stops and reports.
    The Dockerfile and the workflow are written, not built or run (no image pulls, no push). D4's
    Step 1 (`bench/calibrate.py`'s `nnls`, `fit`, the cost-unit factor and the run's collection,
    reading A4's pinned EXPLAIN property names, and `tests/test_calibrate.py`) is written now in
    `es-bench`; its run (Step 2) and the constants wait until B and C have merged, on the parent's go.

17. **A fixseed-only difference that detalloc clears is judged by detalloc and carried to D6's
    wall-clock gate (2026-12-08).** Part A merged fd58fc6 (piece-es-a 4218dba). Its round-1 fix
    (818269d: `rank_tree` compiled once per counting flag, a non-generic `present_in`, the column
    limit's key read once per segment) passes the engine gate against fd58fc6 (worst 1.0037, build
    1.0007) and bench_v2 detalloc (every workload ≤ 1.005 except qs-atleast/3-of-8/count, a
    1.8M-instruction workload that reads 0.9938 isolated). Under fixseed N=3, covered/two-keys/agg
    reads 1.0189 and covered/tag-any/top10 1.0079; detalloc reads 1.0001 and 0.9997. Their
    malloc-family call sequence, VM calls, faults and system time match fd58fc6's. The excess is
    inside libmalloc for identical calls, and it moves with code these workloads never run
    (during-overlaps: A1 alone +7.6%, A1+A2 0%, the merge +3.3%, 818269d 0%). From now on, such an
    item is judged by detalloc when its ledger entry shows two things: detalloc ≤ 1.005, and an
    allocator call sequence that matches the baseline's. It is then listed by name for D6's
    wall-clock gate, where a loss beyond noise reopens it as a regression. This replaces, for such
    items only, the ledger's condition that fixseed N=3 pass on the final head. A fixseed-only item
    without that attribution still fails the gate. Part A goes on: the `RowAt`/`RowRef` unification
    as its own commit, gated against fd58fc6; then the pg suites on the unified head (818269d's were
    not run); then A4–A10.
18. **C4 runs early on its own branch; history that is pushed is not rewritten (2026-12-09).** C4
    touches only the engine (`src/lib.rs`, `src/scan.rs`, `src/column.rs`, `tests/execution_scale.rs`),
    which Part A no longer changes. It runs now beside Part A's extension gate on `piece-es-c4`,
    cut from Part A's head dfd62e6, with its ledger in `c4-early.md` so it merges without a conflict.
    Its gate is against its own cut point, for attribution; C0 merges `piece-es-c4` into `piece-es-c`,
    and C8 still gates all of Part C as written. es-b's deferred fix (the `Lang::Zh` arm behind
    `lindera-zh`, the `embedded://cc-cedict` marker) also runs now. The work branches are public draft
    PRs on GitHub, so from here a part adds commits only: no rebase, autosquash, amend or squash of
    anything committed. Part A's decision-17 items join D6's watch list: covered/during-overlaps,
    covered/keyword-in and qs-atleast/3-of-8/count, beside covered/two-keys/agg and
    covered/tag-any/top10. Once the cloud pilot's Linux counter is proven, gates also report an x86
    column beside the laptop's (the user: x86 is a further data point and a target).
19. **x86-64 is a gate column, counted with callgrind in a cloud session (2026-12-10).** The cloud
    pilot's Linux port of `bench/det` (branch `cloud-pilot`) counts x86-64 with callgrind. A part's
    x86 ratio over 1.005 that the part causes is fixed, or ruled on as an aarch64 one would be;
    x86 ratios compare x86 runs only. The pilot found fd58fc6 → b1ffea2 at 1.0093 on engine
    or/top10 and 19 of 50 bench_v2 top10 workloads at 1.02–1.027 (the scalar `Lanes::any_reaching`
    out of line in `ranked_block`). `piece-x86-lanes` (PR 4) adds an SSE `Lanes`; its aarch64
    `__text` is byte-identical to 7262d7e, and its x86 count (`docs/x86-lanes.md`) is owed by a
    cloud session the user starts.
20. **Open item 4, the user's answer (2026-12-10): the markers ship `PARALLEL SAFE` unless D6
    fails.** B2's planning gate after 964d2e7: our code 0.9973–1.0018 (markers off on both sides)
    and 0.9995–1.0018 (on both sides); the markers alone 1.0024–1.0080, that is 590–2,118
    instructions a statement on 237k–291k of planning, 6,385 on the join's 793k; 8 of 12 files over
    1.005, none over 2%. D6 times the planning-heavy and join workloads with the markers on; if
    either fails, B ships option (b), `bitbm25.parallel_markers(on boolean)` with the markers
    `UNSAFE`.
21. **Part C's gate, the lead's ruling (2026-12-11).** The first run (8ee419a vs 2739145) failed
    planning: 1.0072–1.0097 on all 11 files, about 3,100 instructions a statement. A bisect put it
    in C2 (about 1,900: lists collected into new Vecs, a family Vec per base relation) and C6
    (about 1,000: `stats_visible` read the column list before the table-level SELECT check); 831a23c
    removes both with no change in behaviour (`estimates_with_a_column_grant` pins the column path).
    Against the C4 merge, Part C's planning is now 0.9998–0.9999; three reruns against 8ee419a read
    1.0001–1.0039 (planning) and 1.0010–1.0014 (REINDEX), both pass. Judged queries passed in the
    first run (1.0015–1.0047) and in the reruns except one or two rows a run, a different row each
    time: count-and-churned 1.0137 and 1.0055, two-field-order 1.0070, sparse 1.0145 and 1.0053. The
    base side's own reading moved up to 1.3% between invocations of an unchanged build (swap full,
    Spotlight at 270%), and `.open` setup runs jumped by about 10M; the three rows' single pairs,
    measured again, read 0.9993–1.0042. The lead rules them noise and passes Part C. Those three rows
    join D6's watch list, with bench_v2's fixseed-only rows of this gate (cleared by detalloc, at
    most 1.0018): tin/near5, tin/near10-in-first100, tin/allof5-near10, tin/near5-chain-within30,
    tin/slop2 (count and top10 where listed), qs-const/w0^=1/count and qs-cmp/w0/count.
22. **D6 also times TIN (2026-12-11, the user: "Yeah lets do that").** Beside the pg_search
    column, D6 reports a TIN column from PlanetScale's Lead image (`planetscale/lead:1.0.6-pg18`, as
    `scripts/lead-fixtures.sh` names it). Each workload TIN can express runs as TIN would be used
    (`tin.score(ctid)`, its index options at their defaults and at ours, where they differ); a
    workload it can't express reads "not supported", never a near-equivalent. Fair footing: the same
    machine, Postgres major, data, query texts and server settings, and our extension measured in
    the same Docker VM with the same resources as the competitor beside it (built into that image,
    as the README's pg_search benchmark did, or the difference stated). Every column carries
    correctness against the exact reference. Starting Docker is the user's; an image download is
    asked first, naming the image and its size. Before any TIN number is published (the public
    README, a PR), the Lead image's licence is checked for a clause on publishing benchmarks and
    the user decides; until then TIN numbers stay in the private harness's report.
23. **D2's result: diagnose before D3 (2026-12-11).** D2 (8 writers at 200 rows/s offered, 8 readers,
    30 min, 500k rows; release 18.7, 23b0ff7) fired the rule on the flush spike: insert p50 2.66 ms,
    p99 at a flush 759 ms; debt never passed 0.2 (max 0.133). Inserts reached 448 rows/s of 1,600
    offered. Reads collapsed: 1.49M queries against the reference phase's 67.7M (45x); query p99
    290 ms against 0.47 ms, with windows of 16–200 queries and p99 of 2.8–4.0 s about every 150 s,
    and one of 44 s at 950 s. The flush runs inside the inserting transaction
    (`pending::maybe_flush`), so D3's background merging would remove neither the flush spike nor
    the read stalls. Before D3 is built, a diagnosis (D2b) finds with evidence what readers wait on
    during the stalls (locks, the pending segment's rebuild, flushes, VACUUM, CPU) and what makes a
    flushing insert slow, with the cores not oversubscribed. D3's scope is then set from that: the
    lead's call if the remedy stays within §9's design (background merging, pending reuse, lock
    scope), the user's if it changes what gets built beyond it (for example a background flush).
24. **D3 rescoped from D2b's diagnosis (2026-12-11).** D2b (`esd-logs/d2b-diagnosis.md`, runs r1–r6)
    found no heavyweight-lock or structure-lock waits on the read path. It found three causes.
    (a) The steady read slowdown is CPU: every query whose pending tail moved rebuilds the pending
    segment itself (`view::build_pending`, 76–99% of reader profiles). `bitbm25.enable_pending_reuse`
    cuts reader CPU per query 7.2x at 4x4 and 4.4x at 8x8.
    (b) The multi-second stalls (1.5–44 s, every backend at once) are `cache::ensure`. After a flush
    or a VACUUM merge publishes a segment, every backend builds its own copy of the cache file and
    syncs it with Rust's `sync_all`, which is `F_FULLFSYNC` on macOS, even under `fsync = off`.
    (c) Inserts reached only 448 rows/s because of the harness: four `index_info` calls per
    transaction, each CRC-checking every segment. Without them the offered rate is met.
    D3's background-merge worker fixes none of these and is not built in wave 4. It stays
    specified for when merge debt, not stalls, is the problem; D2's debt never passed 0.2.
    D3 becomes the following, all within the design (no format, SQL or default-behaviour change):
    (1) Cache files are synced through Postgres's own `pg_fsync` and `durable_rename`. These honour
    `fsync` and `wal_sync_method` exactly as Postgres's data files do, so macOS gets `fsync()`, and
    `F_FULLFSYNC` only under `fsync_writethrough`.
    (2) The publisher (a build, a flush, a merge) writes the segment's cache file from the bytes it
    already holds, before the segment becomes visible. No query then builds a just-published file.
    (3) When a file must still be built (after a wipe or a crash, or if a seed failed), there is one
    builder per file. Other backends wait for it under a reported wait event, as Postgres waits
    for a buffer's I/O, instead of writing their own copies.
    (4) The harness probes index state off the writers' path.
    The rerun is D2's benchmark at 8x8 and 4x4, with reuse off and on. `enable_pending_reuse` keeps
    R3's rule: off until D6, which decides it with D2b's and the rerun's numbers. What remains after
    the rerun (the per-query pending rebuild that reuse leaves, and the flush's analysis inside the
    inserting transaction) goes to the user. Those remedies, incremental pending parts, a shared
    pending segment and a background flush, go beyond §9.
25. **D4's acceptance, option C, and D3's result (2026-12-11).**
    - **D4.** D4's constants and fix Y (`beb076c`: under a known LIMIT k, the ordered path carries the
      heap cost of k rows, through Postgres's `index_pages_fetched`) passed the instruction gate
      (judged 0.9964–1.0012, planning 0.9987–1.0007, REINDEX 1.0000). Decision 12's acceptance did
      not pass: 64 rows over 1.1×, against j3's 67.
    - **Acceptance, amended.** At rpc 1.1 the bar stands for every row. At rpc 4 a row may exceed
      it only when two things hold. First, the cost that makes the planner choose the slower plan
      is heap pages priced as random reads (Postgres's own `index_pages_fetched` ×
      `random_page_cost`, cause 3). Second, the same row chooses the fast plan at rpc 1.1. Each
      such row is listed, and the README advises lowering `random_page_cost` on cached data, as
      Postgres's docs do.
    - **Option C.** For a generic `==> $1`, C keeps the unordered scan from going beneath a Sort or
      WindowAgg when a pushed path already gives that order. It moves only generic plans: broad
      prepared sorts and windows run in about 0.25× the time, narrow ones pay at most 0.57 ms
      (1.27×), and rows over 1.1× fall from 64 to 47. C is built behind a Userset switch,
      registered off until D6 (R3), which decides its default from the prep rows.
    - **D3.** D3 (`piece-es-d3` `003929b`): cache files are written at publication, synced through
      `pg_fsync` and a directory fsync, and each is built once, under a lock and a reported wait
      event. On the rerun (`fsync = off`, 500k rows) no reader wrote a cache file. Slowdowns
      against the readers-only phase went from 19.1×/3.5×/27.7×/6.7× (D2b's r3b, r4, r5, r6) to
      10.1×/3.8×/10.7×/4.5×, and the longest stall at 8×8 with reuse on from 10.4 s to 2.2 s.
      With `fsync = on` the slowdown was 5.6×; one 5.3-s stall matches the checkpoint's own sync.
    - **What remains.** The per-query pending rebuild is most of reader CPU (43–91% of profiles),
      and 0.5–2.9 s stalls remain near long flushes, VACUUMs and checkpoints. Before the user is
      asked about building beyond §9, two things are measured. First, the in-design knobs: a
      smaller `max_mutable_segment_size`, now that publication no longer stalls, with reuse on.
      Second, the same write benchmark against pg_search, staged for D6.
