# SDD ledger — plan: /Volumes/ExternalData/repos/bitbm25-specs-w34/docs/superpowers/plans/2026-12-04-execution-scale.md

Spec `docs/superpowers/specs/2026-12-04-execution-scale-design.md` (revision 6, `specs-wave34` worktree).
This file is `piece-es-b`'s ledger; Part A keeps its own in `bitbm25-es` (`piece-es-a`). When Part A
merges into this branch (B0, lead ruling 14), the two ledgers are joined: Part A's sections first,
this "Part B (build half)" section after them.

## Part B (build half)

Executor: inline, one session; tasks B1 and B5 only (lead ruling 14), then the instruction gate.

- Ruling (lead 14): `piece-es-b` cut from `wave3` at d1947c7 (not `wave4`), worktree
  `/Volumes/ExternalData/repos/bitbm25-esb`, `PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-w2` (servers
  29318/29317, tests 33318/33317), rustup's rustc 0ef1bc386 first on PATH. Gate alone against d1947c7
  with `max_parallel_maintenance_workers = 0` and `max_parallel_workers_per_gather = 0`: queries and
  planning ≤ 1.005, builds (REINDEX) ≤ 1.03. B0's refresh becomes the merge of Part A into this branch.

### B1 (pg): Maintenance options — done

- RED: 8 `scale_tests` fail on 18 (both options refused "not supported yet"; the HINT the old one).
  GREEN: `scale_tests` 8/8 and `options_tests` 80/80 on 18 and 17; `./check.sh 18`: pgrx 599/599,
  isolation 9/9, TAP 411/411 (23 files).
- Ruling: under `target_segment_count` a merge never takes the index below T by merging — `merge_all`
  merges only the newest `count + 1 − T` members of a group whose merge would leave fewer (skips it
  under 2); a rewrite of one segment runs, and a run with no live row is dropped (which can leave
  fewer than T: no row is lost) — flushes can't pile up past T and merges stop at T, not at one —
  cost if wrong: merges other than the plan's tail groups near T.
- Ruling: R26's build into T — files dealt into T groups of consecutive files, each ending at the
  file boundary nearest its share of the rows, a group merged into one; with no more files than T,
  one segment per file. The row cut is `ceil(estimate_rel_size tuples / T)` (the planner's own
  estimate, `reltuples` scaled to the current size) — an estimate far too high leaves fewer than T
  segments, never a wrong answer; the README says to run ANALYZE — cost if wrong: fewer segments
  than T after a stale estimate.
- Ruling: R27's cap — a merge group is cut into consecutive runs whose input bytes fit the cap; a
  member over the cap and a run of one are left as they are; a rewrite of one segment (it only drops
  rows, so its output is never larger) runs whatever its size. In a build the same cut applies to
  each of T's groups, so a cap can leave more than T — cost if wrong: a merged output a little over
  the cap when the engine's output outgrows its inputs (none seen; the test checks outputs).
- Ruling: `initial_segment_count` stays refused (R21), its HINT now "Use target_segment_count
  instead: …" — one name per setting, as Postgres keeps — cost if wrong: TIN scripts edit one word.
- Ruling: tests calibrated to the engine's sizes — `merged_size_capped` flushes 1,000 rows (about
  37 kB, so no two fit 64 kB) and 60 rows; `build_into_target_segments` uses documents of up to 402
  words, since at T = 4 R26's row cut (5,000 rows) comes before 1 MB with the default corpus; the
  plan's "= 63 → 22023" is asserted with the SQLSTATE — cost if wrong: none.

### B5 (pg): Parallel build — done

- RED (18): the five B5 tests fail — `bitbm25.build_summary_min_duration` and
  `bitbm25.enable_parallel_build` unknown, phase names NULL, 0 workers launched where 2 were planned.
  GREEN: `scale_tests` 13/13 on 18 and 17; `./check.sh 18`: pgrx 604/604, isolation 9/9, TAP
  411/411; pgrx on 17: 603/603. Smoke on the dev server (what a pg_test can't run): `CREATE INDEX
  CONCURRENTLY`, `REINDEX CONCURRENTLY` and `REINDEX` of 60,000 rows each launched 2 workers
  (summary NOTICE), `bitbm25.verify` clean, nothing in the server log.
- Ruling: a participant's budget is `maintenance_work_mem / planned participants` with no 32 MB
  floor — Postgres's planner already keeps 32 MB each unless the table's `parallel_workers` overrides
  it, nbtsort divides the same way, and a floor would let a build pass `maintenance_work_mem` —
  cost if wrong: smaller files and more merging under a `parallel_workers` override.
- Ruling: R26 in a parallel build cuts a file every `ceil(estimate / T / planned participants)`
  rows in each participant, and the leader deals all participants' files (listed by participant,
  then number: R15) into T groups — fewer launched workers than planned can leave fewer than T —
  cost if wrong: fewer segments than T when workers are short.
- Ruling: `parallel-build-restarted` goes through `Diag::new(..).log()` — a LOG-level `Diag`
  emitter beside `notice()` — rather than a bare `pgrx::log!` (R32): `diag_tests` requires every
  `docs/errors` page to be an id raised through `Diag::new`; the message is R32's `bitbm25
  parallel-build-restarted: <paths>` (paths as `column #>> '{path}'`), with DETAIL and HINT —
  cost if wrong: none.
- Ruling: R16's reported paths travel through the DSM as a descriptor holding only them
  (`Descriptor::encode`, 64 KiB of room; the first participant to set the flag writes them).
  Paths that don't fit are logged as not recorded and the serial build's own scan extends the
  descriptor (0b's mid-build path), so no path is lost — cost if wrong: none.
- Ruling: after merging, the leader checks its segments hold exactly the rows the participants'
  slots counted, else `internal` (XX000) — a participant's file missing from the directory listing
  can't pass silently (no silent failures) — cost if wrong: none (one sum per build).
- Ruling: as nbtsort, the workers' buffer and WAL usage are accumulated into the leader
  (`InstrAccumParallelQuery`), the query text and query id are passed to them, phase 1 is named
  `initializing` (btbuildphasename's), and a worker that fails to start raises Postgres's own
  "parallel worker failed to initialize" from `WaitForParallelWorkersToFinish` — beyond the plan's
  interface, Postgres's conventions — cost if wrong: none.
- Ruling: builds are parallel by default (`enable_parallel_build` on, R3's exemption; Postgres's
  `max_parallel_maintenance_workers = 2`), so B1's `build_into_target_segments`, which counts one
  scanner's files, pins `max_parallel_maintenance_workers = 0`; `parallel_build_target_count` also
  checks `enable_parallel_build = off` launches none — cost if wrong: none.
- Ruling: the B5 tests read the summary NOTICE's text from a test static set where it is raised (a
  pg_test can't read its own client's NOTICEs), and the wide table's index has `positions = true` so
  phrases run — cost if wrong: none.
- Ruling: B1's `unsupported_option` lost its last caller; folded into one
  `unsupported_option(what, hint)` here — cost if wrong: none.

### Instruction gate (piece-es-b 9a45c87 against d1947c7)

- Sides: pg-base is wave3 d1947c7 (gate-wave/pg-d1947c7); pg-head is 9a45c87, built release and
  installed in `/Volumes/ExternalData/gate-esb`. Method: `bench/det/ab.py`, 6 pairs, fixseed +
  detalloc, `postgres --single` on data-base and data-head (setup.sh), each workload's `.open.sql`
  median subtracted. Config: `max_parallel_maintenance_workers = 0`,
  `max_parallel_workers_per_gather = 0`. Workloads: gate-qs's j4 set (cv-*, fnb-*, qs-*, plan-qs-*,
  the clean and churned top10, count and two-field sets with their plan-*), plus the build
  (`REINDEX INDEX docs_bb_idx`). 94 medians, all taken under bench.lock (14:43–15:00). Log:
  `/Volumes/ExternalData/esb-logs/gate.log`.
- Results: build 1.0017 (limit 1.03). Planning max is plan-qs-probe-eq-top10 at 1.0046 (limit
  1.005). Queries: every median is ≤ 1.0027 except qs-probe-lt-top10-off at 1.0057. The minimum is
  qs-boost-base at 0.9955. The only medians above 1.002 are cv-top10 1.0027, qs-probe-lt-count
  1.0027, plan-qs-probe-eq-top10 1.0046 and qs-probe-lt-top10-off 1.0057.
- Noise rule: qs-probe-lt-top10-off (89 M instructions a run) was rerun with 10 pairs, every pair
  printed (`esb-logs/rerun.log`). The median is 0.9634; pairs range 0.9389–1.0199, and the base
  side alone varies 77.7–93.7 M. The workload's pair spread is ±5%, ten times the limit, and 9 of
  10 pairs favour head, so the first 1.0057 is noise. Nothing on this branch touches the probe-off
  query path: B1 adds two reloptions to the decode, and B5 adds two GUCs and the build path. Gate
  passes.

## Part D, moved up to piece-es-b (lead decision 15)

### D1: Concurrent builds and a logical subscriber — done

- `pg/t/042_concurrently.pl` (29 assertions). The table has 30,000 rows with `parallel_workers = 2`.
  Two writers run at least 20 s and until the builds finish; each round inserts 10 rows, rewrites
  the text of 5 (not HOT), bumps an unindexed column on 5 (HOT) and deletes 5. Meanwhile:
  - `CREATE INDEX CONCURRENTLY` with 0 workers, then `REINDEX INDEX CONCURRENTLY` with 2;
  - a second index built the other way round.
  Each build asserts its summary NOTICE (`0 workers` / `2 workers`) and that writer rows committed
  while it ran. Both indexes are valid with no leftover `_ccnew` copy, and `verify` passes. 50 queries
  equal a fresh index built after the writes, before and after VACUUM. Then the switchover:
  - a session prepares a statement on the old index;
  - the new index is built `retired` and left out of planning;
  - one transaction flips both; plans and the prepared statement move to the new index;
  - the old index is dropped concurrently, and the statement answers as before.
- `pg/t/041_logical_subscriber.pl` (23 assertions). Publisher and subscriber have their own bitbm25
  indexes; the subscriber's exist before the initial copy. Two tables: `d` with a primary key, and
  `f` with `REPLICA IDENTITY FULL` and no key, which the apply worker finds by scanning. Four rounds
  of inserts, text updates, HOT updates and deletes. In each round, before and after VACUUM on the
  subscriber, 50 queries per table equal the publisher's. The subscriber's pending list flushed again
  and again, and `verify` passes.
- `pg/README.md` gains the section "Rebuilding without downtime", listed in `pg/docs/llms.txt`.
- RED: nothing was missing. t/042 passed on its first run. t/041's first run failed 4 assertions,
  all in its own sanity check: two queries named words the rounds hadn't written yet. Every
  subscriber-against-publisher comparison passed. As decision 15 expected, these are TAP coverage of
  behaviour B5 and `retired` already had; no bug found.
- GREEN: `./check.sh 18` passed: pgrx 604/604, isolation 9/9, TAP 463/463 (25 files). Its first run
  failed `every_function_has_page`, because `llms.txt` must list every README section; the line was
  added. `./check.sh 17` passed: pgrx 603/603, isolation 9/9, TAP 463/463.
- Ruling: both tests compare match sets (each query's count and an md5 of its ordered ids), not
  scores. A concurrent build's and a subscriber's segments count deleted rows in BM25 statistics
  until VACUUM rewrites them, so their scores legitimately differ from a fresh index's or the
  publisher's. — cost if wrong: a scoring-only difference would pass these tests (the pg tests
  cover scores).
- Ruling: t/042 queries one index at a time by retiring the others, and asserts EXPLAIN's `Index:`.
  Two live indexes on one column are chosen by pages and then oid, or refused when their settings
  differ. — cost if wrong: none.
- Ruling: the README's switchover builds the new index `WITH (retired = true)` and flips both in one
  transaction, rather than the plan's order (create, retire the old, drop). Two live indexes with
  different field settings make `==>` raise `index-settings-conflict` in between. The README's
  existing paragraph already said this and moves into the new section; a rebuild of the same
  definition is `REINDEX INDEX CONCURRENTLY`. — cost if wrong: none.
- Ruling: B5 left two stale lines under "Limits this round": "Builds and scans are single-threaded"
  and "Untested: logical replication". Fixed here. — cost if wrong: none.
- Ruling: t/041's `REPLICA IDENTITY FULL` table is beyond the plan. A bitbm25 index has no
  `amgettuple`, so it is never the apply worker's lookup index; the table shows rows found by
  scanning are maintained too. — cost if wrong: none.

### D2: The write benchmark — Step 1 only (open-search-bench-es `es-bench` 5d645df)

- `bench/writes.py` implements `run(dsn, minutes=30, writers=8, rate=200, readers=8)` and returns the
  plan's dict, plus:
  - per-10-s `windows` (query p99, its degradation, the debt);
  - `calls_for_d3`: spec §9's two triggers, None when the run can't tell (no flushes);
  - counts, `segments_max`, `debt_unlisted_max`, `vacuums`, the achieved `insert_rows_per_s`,
    `build_s` and the settings.
  The CLI is `python -m bench.writes --dsn ... [--out PATH]`.
- `tests/test_writes.py` has 4 tests: `test_writes_summary` (synthetic latencies in, every field
  out), both triggers needing both halves, a run without flushes saying "undecided", and the
  unlisted-segment count. RED: `bench.writes` didn't exist. GREEN: 4/4.
- Smoke on pgrx-w2's 18 dev server (port 29318; a debug build with injection points), under
  bench.lock: 2 writers at 20 rows/s each, 2 readers, 20,000 rows, `max_mutable_segment_size =
  131072` so flushes happen, 45 s per phase. It took 94 s in all and produced every field:
  - 180 write transactions, 40 rows/s achieved, 6 flushes;
  - 191,138 queries against 279,231 in the reference phase;
  - no VACUUM ran, so the debt stayed 0.
  The numbers mean nothing for D3 on that build and machine (24 GB of swap in use).
  Results: `/Volumes/ExternalData/esb-logs/writes-smoke2.json`. The table was dropped and the dev
  server stopped afterwards.
- The first smoke ran every client as a thread of one process. Its median write was 3.6 ms against
  1.5–1.7 ms measured alone, and its insert p99 (318 ms) was above the p99 at flushes (111 ms). With
  16 clients sharing one interpreter lock, a client's timed span includes waits for the others. A
  wait of that size is the same order as the 10× median the flush trigger compares against, so it
  could fire falsely. Every client is now a process of its own (spawn; clients import only psycopg
  and the standard library). Latencies come back as flat `array('d')` buffers and are summarized
  with numpy, so 30 minutes of samples never become Python objects.
- Ruling: `rate` is each writer's rows a second (8 × 200 = 1,600 rows/s at the defaults), read as the
  rate beside `writers` in the interface. — cost if wrong: the 30-minute run offers 8× the meant
  load; `--rate 25` is the other reading.
- Ruling: each write transaction also deletes and rewrites `churn × batch` of the writer's own rows
  (default 0.1 × 10: one delete and one text rewrite per 10 inserts). With inserts alone no row is
  ever excluded, so debt (excluded / rows) stays 0 and spec §9's second trigger can never fire. —
  cost if wrong: `--churn 0` runs insert-only.
- Ruling: a transaction is "at a flush" when `index_info`'s `pending.rows` is lower after it than
  before. The generation alone also moves on VACUUM's manifest swaps. `index_info` is read outside
  the timed span. `flushes` counts the distinct generations among those transactions. — cost if
  wrong: a flush and a VACUUM swap inside one transaction count once.
- Ruling: debt is over `index_info`'s first 64 listed segments (its only per-segment view), and
  `debt_unlisted_max` reports any it didn't list. A window's debt is the most of the samples at its
  two ends. Percentiles are numpy's linear interpolation (never past the largest value). — cost if
  wrong: an unlisted segment's debt is missed, and the report says so.
- Ruling: `run` builds its own table: `rows` (default 500,000) synthetic Zipf documents from
  `corpus.synthetic` in 50,000-row chunks, and a `tokenizer = 'whitespace'` index plus
  `index_options`. Queries are 200 two-term ORs over vocabulary ranks 20–2000, top-10 by score.
  Readers run closed-loop without server-side prepared statements (`prepare_threshold=None`: custom
  plans, like the gate's plain mode). — cost if wrong: a different corpus or query mix for the
  30-minute run is a flag away (`--rows`; the query list is one function).
