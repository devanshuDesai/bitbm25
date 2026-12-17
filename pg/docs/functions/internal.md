# Internal functions

These functions of schema `bitbm25` are written by the planner or used by tests; calling them directly is not supported.

## Signature

- `bitbm25.score_bound(tid, bigint)`: `bitbm25.score(ctid)` bound to one scan (`EXPLAIN VERBOSE` shows it).
- `bitbm25.score_variant_bound(tid, bigint, int)`: `bitbm25.score(ctid, <options>)` bound to one scan, the last argument its variant (the call's options, kept by the scan).
- `bitbm25.max_score_bound(tid, bigint)`: `bitbm25.max_score(ctid)` bound to one scan.
- `bitbm25.explain_score_bound(tid, bigint, int)`: `bitbm25.explain_score(ctid)` bound to one scan; the last argument is the relation's policy's variant, `-1` for the default policy.
- `bitbm25.score_bound_part` (tid, oid, bigint), `bitbm25.score_variant_bound_part` (tid, oid, bigint, int), `bitbm25.explain_score_bound_part` (tid, oid, bigint, int): the same three over a partitioned table or an inheritance parent, bound to its partitions' scans (one key for all of them); the `oid` argument is the row's `tableoid`, which picks the scan of that row's partition, so equal ctids in two partitions never mix.
- `bitbm25.leaf(bigint, int)`: a `==>`'s value for the scan's current row, where it stays in the scan's quals.
- `bitbm25.highlight_bound`, `bitbm25.highlight_ansi_bound`, `bitbm25.highlight_info_bound`, `bitbm25.snippet_bound`, `bitbm25.snippets_bound`, `bitbm25.snippet_positions_bound`: a highlight or snippet call bound by the planner support function to the statement's `==>` texts (`queries text[]`), the index (`index oid`), its column (`attno int2`) and a jsonb path (`path text[]`).
- `bitbm25.facet_transfn`, `bitbm25.facet_finalfn`: `bitbm25.facet`'s transition and final functions.
- `bitbm25.window_value`: a window aggregate of a count scan beside a top-k, written by the planner into the scan's output.
- `bitbm25.match_bound(document, query text, index oid, column int2)` (`document` text or text[]): a `==>` whose query text comes from another relation or the same row, evaluated as the index's key column `column` analyzes it, so a join node or a filter can evaluate it (`EXPLAIN` shows it); such a row has no score. `bitbm25.match_bound_support` is its planner support function (selectivity and cost). Callable by anyone: the index is opened and checked first, and only its analysis is read.
- `bitbm25.match_bound_part` (document, query text, tableoid oid, index oid, column int2; `document` text or text[]): `match_bound` over a partitioned table, for a `==>` a join evaluates above the partitions (a hash or merge join, an outer, semi- or anti-join): the row's `tableoid` picks its partition's index under the partitioned index `index` (looked up once per partition per statement), which analyzes the row and the query text as that partition's own scan would. `match_bound_support` supports it too. Callable by anyone, as `match_bound`; a table with no index under `index` raises `query-unsupported` naming it.
- `bitbm25.check_create_index` (no arguments): the function of the extension's event trigger `bitbm25_check_create_index` on `ddl_command_start` (`CREATE INDEX`, `CREATE SCHEMA`): refuses a bitbm25 index whose opclass parameters pass 1,536 bytes before Postgres stores them, or whose columns' analysis options (over the `WITH` clause's) don't resolve, before `CREATE INDEX CONCURRENTLY` commits its catalog entry (`option-invalid`), on the statement that loads the library too.
- `bitbm25.test_*`: present only in test builds (`pg_test`, `injection_points`).

Measurement builds only (the cargo feature `measure`, which the test builds turn on too; release packages have none of these). Each reads and changes nothing, except that `measure_hold_structure_lock` holds a lock:

- `bitbm25.measure_count_passes` (no arguments) → `int8`: the full counts this backend's count scans made since the last call (swapped to 0).
- `bitbm25.measure_count_corrections` (no arguments) → `int8`: the counts and aggregates this backend corrected for rows VACUUM excluded while they ran, without a new pass, since the last call (swapped to 0).
- `bitbm25.measure_pending_counters` (no arguments) → `TABLE(builds, part_builds, rows_added, compactions, rows_rewritten, expired, build_us, preflight_checked)`, all `int8`: this backend's builds of its pending rows as one segment (a whole list, or a parallel claimant's), its parts built from runs of the list under `enable_pending_reuse` and the rows they added, its compactions of parts and the rows they copied, the caches it dropped as too old to compare positions with (R16's window), the microseconds it spent building them, and the raw INSERTs whose preflight had to analyze the row (no bound proved it within the engine's limits). Cumulative.
- `bitbm25.measure_heap_scope` (open bool) → `TABLE(live int8, peak int8)`: this process's Rust heap. `true` opens a scope (its peak set to what is live) and returns both; `false` returns what is live and the most live since the scope opened. The scope stays open across statements until opened again. Postgres's own memory isn't counted.
- `bitbm25.measure_mappings` (index regclass) → `TABLE(slots int8, mapped_bytes int8, unlinked int8, unlinked_bytes int8, metadata_bytes int8)`: this backend's slots for the index: its mapped segment cache files and read exclusions (`slots`), the bytes the segment files map, those whose file (by its device and inode when mapped) is no longer the one at its path (replaced or removed) and their bytes, and the Rust heap the segment mappings retain for their headers (section tables, fields with their analyzer texts, columns), apart from what opening them used for a moment.
- `bitbm25.measure_estimate_terms` (index regclass, inputs int8[]) → `text`: `terms=<class>:<bytes>,…,am:<bytes>`, the memory estimate of merging the segments of those chain ids by the engine's classes, then the index's own terms, at the inserter's cap. Prepares the merge (reading its inputs' term dictionaries) and writes nothing.
- `bitbm25.measure_pending_peaks` (index regclass, query text) → `TABLE(participant int4, pid int4, peak int8, live int8, len int8, complete bool)`: runs `query` once under `EXPLAIN ANALYZE` inside the open heap scope, assigning no transaction id; per participant (the leader 0, its parallel workers by number), its pid, its heap scope's peak (a worker's: its whole life), what is live after the query, and the serialized bytes of the pending parts it holds for `index` (NULL when none). `complete` is false when a launched worker didn't report.
- `bitbm25.measure_single_reference` (index regclass, generation int8, head int8, tail int8) → `TABLE(peak int8, retained int8, complete bool)`: builds the capture's pending rows as one segment, as a backend with no cache of the index does (`head` and `tail` as `ordinal << 16 | offset`, -1 for the metapage's own; `generation` -1 for any): the most heap the build held at once and what holding its segment takes, both above what was live at the call. Zeros and `false` when the index is no longer at that capture. Run it in a fresh backend.
- `bitbm25.measure_pending_ids` (index regclass) → `TABLE(ordinal int8, tid tid)`: the pending list's rows in list order, from its records' heads.
- `bitbm25.measure_page_accounting` (index regclass) → `TABLE(reachable, free, retired, in_flight, unaccounted)`, all `int8`: where every block of the index is (an error if a block is in two places).
- `bitbm25.measure_manifest_state` (index regclass) → `TABLE(generation int8, segments int8, incarnation int8, head int8, tail int8)`: the metapage's generation and the manifest's segment count, opening no segment, and the rest of the capture a matched reference is identified by: the metapage's incarnation (its 64 bits read as a signed `int8`) and the pending list's head and tail as `ordinal << 16 | offset` (the page's ordinal, the bytes into its data), the form `measure_single_reference` takes. An empty list has `head` = `tail`.
- `bitbm25.measure_waits` (no arguments) → `TABLE(waits, wait_us, flushes, flush_us, polls, threshold_waits, threshold_us, extend_waits, extend_us)`, all `int8`: this backend's inserter waits for the structure lock (past four times the flush threshold, or to publish a new jsonb path) and their microseconds, each from its first failed try to the lock taken; its inserter flushes and theirs; the waits' polls (sleeps on the latch, `Bitbm25StructureLock`); and the waits and microseconds of each path apart (`threshold_*`: past four times the threshold; `extend_*`: a new jsonb path). A lock taken at once is no wait; a wait a cancel or timeout ends still counts. Cumulative.
- `bitbm25.measure_scratch_peak` (no arguments) → `int8`: the most bytes this backend's scratch files (a merge's temporary files, counted as written) held at once since the last call.
- `bitbm25.measure_hold_structure_lock` (index regclass, signal_key int8, reacquire int4) → `float8`: takes the index's structure lock, waits for `pg_advisory_lock(signal_key)` (which the caller's driver holds), releases the structure lock, then takes and releases it `reacquire` times with 1 ms holds; returns when it first released it, in seconds since the Unix epoch. Superuser only (`permission-denied` otherwise): it can keep every writer of the index waiting.
- The setting `bitbm25.trace_swaps` (superuser): a LOG line per flush and per exclusion swap, `bitbm25 swap: index=<oid> incarnation=<i> generation=<g> lsn=<lsn> kind=<flush|exclusions> who=<inserter|vacuum|other> op=0 before=<segments> added=<a> removed=<r> manifest_claim_lsn=<lsn>`: the generation the swap published, the WAL position its metapage record ended at, and the one its new manifest's pages were claimed at.

The `_bound` twins can be called by anyone, with any index: they read only the index's definition and field settings (public, as `pg_get_indexdef` shows them). Anything derived from the rows (each term's document frequency, the list of discovered jsonb paths) is used only for a caller who may `SELECT` the field's column (or the table) and whom row-level security doesn't restrict. Anyone else, whether calling a twin directly or reading through a view the planner looked through, gets the standalone function's scoring (each term counting as `df = 1`). That changes only which snippet fragment ranks first, never what is marked. A jsonb path written in the query still resolves, through the index-level settings every jsonb sub-field shares.

## Arguments

The planner fills them in; see the public function each one stands for.

## Returns

What the public function returns.

## Example

```sql
EXPLAIN (VERBOSE, COSTS OFF) SELECT bitbm25.highlight(body) FROM posts WHERE body ==> 'apple';
-- Output: bitbm25.highlight_bound(body, '<b>', '</b>', ARRAY['apple'], ...)
```

## Errors

`score-unbound` (the score twins), `leaf-unbound` when called outside the plan the planner wrote them into. `index-not-found` when `match_bound` or `match_bound_part` gets an oid that names nothing; `not-a-bitbm25-index` when it names another relation (`match_bound_part` takes a partitioned bitbm25 index too); `query-unsupported` when `match_bound_part` gets a table with no index under its index.
