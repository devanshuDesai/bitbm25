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

## Part D, moved up to piece-es-b (lead decision 16)

### D5: Packaging — done (piece-es-b a2fe8b2)

- Files: `packaging/build.sh <17|18> [pg_config]`, `packaging/smoke.sh <pg_config | bindir> [port]`,
  `packaging/no-cc-cedict.sh <path>...`, `packaging/NOTICE`, `packaging/debian/` (`control.in`,
  `control`, `rules` with `pg_buildext`, `changelog`, `copyright`, `pgversions`, `source/format`),
  `packaging/rpm/pg_bitbm25.spec`, `packaging/homebrew/pg_bitbm25.rb`, `packaging/docker/Dockerfile`
  (+ `Dockerfile.dockerignore`), `META.json`, `.github/workflows/package.yml`, the README's
  "Installing" section (was "Install") and its `pg/docs/llms.txt` line.
- `build.sh` builds `cargo pgrx package --no-default-features --features "pg<v> icu jieba
  chinese-convert lindera-ja lindera-ko"` into `packaging/out/<pg>-<arch>/` (a tree of `pg_config`'s
  paths), adds the licences under `pg_config --docdir`/`extension/pg_bitbm25/`, and fails on any of:
  - `cargo tree -i lindera-cc-cedict` finding the crate in the release graph (it must report "did
    not match any packages"; any other cargo failure fails too);
  - test-only SQL (`test_generation`, `test_pending_rows`) in the script;
  - IPADIC's or ko-dic's embedded metadata (`"name": "ipadic"`, `"name": "ko-dic"`) missing from
    the library: the release features are in, and the byte scan sees embedded dictionaries;
  - `no-cc-cedict.sh` over the whole package: CC-CEDICT's embedded metadata (`"name": "cc-cedict"`,
    which Lindera's `embedded_dictionary!` includes byte for byte beside the data), the
    `lindera_cc_cedict` crate's symbols, `lindera-cc-cedict` paths, any file named `*cedict*`.
- Step 1 on this Mac, offline (`CARGO_NET_OFFLINE=true`, `LINDERA_CACHE` at lindera-cache-an, no
  network wanted), one release build at a time, `CARGO_BUILD_JOBS=4`:
  - 18: 225 s, peak RSS 2.6 GB; 17: 170 s.
  - CC-CEDICT check, both versions: `"name": "cc-cedict"` none, `lindera_cc_cedict` none,
    `lindera-cc-cedict` none, files named `*cedict*` none. On the cached CC-CEDICT dictionary
    (`lindera-cache-an/6.2.0-fmt2/lindera-cc-cedict`) the same check fails, naming
    `metadata.json` and the directory; on the IPADIC one it passes.
  - Sizes: 18-arm64 152,082,815 bytes (the library 151,994,208; SQL 39,451; control 151; licences
    and NOTICE 48 kB), 42.4 MB as tar.gz; 17-arm64 152,064,463 (library 151,975,856), 42.4 MB.
  - `smoke.sh` on both (TMPDIR on the external drive, port 29319): the ranked query returns rows 1
    and 3; `icu`, `jieba`, `chinese_compatible` with `chinese_convert = 't2s'`, `lindera_ja` and
    `lindera_ko` each find their row; `lindera_zh` raises `analyzer-not-built` ("the lindera_zh
    tokenizer is not in this build: build with the cargo feature lindera-zh, or use a package
    that has it"); no `bitbm25.test_*` function or setting; `shared_preload_libraries` empty.
    Each cluster was removed afterwards.
- Step 2: `ruby -c packaging/homebrew/pg_bitbm25.rb` → Syntax OK; `python3 -m json.tool META.json` →
  valid; the workflow parses as YAML; `sh -n` on the three scripts; `rpmspec` is absent (the
  workflow's lint job runs it). The Dockerfile and workflow were written, not built or run.
- Step 3: `./check.sh 18` before the commit: pgrx 604/604, isolation 9/9, TAP 463/463 (25 files).
- Ruling: the smoke installs each package into pgrx-w2's 17.12 and 18.7 installs, copying the
  package tree's files over its paths, rather than PG18's `extension_control_path`. 17 has no such
  setting, and CI installs the same way (the tree copied onto `/`). `check.sh` reinstalls its own
  build over them. — cost if wrong: none for the result; a later `cargo pgrx` on pgrx-w2 replaces
  the release files.
- Ruling: `smoke.sh`'s cluster lives in a `mktemp -d` directory under `$TMPDIR` and listens only on
  a Unix socket there (`listen_addresses = ''`); the port names the socket. It refuses nothing on
  `:5432` or `:28900` because it never binds a TCP port. — cost if wrong: none.
- Ruling: the library holds the text `embedded://cc-cedict`: `src/analysis/lindera.rs`'s `Lang::Zh`
  arm compiles whenever any Lindera feature is on. It is a URI, no data, and unreachable (form.rs
  refuses `lindera_zh` without the feature, which the smoke shows). Gating the arm on
  `lindera-zh` would remove it; the engine is left as it is. — cost if wrong: a stricter scan
  that looks for `cc-cedict` anywhere would flag the release library.
- Ruling: the maintainer is the placeholder `pg_bitbm25 packager <packager@example.invalid>` in
  `debian/control`, `debian/changelog`, the RPM changelog and `META.json`, and
  `debian/copyright` says "the pg_bitbm25 authors": the privacy guard refused writing the commit
  identity into package metadata. The Homebrew formula's `url`/`sha256` name a `v0.1.0` tarball
  not yet tagged. — cost if wrong: both are filled in at release.
- Ruling: packages install their licences under `pg_config --docdir`/`extension/pg_bitbm25/`
  (PGXS's place for an extension's DOCS): LICENSE-MIT, LICENSE-APACHE, NOTICE (the README's
  "Analysis data licences" table, as text) and the ten texts from `licenses/analysis/` for what
  the package embeds. CC-CEDICT's licence is not shipped, as its data isn't. — cost if wrong: a
  file moves.
- Ruling: `packaging/debian/` holds `control.in` and the generated `control` (PGDG's
  `pg_buildext updatecontrol`), `pgversions` (17, 18) and a DEP-5 `copyright` beside the plan's
  four files; `rules` builds each version with `build.sh` and copies its tree into the version's
  package. A PGDG buildd has no network, so its source package would need the crates vendored and
  the Lindera dictionaries in the tarball. — cost if wrong: open for the release step.
- Ruling: `<arch>` is `amd64` or `arm64` (Debian's architecture names and Docker's `TARGETARCH`), so
  the Dockerfile copies `packaging/out/${PG}-${TARGETARCH}/` onto `/`. The workflow builds every
  Linux package inside `postgres:${pg}` (Debian with the PGDG packages), so the files share the
  image's libc and paths, then builds the image from them and smoke-tests it (`smoke.sh` takes a
  bin directory, the image may have no `pg_config`). — cost if wrong: an image built from files of
  another distribution could miss its libc.
- Note: the first build ran cargo from the repository root and failed to link (`_work_mem` and
  every Postgres symbol undefined): cargo reads `pg/.cargo/config.toml`'s macOS `-undefined
  dynamic_lookup` from the working directory, not the manifest's. `build.sh` runs cargo in `pg/`.

### D4: Cost calibration — Step 1 only (open-search-bench-es `es-bench` fd3ecc1)

- `bench/calibrate.py`: `nnls(X, y)` (R23: `numpy.linalg.lstsq` on every non-empty column subset,
  the best with no negative coefficient, the rest 0; ties go to the smaller subset), `fit(rows,
  path)` (constants in units of `cpu_operator_cost`, 2 significant digits), `cost_unit(rows)` (ms
  per cost unit: Postgres's seq scan and btree index scans against their EXPLAIN total costs,
  least squares through the origin), `crossover(rows)` for `parallel_min_matches`, `counters(plan)`
  reading A4's pinned properties (Segments, Segments Pruned, Blocks Scored, Blocks Skipped By
  Bound, Blocks Skipped By Filter, Rows Scored, Searches, Heap Fetches, Heap Pages, Cache Files
  Mapped, Cache Files Built, Pending Rows Searched, Probes), and the run (`collect`, `run`, the CLI
  `python -m bench.calibrate --dsn .. --dataset .. --out ..`). Not run (Step 2 waits for B and C).
- `tests/test_calibrate.py`: `test_nnls`, `test_fit_rounding`, `test_cost_unit` (the plan's three),
  plus `test_parallel_crossover` and `test_counters_from_explain`. RED: `bench.calibrate` didn't
  exist. GREEN: 5/5; the whole bench suite 82 passed, 14 skipped.
- Ruling: each path's fit regresses on at most five counters (R23): row paths on segments, blocks
  scored, rows scored, heap pages and heap fetches; count without heap fetches; multi probe on
  segments, blocks, rows, probes and heap pages. The heap columns are fitted, not subtracted at
  Postgres's page costs: warm runs read cached pages far below `random_page_cost`, so a subtracted
  heap would leave negative remainders and zero constants. Their coefficients are reported, not
  written. — cost if wrong: subtracting is one line per path (`OFFSETS`).
- Ruling: a one-word query scores one posting per match, so its Rows Scored equals its Heap Fetches
  and the two coefficients can't be told apart. Each selectivity therefore runs a one-, two- and
  three-word OR (24 runs a path). — cost if wrong: c_row and the heap's per-row cost trade off.
- Ruling: the matcher's fit subtracts the table's seq scan cost (the reference scan's EXPLAIN total
  cost, the base of cost.rs's `matcher`) and fits one constant, `c_matcher`, on tuples × width / 8
  (cost.rs's operators per row; 1 today). Its time hardly varies with the selectivity, so it
  can't separate the seq part from the analysis itself. — cost if wrong: the matcher's seq part is
  priced at Postgres's constants.
- Ruling: times are the median `Execution Time` of 5 `EXPLAIN (ANALYZE, TIMING OFF, SUMMARY ON,
  FORMAT JSON)` runs after one warm-up. With TIMING OFF the node is still instrumented, so A4's
  counters are collected, but no per-row clock is read. — cost if wrong: `--reps`.
- Ruling: `parallel_min_matches` is the match count where the parallel unordered scan's time
  crosses the serial one's for the same query, interpolated in log(matches) between the last
  slower run and the next. It is infinite if the parallel scan is never faster at the top, and the
  smallest count run if it always was. — cost if wrong: the GUC's default.
- Ruling: the run refuses a server whose `cpu_operator_cost` isn't the default 0.0025, and a plan
  that isn't the path it runs for: a count must be `bitbm25 count`, a matcher must show `Mode:
  matcher`, a multi probe must be `bitbm25 multi` with Probes > 0, and a parallel row must launch
  workers. A scan whose counters are hidden or missing is refused too. Words are chosen from a
  ≤ 100,000-row sample at 1e-4 to 0.3 of the rows, never `and`, `or` or `not`. — cost if wrong: a
  run stops rather than fitting the wrong thing.

### D5 follow-up: no CC-CEDICT URI without lindera-zh (lead's request of 2026-12-09) — done

- `9515b1c` analysis: `Lindera::Zh` is compiled only with `lindera-zh`, and with it the
  `embedded://cc-cedict` URI and every arm naming it (`lindera.rs`, `form.rs`). A build with only the
  Japanese or Korean dictionary has no Chinese Lindera analyzer that could tokenize nothing. Without
  the feature, `lindera_zh` is still refused at parse with `analyzer-not-built` naming
  `lindera-zh` (`tokenizers_not_built_say_which_feature`).
  - New test `cc_cedict_only_with_its_feature` reads its own test binary: the URI is there exactly
    when the feature is. The test builds the URI reversed at run time, so its own text doesn't hold
    it.
  - RED with `--features "lindera-ja lindera-ko"` (left: true, right: false).
- `64aba39` packaging: `no-cc-cedict.sh` also looks for `embedded://cc-cedict`.
  `packaging/test-no-cc-cedict.sh` checks that each of the four markers fails the check and names
  the file, that a file named `*cedict*` fails, and that prose naming CC-CEDICT passes. The
  workflow's lint job runs it. RED: the new marker wasn't found. GREEN: ok.
- `16a7a39` tin: a unit test's untyped `collect()` (src/tin.rs:2020) stopped inferring once a
  Lindera feature brought in rkyv's second `PartialEq` impl for `HashSet`. So the engine's lib tests
  didn't compile under any Lindera feature, which predates this change. Fixed by naming the set.
  Part A has the line unchanged (its 2095) with no hunk near it, so the merge is clean.
- Engine suite, offline, one build at a time:
  - `--features "lindera-ja lindera-ko"`: 474 passed, 0 failed, 1 ignored.
  - `--features "lindera-ja lindera-ko lindera-zh"`: 475 passed, 0 failed, 1 ignored.
  - The first zh run failed two wall-clock bounds under a load average of 29 (`regex_matches` 11.1 s
    against 10 s; `synonyms::many_rules_take_linear_time` 3.96 s against 3 s). Neither path is
    touched here. The `--no-fail-fast` rerun passed both.
- The PG18 release package was rebuilt (456 s) and `build.sh`'s check passed: `"name": "cc-cedict"`,
  `lindera_cc_cedict`, `lindera-cc-cedict`, `embedded://cc-cedict` and files named `*cedict*` all
  none. The library's `embedded://cc-cedict` count went from 1 to 0; `embedded://ipadic` and
  `embedded://ko-dic` are 1 each. `smoke.sh` on PG 18.7 passed, `lindera_zh` refused as before.
  The library is 151,994,032 bytes.
