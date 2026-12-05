# Piece 5: Execution and scale (gates, parallelism, partitions, heap access, joins, operations)

Date: 2026-12-04. Revision 6 (after Grok rounds 1, 3 and 4 and Claude stand-in rounds 2 and 5; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation"), the wave-2 specs (`2026-12-03-query-language-design.md`,
`2026-12-03-analysis-design.md`, `2026-12-03-covering-design.md`) and the wave-3 specs
`2026-12-04-query-shape-design.md` ("Query shape") and `2026-12-04-functions-design.md`
("Functions"). Names come from the built branches: `found-engine-0a` (0a, its ledger
`.superpowers/sdd/2026-12-03-foundation-engine/progress.md`), `found-ext-0b` (0b, plan
`docs/superpowers/plans/2026-12-03-foundation-extension.md`). Wave 4: it starts after Query shape
and Functions part B merge (all three change `pg/src/scan/exec.rs`), alone in its wave.

Sources. TIN: [ps-ops] `planetscale.com/docs/postgres/search/operations` (parallel build and query,
memory, `work_mem`, replicas), [ps-limits] `.../search/reference/limitations` (partitioned tables,
per-partition statistics), [ps-indexes] (`initial_segment_count`, `target_segment_count`,
`max_merged_segment_size`), [ps-settings] (`tin.index_maintenance_mode`). ParadeDB:
[pdb-partition] `reference/indexing/partition-by`, [pdb-config] `reference/configuration`
(parallel, top-K, segment pruning, `index_build_summary_min_duration`), [pdb-perf-build]
`operate/performance-tuning/create-index`, [pdb-reads] `operate/performance-tuning/reads`,
[pdb-logical] `operate/deploy/logical-replication/*`, [pdb-reindex], [pdb-arch]. Postgres 17/18
sources for `amcanbuildparallel`, `CreateParallelContext`, `read_stream_begin_relation`,
`create_customscan_plan`, `set_customscan_references`, `ForeignKeyOptInfo`. Local copies:
`.reviews/ref/`.

## Intent

The foundation and the pieces before this one make pg_bitbm25 answer everything its competitors
answer, on one backend, with costs the planner can compare. This piece makes it scale like them:
builds and scans that use every core, partitioned tables, heap access that reads in order and ahead,
output from the index without heap reads, top-k across joins, counters that explain a slow query,
calibrated costs, a warm cache after restart, writes that stay cheap, and packages. It also owns the
gates that decide whether all of this kept the speed the user requires: a cheap per-piece gate by
instruction counts, and the decisive wall-clock gate once per wave.

## Goals

1. The gates: every piece is checked by instruction counts; every wave by paired wall-clock runs on
   a quiet machine, under the foundation's pass rules.
2. Parallel index build and parallel scan with shared statistics and threshold, results identical
   to serial.
3. Partitioned tables with TIN's per-partition statistics by default and global statistics as an
   option, exact either way.
4. Index segments clustered by a key (ParadeDB's `partition_by`), so selective key filters prune
   whole segments; the planner prices filter-driven plans from it. This is the answer to 0a's
   follow-up (a 10% filter was 1.87x slower than the leaf alone).
5. Heap fetches through read streams in heap order with prefetch; covered columns returned from the
   index on all-visible pages.
6. `LIMIT` pushed below joins that cannot drop or duplicate rows.
7. `EXPLAIN (ANALYZE)` counters in every format; calibrated cost constants; cache prewarm.
8. Writes: the pending list stays cheap under steady inserts; background merging if the write
   benchmark calls for it; maintenance options, build progress, `CREATE`/`REINDEX CONCURRENTLY`
   and a logical replication subscriber tested and documented.
9. Packages for PGDG apt and yum, Homebrew, PGXN and Docker, Postgres 17 and 18, x86-64 and arm64.

## Non-goals

- An executor of our own for joins and aggregates (ParadeDB's MPP and `RankJoinExec`): joins run in
  Postgres's own executor, parallel hash joins included, over our scans (foundation: "Not ours: ...
  other executor nodes' internals").
- Late materialization that moves column computation above a `Limit` (needs replacing the planner's
  upper plan); covered-column output and a pushed `LIMIT` give its effect (call 5).
- A per-column value index (a sorted row permutation as a column encoding): `partition_by` covers
  the key filters that dominate (tenant, time), without a contract change (call 4).
- Co-partitioned joins (ParadeDB's `enable_range_partitioned_join`); sharding (foundation).
- A background worker that needs `shared_preload_libraries` (the foundation's "no preload").

## Anti-goals

- A parallel, partitioned, clustered or index-only plan whose rows or scores differ from the serial,
  unpartitioned, heap-fetching plan (where a `LIMIT` cuts inside a tie on the query's sort keys,
  any of the tied rows is the plan's answer, sections 3 and 4).
- A default that loses the speed gate (every switch here is decided by the gate, as positions were).
- Unbounded memory: every parallel and streaming structure has a stated budget.

## 1. The gates

The foundation's gates stand; this piece makes them runnable on this machine and owns the decisive
run.

This section's tooling is built first, at the start of wave 3, as its own task in open-search-bench
and `scripts/` (no file any wave-3 piece owns), because wave 3's pieces gate with it; the rest of
this piece waits for wave 4.

**Per-piece gate (every piece, from wave 3 on): instruction counts.** Wall clock on this laptop
is noisy (0a's gates 4 to 6: the same commit passed and failed under other load), so a piece is
judged by instructions retired, which other processes don't change:

- *Engine:* `examples/bench.rs` and `examples/bench_v2.rs` count each query workload's instructions
  in process (open and verify left out); `scripts/engine-instr.py` (Analysis's) runs baseline and
  candidate alternately five times and takes medians, build instructions by `/usr/bin/time -l`. It
  gains `--bench-v2` (run `bench_v2`'s workloads too, parsing its `instr/query` lines, since the
  script reads `bench.rs`'s `instructions\t` lines today) and `--max-query`/`--max-build` thresholds,
  set here to 1.005 and 1.05 (its built-in 1.010 and 1.03 are Analysis's).
- *Extension:* `bench/gate.py --instr` (open-search-bench, 0b's harness) runs each SQL workload on a
  native release cluster (not inside a container VM, whose backends the host can't count), one
  client, `max_parallel_workers_per_gather = 0` and `max_parallel_maintenance_workers = 0` (so no
  query or build work hides in workers), warm caches, and a
  fixed pending list (loaded before the run, no writes during it), and reads the **user-mode**
  instructions retired by the serving backend (`perf stat -e instructions:u -p` on Linux; on macOS
  `proc_pid_rusage`'s `ri_instructions`, which the docs page states also counts kernel time, so
  macOS runs are marked and the Linux host decides when they disagree); five alternating runs,
  medians.
- *Which workloads:* the deterministic ones only: today's eight on clean and churned heaps at one
  client, two-field and sparse (judged against the branch point, which, being after the foundation,
  can build them; 0b's ruling R4 concerned the pre-foundation baseline), and each piece's own.
  Steady-insert, 8-client and cold runs depend on timing and I/O and are judged only by the
  per-wave wall-clock gate.
- *Pass:* each judged workload's median query instructions within 1.005× of `main` at the branch
  point (0a's parent rule: 0.5% on query instructions), build instructions within 1.05× (the
  foundation's build-time rule); a workload a piece adds is reported, not judged. *Noise rule:* when
  either side's own five runs spread more than 0.5% (max/min), the pair reruns to ten; still
  spread, or a median past the threshold by less than the spread, is "inconclusive" and goes to the
  user, as the foundation's wall-clock rule does. Equal segment bytes where the piece claims them.

**Per-wave gate (the decisive one): wall clock, owned by this piece.** At the end of each wave (after
wave 3's Query shape and Functions merge; after wave 4) and before any wave's branch merges to
`main`, the foundation's speed gate runs on `main` with the wave against the pre-foundation baseline
and against the previous wave:

- machine: a dedicated Linux host (x86-64, at least 8 cores and 32 GB, local NVMe), set up by
  `bench/cloud/setup.sh` (new, modeled on `lab/vec/cloud/setup.sh`: Postgres 17.x and 18.x release
  builds, pg_search at the measured version, the Wikipedia corpus), running the same container image
  for baseline and candidate; when no such host is available, this laptop, running the same
  container image for both sides, with every other
  code-running session paused (foundation), and the run is marked "laptop";
- the foundation's rules: paired alternating runs, at least 5 pairs after warm-up, per-query
  latencies, `memory_pressure` (or Linux PSI) normal and swap not growing or the run is discarded;
  pass when every workload's paired qps ratio has mean ≥ 0.98 with its 95% bootstrap interval above
  0.95 and p99 within 110%; straddling intervals add pairs up to 10, then "inconclusive" goes to the
  user; size and build rules as stated there;
- workloads: the foundation's: today's eight on clean and churned heaps, steady insert and cold are
  judged against both baselines; two-field and sparse field are judged against the previous wave and
  reported against the pre-foundation baseline (0b's ruling R4, which can't build them); every
  piece's added workloads (each piece's
  spec lists them) are judged only against the previous wave where it can run them (0b's ruling R4:
  a baseline that can't build an index shape is reported, not judged), and reported against
  pg_search;
- report: `bench/reports/wave-<n>.md` with every ratio, interval, p99, the machine and the commit.

## 2. Parallel index build

[ps-ops]: TIN's build "runs in parallel", workers bounded by `max_parallel_maintenance_workers` and
by `maintenance_work_mem` split evenly; [pdb-perf-build] likewise.

- The access method sets `amcanbuildparallel = true` (Postgres 17+). Postgres's
  `plan_create_index_workers` then sets `ii_ParallelWorkers`; `ambuild` (0b's `build.rs`) with a
  positive count creates a `ParallelContext` (`CreateParallelContext("pg_bitbm25",
  "bitbm25_parallel_build_main", n)`), with a DSM holding the table's `ParallelTableScanDesc`
  (`table_parallelscan_initialize`), the descriptor's bytes, each participant's memory budget
  (`maintenance_work_mem / participants`, at least 32 MB, as Postgres requires per participant), and
  a results area (a spinlock'd list of segment files written). Each worker and the leader run
  `table_index_build_scan` over `table_beginscan_parallel` with 0b's build callback
  (`row::from_datums`, `Builder::add_row`), cutting files at the budget as 0b's serial build does, in
  the build's scratch directory (0b's `scratch_dir`).
- With `partition_by` (section 5), each participant routes rows to one builder per key range (its
  budget split across them) and tags each file with its range; the leader merges files range by
  range, never across ranges, giving one segment per range. Without it:
- The leader then merges the files with 0b's `merge_files`, which gains a target count: into
  `target_segment_count` segments when the index sets it (section 9; TIN's `initial_segment_count`
  maps to it), else into one, today's layout (0b's serial build ends with one segment, because
  `merge_plan`'s tail rule merges every file); and publishes them as 0b's `publish` does, once. Inside each
  segment rows are ordered by the order field's length (today's layout); row ids stay heap ctids.
- The order-field sizing pass (0b's ruling R2) and the jsonb discovery pre-pass run first, serially,
  as today; their results are in the DSM. Under `CREATE INDEX CONCURRENTLY` each build scan
  registers a fresh snapshot (`heapam_handler.c`), so the build scan can see a row the pre-pass
  didn't, with a path the descriptor lacks (0b's serial build handles it by cutting and extending,
  `build.rs`). In a parallel build that row's worker reports the path and stops; the leader stops
  the others, deletes every scratch file (nothing was published), publishes the reported paths
  (0b's `descriptor::extend` and `descriptor::publish`, under the structure lock), and runs 0b's
  serial build, which handles any further path its own way and publishes once. Pending entries and
  concurrent `aminsert`s are untouched, so no ctid is indexed twice (logged as
  `parallel-build-restarted`).
- Crash points (the foundation's correctness gate: every new page-writing path): an injection point
  after the workers' files are written and before `publish`, and one inside the restart; a TAP test
  crashes at each and checks the index is absent (a plain build's transaction aborted), left invalid
  (a concurrent build, as Postgres leaves it, then dropped and rebuilt), or whole.
- Progress: `pgstat_progress_update_param` with `PROGRESS_CREATEIDX_SUBPHASE` (scanning, merging,
  publishing, named through the access method's `amphasename`, which 0b's `am.rs` leaves unset) and Postgres's tuple counts through `table_index_build_scan`'s `progress` flag, as 0b
  passes it; `pg_stat_progress_create_index` shows them. A build taking at least
  `bitbm25.build_summary_min_duration` (GUC, default 1 min, ParadeDB's
  `index_build_summary_min_duration`) ends with a NOTICE: rows, segments, bytes, workers, seconds.
- Results equal the serial build's: every query's rows, and scores bit for bit (statistics are summed
  over all parts, today's rule); segment bytes differ.

## 3. Parallel scan

[ps-ops]: "a query can use one parallel worker per segment"; the foundation's contract v2 provides
`with_stats` and `SharedThreshold` for this.

- **Parallel mode must be allowed.** Postgres decides `parallelModeOK` and a relation's
  `consider_parallel` from the functions in the query before our hook runs, so every function a
  bitbm25 query uses is marked `PARALLEL SAFE`: the `==>` functions (`bitbm25_match`,
  `bitbm25_match_array`, Query shape's `match_bound`), `score`, `score_bound`, `leaf`, and Functions'
  bound calls (`score_variant_bound`, `max_score_bound`, `explain_score`'s bound form, `highlight_bound`).
  That is sound only with the next point: each is evaluated in the process that runs its scan.
  Functions' spec leaves them `UNSAFE` until this piece; this piece changes their markers in
  `pg/src/sql.rs` and Functions' and Query shape's files (one line each). When a relation has a
  leaf, the hook clears `rel->partial_pathlist` as 0b clears `rel->pathlist`, so no partial
  sequential scan (whose worker would evaluate `==>` with no scan) competes.
- **Matcher scans in parallel** split the heap, not the parts: their partial path scans with
  Postgres's parallel heap scan (`table_beginscan_parallel` over a `ParallelTableScanDesc` in the
  DSM), each participant building its batch segments from the blocks it gets, all searched with the
  leader's statistics from the DSM; parts are never claimed.
- **Paths.** For a single-index row scan (0b) or matcher scan, `set_rel_pathlist` also adds a
  partial path (`add_partial_path`, `parallel_aware = true`, `parallel_safe = true`) with
  `parallel_workers = min(parts − 1, max_parallel_workers_per_gather, bitbm25.max_parallel_workers)`
  for a row scan, and Postgres's `compute_parallel_worker` over the heap's pages (capped by the
  same GUCs) for a matcher scan,
  when the estimated matches (0b's `Estimate`) are at least `bitbm25.parallel_min_matches`; Postgres
  adds Gather or Gather Merge (`generate_useful_gather_paths`) and costs it with its own
  `parallel_setup_cost`/`parallel_tuple_cost`. Count and aggregate modes and Query shape's
  multi-source plans stay serial (call 2).
- **Shared state** (`EstimateDSMCustomScan`, `InitializeDSMCustomScan`,
  `ReInitializeDSMCustomScan`, `InitializeWorkerCustomScan`): the leader opens the view and writes
  into the DSM the view itself, by its manifest entries (each segment's chain and exclusion
  references, as 0b's `view.rs` reads them), so every worker opens exactly the leader's parts and
  exclusions and never re-reads the metapage (a merge or flush committed meanwhile can't change a
  worker's parts; retired chains stay readable until their horizon passes, `manifest.rs`); the
  pending segment's bytes when they fit `bitbm25.parallel_pending_bytes` (section 9's rule; else
  each worker that claims the pending part builds it from the entries); `CollectionStats::to_bytes` over every part (`Search::stats`); a part
  counter (atomic); the DSM's size is estimated from the entry count and the pending list's byte
  cap (0b's `max_mutable_segment_size`), before anything is built; and the threshold: a `SortTuple::to_bytes`
  buffer of at most 1 kB under a spinlock (a tuple that doesn't fit, a long keyword key, leaves the
  threshold unused, which is only slower).
- **Work.** Every participant (the workers that actually launched and, under
  `parallel_leader_participation`, the leader) claims parts from the counter one at a time, so any
  number of participants covers every part exactly once. Each claimed part is searched with
  `Search::in_schema(schema, vec![part], pred)?.with_stats(shared)`. Unordered scans emit a part's
  rows as they come. Ordered scans (Gather Merge needs each participant's output in pathkey order)
  start each claimed part's cursor (its first refill searched) before claiming the next, and emit
  only after the counter is exhausted, merging their parts' cursors by full sort tuple; the
  searching happens in parallel during the claiming. With `k` (0b's `limit_hint`,
  allowed because Gather and Gather Merge neither drop nor duplicate rows), each participant uses
  `bounded(k, shared)`, including score-only orders (0b uses `cursor()` there because one backend's
  threshold changes nothing; across workers it does). A participant raises the shared threshold
  exactly as 0b's `exec` raises its own: after `ExecScan`'s quals pass (the row is visible and past
  every heap qual), its id joins the participant's accepted set, and at the k-th distinct accepted id
  the threshold becomes that row's `SortTuple` if better than the shared one. k such rows exist, so
  it is a valid global threshold (foundation: raised "only to the k-th best tuple among k distinct
  accepted rows"). A worker never raises it from a row the cursor yielded but MVCC or a qual
  rejected.
- **Scores across processes.** A partial path whose relation has bound calls (`score_bound(ctid, K)`
  and Functions' bound calls) is offered only when that relation is the query's only base relation
  (`bms_membership(root->all_baserels) == BMS_SINGLETON`, the test 0b's `limit_hint` makes), because
  Postgres allows only Vars and PlaceHolderVars in a base relation's target list once it joins
  (`build_joinrel_tlist`). Then the hook adds each bound call to `rel->reltarget`
  (`add_column_to_pathtarget`), so it is a column of the scan target that Gather carries and every
  upper node (an Agg over Gather, a window function) reads as a Var, never a call evaluated in the
  leader. A scored join over a parallel scan is left for later (call 2); its relation gets serial
  paths only. In a parallel plan the row scan sets `custom_scan_tlist` (0b's row
  scan sets none today; 0b's count scan, `count.rs`, is the pattern): the relation's Vars the plan
  needs, then each bound call (`score_bound(ctid, K)` and Functions' bound calls). Its scan slot
  becomes a virtual slot (`TTSOpsVirtual` in `create_state`) filled per row from the heap tuple (or
  the index, section 6) and the bound values, computed in the scan. Postgres's
  `set_customscan_references` and the upper nodes' setrefs match those expressions to the tlist's
  entries, so above the scan a score is a column value carried through Gather, never a call that
  reads `SCANS` in the leader. `leaf` is evaluated in the scan's own quals. Serial plans keep 0b's
  in-place binding and `above` map. Sections 3 and 6 build one `custom_scan_tlist`: the needed Vars
  (heap or index valued) then the bound calls.
- **Results** equal the serial scan's as a set of rows with their scores, bit for bit (the same
  statistics; each row scored by its part with them; the threshold only skips rows strictly worse
  than k accepted rows). Order: Gather Merge orders by the query's sort keys, so rows equal on every
  key come in Gather Merge's order rather than the engine's id order (each participant keeps id
  order within its own output), and a `LIMIT` cut inside such a tie may keep different tied rows,
  each a correct SQL answer; a unique key in `ORDER BY` makes the result deterministic, as Postgres's
  own parallel plans need and as TIN and ParadeDB advise. Unordered parallel output has no order
  (each participant emits its parts in heap order). Call 12.

GUCs (execution class, `PGC_USERSET`): `bitbm25.parallel_pending_bytes` (int, 64 MB; section 9),
`bitbm25.max_parallel_workers` (int, default the gate
decides: Postgres's `max_parallel_workers_per_gather` if the 8-client workloads pass with it, else
0 with the README stating the trade), `bitbm25.parallel_min_matches` (int, default 100,000,
calibrated in section 8).

## 4. Partitioned tables

[ps-limits]: TIN supports partitioned tables when every partition has an index, "BM25 scores are
computed per partition"; [pdb-limits]: ParadeDB "supports partitioned tables".

- `CREATE INDEX .. ON parent USING bitbm25 (..)` creates one index per partition (Postgres's
  partitioned indexes); each partition is an append-relation child. 0b's hook returns for anything
  but a `RELOPT_BASEREL` and refuses an inheritance parent ("==> on a partitioned table or an
  inheritance parent"); this piece changes `set_rel_pathlist` to plan `RELOPT_OTHER_MEMBER_REL`
  children of a partitioned or inheritance parent with their own indexes, and to let the parent
  through. A child with no bitbm25 index raises 0b's `operator-without-index` naming that partition
  (TIN needs every partition indexed too). Partition pruning is Postgres's.
- **Scores.** `score(parent.ctid)` names the parent and is translated to the children only later
  (`apply_scanjoin_target_to_paths`), and ctids repeat across partitions, so 0b's per-relation K
  can't tell children apart. Children are planned (and their ordered, `limit_hint` paths built)
  before the parent's own hook runs, so the binding happens at the **first child's** hook: it
  rewrites in place every score call whose `ctid` Var names the top parent **or any of its
  children** (Postgres has already copied the parent's equivalence-class members to the children as
  `score(child.ctid)`, `add_child_rel_equivalences`, before any child's hook; Merge Append sorts by
  those child members) to `score_bound_part(ctid, tableoid, K)` with that relation's own `ctid` and
  `tableoid` Vars, in `processed_tlist`, the equivalence classes and the other places 0b's
  `bind_scores` walks, and on Postgres 18 also each equivalence class's `ec_childmembers` (18 keeps
  child members apart from `ec_members`; 0b's `bind_scores` and `supported_pathkeys` walk only
  `ec_members`, so both learn the child lists). Because the rewritten calls read `tableoid`, the
  binding adds the `tableoid` Var (with its `attr_needed`) to the target lists of the top parent, of
  every intermediate parent and of every child (Vars are legal there), so Append and Merge Append
  carry it and each child scan emits it. One K per top parent, kept in a per-planner map (top parent relid → K; the
  top parent found by walking `root->append_rel_array[..].parent_relid` up, since a leaf under an
  intermediate partitioned table names the intermediate one). Each child's `is_score_of` accepts
  that form for its own Vars, so every child builds its ordered path with the query's pathkeys and
  `k`, and records K in `Private.scores`; the function finds the scan registered with K whose heap relation is
  `tableoid`, so two partitions' equal ctids never mix. Functions' bound calls get the same form.
  The hook returns at once for every inheritance or partitioned parent (`rte->inh`: a partitioned
  index has no storage, and a traditional inheritance parent's own index list may not hold the
  children's indexes, so `choose_index` never reads either), and for a child that is a dummy relation
  (`IS_DUMMY_REL`: a pruned partition keeps its childless Append, never a cleared pathlist).
  Children of a partitioned or inheritance parent get no partial paths (section 3) when the query
  uses scores or `bitbm25.partition_statistics = global` (a worker's DSM statistics are one index's);
  Parallel Append over children carrying the score column is left for later (call 2). `ORDER BY score DESC LIMIT k` becomes Merge Append
  over the children's ordered scans, each with `k` (the parent is the only base relation, so 0b's
  `limit_hint` holds for each child path with the query's pathkeys).
- **Statistics.** Per partition by default (TIN's rule; each child's index is its own collection).
  `bitbm25.partition_statistics` (enum `partition | global`, default `partition`, execution class):
  with `global`, each child scan uses `with_stats` over the sum of every partition's statistics
  (pruned partitions included, so scores do not depend on the `WHERE` clause), gathered once per
  statement execution (kept in the executor state, never across statements, since a pending-list
  append doesn't move the generation). Every partition's
  index must have the same field settings (analyzers, k1, b) for the scored fields, else
  `partition-statistics-mismatch`. Each row's score then equals its score in one index over the
  whole table bit for bit (statistics summed over parts is the engine's own rule); the order of ties
  across partitions is Merge Append's (below).
- Ties across partitions: ctids repeat across partitions, so equal scores from two partitions come
  in Merge Append's order; documented (TIN says the same of ties without a tie-break key).
- Shapes TIN refuses ([ps-limits]: scores through aggregates or window functions over the parent)
  work here, because the bound form reads `tableoid` and `ctid`, both carried through Append; tested
  with tests that fail under 0b's binding.
- Count and aggregate modes stay single-relation (0b's hooks return for appendrels): over a
  partitioned table, `count(*)` and the aggregates run Postgres's Aggregate over the Append of row
  scans, exact and slower; pushing them per partition is left for later (call 2).
- With `global` statistics, the indexes of pruned partitions are opened with `AccessShareLock` to
  read their statistics, and fields are matched across partitions by their index column (name and
  jsonb path), not by field number.

## 5. Segments clustered by a key (`partition_by`)

ParadeDB's `partition_by` ([pdb-partition]) splits the index's segments by column values so a filter
on them prunes segments. 0a already settles a filter for a whole segment from its block summaries
(0a's ledger, Task 16 (a): "a column's whole range ... settles a filter TRUE or FALSE for a whole
segment (TRUE: plain leaf path incl. df count; FALSE: segment skipped)"). What is missing is
segments whose ranges don't overlap. This piece adds them with no format change and one engine
accessor (`Segment::column_bounds`):

- **Options** (storage class; changing them needs a new index, as every storage switch):
  `partition_by = 'col[, col]'` names covered, single-valued scalar columns (Int, Float, Numeric, Bool,
  Date, Timestamp, TimestampTz, Uuid, or Keyword under `C`/`POSIX`, since ranges need Postgres's
  order), else `partition-by-invalid`; `target_segment_count` (section 9) is the number of key
  ranges. The `partition_by` column list is a catalog option and part of the base fingerprint, as
  every catalog-derived setting is; the boundaries and the range count chosen at build are not in the
  catalog, so they are stored in 0b's descriptor **outside** the fingerprint (as 0b stores the order
  field), and `check_built_with`, which compares the fingerprint with the catalog, never sees them.
- **Boundaries** are chosen at build: equal-frequency cuts over the key tuple (lexicographic over
  the listed columns, NULLs in a range of their own, placed last), from the column's
  `pg_statistic` most-common values and histogram together (the histogram alone leaves out the
  common values, which would skew a tenant key) when `ANALYZE` has run and the key is one column,
  else from a reservoir
  sample of 30,000 keys taken during the pre-pass (Postgres's `ANALYZE` sample size for the default
  statistics target). Later keys outside every boundary fall in the first or last range.
- **Writes.** The build routes each row to its range's builder (one builder per range, each with
  `budget / ranges`, cutting files as 0b does, then merging each range's files at the end, so a
  build ends with one segment per range, or several when a range exceeds `max_merged_segment_size`;
  every split stays inside its range). A pending-list
  flush writes one segment per range its rows touch. VACUUM's merges (0b's `merge_all`, which follows
  the engine's `merge_plan`) group segments by range first and merge within a range only, so
  segments never span two ranges; a segment's range is found from its key column's bounds,
  `Segment::column_bounds(col) -> ColumnBounds { min_max: Option<(Value, Value)>, nulls: bool }`
  (new, `src/lib.rs`, over the non-NULL values' block summaries, computed once at open; Covering's
  `ColumnData::range` returns `None` when any value is NULL, so it is not reused as is). NULL keys
  form their own range, so their segments hold only NULLs and an `IS NULL` or a comparison settles
  them per segment. Floats cut in Postgres's order (NaN greatest). Boundaries are fixed at build: as
  keys move past the end ranges, those grow; `index_info` reports rows per range, and `REINDEX`
  re-cuts.
- **Queries** need no new path once 0a's segment-level settling (`segment_keep`, `src/scan.rs`)
  covers what `partition_by` produces: this piece adds its `IsNull` arm (FALSE for a segment with no
  NULL key, TRUE for one whose keys are all NULL), its `In` arm (FALSE only when every listed value
  lies outside the segment's `[min, max]`, otherwise not settled), and its `Prefix` arm (FALSE when no
  key with that prefix can lie in `[min, max]`, compared bytewise under `C`), and lets a segment
  whose key is NULL in every row (`ColumnBounds.nulls` with no `min_max`) settle `IS NULL` TRUE and
  every comparison UNKNOWN, since `ColumnData::range` returns `None` there today. Then a filter on
  the key is settled per segment, so the scan reads
  only the matching ranges, and inside a range wholly inside the filter it takes the plain leaf path.
  The planner prices it: 0b's `Estimate` (`segments`, `postings`, `posting_blocks`) counts only segments whose key bounds
  can match the pushed key filters (bounds read from the cached view), so filter-driven plans win on
  cost where they should (0b Review Focus 2's `filter_only_path_competes` keeps holding for other
  columns).
- **Parallel**: ranges are parts, so a partitioned index has at least `target_segment_count` parts
  for the parallel scan.
- **Exactness**: clustering changes which segment holds a row, never a row's values or the
  statistics (summed over all parts), so rows and scores equal an unclustered index's bit for bit;
  tested by building both.

## 6. Heap access

**Read streams.** The row scan's heap fetches (0b's `next`, through `index_fetch_tuple` per row) go
through Postgres 17's read stream API: `read_stream_begin_relation(READ_STREAM_DEFAULT, ..)` with a
callback that yields the heap block of each upcoming TID, then `read_stream_next_buffer` and
`heap_hot_search_buffer` under the snapshot (heap tables only, foundation), following HOT chains as
`index_fetch_tuple` does. In 0b's `Mode::Sorted` (heap order) the callback walks the sorted ids, so
reads are sequential and the stream's look-ahead does the prefetching ([ps-ops]: "returns matching
rows in heap order within each segment"). In ordered modes the scan reads ahead, never past the
hits the cursor already holds (`Cursor::buffered(&self) -> usize`, new, says how many; so read-ahead
never forces a refill), keeping each pulled hit's id, score, `SortTuple` and leaf values in its own
queue (the threshold and `leaf()` read the accepted row's, not the cursor's latest), up to `W` hits from
the cursor (starting at 1, doubling to `effective_io_concurrency`, as Postgres's own prefetch grows)
and feeds their blocks; a hit read ahead but not needed (the plan stopped) costs one buffer read.
With `effective_io_concurrency = 0` the stream reads without look-ahead. The read stream API takes
block numbers in any order and returns buffers in the order the callback gave them, so the scan
matches each buffer to its TID by that order. With index-only output, the callback skips blocks the
visibility map marks all-visible (their rows aren't fetched). `bitbm25.enable_read_stream` (bool,
on) falls back to 0b's per-row `index_fetch_tuple`; the gate decides its default.

**Index-only output.** `ctid` is never taken from the index: index ids are HOT-chain roots
(0b's `latest_version` follows the chain), which differ from a pruned page's live tuple's `ctid`, so
a plan that needs `ctid` (an `UPDATE`'s subplan) fetches the heap. When every relation column the
plan needs (target list, quals Postgres
evaluates, join and sort keys above) is a covered column whose stored value is the heap value
(Int, Float, Numeric at its typmod scale, Bool, Uuid, Date, Timestamp, TimestampTz, Keyword, ranges
of these; not arrays, since 0b's array conversion drops NULL elements), or `ctid` used only inside
the scan's own bound calls (which the scan computes from its id), and Postgres's
`enable_indexonlyscan` is on, and the plan has no row
marks and the relation is not the statement's result relation (so EvalPlanQual, whose test tuple
has the relation's row type, never meets the scan's layout), the scan's
`custom_scan_tlist` takes those columns from the index: per row, a page the visibility map marks
all-visible (`VM_ALL_VISIBLE`, the check Postgres's Index Only Scan makes) is not fetched, and the
values come from the engine (`Cursor::values(&self, cols: &[u16]) -> io::Result<Vec<Value<'static>>>`,
new, `src/lib.rs`, the last yielded row's covered values from Covering's column readers); any other
page is fetched. Text fields are never output (the index stores terms, not text).

The visibility-map bit alone is not enough: VACUUM publishes its exclusions (0b's `bulk_delete`,
which bumps the metapage generation), then frees the dead line pointers, then sets the bit, and a
view opened before the exclusion still holds the removed row. So, as 0b's count mode does
(`count.rs`), the scan reads the bit and then the metapage's `meta.generation`; if it differs from
its view's, the scan stops using index-only output for the rest of the execution and fetches every
later row from the heap. With the generations equal, the view includes every exclusion VACUUM made
before setting the bit, an all-visible page holds only the visible version, and the foundation's
HOT rule makes the index's covered values that version's. `-0.0` round-trips (0a keeps it). One difference is documented: a float NaN comes back as
Postgres's canonical NaN (0a stores all NaNs as one), which prints the same and sorts the same. Rows
from the pending part take their values from the in-memory pending segment, the same engine call. EXPLAIN shows
`Heap Fetches` as Index Only Scan does.

## 7. Top-k over joins

The foundation asks for "`LIMIT` pushed below foreign-key joins that can't drop or duplicate rows"
and late materialization. 0b's `limit_hint` gives the scan `k` only with one base relation, and
only then may the threshold skip rows. Postgres itself never relies on a foreign key for a query's
correctness (RI triggers fire at the end of a statement, a writable CTE or `session_replication_role
= replica` can leave a row without its referenced row), so this piece doesn't either: below a join
`k` is a **hint**, never a threshold.

- The scan of relation `R` gets `k_hint = limit_tuples` when 0b's other `limit_hint` conditions hold
  (no `WITH TIES`, no row marks, `query_pathkeys` equal the scan's pathkeys, no `DISTINCT`,
  `GROUP BY`, aggregates, window functions or set-returning functions in the target list) and every
  other base relation joins `R` by an inner join on a foreign key Postgres matched to the join's
  quals (`root->fkey_list`'s `ForeignKeyOptInfo` with `nmatched_ec + nmatched_rcols == nkeys`, Postgres's own full-match test in `initsplan.c`, and the
  join's clauses exactly those equalities), from `R`'s `NOT NULL` columns to the other relation's
  referenced key, the constraint validated and not deferrable, and the other relation with no
  restriction of its own (empty `baserestrictinfo`, no RLS).
- The hint sets the first refill of the scan's exhaustive cursor to `k_hint` rows (a new
  `Search::cursor_from(self, first: usize) -> Cursor`, `src/lib.rs`; 0a's cursor starts at 10 and
  doubles), so the usual case is one search of the right size. The threshold is never raised from
  below a join, and the cursor refills if the join drops rows, so a violated foreign key costs speed,
  never rows.
- What stops the scan early is Postgres's own join choice: a nested loop with the scan's ordered
  path outside pulls rows only as the `Limit` asks, and Postgres picks it for a `LIMIT` through
  `get_cheapest_fractional_path`, because 0b's ordered cost has a small startup (section 8
  calibrates it). A hash join reads the scan whole and wins only when that is cheaper for the
  fraction asked. No `set_join_pathlist_hook` path is added (call 5). Under such a nested loop, with
  covered-column output (section 6) supplying the join and sort keys, rows past the first `k` are
  never fetched from the heap, which is the effect late materialization is for.
- `ORDER BY score(a.ctid) + score(b.ctid) LIMIT` sorts above the join.

## 8. Counters, costs, prewarm

**EXPLAIN counters** (foundation: "segments, blocks scored and skipped, heap pages, cache-file
hits"): under `ANALYZE`, in every format as typed properties (`ExplainPropertyInteger`), per scan and
per worker where Postgres lets a custom scan report them (custom scans get no instrumentation
retrieval of their own, so workers add their counters into the DSM and the leader shows the sums
when they are still readable at `ExplainCustomScan`, else EXPLAIN says workers' engine counters were
not collected; left to the builder): Segments, Segments Pruned (key bounds), Blocks Scored, Blocks Skipped By Bound, Blocks
Skipped By Filter, Rows Scored, Heap Fetches, Heap Pages, Cache Files Mapped, Cache Files Built,
Pending Rows Searched, and Query shape's Probes and rows per source. They are collected only when
the node is instrumented (`ps.instrument != NULL`, i.e. `EXPLAIN ANALYZE` or `auto_explain` with
`log_analyze`): the scan then builds its search with `Search::with_counters(self)` (new), which counts
per block, never per row, read by `Cursor::counters(&self) -> ScanCounters`, and by
`Search::counters(&self)` after a `count` or `aggregate`, which have no cursor; an uninstrumented
search runs 0a's code unchanged. Heap and cache counters live in the host.

**Cost calibration.** 0b's cost constants (`c_segment()`, `c_block()`, `c_row()`), Query shape's
`C_PROBE`, the matcher's per-row cost and `bitbm25.parallel_min_matches` are fitted by a lab job
(`bench/calibrate.py`, open-search-bench): for each path kind, runs over the gate's corpus at several
selectivities record the estimate's components (segments, blocks, matches, heap pages, probes) and
the measured time; a non-negative least-squares fit per path gives each constant in units of
`cpu_operator_cost`, rounded to two significant digits and written into `pg/src/scan/cost.rs` with
the run's date and machine in a comment. Plan-choice tests (0b's `filter_only_path_competes`,
`join_order_uses_estimate`, this piece's parallel and partition choices) must keep passing.

**Prewarm.** `bitbm25.prewarm(index regclass, mode text DEFAULT 'cache') RETURNS bigint` makes every
segment's cache file exist and readable (0b's `cache::ensure`, building missing files) and reads them
through so the OS page cache holds them (a read pass, with `posix_fadvise(POSIX_FADV_WILLNEED)`
first where the platform has it; macOS doesn't);
`mode => 'all'` also reads the index's relation pages into `shared_buffers` (as `pg_prewarm` does,
with `ReadBufferExtended`). It returns bytes read. It runs on primaries and standbys (cache files are
local, not WAL-logged). Restart and failover: the docs give a `pg_cron` job or a startup script; no
background worker, no preload.

## 9. Writes and maintenance

**Pending list under steady inserts.** 0b caches the built pending segment per backend by the
pending list's (head, tail) (`view.rs`), so a grown tail rebuilds it whole from
the pending entries. A backend now keeps its last built pending segment keyed by (index
relfilelocator, `meta.generation`, the pending list's tail as 0b's `PendingRef` names it): a query
whose pending list only grew since then (the old tail still in the chain, new entries after it)
builds a delta segment from the new entries and searches both (two parts), and rebuilds only after a
flush changes the generation. Statistics are over all parts, so results are unchanged. The
foundation's steady-insert workload measures it; `bitbm25.enable_pending_reuse` (bool, on) turns it
off, and the gate decides the default. For a parallel scan the leader writes the pending segment's
bytes (written by the pending `Builder`'s `write_to`, since `Segment` has no public writer;
relocatable) and its `PendingRef` (head and tail) into the DSM when they fit `bitbm25.parallel_pending_bytes` (default
64 MB); larger, each worker that claims the pending part builds it from the entries.

**Background merging, decided by the write benchmark.** A write benchmark (open-search-bench,
`bench/writes.py`: 8 writers inserting at a steady rate while 8 clients query, 30 minutes) measures
insert p99, query p99 and merge debt with merges in VACUUM only (today). If insert p99 exceeds 10× its
median at the flush points, or query p99 degrades more than 10% while merge debt exceeds
`dead_percent_threshold`, this piece adds `bitbm25.background_merge` (bool, execution class): after
a flush or VACUUM that leaves mergeable groups (`merge_plan` non-empty), the backend registers a
dynamic background worker (`RegisterDynamicBackgroundWorker`, library `pg_bitbm25`, which needs no
preload; it connects with `BackgroundWorkerInitializeConnectionByOid`) that runs 0b's `merge_all`
for that index under an advisory lock (one per index) and 0b's structure lock as VACUUM's merges take
it, and the default is decided by the gate. When `max_worker_processes` is exhausted the merge is
left to VACUUM, as today; a standby never registers one (it can't write). TIN's
`tin.index_maintenance_mode` (`background`, `foreground`, `manual`) maps to `on`, to `off` with
VACUUM-driven merges, and `manual` to `off`, documented as such (VACUUM still merges; there is no
way to stop that without stopping heap vacuuming, which the docs advise against). Otherwise the README records the numbers and that VACUUM-driven
merging suffices.

**Maintenance options** (index-level `WITH`, settable with `ALTER INDEX .. SET` without a rebuild,
since they change no stored bytes: like `retired` they are never written into 0b's descriptor, so the
fingerprint `check_built_with` compares doesn't change):
`target_segment_count` (unset by default: today's merges and one-segment builds; the gate measures
an index with 8 and the README reports what it gains parallel scans and costs today's workloads. For
a `partition_by` index it defaults to `max(8, 2 × max_parallel_workers_per_gather)` at build,
ParadeDB's default, recorded in the descriptor outside the fingerprint because it is the
number of key ranges, so changing it there takes effect only at the next `REINDEX`; for other indexes merges never take an index below it,
TIN's option of the same name; 0b refuses `target_segment_count` at parse time today, a refusal this
piece removes from `options.rs`), `max_merged_segment_size` (bytes; merges never write a larger
segment, TIN's), beside 0b's `max_mutable_segment_size` and `dead_percent_threshold`. ParadeDB's
`mutable_segment_rows` (rows, against our bytes), `layer_sizes` and `background_layer_sizes` (its
tiered merge policy; ours is the engine's `merge_plan`) are mapped in the docs, not implemented: the
gap report's row is closed by these options plus `background_merge`.

**Concurrent builds and replication.** `CREATE INDEX CONCURRENTLY` and `REINDEX CONCURRENTLY` work
through Postgres's generic protocol (0b's `aminsert` during the build; the validation pass calls the
access method's `ambulkdelete` with Postgres's callback, which 0b's `bulk_delete` already calls for
every indexed TID); this piece tests both under concurrent writes and documents the `retired`
switchover. A logical replication subscriber whose table has a bitbm25 index applies inserts and
updates through the executor (`aminsert`), and deletes as heap deletions that VACUUM later passes to
`ambulkdelete`, and answers exactly (foundation: "piece 5 tests a subscriber").

## 10. Packaging

`packaging/` (new): `cargo pgrx package` per Postgres version (17, 18) and architecture (x86-64,
arm64), producing the `.so`, `.control` and SQL files; `packaging/debian/` (a PGDG-style source
package built with `pg_buildext`), `packaging/rpm/pg_bitbm25.spec` (PGDG layout), a Homebrew formula
(`packaging/homebrew/pg_bitbm25.rb`, for a tap), `META.json` for PGXN, and `packaging/docker/
Dockerfile` (`FROM postgres:{17,18}` plus the files). `CREATE EXTENSION pg_bitbm25` needs nothing
else (no preload, no settings). A smoke test per artifact (install into a fresh cluster, create an
index, run a query) runs in CI; publishing to the repositories is a release step the user takes.

## Upgrades

Changing a function's markers in `pg/src/sql.rs` changes a new install only. The extension's
upgrade script for this version creates the new functions (`score_bound_part`, `prewarm`) and runs
`ALTER FUNCTION .. PARALLEL SAFE` for every existing function section 3 marks (the `==>` functions,
`score`, `score_bound`, `leaf`, Functions' bound and unbound score calls and `highlight_bound`), not
relying on `CREATE OR REPLACE FUNCTION`.

## Storage and format

No section, encoding tag or engine format change. The descriptor (0b's) gains `partition_by` and its
boundaries: the column list in the base fingerprint (a catalog option), the boundaries and range
count outside it (chosen at build, absent from the catalog); the maintenance options are catalog
options outside it. Cache files are unchanged.

## Feature class and switches

| Feature | Class | Switch, default |
|---|---|---|
| Parallel build | execution | Postgres's `max_parallel_maintenance_workers` (on, as Postgres's default) |
| Parallel scan | execution | `bitbm25.max_parallel_workers`, decided by the gate; `bitbm25.parallel_min_matches` |
| Global partition statistics | execution | `bitbm25.partition_statistics`, `partition` |
| `partition_by` | storage | index option, absent |
| Read streams, look-ahead | execution | `bitbm25.enable_read_stream` (on if the gate passes); `effective_io_concurrency = 0` disables look-ahead |
| Index-only output | execution | `bitbm25.enable_index_only` (on if the gate passes), and Postgres's `enable_indexonlyscan` |
| `LIMIT` hint below joins | execution | `bitbm25.enable_join_limit_hint` (on if the gate passes) |
| Counters | execution | only when the node is instrumented (`EXPLAIN ANALYZE`); no switch needed |
| Pending delta reuse | execution | `bitbm25.enable_pending_reuse` (on if the gate passes) |
| Background merge | execution | `bitbm25.background_merge`, only if the write benchmark calls for it |
| Prewarm | query-only | a function |

Every default must pass the per-wave gate; one that doesn't ships off, with its cost in the README.

## Exactness

- Parallel scan and build, partitions with global statistics, `partition_by`, read streams and the
  pending delta: rows and their scores equal the serial, unclustered, single-segment-pending,
  unpartitioned plan bit for bit (tests compare each against it, with `bitbm25::oracle` over the
  index's rows); order is compared only up to ties on the query's sort keys where Gather Merge or
  Merge Append combines (sections 3 and 4), and exactly with a unique tie-break key.
- Per-partition statistics: each partition's scores equal its own index's oracle.
- Index-only output: every returned value equals the heap's (tests compare against
  `enable_indexonlyscan = off`), NaN's payload aside.
- `LIMIT` below joins: a refill hint only, never a threshold, so a foreign key the data violates
  costs speed, never rows; tests include a violated key (`session_replication_role = replica`).
- Thresholds: a participant raises the shared threshold only from its own k distinct rows that
  passed every qual and were visible.

## Errors

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `partition-by-invalid` | 22023 | a `partition_by` column that is not a covered single-valued scalar (or a keyword not under `C`/`POSIX`) | name a covered scalar column; a keyword column needs `C`/`POSIX` collation for ranges, which changes its ordering, so check that first |
| `partition-statistics-mismatch` | 22023 | `global` statistics over partitions whose indexes' field settings differ | `SET bitbm25.partition_statistics = partition`, or rebuild one partition's index with the others' settings |
| `parallel-build-restarted` | (LOG) | a worker met an undiscovered jsonb path | none: informational |

DETAIL carries the facts (the column and its kind; the two indexes and the differing setting). Each
id has its page in `pg/docs/errors/<id>.md`; HINTs end with `See bitbm25 error <id>.` (0b's `Diag`).
A bad `prewarm` index raises 0b's `not-a-bitbm25-index` through `open_bitbm25_index`; a `mode`
other than `cache` or `all` raises 0b's `invalid-input`.

## Speed risks and gate workloads

Risks: parallel plans chosen at high concurrency (8 clients) where they cost throughput; read-stream
look-ahead past a `LIMIT`; parallel score-only scans leave 0a's one-leaf fast path for `bounded`'s
tuple refills over the general plan; parallel workers start with cold per-backend caches (the
descriptor, engine schemas and mapped cache files are read again in every worker of every query);
counters in the scoring loop; the pending delta's extra part; index-only
checks per row. Workloads added (this piece's own, reported against pg_search where it has the
feature; all of them in the per-wave gate):

| Ours | pg_search |
|---|---|
| top 10 and count, 1 client, parallel 4 workers vs serial, 5M rows | same, `max_parallel_workers_per_gather = 4` |
| `CREATE INDEX` with 1, 2, 4 workers | same |
| partitioned table, 16 partitions, top 10 with and without pruning, both statistics modes | same table |
| `partition_by = 'tenant'`, `tenant = $1` at 1% and 10%, top 10 and count | `partition_by` |
| 10% range filter on a `partition_by` timestamp vs on an unclustered column (0a's 1.87x case) | same |
| covered-only output (`SELECT id, price .. ORDER BY score LIMIT 10`), all-visible heap | same SQL |
| `posts JOIN authors` by foreign key, `ORDER BY score LIMIT 10` | same SQL |
| steady inserts with queries (the foundation's), and the write benchmark | same |
| cold run after `bitbm25.prewarm` vs without | none |

## Tests

- `pg/src/scale_tests.rs` (new): parallel scan equal to serial as rows with scores, and in order
  with a unique tie-break key (unordered, score-ordered, column-ordered, bounded, matcher over a
  parallel heap scan), with `parallel_setup_cost = 0` and forced workers; scores in the
  leader for worker rows (a score in an outer query level above Gather Merge); parallel build equal
  to serial for every query of the SQL oracle's set; the worker-restart path under CIC; partitions
  (pruning, Merge Append, global statistics equal to one index, the mismatch error, a score through
  a window function over the parent); `partition_by` (boundaries, flushes, merges never spanning
  ranges, results equal to an unclustered index, `Segments Pruned`); index-only output equal to heap
  output, and `Heap Fetches` 0 on a vacuumed table; `LIMIT` below joins (each condition that refuses
  the hint, equality with the unbounded plan, and under the chosen nested loop at most `2k` heap
  fetches and one search, read from the counters); partitions under an intermediate partitioned
  table, and a pruned partition's dummy Append; counters' values on a crafted index; prewarm's bytes;
  the pending delta (queries between inserts equal to a fresh build); maintenance options without
  REINDEX.
- TAP: `t/040_parallel.pl` (parallel scan and build under concurrent writes),
  `t/041_logical_subscriber.pl` (a subscriber with a bitbm25 index, exact after replicated DML),
  `t/042_concurrently.pl` (`CREATE`/`REINDEX CONCURRENTLY` under writes, then the `retired`
  switchover), `t/043_prewarm.pl` (restart, prewarm, cold workload).
- **SQL oracle**: its statements run on partitioned tables (both statistics modes), with
  `partition_by`, and with parallel workers forced, results equal.
- **Lead**: `t/030` and `t/032` (Query shape) run once with forced parallel workers and once on a
  partitioned copy of Lead's tables (per-partition statistics, as TIN's), rows equal.

## Interfaces consumed

- From 0a: `Search::in_schema`/`with_stats`/`stats`/`bounded`/`cursor`/`count`, `SharedThreshold`,
  `SortTuple::to_bytes`/`from_bytes`, `CollectionStats::to_bytes`/`from_bytes`/`add`, `merge_plan`,
  `Merge`, `Segment`, scan internals for counters (`src/scan.rs`'s block loop).
- From Covering: the column readers behind `Cursor::values` (`src/column.rs`), block summaries.
- From 0b: `build.rs` (`build`, `build_scan`, `merge_files`, `publish`, `scratch_dir`, the R2 sizing
  pass, `prepass`), `vacuum.rs` (`merge_all`, `bulk_delete`), `cache.rs` (`ensure`, `index_dir`),
  `view::open_view`, `scan/plan.rs` (`set_rel_pathlist`, `limit_hint`, `bind_scores`,
  `plan_custom_path`, `check_built_with`), `scan/exec.rs` (`next`, `start`, `Mode`, `Inner`,
  `HostThreshold`, `above`), `scan/cost.rs` (`Estimate`, constants), `descriptor.rs`, `options.rs`,
  `pending.rs`, `bench/gate.py`.
- From Query shape: multi-source plans (stay serial), `C_PROBE`. From Functions: its bound calls
  (in `custom_scan_tlist`).

## File ownership (wave 4)

Owns, alone in its wave: `pg/src/build.rs`, `pg/src/scan/exec.rs`, `pg/src/scan/plan.rs`,
`pg/src/scan/cost.rs`, `pg/src/scan/matcher.rs`, `pg/src/pending.rs`, `pg/src/vacuum.rs`,
`pg/src/cache.rs`, `pg/src/options.rs` (new options), `pg/src/descriptor.rs` (`partition_by`),
`pg/src/am.rs` (`amcanbuildparallel`), `pg/src/scale.rs` (new: GUCs, `prewarm`; one `mod` line),
`pg/src/scale_tests.rs`, its TAP tests, `packaging/`; in `pg/src/sql.rs`, `score_bound_part` and the
parallel markers (Functions' file in wave 3; this piece is alone in wave 4); in `src/`: `Cursor::values`,
`Cursor::counters`, `Search::with_counters`, `Search::counters`, `Search::cursor_from`,
`Segment::column_bounds`,
`Cursor::buffered`, `segment_keep`'s `IsNull`, `In` and `Prefix` arms and NULL-only segments, and
`search_tree` applying `segment_keep` (today it passes `keep: None`, so the general path and bounded
cursors get no segment skipping) (`src/scan.rs`, `src/lib.rs`), and the counters in `src/scan.rs`'s
block loop; in `pg/`, also `view.rs` (the pending delta), `scan/count.rs` and `scan/agg.rs`
(counters), `scan/mod.rs` (the `score_bound_part` lookup), Query shape's `scan/shape.rs`
(`match_bound`'s parallel marker); in open-search-bench: `bench/gate.py` (`--instr`, wave
reports), `bench/cloud/setup.sh`, `bench/calibrate.py`, `bench/writes.py`, `bench/reports/`.

## Left to the builder

DSM layouts; the static part assignment's balance (by rows rather than by count, if skewed); the
read-ahead window's growth; how `bench/gate.py` reads a backend's instruction counter on each
platform; the write benchmark's rates; the packaging CI's host; histogram versus sample when both
exist for `partition_by`; with several `partition_by` columns, how a segment's range is recorded
for merges (lexicographic cuts can't always be read back from per-column bounds; results are
exact whatever the grouping, only pruning depends on it); retrieving workers' counters.

## Calls made without the user

1. **Per-piece gates count instructions; the wall-clock gate runs once per wave** on a dedicated
   Linux host when one exists (else the paused laptop, marked as such).
2. **Count, aggregate and multi-source plans stay serial**, and so do partitioned plans and joins
   that use scores; parallel aggregates come from Postgres's own partial aggregation over our parallel row
   scan, and counts over partitioned tables run Postgres's Aggregate over the Append.
3. **Per-partition statistics by default** (TIN's), global as an option.
4. **`partition_by` instead of a per-column value index** for 0a's selective-filter follow-up: it
   needs no format or contract change (a few engine accessors) and matches ParadeDB; filters on non-key columns keep 0a's
   fused path (1.87x the leaf alone at 10%), reported in the README.
5. **No late materialization above `Limit` and no join path of our own**; Postgres's nested loop
   over the ordered scan stops early, chosen by its fractional costing; covered-column output plus a pushed `LIMIT` fetch about
   `k` heap rows instead.
6. **Parallel build restarts serially** when a concurrent build meets a jsonb path its pre-pass
   didn't see.
7. **Background merging only if the write benchmark calls for it**, through a dynamic background
   worker (no preload); otherwise VACUUM keeps driving merges.
8. **Scores cross processes as scan output columns** (`custom_scan_tlist`), and the `==>` and bound
   functions become `PARALLEL SAFE`.
9. **Prewarm is a function**, scheduled by the user (`pg_cron` or a script), not a worker.
10. **`LIMIT` below joins is a refill hint, not a threshold**: a foreign key isn't trusted for
    correctness (as Postgres doesn't), so a join that drops rows costs a refill, never a row.
11. **Hot-path changes each get a switch the gate decides** (`enable_read_stream`,
    `enable_join_limit_hint`, `enable_pending_reuse`); counters run only under `EXPLAIN ANALYZE`.
12. **Parallel results equal serial ones as rows with scores; ties on the query's sort keys come in
    Gather Merge's order**, not the engine's id order, as in Postgres's own parallel plans.

## Revision history

The sections below record each round's changes; where a later revision replaced a mechanism, the
body above is current.

## Revision 2: what changed and why

Grok round 1 (NOT ALIGNED, 5 blocking): parallel mode is made possible (every `==>` and bound
function marked `PARALLEL SAFE`, sound because the row scan sets a `custom_scan_tlist` on a virtual
slot and computes bound calls in the scan; competing partial paths cleared); the shared threshold is
raised only from rows past every qual and visible, and score-only orders use `bounded` in parallel;
`LIMIT` below joins is a refill hint (`Search::cursor_from`), never a threshold, since Postgres never
trusts a foreign key for correctness; the gate's thresholds follow 0a's rule and the foundation
(1.005 query instructions, 1.05 build), piece-added workloads are judged only where the baseline can
run them, and the gate tooling is built at the start of wave 3; every hot-path change has a switch
the gate decides, and counters cost nothing outside `EXPLAIN ANALYZE`. Minors: the CIC restart
(scratch discarded, one publish, crash points), NULL and float handling of `partition_by` bounds,
one segment per range after merging, the per-statement statistics cache, read streams in score
order and with index-only output, `-0.0` and pending rows in index-only output, the pending tail as
the delta's key and its DSM bound, `target_segment_count` as a constant default, TIN's and
ParadeDB's maintenance options mapped, the background worker's locks and limits, subscriber deletes,
error HINTs and SQLSTATEs.

## Revision 3: what changed and why

Claude stand-in round 2 (Codex was at its usage limit; NOT ALIGNED, 4 blocking): partitioned tables
get their own planning (children planned, the parent let through) and a score binding by
`(tableoid, ctid)` with one K per parent; parallel scans claim parts dynamically for any number of
launched participants (ordered scans emit after the counter is exhausted), workers open the
leader's parts from the DSM, and bound calls are added to the relation's `reltarget` so they cross
Gather as columns; index-only output never returns `ctid` and is not used under row marks or for the
result relation (EvalPlanQual); the instruction gate runs one client natively with user-mode counts,
workers off and a fixed pending list, judges only deterministic workloads, has a noise rule, and
judges two-field and sparse against the branch point. Minors: `target_segment_count`'s default and
where it lives, "one engine accessor", read-ahead never forcing a refill, the FK full-match test,
0b's pending cache, prewarm on macOS, TIN's `manual` mode, global statistics' locks and field
matching, count over partitions.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 4 blocking): partition scores are bound at the first child's hook, so
children build their ordered, limited paths with the query's pathkeys, and no partial paths are
offered to partition children with scores or global statistics; parallel results are stated as rows
with scores bit for bit and order up to ties on the query's keys (call 12); parallel builds route
rows to per-range builders under `partition_by`; early stop below joins is Postgres's nested loop
chosen by fractional costing, stated as such. Minors: exactness wording, one rule for the pending
segment in the DSM, `bench_v2`'s output format, the laptop fallback's container, an index-only
switch, `sql.rs` in the ownership list, `segment_keep`'s `IsNull`, `In` and NULL-only segments, the
restart as defensive, 0b's `target_segment_count` refusal removed.

## Revision 5: what changed and why

Grok round 4 (NOT ALIGNED, 3 blocking): partition scores bind every call naming the top parent or
any child (the children's equivalence-class members, copied before any hook), with the top parent
found through intermediate parents; the parent hook returns for a partitioned relation and the
child hook for a dummy relation; `partition_by`'s boundaries and range count live in the descriptor
outside the fingerprint, so `check_built_with` doesn't trip on them; parallel matcher scans split
the heap with Postgres's parallel heap scan. Minors: the anti-goal and tests state rows with scores
and order with a tie-break key; `In`, `Prefix` and `IsNull` segment arms defined; ranges may split
inside themselves; counters for count and aggregate modes; a test that the nested loop stops near
`k`; the upgrade script's `ALTER FUNCTION .. PARALLEL SAFE`.

## Revision 6: what changed and why

Claude stand-in round 5 (Codex hit its usage limit mid-run; NOT ALIGNED, 3 blocking; the round cap):
bound calls go into `rel->reltarget` only for single-relation queries, so a scored join never
carries a function in a base relation's target list (scored joins stay serial); index-only output
re-reads `meta.generation` after the visibility bit, as count mode does, and falls back to the heap
when the view is older than VACUUM's exclusions; partition binding adds `tableoid` to every
parent's and child's target list and walks Postgres 18's `ec_childmembers`. Minors: `target_segment_count`
unset by default (today's one-segment layout), every `rte->inh` parent skipped, no arrays in
index-only output, `ctid` inside bound calls allowed there, the CIC restart and crash outcomes
corrected, the pending segment's writer and `PendingRef` in the DSM, read-ahead with
`Cursor::buffered` and per-hit state, builds counted with maintenance workers off, ownership and
names fixed (`Estimate`'s fields, `descriptor::publish`/`extend`, `meta.generation`, `amphasename`),
worker counters left to the builder, the upgrade script, matcher worker counts, MCVs for
boundaries, cold worker caches as a speed risk.
