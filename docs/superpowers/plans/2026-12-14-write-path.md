# Write path (analyze at insert, read only what's new, merge in bounded steps) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** steady inserts stop costing searches.
- Inserters store each row already analyzed.
- Readers build only the records that are new since they last looked, as parts that compact in
  memory.
- Inserters do one bounded flush and, once per `IndexInfo`, at most one capped merge of segments
  with no exclusions.
- No inserter queues on a lock of the AM's that a VACUUM holds.

Every new behaviour is behind a switch registered off. The gate approves complete configurations,
never single switches. No default is assumed for the two options that carry the insert trade: a
cost that remains goes to the owner with both columns measured.

**Revision 2.** This revision answers the plan's adversarial review
(`/Volumes/ExternalData/esd-logs/write-path-plan-codex-review-1.md`: C1–C8, I1–I19) under the
parent's rulings. "Review findings, where each is fixed" at the end maps every finding to its
task or ruling.

**Architecture:**
- *Engine (`src/`).*
  - A new `analyzed.rs` holds:
    - `AnalyzedField`;
    - `RowAnalyzer::analyze_row`, which shares `field_tokens` with `add_row`;
    - the analyzed section's encoding;
    - `decode_analyzed`, which validates a section completely.
  - It adds `Builder::add_analyzed`, `Merge::finish` (extracted from `Merge::write_to`'s in-memory
    path) and a public `Segment::write_to`.
  - A property test proves segments built by `add_row` and by `add_analyzed` equal byte for byte.
  - Segment format, scoring and planner are untouched.
- *Extension (`pg/`).*
  - **Records.**
    - `pending.rs` flags a pre-analyzed record in the entry head's `paths` field (R15).
    - The analyzed section is framed by its length.
    - `row.rs` splits `OwnedRow::encode`.
    - The `pending_analyzed` reloption chooses the kind.
  - **Positions.**
    - The pending list never spans 2^20 pages (R16).
    - A backend's pending cache, single segment or parts, is trusted only within 2,045 generations
      of its last validation, so serial order is provably valid.
  - **Parts.**
    - `view.rs` keeps W0's unchanged-endpoint reuse in both modes.
    - With `bitbm25.enable_pending_reuse` it adds per-backend parts that compact by `merge_plan`'s
      cumulative rule (R20).
    - `scan/exec/parallel.rs` ships the leader's parts under a complete claim contract.
  - **Merging.**
    - A new `merge.rs` holds the merge lock, a structured run plan shared with VACUUM, and the
      merge-and-swap body.
    - The inserter merge runs in `aminsertcleanup`, scoped by `IndexInfo.ii_AmCache` (R5). It
      never takes an input with exclusions.
    - Interrupts release its claims at once (R7).
    - Its counters are read by `bitbm25.backend_merges()`.
  - **Locks.**
    - `page/manifest.rs` gets a polling structure-lock take.
    - `ReplaceSegments` and `ReplaceExclusions` re-check their inputs, atomically and in both race
      directions (R8).
- *open-search-bench.*
  - `bench/writes.py` runs equal-work write phases. It records per transaction:
    - schedule lateness;
    - flushes, flushed bytes and merges.
  - It measures:
    - WAL incrementally;
    - reader memory by `proc_pid_rusage`;
    - autovacuum totals;
    - the standby, with validity rules.
  - It reports the verdicts.
  - `bench/writepath.py` measures:
    - single-row INSERT, UPDATE and upsert for every shipped tokenizer, cold and warm;
    - COPY and its debt;
    - builds;
    - static-list reads;
    - VACUUM and concurrent builds during writes;
    - concurrent writers on separate indexes.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates. The engine tests use
their own xorshift generator, as `tests/query_shape.rs` does: no proptest. Python 3.12 runs through
`uv run`. TAP tests are Perl. Isolation specs run through `pg/check.sh`.

**Spec:** `docs/superpowers/specs/2026-12-12-write-path-design.md` (a3cc00e, `specs-wave34`).
- It is the authority, and "Your direction" governs every call.
- Read it whole before any task. § numbers below are its sections.
- Evidence: open-search-bench `research/fts/write-path-techniques.md` and `write-path-checks.md`
  (main worktree, untracked), and `.superpowers/sdd/2026-12-04-execution-scale/d3.md` in bitbm25.
- Where the code and the spec differ in names, the code wins (see "Interfaces verified").

## Global Constraints

- **Branches and worktrees.**
  - bitbm25: `piece-wp`, cut from `piece-es-d` at `3896a05` ("W0"), in
    `/Volumes/ExternalData/repos/bitbm25-wp` (`git -C /Volumes/ExternalData/repos/bitbm25 worktree add -b piece-wp /Volumes/ExternalData/repos/bitbm25-wp 3896a05`).
  - open-search-bench: `wp-bench`, cut from `es-bench`'s tip (`0d63f16` when this plan was
    written), in `/Volumes/ExternalData/repos/open-search-bench-wp`.
  - Never commit to `main`, `es-bench` or `piece-es-d`, and never push. Merges happen only on the
    parent's go.
- **Environment.** Every command line starts with
  `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5;`
  (tool calls keep no shell state).
  - `pgrx-wp` is an APFS clone (`/bin/cp -cR`) of a pgrx home that no session uses (ask the parent
    which). The clone's `config.toml` still names the source home's `pg_config` paths (I19), so it
    is rewritten whole:
    - `base_port = 29700` and `base_testing_port = 33700`;
    - `[configs]` `pg17` and `pg18` set to `/Volumes/ExternalData/XDG/pgrx-wp/17.12/pgrx-install/bin/pg_config`
      and `.../18.7/pgrx-install/bin/pg_config`.
  - Before the first install, check and ledger:
    - `cargo pgrx info pg-config pg18` prints the clone's path;
    - that `pg_config`'s `--bindir`, `--pkglibdir` and `--sharedir` lie inside `pgrx-wp`;
    - no `postmaster.pid` exists under `pgrx-wp`.
  - pgrx servers listen on 29717/29718, its tests on 33717/33718.
  - **Check commands.** `check.sh`'s port fallback is `288$v` (I19), so every run names its port.
    These two names are used everywhere below:
    - `CHECK18` = `cd pg && PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18`;
    - `CHECK17` = the same with `PGPORT=29717 ./check.sh 17`.
  - Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`, `/bin/df` (`ls`, `du` and `df` are aliased).
  - Everything stays on `/Volumes/ExternalData`. Download and install nothing.
- **Disk.** The drive held about 41 GB free when this revision was written.
  - Every step that builds starts with `/bin/df -h /Volumes/ExternalData`. Under 20 GB free, stop
    and ask the parent.
  - Builds with the analysis features (Tasks 1, 2, 6, 7, 11) need more room, because the lindera
    dictionaries are embedded. Ask the parent before the first one.
  - Each worktree has one `target/`. The gate's installs build in one detached worktree,
    `gate-wp/src`, as `gate-esd/setup.sh` does.
- **Machine.** 16 GB, and it falls over under swap.
  - At most three code-running sessions machine-wide, and one cargo build or `cargo pgrx test` at a
    time here.
  - Run `memory_pressure | tail -1` before heavy steps.
  - Test tables stay at or below 50k rows.
  - Gates and benchmarks run only on the parent's go (see "Gate protocol").
- **Where a test can run.**
  - A `#[pg_test]` runs inside one transaction: no `VACUUM`, no committed concurrency, no top-level
    abort.
  - Flushes go through `pending::flush_all` under `structure_lock`, cleanup through
    `test_helpers::cleanup(index)`, and bulk deletes through `test_helpers::bulk_delete`.
  - `aminsertcleanup` runs at every SPI statement's end with that statement's own `IndexInfo`, so
    the per-`IndexInfo` merge rules can be tested as pg tests.
  - A `DO` block with `EXCEPTION` gives a subtransaction rollback.
  - Anything needing VACUUM proper, autovacuum, a crash, a standby, a top-level abort or two
    sessions goes to TAP (`t/049`–`t/052`, new; `t/010`, `t/020`, `t/042` extended) or an isolation
    spec.
- **Test commands.**
  - Engine: `cargo test --test write_path`, and once per engine task
    `cargo test --test write_path --features icu,jieba,chinese-convert,lindera-ja,lindera-ko` (the
    shipped set: every analysis feature except `lindera-zh`).
  - Extension: `cd pg && cargo pgrx test pg18 <name>`, then `pg17`.
  - TAP and isolation: `CHECK18`, then `CHECK17`.
  - Python: `uv run --quiet pytest tests/<file>`.
- **Test kinds** (I15).
  - Each Step 1 lists **RED** tests, each naming the assertion that fails before the step's code.
  - It lists **preservation** tests apart. They pass at W0 too, and guard behaviour that must not
    change.
  - Fixtures that inspect raw record text pin `pending_analyzed = false` in their `WITH`.
  - Fixtures that need a flush or an overflow use `test_helpers::entropy_text(seed, bytes)` (random
    distinct hex words). They assert the record kind and size, and that the injection point they
    wait for was reached. A default flip then can't turn them into silent no-ops.
- **Shared test helpers** (I15).
  - `pg/src/test_helpers.rs` (new, `cfg(any(test, feature = "pg_test"))`) holds:
    - `cleanup` and `bulk_delete`, moved out of the private `tests` modules of `scale_tests.rs` and
      `vacuum_tests.rs`, whose own tests now call the moved ones;
    - `pd_table` and `pd_equals_fresh`;
    - `entropy_text`;
    - `twin_bits(a, b, queries)`: two indexes' answers compared id by id and `f32::to_bits` by
      `to_bits`.
- **File ownership** (this piece is alone on the write path):
  - Engine: `src/analyzed.rs` (new), `src/seg.rs` (`add_analyzed`, a `commit` helper both paths
    share, `Segment::write_to`), `src/lib.rs` (exports, `Merge::finish`), `src/analyzer.rs` (only
    what `RowAnalyzer` needs), `tests/write_path.rs` (new).
  - Extension, in `pg/src/`:
    - `pending.rs`, `row.rs`, `view.rs`, `am.rs`, `vacuum.rs`, `merge.rs` (new), `options.rs`;
    - `descriptor.rs` (the polling `extend`, `with_row_analyzer`);
    - `page/manifest.rs`, `page/meta.rs` (`serial_cmp`), `page/alloc.rs` (`RELEASED_OWNER`,
      `release`), `page/chain.rs` (`read_chain`'s allocation bound, the first-claim hook);
    - `scan/exec/parallel.rs` (pending shipping and claims only), `scan/exec.rs` (the
      `pending_parts` host counter only);
    - `cache.rs` (the wait event, `map_existing`), `scale.rs` (the reuse default only), `sql.rs`
      (two functions), `testing.rs` (the helpers named per task), `inspect.rs` (`ERROR_PAGES`
      rows), `diag.rs` (an `ENGINE_IDS` row);
    - `lib.rs` (`mod merge; mod write_path_tests; mod test_helpers;`);
    - `write_path_tests.rs` and `test_helpers.rs` (new);
    - the callers and fixtures Task 2 migrates: `pending_tests.rs`, `pending2_tests.rs`,
      `scale_tests.rs`, `vacuum_tests.rs`, `diag_tests.rs`.
  - Extension tests and docs:
    - `pg/specs/insert_merge.spec` with `expected/insert_merge.out`;
    - `pg/t/049_insert_waits.pl`, `050_pending_records.pl`, `051_insert_merge.pl`,
      `052_merge_bound.pl` (all new);
    - new cases in `t/010_crash.pl`, `t/020_replica.pl` and `t/042_concurrently.pl`;
    - `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (new, R22) and `pg/Cargo.toml`'s version;
    - `pg/README.md`, new pages in `pg/docs/errors/` and `pg/docs/functions/`, and
      `docs/llms.txt`.
  - open-search-bench: `bench/writes.py`, `bench/writepath.py` (new), `bench/writepath_rows.py`
    (new), `bench/analyzers.py` (new), `bench/footprint.py` (new), `tests/test_writes.py`,
    `tests/test_writepath.py` (new), `bench/reports/write-path.md` (new).
  - Gate scripts: `/Volumes/ExternalData/gate-wp/` (new, outside any repository).
  - Existing tests this plan turns around are named in the task that turns them.
- **Contract.** `pg/` calls only the engine's public API. A missing capability is added in `src/` by
  an engine step of the task that needs it.
- **Exactness** (spec anti-goal; I10). "Equal" means every matching id and every score's
  `f32::to_bits`, in order.
  - **Pending representation.** Parts, compaction, shipping, the endpoint cache and the age rule
    are checked by `bitbm25.test_reference_check(index, query)`.
    - It runs the query twice in the same backend: once as built, once with the pending rows as one
      segment built fresh in one `Builder` from [head, tail). The second run has the same manifest,
      exclusions, descriptor and endpoints, through a test-only switch in `testing.rs`.
    - It compares the full answers.
    - If the generation or the endpoints move between the two runs, it retries three times, then
      reports `unstable`.
  - **Record kinds** (raw against analyzed) are checked by twin indexes on one table: equal answers.
  - **Inserter merges** are checked by twin indexes, `merge_on_insert` on and off, with the same
    rows and exclusions: equal answers (C1).
  - **Fresh-index comparisons** (`pd_equals_fresh`) are used only where nothing was deleted or
    aborted, so a fresh index has the same statistics.
  - The existing `test_check` (1e-5 tolerance) stays for the tests that use it, and proves nothing
    here.
- **No silent failures** (the user's rule):
  - A corrupt or malformed record raises `index-corrupted`. Decode validates completely, so
    `bitbm25.verify` sees it (I9).
  - A refused merge swap is counted once, by `merge_run`, and logged at `LOG`. A refused exclusion
    swap raises (R8).
  - Every inserter merge attempt ends in exactly one counted outcome.
  - A body whose length doesn't fit 31 bits is refused at insert (`pending-record-too-large`, R23).
  - An append that would make the list span 2^20 pages is refused (`pending-list-full`, R16).
  - An expired pending cache is counted.
- **No regression** (C5, R17).
  - Every new switch is registered off.
  - The gate approves complete configurations, and every configuration considered for shipping is
    measured on every applicable row.
  - A missing, failed or inconclusive row blocks approval.
  - A failed all-off configuration blocks shipping.
  - Defaults change only in Task 11, and the final binary is then confirmed with indexes created
    with and without explicit options.
- **No new durable state** (spec anti-goal).
  - The record flag lives in the entry head's existing `paths` field (R15).
  - Released claims use an owner sentinel inside the existing in-flight records (R7).
  - No metapage field and no `layout_version` bump.
  - The merge lock is a heavyweight lock, not stored.
- **Postgres mechanisms first.**
  - Settings: reloptions settable by `ALTER INDEX`, as GIN's `fastupdate` is.
  - Statement-scoped state: `IndexInfo.ii_AmCache`, allocated in `ii_Context`, as BRIN does.
  - Interrupts during publication: `HOLD_INTERRUPTS` with explicit checks of the pending flags
    (R7).
  - Waits: `WaitEventExtensionNew`, and `ConditionalLockPage` with `WaitLatch` polling (as
    `lazy_truncate_heap` polls for its lock).
  - Inserters only try the merge lock, as `ginInsertCleanup` tries its metapage lock
    (ginfast.c:827).
  - No background worker, no preload, no shared memory.
- **Bounded, interruptible loops; checked conversions.** Every loop over records, parts, manifest
  entries or tokens calls `check_for_interrupts`, the engine's interrupt, or (inside the inserter
  merge's held region) the pending-flag check, at least every 4,096 iterations or 1 MB. No
  `as u16`/`as u32` on a count that can overflow.
- **Diagnostics.**
  - Every refusal goes through `diag::Diag` (pg) or `crate::refused` (engine). Each one gets:
    - a stable id;
    - a real SQLSTATE;
    - a HINT ending `See bitbm25 error <id>.`;
    - a page `pg/docs/errors/<id>.md`;
    - an `ERROR_PAGES` row;
    - an `llms.txt` line;
    - for a new engine id, its `ENGINE_IDS` row.
  - The new ids are `analyzed-row-invalid` (engine), `pending-record-too-large`,
    `pending-list-full` and `exclusions-refused`.
  - New SQL functions get a page in `pg/docs/functions/` and an `llms.txt` line
    (`every_function_has_page`).
- **Gate protocol** (C5, C6, R13, I16, I18).
  - **Isolation.** Gates run only on the parent's go, with every other code-running session paused,
    under `/Volumes/ExternalData/bench.lock` (`mkdir` and `owner.txt`, as `gate-esd/gate.sh` does).
  - **Servers.** Copies of the release Postgres `/Volumes/ExternalData/XDG/pg-bench/18.7` in
    `/Volumes/ExternalData/gate-wp/`. The ports:
    - 29706: single-row, COPY, build and static-list runs;
    - 29707: A10 data;
    - 29708: write-benchmark primary;
    - 29709: its standby;
    - 29710/29711: G4's paired instruction servers.
  - **Instruction rows** follow exec-scale R1's noise rule. A spread above 0.5% means rerun to ten
    pairs, and a result still unclear is "inconclusive".
  - **Wall-clock rows** alternate W0 and head runs (ABAB…) and compare medians.
    - If the limit lies inside the range of the per-pair ratios, rerun to ten pairs (four for
      write-benchmark runs).
    - A result still inside the range is "inconclusive", which blocks approval.
  - **Equal committed work** (C6).
    - Every write-benchmark run is an equal-work run: its write phase ends when the writers have
      committed the run's rows. That is 960,000 rows (1,600 rows/s × 600 s), with a hard stop at
      900 s.
    - Each transaction records its scheduled start, actual start, commit, and lateness (commit
      minus scheduled start).
    - Each run reports achieved rows/s, completed transactions and backlog (scheduled minus
      completed at the end).
    - A run below 0.97× the offered rate is marked "behind". The throughput rows judge it, and its
      reads are still compared at equal committed work.
  - **Coverage.** Every configuration considered for shipping is measured on every row that applies
    to it, never inferred from another configuration.
  - **Standby rows** run at `fsync = on` and `off` (R13).
  - **Time.** Each design gate needs about 24 hours of exclusive machine time. The parent schedules
    them.
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-14-write-path/progress.md` in the bitbm25 worktree (tracked,
  as the exec-scale ledger is). It records:
  - each task's commit;
  - every ruling;
  - every interface found different;
  - every gate number.

## Interfaces verified at 3896a05

Each location was re-read at `3896a05`, and drift from the spec's 36ec0e6 citations is noted. Task 0
re-checks them at the worktree's base, and a mismatch goes into the ledger as
`Ruling (refresh): <assumed> is <actual>`.

- **Engine.**
  - `seg.rs`:
    - `pub struct Builder` (2873); `Builder::new` (2910); `finish` (2979); `write_to` (2984–2987).
    - `add_row(id, texts: &[Option<TextValue>], values: &[Value])` (3030). With one field under
      Collapse it calls `for_each_token` directly; otherwise it calls `field_tokens`.
    - `fn commit` (3085):
      - interrupts every 1,024 rows;
      - sorts `by_text`;
      - `lens[f]` counts emitted terms (dl);
      - `exts[f] = max(p + 1)` (3121; the spec says 3119);
      - `field.ext.push` when the extent exceeds dl (3157–3158);
      - then lexicon key, row delta, tf, position gaps.
    - `pub struct Segment(pub(crate) Arc<Index>)` (1147) has no public writer. `Index::write_to`
      (1848) is crate-internal. `SegmentInfo.bytes` (1161) is what `write_to` writes.
  - `analyzer.rs`: `ANALYSIS_VERSION = 2`; `pub fn field_tokens(a, gaps, value: TextValue, f)`.
  - `lib.rs`:
    - statistics sums over parts (1441–1456; the spec says 1443–1455);
    - `merge_plan` (2651–2665): the longest newest run whose oldest holds no more live rows than all
      newer, so every segment holds more than all newer together;
    - `pub struct Merge` (2671): `new`, `in_schema`, `memory_needed`, `threads`, `memory`,
      `scratch`, `interrupt`, `write_to`;
    - `write_to`'s budget check (2756–2761) recomputes `merge_needs`, whose fixed part is 8 MB;
    - without scratch, `merged(..).finish()` is an in-memory `Index` (2762–2766): `Merge::finish`'s
      source (R2);
    - the engine calls a merge's `stop` on the backend's own thread.
- **Extension.**
  - `pending.rs`:
    - head of 24 bytes: tid (8), `schema.base` (8), `schema.paths` (4), length (4);
    - `OVERFLOW = 1 << 31`, `INLINE_MAX` (35);
    - `append` (40–63) writes `body.len() as u32 | OVERFLOW` unchecked (52);
    - `link` (74), which sets the head only on a never-used list (107–110);
    - ordinal `wrapping_add` (107, 343);
    - `corrupt` raises `index-corrupted` (141–146);
    - `FLUSHES` (149), `FLUSH_ROWS = 16_384` (152);
    - `maybe_flush` (157–170): waits at 4× bytes or 4× rows;
    - `flush_all` (181–228): one swap per flush;
    - `decode_rows` (231–245) checks `schema.base` (235), then `schema.paths > desc.paths.len()` →
      `corrupt` (238–240), before any body decode;
    - `scan` (285–345) reads every overflow chain before `decode_rows` runs.
  - `row.rs`: `MAX_JSON_PATHS = 1000` (211); `from_datums` (286), `add_to` (372), `encode`
    (383–405), `decode` (408–429).
  - `descriptor.rs`:
    - `SchemaId { base, paths: self.paths.len() as u32 }` (549);
    - `with_paths` caps paths at `MAX_JSON_PATHS` (631–638), the only route that grows them
      (`extend` 890–894, build 428);
    - `engine_schema_of(&Arc<Descriptor>)`, a weak-pointer cache (821–835);
    - `read_descriptor` (792), with its `ANALYSIS_VERSION` check (808);
    - `extend` takes the structure lock blocking (892).
  - `view.rs`:
    - `thread_local!` (21–26); `struct PendingCache` (31);
    - `fn between` (42–45): tuple order, not wrap-safe;
    - `pending_segments` (73–110): reuses the cached segment whenever both endpoints are unchanged,
      **with or without** `enable_pending_reuse` (82–85);
    - `pending_bytes` (217), `pending_from_entries` (227), `segment_from_bytes` (243);
    - `open_entries` (255–268) builds at most one pending segment;
    - `open` (289–311) maps or builds every entry's cache file and sweeps.
  - `scan/exec/parallel.rs`:
    - `Parallel::part` (278–293) returns `view.pending.first()` for every index past the entries;
    - `publish` (363–410): `nparts = entries + (kind != 0)` (395);
    - `put` allocates DSA before any size check (334–345);
    - `part_search` (546–555) counts only `i == parts.len()` as pending;
    - `claim_hits` records `RowAt::among(i)` (579–591).
  - `page/meta.rs`:
    - `LAYOUT_VERSION = 2`;
    - `PendingPos { block, ordinal: u32, offset: u16 }` (17);
    - `Meta.next_chain_id: u64` and `generation: u64`;
    - `new_chain_id` writes the metapage (213–224).
  - `page/manifest.rs`:
    - `SegmentEntry::stats()` (34–37);
    - `Swapped { recycled }` (226–229);
    - `swap` (234–354):
      - `ReplaceExclusions` skips a missing segment silently (251–261);
      - `ReplaceSegments` ignores a missing input silently (262–276);
      - `ReclaimInFlight` frees a finished owner's claim as wholly unused (296–307);
      - every published claim's written pages leave the free list (313–315);
      - the generation rises by one on every swap that publishes (334);
      - the head moves only with a flush's swap (337–340);
    - `structure_lock(rel, wait)` (362); the `HELD` counter.
  - `page/alloc.rs`:
    - a claim's owner is `GetCurrentTransactionId()`, or `VACUUM_OWNER` (`FrozenTransactionId`) in
      parallel mode (135–150);
    - `PENDING_OWNER` is `InvalidTransactionId` (129).
  - `page/chain.rs`:
    - `ChainWriter::new` claims nothing (84–110); `next_block` claims as pages are written
      (113–127);
    - `walk` errors `Length` on a byte-count mismatch (249–273);
    - `read_chain` allocates `r.bytes` before walking (277–289).
  - `am.rs`: `aminsert` (184–217) ignores its `IndexInfo` (`_info`); `descriptor::extend` is called
    at 206. There is no `aminsertcleanup`.
  - `vacuum.rs`:
    - `bulk_delete` (26), structure lock at 36;
    - `cleanup` (83–108) releases its flush's structure lock before `merge_all`;
    - `budget()` (118);
    - "only this VACUUM changes exclusions" (131–134; the spec says 130);
    - `merge_all` (146–218; the spec says 144–216) plans before taking any lock;
    - `merge_groups` (224–237) maps every segment for its bounds and returns groups in `BTreeMap`
      order;
    - `merge` (244–270) calls `memory_needed()` (249) and `new_chain_id` before `write_to`.
  - `options.rs`:
    - `flush_bytes` (397–401) returns a hard-coded `4 << 20` when `rd_options` is NULL;
    - `Raw` (`retired` at 417), `register` (432), `max_mutable_segment_size` range
      131,072–`i32::MAX` (441);
    - the `amoptions` elts (693).
  - `scale.rs`: `ENABLE_PENDING_REUSE` (20), `PARALLEL_PENDING_BYTES` (46).
  - `cache.rs`:
    - `EVENT_IDS: [AtomicU32; 2]` and `register_events`, called only from cache writes (80–106,
      312, 587);
    - `Build::{WaitForBuilder, BuildSelf}` (284–296), `ensure` (311);
    - `Draft`, whose temporary file is removed on drop (395);
    - `install` (494) and the `Installed` guard, which removes unpublished files on drop
      (514–544).
  - `diag.rs`: `engine_interrupt` services interrupts and returns false (618–625); `ENGINE_IDS`
    (252).
  - `scan/count.rs`: the stale-view retries (443–454); `PASSES` and `HEAP_FETCHES` are test-only
    (24–26).
  - `build.rs`: `split_by_cap` (659).
  - `testing.rs`: `test_page_accounting` (148), `test_check` (247, 1e-5 through `oracle.rs:37–40`),
    `test_pending_json` (365–375), `test_search` (505).
- **Postgres** (17.12 and 18.7 sources under `/Volumes/ExternalData/XDG/pgrx-w2/`):
  - `index_insert_cleanup` calls `aminsertcleanup` unconditionally (indexam.c:241–248).
  - `ExecCloseIndices` calls it once per `IndexInfo` (execIndexing.c:236–262). `validate_index` and
    each change of a logical apply worker call it too.
  - BRIN keeps insert state in `ii_AmCache`, allocated in `ii_Context`, and clears the pointer first
    in cleanup (PG18 brin.c:318–325, 512–521; PG17 316, 505–512).
  - `errfinish` resets `InterruptHoldoffCount` on ERROR (elog.c:534).
  - GIN's insert-path cleanup uses `work_mem` (ginfast.c:829).
  - PG 18's lock manager has no page-lock special case.
  - Both installs ship `pg_stat_statements` and `pg_walinspect`. Only pgrx's has `injection_points`.
- **Tooling.**
  - `pgrx-w2/config.toml` names its own home's `pg_config` paths.
  - `check.sh` installs with `--features "pg$v injection_points"` and defaults `PGPORT` to
    `288$v`.
  - `bench/det/backend_ab.py` runs two postmasters on two data directories.
  - `writes.py`'s writer loop (284–319) keeps a steady schedule but ends at phase end, and reports
    offered and achieved rates apart (456–459).

## Interface contract (one shape that compiles together; I8)

Task 0 checks this contract against W0 (names, argument types, and the callers listed below) and
ledgers each difference before Task 1 starts. Tasks refer to it instead of repeating it.

```rust
// ---- engine (src/), re-exported from lib.rs
pub struct AnalyzedField { pub dl: u32, pub extent: u32 /* + private terms, ends, tfs, positions */ }
impl AnalyzedField {
    pub fn len(&self) -> usize;
    pub fn term(&self, i: usize) -> (&[u8], u32 /* tf */, &[u32] /* positions; empty without */);
}
pub struct RowAnalyzer { /* Arc<Schema>, scratch reused across rows */ }
impl RowAnalyzer {
    pub fn new(schema: Arc<Schema>) -> RowAnalyzer;
    pub fn interrupt(&mut self, f: impl Fn() -> bool + 'static);   // every 65,536 tokens
    /// Appends one section (unframed) for `texts`, one per schema field (None = NULL).
    pub fn analyze_row(&mut self, texts: &[Option<TextValue>], out: &mut Vec<u8>) -> io::Result<()>;
}
/// Decodes exactly `section` (trailing bytes are an error), written under a record whose schema
/// had `record_fields` fields, into `out` resized to `schema.fields.len()` (fields past
/// `record_fields` are None). Validates everything listed under R21. Errors: InvalidData,
/// refusal id `analyzed-row-invalid`.
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], out: &mut Vec<Option<AnalyzedField>>) -> io::Result<()>;
impl Builder { pub fn add_analyzed(&mut self, id: u64, fields: &[Option<AnalyzedField>], values: &[Value]) -> io::Result<()>; }
impl Merge { pub fn finish(self) -> io::Result<Segment>; }              // no scratch, no budget
impl Segment { pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64>; }

// ---- pg/src/pending.rs
const ANALYZED_PATHS: u32 = 1 << 31;                                   // R15
const _: () = assert!(crate::row::MAX_JSON_PATHS < ANALYZED_PATHS as usize);
pub(crate) const MAX_LIST_PAGES: u32 = 1 << 20;                        // R16
pub(crate) enum RecordKind { Raw, Analyzed }
struct Head { tid: u64, schema: bitbm25::SchemaId /* paths without the flag */, kind: RecordKind, len: u32 /* 31 bits */, overflow: bool }
impl Head {
    fn parse(b: &[u8; HEAD]) -> Head;                                  // the only reader of head bytes
    fn encode(&self, out: &mut Vec<u8>);                               // len checked by `body_len`
}
fn body_len(n: usize) -> u32;                                          // >= 2^31 → pending-record-too-large
pub(crate) enum PendingBody {
    Raw(OwnedRow),
    Analyzed { fields: Vec<Option<bitbm25::AnalyzedField>>, values: Vec<bitbm25::Value<'static>>, impure: Vec<u16> },
}
pub(crate) struct PendingRow { pub(crate) tid: u64, pub(crate) schema: bitbm25::SchemaId, pub(crate) body: PendingBody }
impl PendingRow {
    pub(crate) fn values(&self) -> &[bitbm25::Value<'static>];         // routing, index-only output
    pub(crate) fn raw(&self) -> Option<&OwnedRow>;                     // raw records only (inspection)
    pub(crate) fn add_to(&self, b: &mut bitbm25::Builder) -> std::io::Result<()>; // mark_impure, then add_row or add_analyzed
}
/// As today: packs `tid` itself and returns the list as the append left it.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, desc: &Arc<Descriptor>, analyzed: bool) -> PendingRef;
pub(crate) fn maybe_flush(index: &PgRelation, pending: &PendingRef) -> bool;   // true iff this call published a flush
pub(crate) fn read_pending(index: &PgRelation, r: &PendingRef) -> Vec<PendingRow>;
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Descriptor) -> Vec<PendingRow>;
pub(crate) static FLUSHED_SEGMENTS: AtomicU64; pub(crate) static FLUSHED_BYTES: AtomicU64;  // process-local

// ---- pg/src/row.rs: encode = encode_texts ++ encode_values, byte for byte as today
impl OwnedRow { pub(crate) fn encode_texts(&self, out: &mut Vec<u8>); pub(crate) fn encode_values(&self, out: &mut Vec<u8>); }
/// The values half of an analyzed record: every column and impure reference below `record_columns`.
pub(crate) fn decode_values(desc: &Descriptor, record_columns: usize, b: &[u8]) -> Option<(Vec<Value<'static>>, Vec<u16>)>;

// ---- pg/src/descriptor.rs: one RowAnalyzer per descriptor per backend, weak-pointer cache beside engine_schema_of
pub(crate) fn with_row_analyzer<T>(desc: &Arc<Descriptor>, f: impl FnOnce(&mut bitbm25::RowAnalyzer) -> T) -> T;

// ---- pg/src/options.rs: registration and the rd_options-NULL branch read the same constant (C5)
pub(crate) const FLUSH_BYTES_DEFAULT: i32 = 4 << 20;
pub(crate) const PENDING_ANALYZED_DEFAULT: bool = false;
pub(crate) const MERGE_ON_INSERT_DEFAULT: bool = false;
pub(crate) fn pending_analyzed(index: &PgRelation) -> bool;
pub(crate) fn merge_on_insert(index: &PgRelation) -> bool;

// ---- pg/src/page/meta.rs
impl PendingPos { pub(crate) fn serial_cmp(&self, other: &PendingPos) -> std::cmp::Ordering; }  // valid under R16

// ---- pg/src/page/alloc.rs (R7)
pub(crate) const RELEASED_OWNER: pg_sys::TransactionId = pg_sys::BootstrapTransactionId;
pub(crate) fn release(rel: &PgRelation, claims: &[Claim]);           // re-owns them in the metapage

// ---- pg/src/page/chain.rs
impl ChainWriter<'_> { pub(crate) fn on_first_claim(&mut self, f: impl FnOnce() + 'static); }

// ---- pg/src/page/manifest.rs (R8)
pub(crate) struct MergeInput { pub(crate) chain_id: u64, pub(crate) exclusion: Option<u64> /* its chain id, as read */ }
pub(crate) struct ExclusionUpdate { pub(crate) segment: u64, pub(crate) replaces: Option<u64>, pub(crate) chain: ChainRef, pub(crate) excluded: u64, pub(crate) crc: u32 }
// Delta::ReplaceSegments { inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<Claim> }
// Delta::ReplaceExclusions { exclusions: Vec<ExclusionUpdate>, claims: Vec<Claim> }
pub(crate) struct Swapped { pub(crate) recycled: Vec<Retired>, pub(crate) refused: bool }
/// ConditionalLockPage; if busy, WaitLatch 10 ms under Bitbm25StructureLock, then the interrupt
/// check; None as soon as `abandon` says so (R7's caller); waits otherwise.
pub(crate) fn structure_lock_polling<'a>(rel: &'a PgRelation, abandon: Option<&dyn Fn() -> bool>) -> Option<StructureGuard<'a>>;

// ---- pg/src/cache.rs
pub(crate) fn map_existing(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Option<bitbm25::Segment>; // never builds, never waits (R19)
pub(crate) fn structure_wait_event() -> u32;                          // registers all three events first (I13)

// ---- pg/src/merge.rs (new)
pub(crate) struct MergeGuard<'a>;                                      // LockPage(index, InvalidBlockNumber, ExclusiveLock) (R6)
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>>;  // asserts no structure lock held
pub(crate) enum Who { Vacuum, Inserter }
pub(crate) enum Reason { OverCap, Excluded, NotCached, TargetCount }
pub(crate) struct Run { pub(crate) group: usize, pub(crate) members: Vec<usize> /* manifest positions, ascending */, pub(crate) bytes: u64, pub(crate) live: u64 }
pub(crate) struct Rejected { pub(crate) members: Vec<usize>, pub(crate) reason: Reason }
pub(crate) struct Plan { pub(crate) runs: Vec<Run> /* eligible, newest last by manifest position */, pub(crate) rejected: Vec<Rejected> }
pub(crate) fn plan_runs(entries: &[SegmentEntry], groups: &[Vec<usize>], cap: Option<u64>, target: usize, threshold: f64, who: Who) -> Plan;
pub(crate) enum Outcome { Merged, Refused, OverBudget, Interrupted }
pub(crate) fn merge_run(index: &PgRelation, desc: &Arc<Descriptor>, entries: &[SegmentEntry], parts: Vec<bitbm25::Part>, run: &Run, budget: usize, who: Who, held: &MergeGuard) -> Outcome;
#[repr(C)] struct InsertState { flushed: bool }                        // ii_AmCache, palloc'd in ii_Context (R5)
pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo);
pub(crate) struct Counters {                                           // process-local
    pub(crate) attempts: u64,                                          // = merges + no_run + skipped_busy + over_budget + interrupted + refused
    pub(crate) merges: u64, pub(crate) no_run: u64, pub(crate) skipped_busy: u64,
    pub(crate) over_budget: u64, pub(crate) interrupted: u64, pub(crate) refused: u64,
    pub(crate) left_over_cap: u64, pub(crate) left_excluded: u64, pub(crate) left_not_cached: u64, // rejected candidates, summed
    pub(crate) publish_wait_us: u64,
}

// ---- pg/src/am.rs: aminsert passes its IndexInfo; marks ii_AmCache when maybe_flush returns true; amroutine gains aminsertcleanup

// ---- pg/src/sql.rs (public, release builds; reached by ALTER EXTENSION UPDATE, R22)
#[pg_extern(volatile, parallel_restricted)]
fn backend_merges() -> TableIterator<'static, (name!(attempts, i64), name!(merges, i64), name!(no_run, i64), name!(skipped_busy, i64),
    name!(over_budget, i64), name!(interrupted, i64), name!(refused, i64), name!(left_over_cap, i64), name!(left_excluded, i64),
    name!(left_not_cached, i64), name!(publish_wait_ms, f64), name!(flushed_segments, i64), name!(flushed_bytes, i64))>;
#[pg_extern(stable, parallel_safe)]
fn segment_count(index: PgRelation) -> i64;                            // the manifest's count; index_info's privilege check
```

Callers to migrate in Task 2:
- `pending2_tests.rs:17–19, 42–55`, `pending_tests.rs:92` and `testing.rs:370–375`
  (`test_pending_json`) destructure `(u64, SchemaId, OwnedRow)` and read raw text. They move to
  `PendingRow` and `raw()`, with fixtures pinned raw.
- `view.rs`'s `build_pending`, `pending_builder`, `pending_bytes` and `pending_from_entries`.
- `flush_all`'s range routing (pending.rs:202–206).
- `parallel.rs`'s claimant build.

## Plan rulings

Each ruling is the smallest change that keeps the spec's intent where the spec cannot be built as
written, or a decision where the spec is silent.

- **R1. `analyze_row` lives on a schema-level `RowAnalyzer`, cached per descriptor `Arc`.**
  - Why: an `Analyzer` knows one tokenizer chain. A row's analysis also needs each field's gaps mode
    and positions flag, which live in `Schema.fields`.
  - What: `with_row_analyzer(&Arc<Descriptor>, ..)` keeps one `RowAnalyzer` per descriptor in the
    same weak-pointer cache as `engine_schema_of` (descriptor.rs:821–835), so no schema is rebuilt
    per row.
  - Cost if wrong: names differ from the spec's sketch; nothing else.
- **R2. Three engine additions beyond the spec's list, each from existing code:**
  - `Merge::finish` is the extracted no-scratch path of `Merge::write_to` (`merged(..).finish()`,
    lib.rs:2762–2766). `write_to`'s no-scratch branch then becomes `finish()` followed by
    `Segment::write_to`, so the two can't diverge.
  - `Segment::write_to` exposes `Index::write_to` as `Builder::write_to` does (seg.rs:2984–2987).
  - `decode_analyzed`.

  Cost if wrong: three more public items to keep stable.
- **R3. "The previous release's binary" is W0 (`3896a05`), installed with tests enabled (I14).**
  - Why: 0.1.0 is unreleased. The gate's release install lacks `injection_points` and
    `test_check`, and its Postgres build differs from the TAP server's.
  - The upgrade pair runs on pgrx's own Postgres 18.7 build.
    `BITBM25_PREV_INSTALL` names a copy of `$PGRX_HOME/18.7/pgrx-install` with W0 installed by
    `cargo pgrx install --features "pg18 injection_points" --no-default-features` (`check.sh`'s
    own set). Both sides then have the test functions and injection points, and `pg_control`
    matches.
  - Without the variable, t/050's old-binary cases are a TAP `skip` with that reason in the output,
    never a pass.
  - Task 2 runs them with the variable set and ledgers the output. Task 11 runs them again on the
    final code.
  - Cost if wrong: a CI run without the variable doesn't exercise them.
- **R4. The inserter merge's install-and-swap takes the structure lock by polling** (the same loop
  as the 4× wait and `extend`).
  - Why: a blocking take would queue behind cleanup's flush or `Recycle` in an autovacuum worker
    and, past `deadlock_timeout`, cancel it, which breaks §4.3.
  - The wait is measured: `backend_merges().publish_wait_ms` sums it.
  - It is tested with an autovacuum worker parked in its cleanup flush (t/049 (d)), and a cancel
    during that wait abandons the merge (R7).
  - Cost if wrong: none to correctness. `lock_timeout` doesn't bound this wait either; the README
    says so.
- **R5. The statement's flush mark lives in `IndexInfo.ii_AmCache`, as BRIN keeps its insert
  state** (replaces the OID set; I1).
  - What:
    - `aminsert` palloc0s an `InsertState` in `info->ii_Context` the first time `maybe_flush`
      returns true for that `IndexInfo`, and sets `flushed`.
    - `aminsertcleanup` reads the pointer, sets `ii_AmCache = NULL` before anything else, and
      merges only if `flushed` and `merge_on_insert`.
    - There is no OID set and no transaction callback.
  - Scope: once per `IndexInfo` an executor opened (§4.3).
    - Each routed partition, each index, and each nested trigger statement has its own.
    - A statement that errors never reaches cleanup, and its mark goes with its memory context, so
      no later statement merges for it.
  - Cost if wrong: one merge per `IndexInfo`, not per SQL statement. A statement routing rows into
    eight partitions can merge eight partition indexes, one each.
- **R6. Merge-lock tag:** `LockPage(index, InvalidBlockNumber, ExclusiveLock)`. Block 0xFFFFFFFF is
  never a page, so it collides with neither the structure lock (block 0) nor a cache builder lock (a
  chain's first block). Cost if wrong: none known (§10 leaves the tag to the builder).
- **R7. An interrupted inserter merge releases its claims at once** (replaces deferred
  reclamation; I2).
  - **The held region.** The merge runs from its first byte to its swap under `HOLD_INTERRUPTS`.
    It checks `QueryCancelPending || ProcDiePending || TransactionTimeoutPending` at:
    - the engine's `stop` callback, which returns true instead of servicing;
    - every chain write;
    - every structure-lock poll (`abandon`);
    - after install;
    - just before the swap.
  - **Abandoning.** On a pending flag it abandons:
    - the draft is dropped;
    - an installed file goes with the still-armed `Installed` guard;
    - `alloc::release` re-owns every claim of the merge's chain writer to `RELEASED_OWNER` in the
      metapage's in-flight list. That is one metapage update under its buffer lock, with no
      heavyweight lock.
  - **Freeing.** Every swap of any kind (the next flush, merge or `Recycle`) publishes released
    claims as wholly unused, as `ReclaimInFlight` already does for a finished owner
    (manifest.rs:296–307). `ReclaimInFlight` frees them too, and W0's does as well (an owner of 1
    is never in progress).
  - **Servicing.** Then `RESUME_INTERRUPTS` and `CHECK_FOR_INTERRUPTS` service it.
  - **Errors.** An ERROR inside the region resets the holdoff count itself (elog.c:534), so the
    guard resumes only on the normal path.
  - **Injection points**, one at each stage:
    - `bitbm25-insert-merge-assembly` (first `stop` call; no claim exists yet);
    - `-after-claim` (`on_first_claim`);
    - `-copy` (after 64 kB written);
    - `-before-lock`;
    - `-installed`;
    - `-before-publish`.
  - Why: freeing pages needs a manifest swap, so the structure lock, which an `ambulkdelete` can
    hold for minutes. A cancel must not wait for it, and the pages must not wait for a VACUUM.
  - Cost if wrong:
    - released pages stay out of the free list until the next swap (one flush away while inserts
      continue);
    - harmless interrupts (barriers, notifies) wait for one capped merge;
    - another ERROR mid-merge still leaves its claim to `ReclaimInFlight`, as VACUUM's merges do
      today.
- **R8. Swaps re-check their inputs, atomically, in both race directions** (I5).
  - **`ReplaceSegments`.**
    - The check: every `MergeInput` must be present with the exclusion chain id the merge read.
    - On refusal: no segment changes; every claimed page is marked unused (`Claim { unused:
      pages.clone(), .. }`, as `ReclaimInFlight` builds it) and freed in that same swap; and
      `Swapped.refused` is set.
    - `merge_run` alone counts the refusal and logs it at `LOG`, naming the inputs and what
      changed.
    - The `Installed` guard stays armed and removes the output's file (cache.rs:514–544).
  - **`ReplaceExclusions`.**
    - Each update names the exclusion chain it replaces.
    - A missing segment or a different exclusion refuses the whole delta (today it skips the
      segment silently, manifest.rs:251–261), and `bulk_delete` raises `exclusions-refused`
      (XX000).
    - That is safe: the heap frees TIDs only after every index's bulk delete returns, so the
      VACUUM fails with nothing freed and the next VACUUM redoes it.
  - Cost if wrong: one extra manifest write per refused merge, and a failed VACUUM on a lock bug.
- **R9. Goals never flip a switch** (replaces the conditional reading).
  - A configuration that meets a goal but fails a row is ineligible.
  - One that passes every row but misses a goal stays eligible, and the missed goal stays open: it
    goes into the README with its number and into Task 12's inputs. G1 points to option c and the
    shared tail, G2 to option A, G3 to option A and the merged view.
  - Goals are measured on every candidate's runs, at `fsync = on` and `off`.
  - Cost if wrong: an approved default misses a goal, visibly.
- **R10. The threshold has no fallback** (replaces the lowest-p99 fallback).
  - The default is the largest of {1, 2, 4, 8} MB whose complete configuration passes every row and
    meets G2.
  - If no size does, G2 is recorded unmet and the threshold change ships off: the default stays
    W0's 4 MB, judged inside the shipped configuration like everything else.
  - Cost if wrong: a smaller unit that would have helped reads doesn't ship without G2.
- **R11. Reads during inserts** (now §5's last row) are judged against W0 with reuse off **and** W0
  with reuse on.
  - Both comparisons are at equal committed work, at `fsync = on` and `off`.
  - They cover top 10, counts, aggregates and parallel top 10.
  - Limits, for every class: QPS ≥ 1.0× both, p99 ≤ 1.0× both, and failed or retried queries no
    more than W0's.
  - Cost if wrong: the gate rejects a configuration the other rows allow.
- **R12. G4 runs before Design 1's gate** (Task 6). §8 allows "any time after step 2". Cost if
  wrong: none.
- **R13. Standby rows run at `fsync = on` and `off`, for every configuration considered**
  (replaces fsync-off only).
  - The runs are dedicated, W0 against head, each with one local streaming standby.
  - The goal runs carry no standby, so G1 and G2 measure the primary alone, as D3's runs did.
  - Cost if wrong: twice the standby runs.
- **R14. The inserter merge's memory bound** (replaces "`budget()`, unbounded across indexes").
  - **Per merge.** Heap within `maintenance_work_mem`. The engine's budgeted `write_to` is the one
    decisive check (lib.rs:2756–2761). The chain writer, and with it a chain id, is created on the
    first output byte, so a refused merge takes no id, writes nothing and claims nothing. A run
    that needs more is left to VACUUM (`over_budget`).
  - **At once.** One inserter merge per index runs at a time (the merge lock), and one per backend
    (a backend's `IndexInfo`s close one after another). So inserter merges hold at most
    min(inserting backends, indexes with `merge_on_insert`) × `maintenance_work_mem` of heap at
    once.
  - **Besides the heap.** Mapped inputs (page cache, at most the insert cap each) and scratch
    files (at most the inputs' bytes).
  - Why not `work_mem`, GIN's insert-path budget (ginfast.c:829)? `merge_needs` alone has an 8 MB
    floor, so `work_mem`'s 4 MB default would refuse every merge. `maintenance_work_mem` is what
    VACUUM's merge of the same run gets.
  - The README states the bound. Task 11 gates concurrent writers on separate indexes against it,
    and t/051 (h) runs three such merges at once.
  - Cost if wrong: many indexes merging at once reach that product, visibly and within the stated
    bound.
- **R15. The pre-analyzed flag is bit 31 of the entry head's `paths` field, not bit 30 of its length**
  (C8; §4.1's "bit 30 of the length" is ambiguous as written).
  - **Evidence that the length can't carry it.** W0 writes the length as `body.len() as u32 |
    OVERFLOW` (pending.rs:52) with no cap below 2^31. A raw body is several texts plus covered
    values (row.rs:383–405), so W0 can write bodies of 2^30 bytes or more. Such a body has bit 30
    set.
  - **Evidence that the paths field is free.**
    - Every head W0 writes has `paths = desc.paths.len() as u32` (descriptor.rs:549).
    - Paths grow only through `with_paths`, capped at `MAX_JSON_PATHS = 1000` (descriptor.rs:631–638;
      row.rs:211, 280).
    - So bit 31 of `paths` is never set by W0. A compile-time assert keeps the cap below 2^31.
  - **A downgraded binary fails before any untrusted allocation.**
    - The flag leaves the length exact, so W0's `scan` reads overflow chains at their true size.
    - W0's `decode_rows` then compares the flagged `paths` (≥ 2^31) with the descriptor's count
      before decoding any body. That check raises `index-corrupted` with detail "an entry names
      2147483648+n jsonb paths" (pending.rs:238–240).
  - **The new binary reads every head through `Head::parse`.** It strips the flag and keeps W0's
    31-bit length, so W0's large raw records stay readable.
  - Also, `read_chain` checks `bytes ≤ pages × CAPACITY` and `pages ≤ meta.blocks` before
    allocating. No corrupt length sizes an allocation in the new binary either.
  - No `layout_version` bump.
  - Cost if wrong: a reader that bypassed `Head::parse` would see 2^31 + n paths and fail loudly.
- **R16. Pending positions are provably ordered** (C4).
  - **The cap.** `link` refuses, with `pending-list-full` (54000), an append that would make the
    list span `MAX_LIST_PAGES` = 2^20 pages (tail ordinal minus head ordinal). Normal operation
    stays below it:
    - `maybe_flush` waits for a flush past 4 × the byte threshold, 4 × 16,384 rows, or (new) a
      span of 2^19 pages. The third condition matters only for thresholds near
      `max_mutable_segment_size`'s 2 GiB maximum, where 4 × the threshold is about 2^20 pages;
    - each backend appends at most one entry before it checks, so the list passes 2^19 pages by
      at most the entries appended concurrently;
    - so the cap is reached only when flushes keep failing, or when concurrent rows totalling over
      4 GiB arrive at once.
  - **The age rule.** Every head move is a flush's swap, and every swap raises the generation by
    one (manifest.rs:334–340). So between a cache's validation at generation g and a revisit at g′:
    - the head moved at most (g′ − g) × 2^20 pages;
    - the tail stayed within 2^20 pages of the head.
  - **The rule.** A backend's pending cache (W0's single segment or the parts) is trusted only if
    the incarnation is unchanged and (g′ − g + 2) × 2^20 < 2^31, that is g′ − g ≤ 2,045. Every
    position compared then lies in a window under 2^31 pages, where `serial_cmp` is exact.
  - **Otherwise** the cache is dropped and counted (`PENDING_EXPIRED`), even if the positions look
    equal: a full ordinal cycle can recreate them on a recycled block.
  - Each revisit that trusts it records g′ as its new validation.
  - Cost if wrong:
    - a backend idle for 2,046 swaps rebuilds once;
    - an insert errors only where flushes keep failing or over 4 GiB of rows arrive at once;
    - an index whose threshold is near 2 GiB flushes at 4 GiB of span instead of 8 GiB;
    - the same rule closes W0's latent aliasing in its endpoint cache, which is a change to off
      mode in that one case.
- **R17. Approval is per complete configuration, and defaults flip once** (C5).
  - The candidates are named in Tasks 7 and 11. Each is measured on every applicable row:
    - the instruction rows;
    - single-row and bulk;
    - the write benchmark at both fsync settings;
    - positions;
    - standby at both settings;
    - the added matched rows.
  - A missing, failed or inconclusive row means "not approved".
  - Task 7 qualifies Design 1's configurations and flips nothing. Task 11 measures the candidates
    again on the Design 2 binary, decides, flips the registered defaults, builds the final binary,
    and confirms it.
  - The confirmation uses indexes created with every option explicit and with none (`rd_options`
    NULL, whose readers return the same constants).
  - A failed all-off configuration stops shipping.
  - Cost if wrong: longer gates, and Design 1's switches ship only with Design 2's decision.
- **R18. G3 under option B: the bound it gives, and the verdict** (C7).
  - **The bound**, per merge group r, between VACUUMs:

    count ≤ C_v + Σ_r (⌈log₂(cap_r / u_r)⌉ + 2) + Σ_r ⌈2·F_r / cap_r⌉ + s_max · M, where:
    - C_v is the count after the last VACUUM;
    - cap_r is min(4 × `max_mutable_segment_size`, `max_merged_segment_size`);
    - u_r is the smallest flushed segment in r (the 16,384-row trigger can make it far below the
      byte unit);
    - F_r is the bytes flushed into r since that VACUUM;
    - M counts flushing `IndexInfo`s whose merge didn't run (`skipped_busy`, `no_run` with
      rejections, `over_budget`, `interrupted`, `refused`);
    - s_max is the most segments one flush made (`partition_by`).
  - **No hard bound exists under B.**
    - A segment past cap_r / 2 is never an inserter input.
    - So the third term grows with work between VACUUMs.
    - M grows with lock contention.
    - A small `max_merged_segment_size` or a `target_segment_count` stops inserter merging
      altogether.
  - **So G3 is reported unmet by construction.** The gate measures the counts on adversarial
    workloads against this formula (Tasks 10 and 11), and the missing work goes to option A
    (Task 12), per §4.3.
  - Cost if wrong: none to correctness. If the gate shows the formula loose, the report says by
    how much.
- **R19. An inserter merge tries the merge lock before anything else, plans from entry statistics,
  and maps only cache files that exist** (I4).
  - Under the lock it reads the manifest and plans from `SegmentEntry::stats()` and chain bytes.
  - It maps each selected input with `cache::map_existing`, which never builds and never waits.
    With `partition_by`, it reads grouping bounds the same way.
  - An entry without a file is rejected (`left_not_cached`).
  - It reads no exclusion chains (it takes no excluded input), builds no pending view and sweeps
    nothing.
  - The swap re-checks inputs anyway (R8).
  - Cost if wrong: a run whose input lost its cache file waits for VACUUM. Flushes and merges
    install their files before the swap, so only a failed install or a cache wipe causes it.
- **R20. Parts compact by `merge_plan`'s cumulative rule, not §4.2's pairwise rule** (I11).
  - Why: the pairwise rule bounds nothing. Batches of 180, 179, …, 1 keep 180 parts.
  - The rule: after each new part, and after a straddle rebuild, `merge_plan` over the parts' row
    counts (no exclusions, no rewrites) names the longest newest run whose oldest holds no more
    rows than all newer, and that run is merged.
  - What it guarantees: every part holds more than all newer parts together. So there are at most
    ⌊log₂(rows / smallest)⌋ + 2 parts, and each row is rewritten O(log rows) times
    (lib.rs:2645–2665).
  - §10 leaves the threshold to the builder. This changes the rule's form to keep §4.2's stated
    log₂ bound.
  - Cost if wrong: more rewrites than pairwise on some batch shapes. Task 7 records compaction work
    per row added.
- **R21. The analyzed section is framed and validated completely in decode** (I9).
  - pg's analyzed body is a varint section length, the section, then the values half.
  - `decode_analyzed` rejects:
    - truncation, trailing bytes, and a varint past 10 bytes;
    - a field count above the record's own field count, field ids not strictly ascending, and a
      field id at or past the record's field count;
    - `extent < dl`, and a term count or suffix length above the bytes left (no allocation is
      sized beyond the remaining input);
    - a shared prefix longer than the previous term, and terms not strictly ascending;
    - tf 0, and Σ tf ≠ dl;
    - positions present for a field without them, or absent for one with them;
    - a term's positions decreasing, or any position at or past the extent.
  - It accepts zero position gaps (stacked tokens).
  - `decode_values` rejects columns and impure references at or past the record's column count.
  - Cost if wrong: one varint per record.
- **R22. The two public SQL functions arrive through an extension version step** (I14).
  - `pg/Cargo.toml` goes 0.1.0 → 0.1.1, with `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` creating
    `backend_merges()` and `segment_count(regclass)`.
  - A physical upgrade from W0 keeps W0's catalog, so t/050 runs `ALTER EXTENSION pg_bitbm25
    UPDATE` after the binary swap and then calls both.
  - Task 10 checks that `cargo pgrx install` copies `sql/` upgrade scripts. If it doesn't, the
    install step copies the file, and the ledger says so.
  - The number is the owner's (see "Open for the owner"); 0.1.1 is the placeholder.
  - Cost if wrong: a renamed file.
- **R23. A body whose length doesn't fit 31 bits is refused at insert, in both modes.**
  - W0 truncates it into the flag bit (pending.rs:52), and the entry then fails its read. The new
    code raises `pending-record-too-large` (54000) before anything is written.
  - Every record W0 writes correctly is still written byte for byte.
  - Cost if wrong: a ≥ 2 GiB row errors at insert instead of corrupting the list.
- **R24. Count and aggregate retries are judged through what both binaries show** (I18).
  - W0 has no retry counter in release builds (count.rs:24–26). The gate judges:
    - count and aggregate p99;
    - the heap-check fallback rate (EXPLAIN ANALYZE's heap fetches on a 1-in-20 sample, which W0
      reports);
    - 40001 rates on the standby.
  - Cost if wrong: a retry that costs neither latency nor a fallback goes unseen; it is free.
- **R25. Reader memory is measured by macOS `proc_pid_rusage(RUSAGE_INFO_V4)`** (I16).
  - What: each reader backend's `ri_phys_footprint` and `ri_lifetime_max_phys_footprint`. Backends
    start fresh per run, and the value after warm-up is subtracted.
  - Why: it excludes clean mapped segment pages and catches short-lived compaction allocations,
    which one-second RSS samples miss. W0 and head are paired.
  - Cost if wrong: macOS-only. The benchmark machine is macOS.

## Calls left to the builder (§10), made here

- **Record layout** (the engine owns the section; G4 may change it, and the property test and
  `decode_analyzed` follow):
  1. a varint count of present fields;
  2. per field, ascending: varint field number, varint `dl`, varint `extent - dl` (0 = not recorded,
     as `commit` records it only when it exceeds dl), varint term count;
  3. per term: varint shared-prefix length, varint suffix length, the suffix bytes, varint tf;
  4. when the field stores positions, each term's tf positions as varint gaps (zero allowed).

  pg frames it (R21) and puts `OwnedRow`'s values and impure columns after it, encoded as today.
- **Compaction rule:** R20.
- **Merge-lock tag:** R6.
- **Counter function:** `bitbm25.backend_merges()` with the contract's columns, process-local like
  `backend_flushes`. Beside it, `bitbm25.segment_count(index regclass)` reads the manifest only.
- **Buffer reuse:** one `RowAnalyzer` per descriptor per backend (R1), with its scratch reused
  across rows, and `append`'s body buffer too.
- **Test files:** as listed under "Files".
- **`ambulkdelete` and missing cache files:** unchanged. It still builds them under the structure
  lock, and now under the merge lock too. Task 11's manual-VACUUM row measures the waits this
  causes.

## Open for the owner

1. **The default of `pending_analyzed` and `merge_on_insert` when a cost remains** (§6). The plan
   ships today's behaviour (both off) until the owner chooses, with both columns' numbers in the
   README. A flip is one constant plus a confirmation run (Task 11, Step 9).
2. **The extension version for the catalog step** (R22). 0.1.1 is a placeholder.
3. **G3 is unmet under option B by derivation** (R18). §4.3 routes it to option A, which needs its
   own spec and approval.

## Review Focus

1. **Pending positions and cache age** (R16): the list-span cap, the 2,045-generation rule applied
   to W0's endpoint cache and to the parts, the wrap with a real tail page, and the idle reader.
   Tests: `cache_valid_rule`, `idle_reader_rebuilds`, `endpoint_cache_across_wrap` (Task 3),
   `parts_across_ordinal_wrap`, `parts_idle_reader_expire`, `parallel_parts_across_wrap`
   (Task 4).
2. **Parallel claims** (C2):
   - the claimed index mapped to its own pending part;
   - one order in the leader and the workers;
   - exactly one claim over the cap;
   - every pending claim counted;
   - `RowAt::among(i)` locations;
   - the framed size checked before DSA.

   Tests: `parallel_parts_*` (Task 4).
3. **The record flag** (R15): W0 heads with bit 30 of the length set, flagged heads, W0's decode
   order on a flagged head, and `read_chain`'s allocation bound. Tests: `head_fixtures`,
   `malformed_records_refused` (Task 2); t/050 (c).
4. **Statistics under inserter merges** (C1): no excluded input. Twin indexes compare every score
   bit before and after each merge, including a merge whose transaction rolls back. Tests:
   `insert_merge_scores_bit_equal` (Task 10); t/051 (c).
5. **Interrupts** (R7):
   - the held region and its checks;
   - release through `RELEASED_OWNER`;
   - the six injection points;
   - `errfinish` resetting the holdoff count.

   Tests: t/051 (a), t/049 (d).
6. **Statement scope** (R5): `ii_AmCache` under nested statements, caught errors, routed
   partitions, COPY and validation. Tests: Task 10's scope tests; t/042.

---

## Files

Engine (`src/`): `analyzed.rs` (new: T1, T6), `seg.rs` (T1, T4), `lib.rs` (T1, T4), `analyzer.rs`
(T1, T6); `tests/write_path.rs` (new: T1, T4, T6).

Extension (`pg/`):
- `src/pending.rs` (T2, T3, T8, T10), `src/row.rs` (T2), `src/view.rs` (T2, T3, T4), `src/am.rs`
  (T2, T10), `src/vacuum.rs` (T9, T10), `src/merge.rs` (new: T9, T10);
- `src/options.rs` (T2, T10, T11), `src/descriptor.rs` (T2, T8);
- `src/page/manifest.rs` (T8, T9, T10), `src/page/meta.rs` (T3), `src/page/alloc.rs` (T10),
  `src/page/chain.rs` (T2, T10);
- `src/scan/exec/parallel.rs` (T2, T4), `src/scan/exec.rs` (T4), `src/cache.rs` (T8, T10);
- `src/scale.rs` (T11), `src/sql.rs` (T10), `src/testing.rs` (T2, T3, T4, T9, T10), `src/inspect.rs`
  (T2, T3, T9), `src/diag.rs` (T1), `src/lib.rs` (T2, T9);
- `src/write_path_tests.rs` and `src/test_helpers.rs` (new: T2 onward);
- migrated callers and fixtures: `src/pending_tests.rs`, `src/pending2_tests.rs`,
  `src/vacuum_tests.rs`, `src/diag_tests.rs` (T1, T2), and `src/scale_tests.rs` (T2, T4: the
  `pending_delta_*` tests are turned around); `src/parallel_tests.rs` (T4);
- `specs/insert_merge.spec` and `expected/insert_merge.out` (new: T10);
- `t/049_insert_waits.pl` (new: T8, T10), `t/050_pending_records.pl` (new: T2, T10),
  `t/051_insert_merge.pl` and `t/052_merge_bound.pl` (new: T10);
- `t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl` (T10);
- `sql/pg_bitbm25--0.1.0--0.1.1.sql` (new) and `Cargo.toml`'s version (T10);
- `README.md` (T2, T4, T8, T10, T11), `docs/errors/*` (T1, T2, T3, T9),
  `docs/functions/backend_merges.md` and `segment_count.md` (new: T10), `docs/llms.txt`.

open-search-bench (`wp-bench`):
- T5: `bench/writes.py`, `bench/writepath.py` (new), `bench/writepath_rows.py` (new, ported from
  bitbm25-wpcheck's `bench/wpcheck/gen_rows.py` and `cjk_rows.py`), `bench/analyzers.py` (new),
  `bench/footprint.py` (new), `tests/test_writes.py`, `tests/test_writepath.py` (new).
- `bench/reports/write-path.md` (new: T6, T7, T11).

Gate scripts: `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}` (T5).

Ledger: `.superpowers/sdd/2026-12-14-write-path/progress.md` (T0 onward),
`follow-on-inputs.md` (T12).

---

### Task 0: Pre-flight

**Files:** Create the ledger.

- [ ] **Step 1:** Create both worktrees as in "Branches and worktrees". Check that `es-bench`'s tip
  is still `0d63f16`, and ledger it if not.
- [ ] **Step 2:** Clone the pgrx home (ask the parent which one is free). Rewrite its `config.toml`
  and run the checks in "Environment". Record `/bin/df -h /Volumes/ExternalData` (stop under
  20 GB).
- [ ] **Step 3:** Re-check every location in "Interfaces verified" at the worktree's base. Check
  the "Interface contract" against W0: names, argument types, and every caller it lists. Ledger
  each difference.
- [ ] **Step 4:** Baseline at W0:
  - `cargo test --test analysis --test contract` (engine);
  - `cd pg && cargo pgrx test pg18`;
  - `CHECK18`.

  Ledger every failure that predates this plan, so later tasks don't own it.
- [ ] **Step 5: Commit** `write path: ledger and pre-flight`.

---

# Design 1: pre-analyzed records and per-backend parts

### Task 1 (engine): `analyze_row`, `add_analyzed`, the validated section, the property test

**Files:**
- Create `src/analyzed.rs`, `tests/write_path.rs`.
- Modify:
  - `src/seg.rs` (`add_analyzed`; the per-row posting push factored out of `commit`, so both paths
    share it);
  - `src/lib.rs` (`mod analyzed;` and the exports);
  - `pg/src/diag.rs` (the `ENGINE_IDS` row, line 252);
  - `pg/src/diag_tests.rs` (its id list, 76–103);
  - `pg/docs/errors/analyzed-row-invalid.md`;
  - `docs/llms.txt`.

**Interfaces:** the engine block of the contract.
- `analyze_row` tokenizes through `field_tokens` for every field, the single-field Collapse case
  included. It computes `dl`, extent, tf and positions as `commit` does, then sorts and
  de-duplicates per field.
- `add_row`'s own path stays as it is (REINDEX's row in §5 guards it).
- `add_analyzed` re-checks what `commit` guarantees: terms ascending, tf ≥ 1, positions below the
  extent, and positions present exactly when the field stores them.

- [ ] **Step 1: Write the failing tests** (`tests/write_path.rs`, the xorshift `Rng` of
  `tests/query_shape.rs`). All RED: the items don't exist.
  - `analyzed_rows_build_identical_segments` (§4.1's property test). The cases:
    - **Analyzers:** every analyzer in `tests/analysis.rs::every_tokenizer()` for the build
      (`standard`, `whitespace`, `simple`, `literal`, `regex regex=%5Cw%2B`, `source_code`,
      `chinese_compatible`, `ngram ngram=1,3`, `edge_ngram ngram=2,4`, plus the feature
      analyzers; copy the list into the file).
      - Each also runs with ` stop=english stem=english` and ` case=preserve` where they parse
        (n-gram tokenizers refuse some; a refused form is skipped by name).
      - The n-gram and jieba search-mode analyzers emit several tokens at one position, so zero
        position gaps occur.
    - **Positions** on and off.
    - **Schemas:** one field; three fields, one of them `Many` under each gaps mode; and one with
      covered values and an impure column.
    - **Rows:** each case is 300 random rows from a vocabulary that mixes ASCII, accents, CJK,
      Hangul and emoji. The rows always include Review Focus inputs for zero-term fields (`''`,
      `' '`, stop words only, `ARRAY[]`, `ARRAY['']`, `ARRAY[NULL]`, an over-long token under
      `long=discard`), repeated terms, NULL fields, and every field NULL.
    - **Check:** segment A is built by `add_row`. Segment B is built by `analyze_row`, then
      `decode_analyzed`, then `add_analyzed`. The `write_to` bytes must be equal.
    - Seeds 0..8. The whole run stays under 90 s at the test profile.
  - `analyzed_section_round_trips`: `decode_analyzed(analyze_row(x))` gives fields whose
    `term(i)`s, `dl` and `extent` equal those derived from `field_tokens` directly.
  - `analyzed_section_under_wider_schema`: a section written under 2 fields decodes under 4 with
    fields 2 and 3 None. It builds a segment byte-equal to `add_row` with those fields NULL.
  - `analyzed_section_refusals`: each case of R21's list gives `InvalidData` with id
    `analyzed-row-invalid`.
    - A term count of 2^60 must return the error without allocating it (the test runs it in a
      thread and asserts a prompt result).
    - Zero position gaps decode.
  - `analyze_row_interrupts`: a 1M-token text with `interrupt(|| true)` gives `Interrupted`.
  - Preservation: `diag_tests`'s id coverage passes with the new id listed.
- [ ] **Step 2: Run** `cargo test --test write_path` → fails (no such items).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test write_path`, then with the shipped features (check disk
  first). Then run the existing engine suites (`cargo test`) and `cd pg && cargo pgrx test pg18
  diag_` → pass.
- [ ] **Step 5: Commit** `engine: RowAnalyzer::analyze_row and Builder::add_analyzed, proven equal to add_row`.

### Task 2 (pg): Records in `aminsert`, the flush, readers' full builds, upgrade and downgrade

**Files:**
- Modify:
  - `pg/src/pending.rs`: `Head`, `ANALYZED_PATHS`, `body_len`, `PendingRow`, `scan`, `append`,
    `decode_rows`, `flush_all`;
  - `pg/src/row.rs`: split `encode`, add `decode_values`;
  - `pg/src/am.rs`: analyze in `aminsert`;
  - `pg/src/view.rs` and `pg/src/scan/exec/parallel.rs`: full builds and claimants from
    `PendingRow`;
  - `pg/src/descriptor.rs`: `with_row_analyzer`;
  - `pg/src/options.rs`: the `pending_analyzed` reloption, the three default constants, and the
    NULL branches;
  - `pg/src/page/chain.rs`: `read_chain` checks `bytes ≤ pages × CAPACITY` and `pages ≤
    meta.blocks` before allocating;
  - `pg/src/testing.rs`: `test_pending_kinds`, `test_pending_bodies`, `test_rewrite_pending_body`,
    `test_append_head`, `test_field_stats`, and `test_pending_json` moved to `PendingRow`;
  - `pg/src/inspect.rs` and the error page `pending-record-too-large`;
  - `pg/src/lib.rs`: `mod write_path_tests; mod test_helpers;`;
  - `pg/src/scale_tests.rs`, `vacuum_tests.rs`: helpers moved to `test_helpers.rs`;
  - `pg/src/pending_tests.rs`, `pending2_tests.rs`: callers migrated, fixtures pinned raw;
  - `pg/README.md` ("How it stores and maintains the index": records, the upgrade note);
  - `docs/llms.txt`.
- Create: `pg/src/write_path_tests.rs`, `pg/src/test_helpers.rs`, `pg/t/050_pending_records.pl`.

**Interfaces:** the contract's `pending.rs`, `row.rs`, `descriptor.rs` and `options.rs` blocks.
Test helpers (test builds):
```rust
fn test_pending_kinds(index: pg_sys::Oid) -> Vec<String>;              // 'raw' | 'analyzed', '+overflow' when long
fn test_pending_bodies(index: pg_sys::Oid) -> Vec<Vec<u8>>;
fn test_rewrite_pending_body(index: pg_sys::Oid, n: i32, body: &[u8]); // inline entry n, CRC recomputed
fn test_append_head(index: pg_sys::Oid, len_field: i64, paths_field: i64, chain_bytes: &[u8]); // a raw head as given, for fixtures
fn test_field_stats(index: pg_sys::Oid, field: i32) -> (i64 /* rows with the field */, i64 /* Σ dl */); // segments + pending
```
How the pieces behave:
- `aminsert` analyzes after the final descriptor is known (after `extend` and the second
  conversion), through `with_row_analyzer(&desc, ..)`.
- The body is built before `link` takes any buffer lock, so a slow analyzer holds no lock.
- `Head::parse` is the only reader of head bytes. `scan`, `decode_rows` and the test-only
  `overflow_chains` use it.
- Raw records decode with W0's `OwnedRow::decode`, unchanged.
- Analyzed records decode as follows:
  - the framed section goes through `decode_analyzed(engine schema, base fields + head paths, ..)`;
  - the rest goes through `decode_values(desc, base columns + head paths, ..)`;
  - every byte must be consumed.
- A decode failure of either kind raises `index-corrupted`, with the engine's message as detail.
  `verify` decodes every record, so it reports them.
- `p.bytes` still counts body bytes.
- The flush routes by `PendingRow::values()`, unchanged.

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`; `max_mutable_segment_size =
  67108864` unless stated).
  - RED:
    - `analyzed_records_exact`:
      - Two indexes on one table, `pending_analyzed` false and true; 300 inserts.
      - `test_pending_kinds` is all `analyzed` on the second.
      - `twin_bits` over 20 queries is equal.
      - Then `flush_all` on both: equal again, and equal to a fresh index (no deletes).
      - Positions off and on, under `standard`, `whitespace`, `standard stem=english
        stop=english` and `ngram ngram=1,3`.
    - `mixed_lists_exact` (records toggled between batches): batches of 50, with `ALTER INDEX ..
      SET (pending_analyzed = ..)` toggled between them. Kinds alternate per batch. Twin raw index
      equal before and after `flush_all`.
    - `zero_term_rows_exact`:
      - A table with `body text` and `tags text[]`, holding the zero-term values beside NULLs and
        normal rows.
      - `test_field_stats` for both fields equals the raw twin's and a fresh index's.
      - `twin_bits` is equal.
    - `analyzed_overflow_round_trip`: an `entropy_text` body of 200 kB with positions gives
      `analyzed+overflow` (asserted). Twin equal, and `flush_all` takes it.
    - `analyzed_overflow_crc_checked`: corrupt one byte of that record's chain (as
      `pending2_tests::overflow_crc_checked`) → `index-corrupted`.
    - `malformed_records_refused` (I9): for each of R21's cases, `test_rewrite_pending_body` with a
      recomputed CRC.
      - A query gives `index-corrupted` with the engine's message, and so does `bitbm25.verify`.
      - A valid record with zero position gaps reads.
    - `head_fixtures` (C8), through `test_append_head`:
      - (i) a W0-style raw overflow head whose length has bit 30 set (`len = 2^30 + 5 |
        OVERFLOW`, `paths = 3`) over a one-page chain. `Head::parse` gives raw, length
        2^30 + 5, paths 3. A read raises `index-corrupted` (the chain's `Length` mismatch) with no
        allocation of that size: it is refused by `bytes ≤ pages × CAPACITY` first.
      - (ii) a flagged head (`paths = 3 | 2^31`) parses as analyzed with paths 3.
      - (iii) `paths = 2^31 - 1` without the flag is raw and refused by the paths check.
    - `jsonb_paths_between_records`: following `pending2_tests::insert_discovers_path`, records
      written before a new jsonb path decode NULL for it. Twin equal on the new and old paths.
    - `partition_by_flush_from_records`: a `partition_by` index whose analyzed records span three
      ranges. `flush_all` writes one segment per range touched (as `partition_by_tests` asserts),
      and the twin is equal.
    - `body_length_refused`: `body_len(1 << 31)` raises `pending-record-too-large` (54000), and
      `body_len((1 << 31) - 1)` passes. This is a unit test of the function: no row can be 2 GiB.
    - `option_defaults_without_reloptions` (C5): an index created with no `WITH`, so `rd_options`
      is NULL:
      - `pending_analyzed()` equals `PENDING_ANALYZED_DEFAULT`;
      - `flush_bytes()` equals `FLUSH_BYTES_DEFAULT`;
      - after `ALTER INDEX .. SET`, they read the set values.
  - Preservation:
    - `raw_records_unchanged_when_off`: with the option false, each body is byte-equal to
      `OwnedRow::encode` of the same row.
    - The existing `pending_tests` and `pending2_tests` pass, raw pinned.
  - `t/050_pending_records.pl`:
    - (a) Upgrade (§7; R3, skip without `BITBM25_PREV_INSTALL`):
      - A node on W0 builds an index and appends raw records, one of them an overflow.
      - A backup is restored on the new binary (`init_from_backup`).
      - It sets `pending_analyzed = true` and inserts more.
      - It answers `test_reference_check` exactly over the mixed list (Task 3 adds the function;
        until then this case uses the raw twin). Then VACUUM, and `verify`.
      - Task 10 adds the catalog step.
    - (b) Standby: a streaming standby answers exactly over analyzed records, inline and overflow,
      before and after the primary flushes them.
    - (c) Downgrade (R3, R15; skip without the variable):
      - The new node writes one inline and one overflow analyzed record in two indexes.
      - Then `ALTER INDEX .. RESET (pending_analyzed)`: W0 then meets no unknown option, while the
        flagged records stay pending. Then `CHECKPOINT`.
      - A backup is restored on W0's install. Each index's query fails with `index-corrupted`
        whose DETAIL names 2147483648 + paths (W0's message, pending.rs:239): the record, not the
        options.
      - `pg_postmaster_start_time()` is unchanged.
      - The log has no "out of memory" and no "terminated by signal".
      - `SELECT 1` answers after each.
- [ ] **Step 2: Run** `cargo pgrx test pg18 analyzed_` (and the rest by name) → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.**
  - The new tests and the pending, pending2, row, partition_by and parallel suites on 18 and 17.
  - `CHECK18` with `BITBM25_PREV_INSTALL` unset.
  - t/050 once with it set to `gate-wp/pgrx-prev`, then → pass.
  - Ledger t/050 (c)'s errors verbatim.
  - `pgrx-prev` is made as follows:
    - `/bin/cp -cR $PGRX_HOME/18.7/pgrx-install /Volumes/ExternalData/gate-wp/pgrx-prev`;
    - in `gate-wp/src` at `3896a05`, `cargo pgrx install --features "pg18 injection_points"
      --no-default-features --pg-config /Volumes/ExternalData/gate-wp/pgrx-prev/bin/pg_config`;
    - Task 5 turns this into `setup.sh install prev`.
- [ ] **Step 5: Commit** `pg: pre-analyzed pending records behind pending_analyzed`.

### Task 3 (pg): The exactness reference, provably ordered positions, the endpoint cache in both modes

**Files:**
- Modify:
  - `pg/src/page/meta.rs`: `serial_cmp`;
  - `pg/src/pending.rs`: `link`'s span check and `pending-list-full`; `maybe_flush`'s 2^19-page
    wait (R16);
  - `pg/src/view.rs`: the cache records its validation generation; the age rule (R16); W0's
    endpoint reuse kept in both modes; `between` replaced by `serial_cmp`;
  - `pg/src/testing.rs`: `test_reference_check` and its switch, `test_set_pending_ordinal`,
    `test_advance_generation`, `test_pending_counters`;
  - `pg/src/write_path_tests.rs`;
  - `pg/docs/errors/pending-list-full.md`, `ERROR_PAGES`, `docs/llms.txt`.

**Interfaces:**
```rust
// view.rs: a pure function, so the rule is testable alone
pub(crate) enum Validity { Same, Moved, Expired }
pub(crate) fn cache_validity(cached: (u64 /* incarnation */, u64 /* generation validated */), now: (u64, u64)) -> Validity;
pub(crate) const MAX_AGE: u64 = 2045;                       // R16
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PENDING_EXPIRED: AtomicU64;
// pending.rs
fn span(head: PendingPos, tail: PendingPos) -> u32;         // tail.ordinal.wrapping_sub(head.ordinal)
fn span_ok(head: PendingPos, new_tail: PendingPos) -> bool; // span < MAX_LIST_PAGES; link refuses otherwise
// maybe_flush's `over(p, 4)` is also true when span(p.head, p.tail) >= MAX_LIST_PAGES / 2
// testing.rs (test builds)
fn test_reference_check(index: pg_sys::Oid, query: &str) -> String;     // 'ok' | 'unstable' | the first difference
fn test_set_pending_ordinal(index: pg_sys::Oid, ordinal: i64);          // needs a used, empty list (head == tail, tail.block != 0):
                                                                        // rewrites the tail page's stamp ordinal and the metapage's
                                                                        // head and tail ordinals in one Generic WAL record
fn test_advance_generation(index: pg_sys::Oid, n: i64);                 // meta.generation += n
fn test_pending_counters() -> (i64 /* builds */, i64 /* part builds */, i64 /* rows added */, i64 /* compactions */, i64 /* rows rewritten */, i64 /* expired */);
```
How it behaves:
- Off (`enable_pending_reuse = off`): W0's reuse of the cached segment while both endpoints are
  unchanged (view.rs:82–85), under the age rule. When the endpoints move, the whole list is rebuilt
  from records.
- On: this task keeps W0's base-plus-delta under the age rule. Task 4 replaces it with parts.
- `test_reference_check` compares the query as built with the query over one fresh pending segment
  (see "Exactness").

- [ ] **Step 1: Write the failing tests.**
  - RED:
    - `serial_cmp_wraps`:
      - (u32::MAX, 5) < (0, 0) < (1, 0);
      - (7, 3) < (7, 4);
      - positions 2^31 − 1 pages apart order correctly in both directions;
      - equal positions compare equal.
    - `cache_validity_rule` (pure):
      - the same generation → `Same`;
      - an age of 2,045 → `Moved`;
      - an age of 2,046 → `Expired`, also when the positions are equal (a full cycle);
      - another incarnation → `Expired`.
    - `list_span_refused` (pure): `span_ok` at 2^20 − 1 and 2^20 pages, and the 4× wait's span
      condition at 2^19 − 1 and 2^19, each across the wrap; and the `pending-list-full`
      diagnostic's page exists.
    - `idle_reader_rebuilds`:
      - One query builds the cache.
      - `test_advance_generation(2046)`, then a query: `expired` +1, builds +1, reference `ok`.
      - Then `test_advance_generation(2045)` and a query: builds +0.
    - `endpoint_cache_across_wrap`:
      - Insert one row and `flush_all`: the list is used and empty, with a real tail page.
      - `test_set_pending_ordinal(idx, 4294967293)`.
      - Batches crossing four pages, each followed by `test_reference_check` `ok` on 20 queries.
      - Then `flush_all`, more batches, `ok`.
    - `reference_check_detects_difference`: with the reference told to leave out its last pending
      record (a test switch), `test_reference_check` reports a difference. The oracle can fail.
  - Preservation:
    - `static_list_built_once` (C3): 300 inserts, then 50 queries. Builds rise by exactly 1, with
      reuse off and with it on. W0 passes this; the first draft of this plan would not have.
    - `scale_tests::pending_delta_*` still pass (Task 4 turns them around).
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests, `scale_tests` and the pending suites on 18 and 17, then
  `CHECK18` (t/009) → pass.
- [ ] **Step 5: Commit** `pg: exactness reference, provably ordered pending positions, endpoint reuse in both modes`.

### Task 4 (engine + pg): Per-backend parts and the parallel claim contract

**Files:**
- Modify:
  - `src/lib.rs`: `Merge::finish` (R2);
  - `src/seg.rs`: `Segment::write_to`;
  - `tests/write_path.rs`;
  - `pg/src/view.rs`: `PendingParts`;
  - `pg/src/scan/exec/parallel.rs`: `publish`, `open`, `Parallel::part`, `part_search`, the frame;
  - `pg/src/scan/exec.rs`: a `pending_parts` host counter (EXPLAIN ANALYZE "Pending Parts"; the
    EXPLAIN expected outputs that list host counters are updated, each ledgered);
  - `pg/src/testing.rs`: `test_pending_parts`;
  - `pg/src/write_path_tests.rs`, `pg/src/parallel_tests.rs`;
  - `pg/README.md`: the `bitbm25.enable_pending_reuse` row at line 464.
- Turn around: `scale_tests::pending_delta_equals_fresh`, `pending_delta_across_flush` and
  `pending_reuse_off` (base-plus-delta counters), replaced by the tests below.

**Interfaces:**
```rust
// view.rs: key unchanged (spc, db, relnumber, incarnation, chain id 0)
struct PendingPart { from: PendingPos, to: PendingPos, rows: u64, segment: Segment }
struct PendingParts { validated: u64 /* generation (R16) */, parts: Vec<PendingPart> }  // oldest first, contiguous
fn plan_parts(parts: &[(PendingPos, PendingPos, u64)], head: PendingPos, tail: PendingPos) -> Vec<PartAction>; // pure
enum PartAction { Drop(usize), Rebuild { from: PendingPos, to: PendingPos }, Keep(usize), Add { from: PendingPos, to: PendingPos }, Merge(std::ops::Range<usize>) }
// parallel.rs: pending_kind 0 none; 1 parts: u32 count, per part from (10 bytes), to (10), u64 length, bytes;
// 2 entries: one claim, built by its claimant from the leader's [head, tail)
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PARALLEL_PARTS_SHIPPED: AtomicU64;
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PARALLEL_PENDING_CLAIMS: AtomicU64;
fn test_pending_parts(index: pg_sys::Oid) -> Vec<i64>;   // rows per part, oldest first
```
How the parts are kept (reuse on):
1. **On a revisit**, R16 decides:
   - `Expired` drops every part;
   - after a flush moved the head to h, parts ending at or before h are dropped;
   - a part straddling h is dropped and [h, its end) rebuilt;
   - the parts after h stay.
2. **New records** [newest end, tail) become one new part. Analyzed records go through
   `add_analyzed`, raw ones through `add_row`.
3. **Compaction** (R20): `merge_plan` over the parts' row counts names the run to merge, merged by
   `Merge::in_schema(current schema, ..).finish()`. The same runs after a straddle rebuild.
4. **A generation bump alone** (merge, exclusion swap, `Recycle`, descriptor extension) keeps every
   part within R16's age.

Off: Task 3's endpoint cache.

The parallel contract (C2):
1. **Shipping.** When parts are needed (`!matcher || rescores`), the leader computes the framed size
   from each part's `SegmentInfo.bytes`: 4 + Σ (28 + length). It compares that with
   `parallel_pending_bytes` before any DSA allocation.
   - At or under the cap: kind 1, with its parts serialized oldest first by `Segment::write_to`,
     and `nparts = entries + count`.
   - Over it: kind 2, and `nparts = entries + 1`.
2. **Claims.** `Parallel::part(i)`:
   - i < entries → the entry's part;
   - kind 1 → pending part i − entries;
   - kind 2 → only i = entries, built once by its claimant from the leader's full [head, tail).
3. **Order.** The leader and every worker hold the pending parts in the shipped order: the leader
   its own segments, workers decoded from the frame. A worker checks that the frame's positions run
   contiguously from the leader's head to its tail, and raises an internal error otherwise.
4. **Counting.** `part_search` counts every claim with i ≥ entries as pending (`c.pending_part`),
   not just the first.
5. **Rescoring.** `all_parts` and `RowAt::among(i)` see each pending part once, at its own index.

- [ ] **Step 1: Write the failing tests.**
  - Engine, RED:
    - `merge_finish_equals_write_to`: `Merge::finish` then `write_to` gives the same bytes as
      `Merge::write_to`.
    - `segment_write_to_equals_builder`: a built segment's `write_to` bytes equal
      `Builder::write_to`'s.
  - pg, reuse on, RED:
    - `pending_parts_reference_exact`: eight batches of 50, each followed by
      `test_reference_check` `ok` on 20 queries.
      - `test_pending_parts` reads [50], [100], [100, 50], [200], [200, 50], [200, 100],
        [200, 100, 50], [400].
      - Rows added rise by exactly 50 per batch.
    - `parts_descending_batches` (I11): batches of 180, 179, …, 1, which is 16,290 rows (under the
      16,384-row trigger; 64 MB threshold).
      - The part count never exceeds ⌊log₂ 16,290⌋ + 2 = 15. The pairwise rule keeps 180.
      - Every 20th batch is reference-exact.
    - `parts_irregular_batches`: seeded random batch sizes 1–500. The bound holds after each batch,
      and the answers are reference-exact.
    - `parts_survive_generation_bump`: between batches, `bitbm25.test_republish` and a bulk
      delete's exclusion swap. Neither raises part builds nor rows added, and the answers are
      exact.
    - `parts_after_flush`:
      - `flush_all`, then a batch: one new part.
      - `plan_parts`' straddle case on parts [a, b) and [b, c), with the head inside the first,
        rebuilds [h, b), keeps [b, c), then merges if the cumulative rule says so.
    - `parts_across_ordinal_wrap`: Task 3's used-empty-list set-up near `u32::MAX`; batches across
      the wrap; a flush; more batches; exact throughout.
    - `parts_idle_reader_expire`: parts built, then `test_advance_generation(2046)`. The next query
      counts one expiry, rebuilds every row, and is exact.
    - `parts_over_toggled_records`, `parts_with_new_jsonb_paths` (§7): reference-exact.
  - pg, preservation: `reuse_off_endpoint_cache`, Task 3's behaviour with the parts code present.
  - `parallel_tests.rs`, RED. Each runs with more than one part under the cap, and each batch gets
    its own vocabulary, so a part searched twice or missed changes the answer:
    - `parallel_parts_disjoint_terms`: ordered (top 10) and unordered scans are reference-exact,
      and `PARALLEL_PARTS_SHIPPED` equals the part count.
    - `parallel_parts_duplicate_sensitive_count`: `count(*)` of a term in every part equals the
      reference.
    - `parallel_parts_rescoring`: a rescoring policy is exact to the bit.
    - `parallel_parts_rescan`: a nested-loop rescan (`ReInitializeDSM`) is exact.
    - `parallel_parts_leader_participation`: `parallel_leader_participation` on and off.
    - `parallel_parts_cap_transition`:
      - a cap of the framed size − 1 gives kind 2, with exactly one pending claim
        (`PARALLEL_PENDING_CLAIMS = 1`);
      - a cap of the framed size gives kind 1;
      - both are exact.
    - `parallel_parts_across_wrap`.
    - Preservation: `parallel_pending_from_entries` (cap 0).
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suite, the new tests, `scale_tests` and `parallel_tests` on 18 and
  17, then `CHECK18` (t/009, t/040) → pass.
- [ ] **Step 5: Commit** `pg: per-backend pending parts (cumulative compaction) and the parallel claim contract`.

### Task 5 (open-search-bench + gate scripts): Measurements for both gates

**Files:**
- open-search-bench `wp-bench`:
  - Modify `bench/writes.py`, `tests/test_writes.py`.
  - Create `bench/writepath.py`, `bench/writepath_rows.py`, `bench/analyzers.py`,
    `bench/footprint.py`, `tests/test_writepath.py`.
- Create `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}`, copied from
  `gate-esd/` with this plan's ports, paths and the shipped analysis features.

**Interfaces:**
```python
# bench/writes.py
@dataclass
class Mix:  # reader classes, each its own connections
    top10: int = 8; counts: int = 0; aggs: int = 0; parallel_top10: int = 0
def run(dsn: str, *, work_rows: int = 960_000, max_seconds: int = 900, writers: int = 8, rate: int = 200,
        mix: Mix = Mix(), rows: int = 500_000, batch: int = 10, churn: float = 0.1, seed: int = 0,
        table: str = "writes_docs", index_options: str = "", settings: dict[str, str] | None = None,
        partition_by: str | None = None, standby_dsn: str | None = None, standby_readers: int = 0,
        server_log: str | None = None) -> dict: ...
def g3_formula(after_vacuum: int, groups: list[GroupWork], misses: int, per_flush_max: int) -> int:   # R18
def autovacuum_runs(log_text: str, table: str) -> list[AutovacuumRun]:   # elapsed, cancelled
def wal_interval(prev_lsn: str, cur_lsn: str, rows: list[dict]) -> WalSample:   # Generic combined_size, total, coverage
# bench/footprint.py
def footprint(pid: int) -> tuple[int, int]:   # (ri_phys_footprint, ri_lifetime_max_phys_footprint), proc_pid_rusage V4 (R25)
# bench/analyzers.py
SHIPPED: list[str]                    # every_tokenizer() for the shipped features, plus high-expansion forms
# bench/writepath.py  (CLI: python -m bench.writepath insert|update|upsert|copy|build|static|vacuum|concurrent --dsn .. --out .. [--smoke])
def insert_p50(dsn: str, analyzer: str, rows_file: str, runs: int = 5, n: int = 2000, cold: bool = False, fts: bool = False, index_options: str = "") -> dict: ...
```
What `writes.py` adds:
- **Per transaction** (C6, I16), read after its commit, outside the timed window:
  - scheduled start, actual start, commit;
  - service ms and lateness ms;
  - the deltas of `backend_flushes()` and, where it exists, `backend_merges()`' merges, outcomes and
    `flushed_bytes`. W0 lacks `backend_merges()`, so those are recorded as `None`.
- **Equal work:** each writer stops after its share of `work_rows`, and readers stop with them.
- **Every second**, the sampler records:
  - `bitbm25.index_info`'s segment count, on both binaries alike, so the cache-file reads it costs
    are symmetric (I16);
  - `pg_relation_size`;
  - `vacuum_count + autovacuum_count`;
  - `pg_current_wal_insert_lsn()`;
  - with a standby, `replay_lag` and replay LSN.
- **WAL** (I16): each second's interval goes to `pg_get_wal_stats(prev, cur, false)`, with Generic
  `combined_size` (FPIs included).
  - The intervals must chain without gaps.
  - Their sum must reconcile with `cur − start` within 1%.
  - `wal_keep_size = 4GB` keeps segments meanwhile.
- **At the end:** a manual `VACUUM` and the size after it, and autovacuum runs from `server_log`
  (`log_autovacuum_min_duration = 0`), with "canceling autovacuum task" counted.
- **Reader footprints** (R25) at connect, after warm-up, and at the end.
- **Count readers** sample 1 in 20 counts with `EXPLAIN (ANALYZE, FORMAT JSON)` for heap fetches
  (R24).
- **Planning:** `pg_stat_statements.track_planning = on` gives each reader query's mean plan time.
- **`summarize` adds:**
  - achieved rows/s, completed transactions, backlog;
  - lateness p50, p99 and max; service p50 and p99;
  - at-flush and at-merge p99 and max (transactions whose deltas show a flush or a merge);
  - `g1_ratio`, and `g2_p99_ms` on lateness (schedule-charged);
  - per VACUUM interval, the peak segment count against `g3_formula` (F from summed
    `flushed_bytes`, M from the outcomes);
  - `wal_generic_per_row`;
  - `size_after_vacuum` and `peak_size_abs`;
  - autovacuum: per-run median, total seconds, run count, cancellations, and the debt left (segment
    count above the after-VACUUM count, plus pending bytes);
  - reader footprint delta and peak;
  - per reader class: QPS, p50, p99, errors, retries; the count fallback rate; mean plan time;
  - standby:
    - replay-lag p99 over valid samples (non-null, fresher than 2 s), with coverage of at least 90%
      of seconds;
    - catch-up seconds after the phase;
    - standby query p99;
    - 40001 count and the exactness of each retry.

`writepath.py`:
- **`insert`** follows `bitbm25-wpcheck/bench/wpcheck/pg_run.sh`:
  - `t(id bigint PRIMARY KEY, body text)`, a CHECKPOINT, 200 warm-up inserts (none with `cold`: the
    first INSERT of a fresh backend pays the dictionary load);
  - `pgbench -n -M prepared -c 1 -t 2000 -l` per run;
  - p50 per run, then the median of 5.
  - The FTS reference is a `tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body))
    STORED` column with a GIN index.
- **`update` and `upsert`:** the same shape, with single-row `UPDATE .. SET body` and `INSERT ..
  ON CONFLICT (id) DO UPDATE` over existing ids (I18).
- **Analyzers** (I17): `analyzers.SHIPPED`.
  - It holds every tokenizer of `every_tokenizer()` for the shipped features, each with its default
    filters.
  - It adds `standard stem=english stop=english`, and high-expansion forms: `ngram ngram=1,3` and
    `edge_ngram ngram=2,4` on long words, and `regex regex=.`.
  - Rows come from `writepath_rows.py`: English, source code, and zh/ja/ko for the CJK analyzers.
- **`copy`:** COPY of 200k rows into a 500k-row index (rows/s). Then the segment count right after
  it, and the seconds autovacuum takes to bring the count back to its after-VACUUM level.
- **`build`:** CREATE INDEX and REINDEX wall clock.
- **`static`:** a 3 MB pending list left by a stopped writer, then 8 readers × 1,000 queries. Per
  query p50, QPS, and the first query's time.
- **`vacuum`:** during a write phase, a manual `VACUUM` (wall clock, and its wait on the merge lock
  from `pg_locks` sampling at 10 ms). Then `CREATE INDEX CONCURRENTLY` and `REINDEX INDEX
  CONCURRENTLY` (wall clock).
- **`concurrent`:** 8 writers, each on its own table and index with the run's options. Each
  writer's footprint delta and peak, and their sum.

Gate scripts:
- `setup.sh`:
  - `install base|head <rev>` builds release installs with
    `--features "pg18 icu jieba chinese-convert lindera-ja lindera-ko"`;
  - `install prev` makes Task 2's `pgrx-prev`;
  - `data` sets up A10 on 29707, as gate-esd's does.
- `writes.sh`:
  - a fresh initdb on 29708, with gate-esd's settings plus `log_autovacuum_min_duration = 0`,
    `shared_preload_libraries = 'pg_stat_statements'`, `pg_stat_statements.track_planning = on` and
    `wal_keep_size = 4GB`;
  - `fsync` as an argument;
  - `--standby` adds `pg_basebackup -R` to 29709 and starts it;
  - `--partitioned` makes a `partition_by` index of 8 ranges.
- `writepath.sh` uses port 29706.
- **Smoke** (I19): every script and subcommand accepts `--smoke`. Each smoke is defined:
  - `writes.sh`: 20,000 rows, `work_rows` 20,000, 2 writers, 2 readers, a 60 s cap;
  - `writepath.sh insert|update|upsert`: 1 run × 200 rows × 2 analyzers;
  - `copy`: 20k into 20k;
  - `build`: 20k rows;
  - `static`: a 200 kB list, 2 readers × 20 queries;
  - `vacuum` and `concurrent`: 2 writers for 30 s;
  - `gate.sh judged --smoke`: one pair of one query.

- [ ] **Step 1: Write the failing tests** (no server). All RED:
  - `test_writes.py`:
    - `test_writes_verdicts`: synthetic per-transaction records give, as computed by hand:
      - achieved, backlog and lateness, charged from the schedule;
      - at-flush and at-merge p99;
      - `g1_ratio` and `g2_p99_ms`;
      - `peak_size_abs`;
      - the footprint delta;
      - standby p99 over valid samples only.
    - `test_equal_work_stop`: writers stop at their share.
    - `test_g3_formula`: hand cases, with two partition groups and misses.
    - `test_wal_incremental`: a coverage gap is detected, and the totals reconcile.
    - `test_autovacuum_runs`: two runs of the table, one of another, one cancellation.
    - `test_standby_validity`: null and stale samples are excluded, and coverage is computed.
  - `test_writepath.py`:
    - `test_inventory_matches_engine`: reads `bitbm25/tests/analysis.rs`'s `every_tokenizer()`
      and compares it with `SHIPPED`.
    - `test_pgbench_log_p50`, `test_rows_deterministic`.
    - `test_smoke_args`: every subcommand parses `--smoke`.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_writes.py tests/test_writepath.py` → fails.
- [ ] **Step 3: Implement**, including the gate scripts.
- [ ] **Step 4: Run** → pass. Then, on the parent's go only, run every script's `--smoke` against
  `gate-wp/pg-base`.
- [ ] **Step 5: Commit** (open-search-bench) `bench: write-path measurements (equal work, lateness, WAL, footprints, standby, analyzers)`.

### Task 6 (engine): G4, cut `analyze_row`'s cost

**Files:** Modify `src/analyzed.rs`, `src/analyzer.rs` (only for borrowing token bytes),
`tests/write_path.rs`, and open-search-bench `bench/reports/write-path.md` (a G4 section).

- [ ] **Step 1: Ask the parent before measuring.**
- [ ] **Step 2: Baseline.** Install head release builds, with the shipped features, into
  `gate-wp/pg-head`.
  - **Instructions per single-row INSERT** through `bitbm25/bench/det/backend_ab.py` (I19):
    - Two independently initialized data directories from that install, `gate-wp/data-g4-off`
      (port 29710) and `data-g4-on` (29711).
    - Workload file:
      - `DROP TABLE IF EXISTS t; CREATE TABLE t (id bigint PRIMARY KEY, body text); CREATE INDEX
        t_idx ON t USING bitbm25 (body) WITH (tokenizer = '<a>', max_mutable_segment_size =
        67108864, pending_analyzed = off|on)`;
      - 200 warm-up inserts, then 2,000 single-row INSERTs with ids 1–2,000.
      - The table is recreated every repetition, so keys and pending size are identical each time,
        and no flush happens (2,200 rows, far under 16,384 rows and 64 MB).
    - Open file: the same without the 2,000 inserts.
    - Every analyzer of `SHIPPED`.
  - **Wall-clock p50** from `writepath.sh insert`, off and on, warm and cold.
  - Ledger the on ÷ off ratios. These are what G4 cuts.
- [ ] **Step 3: Profile.**
  - Use macOS `sample` on a backend running the INSERT workload.
  - The build is `cargo pgrx install --release --features "pg18 icu jieba chinese-convert
    lindera-ja lindera-ko bitbm25/prof"` (I17: the shipped features plus `prof`, which keeps hot
    functions out of line), into its own `gate-wp/pg-prof`.
  - Profile `standard`, `whitespace` and the two worst analyzers of Step 2.
- [ ] **Step 4: Cut, one change at a time.**
  - Each change must keep `analyzed_rows_build_identical_segments` passing with the shipped
    features.
  - It stays only if it takes ≥ 2% off `standard`'s instructions per INSERT, or off the worst
    analyzer's.

  Candidates, in the checks' order of expected gain:
  1. De-duplicate terms with a hash map before sorting, so only distinct terms are sorted.
  2. No per-row allocation: the `RowAnalyzer` scratch and `append`'s body buffer are reused.
  3. Borrow token bytes from the text when the analyzer emitted a slice of it.
  4. Write varints and front coding with no intermediate buffers.
- [ ] **Step 5: Stop rule.** Stop when either holds:
  - two consecutive candidates each take < 2% off both measures;
  - the profile puts ≥ 90% of the remaining on-minus-off cost inside the tokenizer and its filters
    (`for_each_token` and callees), which a reader pays today on every build.

  Ledger before and after per analyzer, cold and warm, and the stop reason. Write the report's G4
  section.
- [ ] **Step 6: Commit** (bitbm25 and open-search-bench) `engine: cheaper analyze_row (G4)`.

### Task 7: Design 1's gate: qualify configurations (nothing flips)

**Files:** open-search-bench `bench/reports/write-path.md` (Design 1), and the ledger. No default
changes here (R17).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Installs.** `gate-wp/setup.sh install base 3896a05` and `install head <piece-wp
  HEAD>`, both with the shipped features; then `setup.sh data base|head`.
- [ ] **Step 3: Configurations**, all at 4 MB with `merge_on_insert` off:
  - K0 all off ("presence");
  - K_r: `enable_pending_reuse` on;
  - K_a: `pending_analyzed` on;
  - K_ar: both.
- [ ] **Step 4: A10 instruction gate** (`gate-wp/gate.sh judged`) for each configuration:
  - judged top 10 and count × OR and AND × clean and churned, two-field and sparse → ≤ 1.005;
  - their planning → ≤ 1.005;
  - build → ≤ 1.03.
- [ ] **Step 5: Single-row and bulk rows** (`writepath.sh`), each configuration against W0, ABAB,
  5 runs:
  - INSERT p50 for every analyzer of `SHIPPED`, cold and warm: `standard` ≤ 1.5×, every other
    ≤ 3.0×, with the FTS reference beside them;
  - UPDATE and upsert p50, the same limits;
  - COPY ≥ 0.95×;
  - CREATE INDEX and REINDEX wall clock ≤ 1.03×.
- [ ] **Step 6: Write benchmark** (`writes.sh`): equal-work runs, 8 writers × 8 readers (plus 2
  count, 2 aggregate and 2 parallel readers), `fsync` off and on. Two runs per configuration, ABAB
  against W0 with reuse off and W0 with reuse on. Each configuration also runs at `fsync = off`
  with `positions = true`. Rows and limits:
  - 10-row transaction p50 (service) ≤ 1.15×;
  - achieved rows/s ≥ 1.0×, completed transactions ≥ 1.0×, backlog ≤ 1.0×, lateness p99
    ≤ 1.0×;
  - at-flush p99 and max ≤ 1.0×;
  - Generic WAL per row (combined) ≤ 1.10× (with positions ≤ 1.25×);
  - size after VACUUM ≤ 1.02×; peak ≤ 1.5× its own after-VACUUM size and ≤ 1.5× W0's;
  - autovacuum per-run median ≤ 1.0×, total seconds ≤ 1.0×, cancellations ≤ W0's, debt left
    ≤ 1.0×;
  - reader footprint delta and peak ≤ 1.5× W0's (R25);
  - reads during inserts (R11), against both W0s, for top 10, counts, aggregates and parallel top
    10: QPS ≥ 1.0×, p99 ≤ 1.0×, errors and retries ≤ W0's, count fallback rate ≤ W0's (R24);
  - mean plan time ≤ 1.0×.
- [ ] **Step 7: Standby runs** (R13), each configuration at `fsync = on` and `off`, two runs each:
  - replay-lag p99 ≤ 1.1×;
  - standby query p99 ≤ 1.1×;
  - 40001 rate ≤ W0's, with every retry exact;
  - catch-up ≤ 1.1×.
- [ ] **Step 8: Static-list and after-writes rows** (`writepath.sh static`), against both W0s: p50
  ≤ 1.0×, QPS ≥ 1.0×.
- [ ] **Step 9: Record** each configuration's verdict (R17):
  - approved iff every row passes;
  - a configuration not approved leaves the candidate set (the conservative direction);
  - record G1–G3, part counts (EXPLAIN "Pending Parts" samples) and compaction work (rows rewritten
    per row added);
  - if K0 fails a row, it is fixed before Design 2, and the parent is told.
- [ ] **Step 10:** Write the report's Design 1 section and commit (both repositories) `write path: Design 1 gate (configurations qualified)`.

---

# Design 2: bounded flushes and merges by inserters

### Task 8 (pg): No inserter queues on a lock of the AM's that a VACUUM holds

**Files:**
- Modify:
  - `pg/src/page/manifest.rs` (`structure_lock_polling`);
  - `pg/src/pending.rs` (the 4× wait);
  - `pg/src/descriptor.rs` (`extend`);
  - `pg/src/cache.rs` (`EVENT_IDS: [AtomicU32; 3]`, `structure_wait_event()`).
- Modify `pg/README.md` ("How it stores and maintains the index", line 350):
  - `lock_timeout` no longer applies;
  - the wait event;
  - the scope below.
- Create `pg/t/049_insert_waits.pl`.

**Interfaces:** the contract's `structure_lock_polling` and `structure_wait_event`.
- **Registration** (I13): `structure_lock_polling` calls `structure_wait_event()` before its first
  `ConditionalLockPage`.
  - That registers all three events through `register_events`, keeping D3's failure handling (a
    caught "too many custom wait events" is logged once and reported as `Extension`).
  - Callers hold no buffer lock and no critical section there.
- `maybe_flush`'s `structure_lock(index, over(pending, 4))` becomes a conditional take below 4×, and
  `structure_lock_polling(index, None)` at or past it.
- `extend` (descriptor.rs:892) polls too. VACUUM's own takes stay blocking.
- **Scope** (I13): the guarantee covers the AM's own locks: the structure lock, the merge lock (only
  ever tried), and the cache builder lock (D3). Heap truncation's `AccessExclusiveLock` can still
  queue an INSERT before the AM runs. The README says so, and every fixture here sets
  `vacuum_truncate = off`.

- [ ] **Step 1: Write the failing test** `t/049_insert_waits.pl`, in t/048 (c)'s form.
  - Set-up: `autovacuum_naptime = 1s`, `deadlock_timeout = 20ms`, injection points preloaded,
    `max_mutable_segment_size = 131072`, the table at `vacuum_truncate = off`.
  - (a) An autovacuum worker parks at `bitbm25-bulkdelete-after-flush`
    (`wait_for_event('autovacuum worker', ..)`). A fresh session inserts `entropy_text` rows past 4
    × 131072 bytes.
    - The first assertion is bounded so it fails at W0 within 2 s: no `canceling autovacuum task`
      in the log for 2 s. W0 logs it after 20 ms.
    - Then, polled for up to 10 s, `pg_stat_activity` shows the INSERT on `Bitbm25StructureLock`.
      The backend is fresh, so this proves registration before the first poll.
    - After the wakeup: the worker's `autovacuum_count` rises, the INSERT returns, and
      `backend_flushes()` in that session shows its flush.
  - (b) An INSERT whose row brings a new jsonb path waits in `extend` with no cancel. After the
    wakeup it returns and `index_info`'s jsonb path count is one higher. No flush is expected.
  - (c) While (a)'s INSERT polls:
    - `pg_cancel_backend` ends it with 57014 within 1 s;
    - `SET statement_timeout = '200ms'` ends it with the statement-timeout error;
    - `SET lock_timeout = '10ms'` does not end it before the wakeup.
  - (d) Task 10 adds the inserter merge's publication wait.
- [ ] **Step 2: Run** `CHECK18` (t/049) → fails ((a) logs the cancel today).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `CHECK18` and `CHECK17` → pass. Run the pending and descriptor pg suites →
  pass.
- [ ] **Step 5: Commit** `pg: inserters poll for the structure lock (no autovacuum cancel)`.

### Task 9 (pg): The merge lock, lock order, input checks in both directions, the structured plan

**Files:**
- Create `pg/src/merge.rs`: the merge lock, `plan_runs`, and `merge_run` (VACUUM's path first).
- Modify:
  - `pg/src/vacuum.rs`:
    - `bulk_delete` takes the merge lock, waiting, before the structure lock, holds it for the
      call, and raises `exclusions-refused` on a refused `ReplaceExclusions`;
    - `merge_all` takes the merge lock, waiting, and plans with `plan_runs(.., Who::Vacuum)`;
    - `merge` makes its chain writer on the first output byte, so the engine's budget check is the
      one estimate (R14), and its separate `memory_needed()` call (249) goes;
    - the comment at 131–134 is rewritten;
  - `pg/src/page/manifest.rs`: `MergeInput`, `ExclusionUpdate`, the atomic checks, a refused swap's
    claims freed as unused, `Swapped.refused`;
  - the `ReplaceSegments` callers in `pg/src/testing.rs:321` and `pg/src/page/tests.rs:130`;
  - `pg/src/lib.rs`: `mod merge;`;
  - `pg/src/testing.rs`: `test_manifest`, `test_retired`, `test_merge_run`;
  - `pg/src/write_path_tests.rs`;
  - `pg/docs/errors/exclusions-refused.md`, `ERROR_PAGES`, `docs/llms.txt`.

**Interfaces:** the contract's `manifest.rs` and `merge.rs` blocks.
```rust
// testing.rs (test builds)
fn test_manifest(index: pg_sys::Oid) -> Vec<(i64 /* chain id */, Option<i64> /* exclusion id */, i64 /* rows */, i64 /* excluded */, i64 /* bytes */, String /* pages */)>;
fn test_retired(index: pg_sys::Oid) -> Vec<(i64 /* chain id or 0 */, i64 /* horizon */, String /* pages */)>;
fn test_merge_run(index: pg_sys::Oid, inputs: Vec<i64>, stale_exclusions: bool, budget: i64) -> String; // the Outcome
```
`plan_runs`:
- **Groups:** without `partition_by`, one group of every entry. With it, `merge_groups`' grouping by
  key bounds, from mapped segments (VACUUM) or from `map_existing` (inserter, R19).
- **Per group:** `merge_plan` on entry stats, then each multi-member group split by
  `split_by_cap(bytes, cap)` into runs of two or more.
- **Rejections** carry their reason: over the cap; an input with exclusions (inserter only, so the
  run splits around it); no cache file; target count.
- **`Who::Vacuum`** keeps `merge_all`'s behaviour exactly:
  - groups of one rewrite;
  - target-count handling after skipped and successful runs;
  - all-dead runs dropped;
  - the skipped set.
- **`Who::Inserter`** uses the insert cap and selects the newest eligible run by manifest position
  across groups, not `BTreeMap` order.

Lock order everywhere: merge lock, then structure lock.
- `merge_lock` asserts this backend holds no structure lock (`HELD == 0`).
- Cleanup's flush, `Recycle` and `ReclaimInFlight` take only the structure lock, and cleanup releases
  it before `merge_all` (vacuum.rs:90–95).

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`, with `test_helpers::bulk_delete`).
  - RED:
    - `replace_segments_refuses_changed_exclusion`:
      1. Build three flushed segments.
      2. Read the `MergeInput`s of two.
      3. Exclude rows from one with `bulk_delete`.
      4. Swap the stale `ReplaceSegments` with a real claim.

      Then:
      - `Swapped.refused` is true and the manifest's segments are unchanged (`test_manifest`);
      - `test_page_accounting` shows the claim's pages free, none in flight, none unaccounted;
      - `test_retired` lists no run twice;
      - the excluded rows stay out of `test_search`.

      Counting is not asserted here: `merge_run` owns it.
    - `replace_segments_refuses_missing_input`: an input replaced by an earlier swap → refused, and
      nothing is retired twice.
    - `replace_exclusions_refuses_missing_segment` (I5's inverse race): a `ReplaceExclusions`
      naming a segment a merge replaced → refused, and the manifest is unchanged. Through
      `bulk_delete`'s path it raises `exclusions-refused`.
    - `replace_exclusions_refuses_changed_exclusion`.
    - `merge_run_counts_and_cleans`: `test_merge_run` with stale exclusions gives `Refused`.
      - `refused` +1, owned by `merge_run`.
      - One LOG line names the inputs.
      - The installed cache file is gone.
      - Page accounting is exact.
    - `merge_run_over_budget_takes_nothing`: a 1 MB budget gives `OverBudget`. `next_chain_id` is
      unchanged and nothing is in flight.
    - `plan_runs_structured`:
      - multi-range ordering picks the newest eligible run by manifest position;
      - a custom `max_merged_segment_size` cap;
      - `target_segment_count`;
      - an all-dead run;
      - an over-cap member and an excluded member, each rejected with its reason;
      - `Who::Vacuum` plans equal W0's `merge_all` choices on the same manifests (a table of
        cases).
    - `merge_lock_after_structure_lock_refused`: a test helper taking the merge lock under the
      structure lock gets the assertion's internal error.
  - Preservation:
    - `merge_all_still_merges`: segment counts as the existing vacuum tests expect, with no
      refusal.
    - The existing `vacuum_tests` and `partition_by_tests` pass.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests, `vacuum_tests`, `scale_tests`, `page::tests` and
  `partition_by_tests` on 18 and 17. Then `CHECK18` (t/010, `vacuum.spec`, `count_stale`,
  `facet_stale`) → pass.
- [ ] **Step 5: Commit** `pg: a merge lock before the structure lock, and swaps that re-check their inputs both ways`.

### Task 10 (pg): `merge_on_insert`: one capped merge per `IndexInfo`, released on interrupt, counted

**Files:**
- Modify:
  - `pg/src/options.rs`: the `merge_on_insert` reloption, its constant and NULL branch;
  - `pg/src/am.rs`: `aminsert` passes its `IndexInfo` and marks `ii_AmCache`; `aminsertcleanup` in
    the handler;
  - `pg/src/pending.rs`: `maybe_flush` returns whether it published; `FLUSHED_SEGMENTS` and
    `FLUSHED_BYTES`;
  - `pg/src/merge.rs`: `aminsertcleanup`, the inserter merge, the held region, the counters;
  - `pg/src/page/alloc.rs`: `RELEASED_OWNER`, `release`;
  - `pg/src/page/manifest.rs`: every swap publishes released claims as unused;
  - `pg/src/page/chain.rs`: `on_first_claim`;
  - `pg/src/cache.rs`: `map_existing`;
  - `pg/src/vacuum.rs`: injection point `bitbm25-cleanup-before-merge` before `merge_all`;
  - `pg/src/sql.rs`: two functions;
  - `pg/Cargo.toml` (version) and `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (R22);
  - `pg/src/testing.rs`: `test_skip_merge_lock`, `test_in_flight`;
  - `pg/t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl`, `t/049_insert_waits.pl` (d),
    `t/050_pending_records.pl` (the catalog step);
  - `pg/README.md`:
    - "Index options";
    - "How it stores and maintains the index": inserter merges, the memory bound, the counters,
      `ALTER EXTENSION .. UPDATE`;
  - `docs/llms.txt`.
- Create:
  - `pg/specs/insert_merge.spec` and `pg/expected/insert_merge.out`;
  - `pg/t/051_insert_merge.pl`, `pg/t/052_merge_bound.pl`;
  - `pg/docs/functions/backend_merges.md`, `segment_count.md`.

**Interfaces:** the contract's `merge.rs`, `alloc.rs`, `chain.rs`, `cache.rs`, `am.rs` and `sql.rs`
blocks.
```rust
// testing.rs (test builds)
fn test_skip_merge_lock(on: bool);   // this backend neither takes nor tries the merge lock (the mutation)
fn test_in_flight(index: pg_sys::Oid) -> Vec<(i64 /* owner xid */, i64 /* pages */)>;
```
`aminsertcleanup(index, info)`, step by step (§4.3; R5, R7, R14, R19):
1. Read `info->ii_AmCache` and set it to NULL first. Return unless it was set and
   `merge_on_insert(index)`.
2. `attempts += 1`. Try the merge lock (R6). If it is busy, `skipped_busy += 1` and return. No view
   has been opened.
3. Under the lock, read the metapage and manifest. Group (R19), and run `plan_runs(.., cap =
   min(4 × flush_bytes, max_merged_segment_size), .., Who::Inserter)`.
4. Add the rejected candidates to `left_over_cap`, `left_excluded` and `left_not_cached`. If no run
   is eligible, `no_run += 1` and return.
5. Map the run's inputs with `map_existing`. One missing → `left_not_cached`, `no_run += 1`, and
   return.
6. `HOLD_INTERRUPTS`. Then `merge_run(.., budget = maintenance_work_mem, Who::Inserter)`:
   - `Merge::in_schema(current schema, parts).memory(budget).scratch(dir)`, with a `stop` that
     checks the pending flags;
   - output through a writer that makes its chain writer (and chain id) on the first byte, checks
     the flags on every write, and tees the cache draft;
   - the draft finished, then WAL flushed;
   - `structure_lock_polling(index, Some(&pending))` (R4), with the wait summed into
     `publish_wait_us`;
   - install, the flag check, `ReplaceSegments` with the inputs' `MergeInput`s, and the outcome.
7. Count the outcome: `merges`, `over_budget`, `refused` (with the LOG line), or `interrupted`
   (after abandoning, R7).
8. `RESUME_INTERRUPTS`, then `CHECK_FOR_INTERRUPTS`.

Injection points: R7's six for the inserter merge. VACUUM's merges keep theirs
(`bitbm25-merge-after-write`, `-before-swap`, `-locked`, `-installed`, `-after-swap`). The new
`bitbm25-insert-merge-after-swap` is used only by t/010.

- [ ] **Step 1: Write the failing tests.**
  - pg tests (`write_path_tests.rs`; `max_mutable_segment_size = 131072`, `merge_on_insert = true`
    unless said). RED:
    - `insert_merge_once_per_statement`: one `INSERT .. SELECT` of 40,000 `entropy_text` rows.
      `backend_flushes()` rises ≥ 2; `attempts` and `merges` rise by exactly 1. Reference-exact.
    - `insert_merge_scores_bit_equal` (C1):
      - Set-up: two indexes on one table, `merge_on_insert` true and false.
      - The rows later deleted have a deliberately different term distribution: long documents
        repeating `zz` and `yy`.
      - They are deleted, and `test_helpers::bulk_delete` excludes them in both indexes, with
        `dead_percent_threshold` high so no rewrite drops them.
      - Then flushing statements. The first index merges (`merges` ≥ 1). The excluded segment's
        chain id survives there, with its exclusion: it is never an input, and `left_excluded`
        ≥ 1.
      - `twin_bits` over 20 queries is equal after every statement.
      - The same after a `DO` block whose flushing INSERT merged and then raised (subtransaction
        rollback; the swap survives).
    - `insert_merge_respects_cap`:
      - The 2 MB segment has few long rows; the later flushes have many short ones. So
        `merge_plan`'s tail group contains the 2 MB segment.
      - It is never an input (its chain id survives), and `left_over_cap` ≥ 1.
    - `insert_merge_off`: the option off → `attempts` stays 0 across flushes.
    - `no_flush_no_merge`: a statement that doesn't flush → `attempts` unchanged.
    - `caught_error_no_merge` (I1; replaces the first draft's defect test). In a `DO` block, an
      INSERT flushes, then fails on a later row inside `BEGIN .. EXCEPTION`: `attempts` unchanged.
      The next non-flushing INSERT: `attempts` still unchanged.
    - `nested_statement_scope` (I1): a row trigger on table `a` inserts into `b` (bitbm25), with
      flushing rows.
      - A non-flushing `INSERT INTO b` whose trigger cascade runs a flushing nested INSERT into
        `b` gives exactly one attempt, from the nested statement's own `IndexInfo`.
      - The outer statement makes none.
    - `two_indexes_one_statement`: two bitbm25 indexes on a table; one flushing statement →
      `attempts` += 2, one per index.
    - `routed_partitions`: a partitioned table of three partitions, each with its own index. An
      `INSERT .. SELECT` that flushes two of them → `attempts` += 2.
    - `copy_one_merge`: `COPY .. FROM PROGRAM 'seq 1 40000'` into a one-text-column table:
      `backend_flushes` ≥ 2, `attempts` = 1.
    - `over_budget_left`: `SET maintenance_work_mem = '1MB'` gives `over_budget` 1.
      `next_chain_id` is unchanged, and `test_in_flight` shows no record of this transaction.
    - `not_cached_left`: an input's cache file is removed (`cache::remove`). That gives
      `left_not_cached` ≥ 1, the cache file count is unchanged (nothing was built), and the next
      VACUUM merges the run.
    - `counters_invariant`: after the tests above in one session, `attempts` equals the sum of the
      six outcomes.
    - `segment_count_reads_manifest`: equals `index_info`'s `segments.count` through flushes and
      merges.
    - `merge_option_default_without_reloptions` (C5): `merge_on_insert()` equals
      `MERGE_ON_INSERT_DEFAULT` on an index with no `WITH`.
    - The scheduler bound (C7, R18), each asserting the peak segment count ≤ `g3_formula` from the
      counters (F from `flushed_bytes`, M from the outcomes). Each also asserts the growth the
      formula predicts, which shows the bound is not constant:
      - `bound_copy_many_flushes`: a COPY of 19 flushes and one merge;
      - `bound_partitioned`: `partition_by` with 8 ranges, several segments per flush;
      - `bound_small_cap`: `max_merged_segment_size` below 2 × the flush unit, so no merge;
      - `bound_target_count`: `target_segment_count` stops merging;
      - `bound_row_trigger`: 16,384-row flushes far under the byte unit.
  - `insert_merge.spec`, the four §7 lock cases. The inserter's session uses
    `injection_points_set_local`; the table has `vacuum_truncate = off`.
    1. **`ambulkdelete` and `merge_all` wait behind an inserter merge.**
       - s1's flushing INSERT parks at `bitbm25-insert-merge-assembly`, holding the merge lock.
       - s2's `VACUUM` blocks: `pg_locks` shows it waiting on the page lock at block 4294967295.
       - s3 wakes s1. s1's swap lands, then s2 finishes. `verify` passes.
    2. **Inserters skip while VACUUM holds the merge lock.** s2's `VACUUM` parks at
       `bitbm25-merge-before-swap` inside `merge_all`. s1's flushing INSERT returns at once, with
       `skipped_busy = 1`.
    3. **A COPY that flushes many times does one merge**: `attempts = 1`, `merges = 1`.
    4. **An inserter merge raced against an `ambulkdelete` whose rows it covers** (I3's schedule):
       - The deletion of rows in segment S1 commits before s1 starts.
       - `test_manifest` shows S1 and S2 as the only unexcluded segments under the cap, so the
         run's inputs.
       - s1 parks at `-assembly`. s2's VACUUM blocks on the merge lock.
       - s1 wakes and swaps: S1 is gone. s2's bulk delete excludes from the merged output
         (`test_manifest` shows its exclusion).
       - `test_search` returns none of the deleted TIDs.
  - `t/051_insert_merge.pl`:
    - (a) **Interrupts at each stage** (I2, R7). For each of R7's six points × {`pg_cancel_backend`,
      `statement_timeout = '300ms'`}, the session runs `BEGIN; SELECT pg_current_xact_id();
      <flushing INSERT>`.
      - At `-assembly`: `test_in_flight` has no record of that xid. At `-after-claim` and `-copy`:
        at least one. From `-installed` on, the output's cache file exists.
      - Send the interrupt, wake, and check:
        - the error is 57014, or the statement-timeout error;
        - `test_in_flight` has no record of that xid;
        - after a flushing INSERT in another session (a swap, with no VACUUM), no
          `RELEASED_OWNER` record remains, the claim's pages are free (`test_page_accounting`'s
          free count rose by them), and none is unaccounted;
        - the abandoned output's cache file doesn't exist;
        - the segments are the earlier ones plus the statement's flush, which survived;
        - `verify` passes.
      - Then the next flushing statement merges the run.
    - (b) **Top-level abort** (R5): a statement that flushes, then errors on a later row, makes no
      attempt. The next transaction's non-flushing INSERT makes none either.
    - (c) **A swap survives its transaction** (§4.3, C1):
      - Two indexes, `merge_on_insert` true and false. `BEGIN; <flushing INSERT>; ROLLBACK`.
      - The merge stays (`segment_count`), `verify` passes, `test_reference_check` is `ok`, and
        `twin_bits` is equal.
    - (d) **Counters are per backend.** A session that merged reports `merges` ≥ 1 before it
      disconnects. A new session reports zeros.
    - (e) **The mutation** (§7; I3's schedule), with `test_skip_merge_lock(true)` in s1 and s2 and a
      one-page table:
      1. The deletion of rows in S1 commits before s1 starts, and their TIDs are recorded.
      2. s1 parks at `-assembly`.
      3. s2's VACUUM publishes an exclusion on S1 (`test_manifest` shows the change), then parks at
         `bitbm25-cleanup-before-merge`, after its heap pass.
      4. A replacement row with a distinguishable body takes a deleted row's TID (asserted by
         `ctid`).
      5. s1 wakes. Its swap is refused:
         - the LOG line names S1 and the exclusion change;
         - `refused` = 1 in s1's session;
         - the manifest is unchanged but for S1's new exclusion;
         - page accounting is exact, with the claims released;
         - the output's cache file doesn't exist.
      6. `test_search` for the deleted rows' term returns none of their TIDs, the reused one
         included. `verify` passes.
    - (f) **The inverse race** (I5), with locks skipped:
      1. s2's VACUUM parks at `bitbm25-bulkdelete-before-swap`.
      2. s1's merge of S1 and S2 swaps.
      3. s2 wakes, and its VACUUM fails with `exclusions-refused`.
      4. A normal VACUUM then excludes the deleted rows from the merged output. They never return
         (`test_search`), and `verify` passes.
    - (g) **A held old snapshot** (I7):
      1. Session A, in REPEATABLE READ, reads through the index and is paused at
         `bitbm25-chain-after-first-page` on an input chain.
      2. An inserter merge swaps. VACUUM runs. The inputs' exact pages (`test_manifest` before) are
         in `test_retired`, not free.
      3. A wakes and answers exactly. It commits.
      4. VACUUM frees exactly those pages. Later inserts reuse some (they appear in new chains),
         and the answers stay exact.
    - (h) **Three indexes merging at once** (R14):
      - Three sessions, each inserting into its own table, park at `-assembly`. `pg_locks` shows
        three granted page locks at block 4294967295.
      - All wake, and all three swap. `verify` passes on each.
  - `t/052_merge_bound.pl` (C7, R18): eight concurrent inserters (merges skipped busy), a
    `partition_by` index of 8 ranges, and a 1 MB `max_merged_segment_size`.
    - The segment count, sampled, stays ≤ `g3_formula` with the measured F and M.
    - After four times the flushes the count has grown as the F term predicts, which documents
      that B has no constant bound.
  - `t/049` (d): **the publication wait** (R4).
    1. s1 parks at `-before-lock`.
    2. An autovacuum worker's cleanup flush parks at `bitbm25-flush-after-write`, holding the
       structure lock and not the merge lock.
    3. s1 wakes: `pg_stat_activity` shows `Bitbm25StructureLock`.
    4. After 300 ms, no cancel is logged.
    5. The worker wakes, and s1 publishes. `publish_wait_ms` > 0.

    Then the same with `pg_cancel_backend` during the wait: the merge is abandoned, with its claims
    released as in (a).
  - `t/010_crash.pl` rows (§7; I7):
    - Points `bitbm25-insert-merge-after-claim`, `-before-publish` and
      `bitbm25-insert-merge-after-swap`, each durable and at once.
    - Each under `stop('immediate')`, and separately with the inserting backend killed (`kill
      'KILL'` on its pid, then waiting for the postmaster's crash restart).
    - Before: `merge_on_insert = true`, two flushing inserts, and `test_manifest` and
      `test_retired` captured: the run's input chain ids and page sets.
    - After recovery:
      - before-swap points: the inputs are present and the output absent. The claim is on record
        if durable, and VACUUM frees it.
      - durable `-after-swap` (another transaction's commit makes the swap's WAL durable): the
        output is present, the inputs gone, and their exact pages in `test_retired`, not free,
        until the first VACUUM after restart.
      - at once `-after-swap`: either complete state is accepted (inputs present and no output,
        or the output present and the inputs retired). A partial state fails the test.
    - The loop's checks stay: exact (`test_reference_check`), `verify`, VACUUM, every page
      accounted for.
  - `t/020_replica.pl` (§7 standby; I6), on an index with `merge_on_insert = true`:
    - An inserter merge on the primary while a standby query is paused mid-chain on an input.
      Then the primary's VACUUM recycles and new inserts reuse the pages.
      - With `hot_standby_feedback = on`: the standby answer is exact.
      - With it off: 40001, and the retry is exact.
    - An analyzed overflow record read on the standby: exact.
    - A parallel query on the standby with one claimant paused at
      `bitbm25-chain-after-first-page`, while the primary merges and recycles: exact, or 40001
      and an exact retry.
    - Counts and aggregates on the standby overtaken by an inserter merge: exact or 40001, and the
      retry exact.
  - `t/042_concurrently.pl` (Review Focus 6): its CIC and REINDEX CONCURRENTLY cases run a second
    time with `merge_on_insert = true`, `max_mutable_segment_size = 131072` and concurrent flushing
    inserters.
    - `validate_index`'s own `IndexInfo` merges at most once.
    - ID digests match, `test_reference_check` is `ok` at the end, and `verify` passes.
  - `t/050` (a) gains the catalog step: after the binary swap, `ALTER EXTENSION pg_bitbm25 UPDATE`,
    then `backend_merges()` and `segment_count()` answer.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.** Check whether `cargo pgrx install` copies `sql/` upgrade scripts, and
  ledger the answer (R22).
- [ ] **Step 4: Run** every pg suite on 18 and 17, `CHECK18` and `CHECK17`, and
  `every_function_has_page` → pass.
- [ ] **Step 5: Commit** `pg: merge_on_insert: one capped merge per IndexInfo, released on interrupt, counted`.

### Task 11: Design 2's gate: candidates, the threshold, decisions, flips, confirmation, README

**Files:**
- Modify `pg/src/options.rs` (the default constants: `merge_on_insert`, `pending_analyzed`,
  `max_mutable_segment_size`) and `pg/src/scale.rs` (`ENABLE_PENDING_REUSE`'s default), with the
  tests that assert them, each named in the ledger.
- Modify `pg/README.md`:
  - "Index options";
  - "Feature cost and switches";
  - TIN's `tin.index_maintenance_mode` mapping;
  - the upgrade note;
  - `lock_timeout` and the scope (Task 8);
  - the memory bound (R14);
  - G3's verdict.
- Modify `docs/llms.txt` and open-search-bench `bench/reports/write-path.md` (Design 2).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Install** head (Task 10) with the shipped features. W0's install stays.
- [ ] **Step 3: Threshold sweep** (R10): the "favour searches" configuration K_s(t) (all three
  switches on) and K_m(t) (reuse and `merge_on_insert` on, `pending_analyzed` off).
  - Each at t ∈ {1, 2, 4, 8} MB, with equal-work write runs at `fsync` off and on, one run each.
  - R10 names the candidate t*. Then t* and the next larger size get two more runs each, ABAB with
    both W0s.
- [ ] **Step 4: Every applicable row for every configuration considered for shipping** (R17), on
  this binary: K0, K_r and K_ar (re-measured: the code changed since Task 7), K_m(t*) and
  K_s(t*). The rows:
  - Task 7's Steps 4–8;
  - Generic WAL ≤ 1.5× with `merge_on_insert`;
  - at-merge p99 and max ≤ W0's at-flush p99 and max;
  - manual `VACUUM` during writes ≤ 1.0×, with its merge-lock wait p99 ≤ head's at-merge p99 (one
    capped merge);
  - CIC and REINDEX CONCURRENTLY during writes ≤ 1.0×;
  - segment count right after a 200k-row COPY ≤ 1.0× W0's, and autovacuum's time to clear it
    ≤ 1.0×;
  - the partitioned write benchmark (8 ranges): Task 7's write rows;
  - 8 writers on 8 separate indexes: each writer's footprint peak ≤ W0's + `maintenance_work_mem`,
    and their sum ≤ W0's + 8 × `maintenance_work_mem` (R14);
  - standby rows at both fsync settings;
  - A10 instruction rows.
- [ ] **Step 5: Goals and profiles.**
  - G1–G3 for each candidate at both fsync settings. G3 per R18: `g3_formula` against the measured
    peaks on adversarial workloads (COPY of many flushes; 32 inserters; partitioned; a 1 MB cap),
    reported unmet as a hard bound.
  - A `sample` profile of two readers during K_s(t*)'s write phase, for Task 12: the share in part
    building and compaction.
- [ ] **Step 6: Decide** (R9, R10, R17).
  - A configuration is approved iff every applicable row passes. Missing, failed or inconclusive
    means not approved.
  - K0 not approved → stop. Shipping is blocked, and the parent takes it to the owner.
  - The threshold is t* by R10, else W0's 4 MB.
  - The candidates, most-on first: K_s(t*), K_m(t*), K_ar, K_r, K0.
  - The shipped configuration is the first approved one in which **no cost remains** in a row that
    `pending_analyzed` or `merge_on_insert` carries (§6). Every such row's ratio must be ≤ 1.0×
    beyond noise: single-row INSERT, UPDATE and upsert p50 (cold and warm, any analyzer), WAL,
    at-merge latency, and footprint.
  - If an approved configuration with either option on still shows such a cost, those options stay
    off in the registered defaults. The parent brings both columns' numbers to the owner.
  - `enable_pending_reuse` is not part of the trade (§6). It is on iff the shipped configuration
    includes it.
- [ ] **Step 7: Flip** the default constants chosen (registration and NULL branches read the same
  ones), and update the tests that assert them. Build the final binary, and install it.
- [ ] **Step 8: Confirm** (C5) on the final binary.
  - Every row of the shipped configuration runs twice: with indexes created with every option
    explicit, and with none (`rd_options` NULL).
  - That includes the A10 rows at the defaults and the standby rows at both fsync settings.
  - On any missing, failed or inconclusive row, step down to the next approved candidate, revert
    the flip, rebuild, and confirm again. If K0 fails, stop.
- [ ] **Step 9: Owner flip, if chosen later.** If the owner picks the other column, flip its
  constants, rebuild, and run Step 8 for it.
- [ ] **Step 10:** Run t/050 with `BITBM25_PREV_INSTALL` on the final code (R3).
- [ ] **Step 11: README.**
  - **The table "Favour searches | Favour single-row inserts"**, with both columns' confirmed
    numbers:
    - absolute times and ratios;
    - reads during inserts ÷ reads alone;
    - insert p50, and p99 (service and schedule-charged);
    - single-row INSERT p50 for `standard`, with the FTS reference, and the worst analyzer, cold
      and warm;
    - G3's measured counts against the formula;
    - WAL per row.

    The actual default combination is stated beside it.
  - **The TIN mapping:** `background` and `foreground` → `merge_on_insert = on`, `manual` → off.
    VACUUM merges in every mode.
  - **The upgrade note:** upgrade standbys before the primary, then run `ALTER EXTENSION
    pg_bitbm25 UPDATE`.
  - Any missed goal, with its number. G3's verdict.
- [ ] **Step 12: Whole-plan review.** A fresh reviewer checks the diff against §§4–7. Fix blocking
  findings; every suite stays green on 18 and 17.
- [ ] **Step 13:** Ledger every ratio and decision, write the report's Design 2 section, and commit
  (both repositories) `write path: Design 2 gate, confirmed defaults, README`. Merge only on the
  parent's go.

### Task 12: The follow-on designs' inputs (§8 step 8; nothing implemented)

**Files:** Create `.superpowers/sdd/2026-12-14-write-path/follow-on-inputs.md` on `piece-wp`.

- [ ] **Step 1:** For each §8 follow-on, record the trigger the spec names, the gate numbers that
  bear on it, and whether the trigger is met.
  - **Design 1 option c**, if parts leave reader overhead above noise. Inputs:
    - G1's ratio at the shipped defaults and in the "favour searches" column;
    - the reader profile's share in part building and compaction (Task 11, Step 5);
    - part counts, average and peak (EXPLAIN "Pending Parts" samples);
    - compaction work per row added;
    - query p99 during writes ÷ reads alone.
  - **Design 2 option A**, if B's insert p99 sits above a few ms, and for G3 (R18). Inputs, per
    fsync setting:
    - insert p99, service and schedule-charged;
    - at-flush and at-merge p99 and max;
    - the share of p99 transactions that flushed or merged (per-transaction attribution);
    - the flush p50;
    - G3's measured counts against `g3_formula`, and M's share.
  - **A shared pending tail through `GetNamedDSMSegment`**, if reader CPU at 8 readers still
    matters. Input: reader CPU spent building parts, summed over the 8 readers, against the checks'
    0.5–1.35-core estimate.
  - **A merged read view in the cache**, if G3's bound still costs reads. Inputs:
    - peak segment counts;
    - reads during inserts against the segment count;
    - the reader profile's per-segment share.
- [ ] **Step 2:** Add each missed goal (R9) with the stage it points to, G3 included. Add the owner's
  pending default choice, if any. Add the order the numbers suggest, as the author's call for the
  owner to approve; each stage needs its own spec.
- [ ] **Step 3: Commit** `write path: inputs for the follow-on designs`.

---

## Spec coverage (self-review)

| Spec | Task |
|---|---|
| Direction: work is no reason to stop; no regression; Postgres mechanisms | Global Constraints; R9, R11, R17; T12 |
| §2 G1–G4 | T7, T11 (R9, R18); T6 |
| §4.1 records: build-time analyzers from `engine_schema_of`; head and CRC; body fields; empty vs NULL; covered and impure as today; jsonb rule | T2 (`with_row_analyzer`, `PendingRow`), T1 (layout, R21) |
| §4.1 format hook; mixed lists; no REINDEX; no `layout_version` bump | T2 (R15: the flag in the paths field, with the code's evidence) |
| §4.1 old binary fails loudly; upgrade note | T2 (t/050 (c), R3, R15), T10 (catalog step, R22), T11 (README) |
| §4.1 engine API and the property test | T1 (R1, R2) |
| §4.1 standbys read the primary's terms; `p.bytes` | T2 (t/050 (b)) |
| §4.2 parts keyed by position; new part per tail; compaction with `Merge`; after a flush; wrap-safe positions | T3 (R16), T4 (R2, R20) |
| §4.2 exact statistics; the parallel leader ships parts; larger lists built by claimants | T3 (reference), T4 (contract) |
| §4.2 the switch: off keeps endpoint reuse; a static list built once per backend | T3 (`static_list_built_once`), T4, T7 |
| §4.3 flush unit; the threshold from {1, 2, 4, 8} MB | T11 (R10) |
| §4.3 the 4× wait and `extend` poll; wait event; cancel and `statement_timeout`; no `lock_timeout`; README | T8 (I13 scope), R4 |
| §4.3 one capped merge per `IndexInfo` in `aminsertcleanup`; `ii_AmCache`; plan per range; the insert cap; newest run; try-lock | T10 (R5, R14, R19), T9 (`plan_runs`) |
| §4.3 never an input with exclusions; VACUUM alone changes statistics | T9 (`plan_runs` rejections), T10 (`insert_merge_scores_bit_equal`, t/051 (c)) |
| §4.3 lock order; `ambulkdelete` and `merge_all` take the merge lock; input check | T9 (R6, R8) |
| §4.3 what VACUUM still does; retire-then-recycle | T9, T10 (t/051 (g), t/010) |
| §4.3 the bound for this scheduler, adversarial workloads, G3 unmet where no hard bound | R18; T10 (bound tests, t/052), T11 |
| §4.3 interrupts: abandon, release the claim, then service; other errors raise; swap survives abort | T10 (R7; t/051 (a)–(c)) |
| §4.3 counters; segment count function; the benchmark reads counters | T10, T5 |
| §5 every row; the added matched gates with limits; equal committed work | T7, T11; Gate protocol; R11, R24, R25 |
| §5 goals as gates; the one trade | T7, T11 (R9) |
| §6 switches; no assumed default; README table; TIN mapping | T2, T4, T10, T11 (R17); Open for the owner |
| §7 exactness: property test; n parts against an independent reference with `to_bits`; scores before and after an inserter merge incl. rollback; mixed lists; jsonb; `partition_by` | T1; T3, T4; T10; T2 |
| §7 crash | T10 (t/010) |
| §7 interrupts | T10 (t/051 (a)) |
| §7 locks: four cases and the mutation | T10 (`insert_merge.spec`; t/051 (e), (f)) |
| §7 no autovacuum cancel | T8 (t/049), T10 (t/049 (d)) |
| §7 upgrade | T2, T10 (t/050 (a), (c)) |
| §7 standby | T2 (t/050 (b)), T10 (t/020) |
| §8 order 1–7 | T1, T2, T3–T4, T7, T8–T10, T11, T6 (R12) |
| §8 step 8, inputs only | T12 |
| §10 calls | "Calls left to the builder" |

## Review findings, where each is fixed

| Finding | Where |
|---|---|
| C1 inserter merges change statistics | §4.3 rule in `plan_runs` (T9); twin-index bit tests incl. rollback (T10, t/051 (c)) |
| C2 parallel claims | T4's contract and `parallel_parts_*` tests |
| C3 endpoint reuse with reuse off | T3 (kept in both modes; `static_list_built_once`); T7 static-list row |
| C4 ordinal precondition | R16; T3 and T4 wrap and idle-reader tests with a real tail page |
| C5 configuration approval; NULL `rd_options` | R17; T7, T11 Steps 4–8; `option_defaults_without_reloptions` |
| C6 slower writers | Gate protocol (equal work, lateness, backlog); T5; T7 and T11 throughput rows |
| C7 segment bound | R18; T10 bound tests and t/052; T11 Step 5 |
| C8 bit 30 ambiguity; downgrade allocation | R15; `head_fixtures`; `read_chain` bound; t/050 (c) |
| I1 statement ownership | R5; T10 scope tests |
| I2 claims before allocation | R7; t/051 (a) at six points |
| I3 mutation schedule | T10 spec case 4 and t/051 (e) |
| I4 planning before the lock | R19; T10 steps 2–5; `not_cached_left` |
| I5 inverse race, counting, claim disposal | R8; T9 tests; t/051 (f) |
| I6 standby conflicts | T10 t/020 cases; T7 and T11 standby rows |
| I7 crash page identity, killed backend | T10 t/010 rows; t/051 (g) |
| I8 interfaces that don't compile together | "Interface contract"; T0 Step 3; T1 and T2 files |
| I9 record validation | R21; T1 refusals; `malformed_records_refused` |
| I10 bit-exact oracle | "Exactness"; `test_reference_check`, `twin_bits` |
| I11 part count bound | R20; `parts_descending_batches`, `parts_irregular_batches` |
| I12 structured plan | T9 `plan_runs`, `plan_runs_structured`; T10 counters |
| I13 wait-event registration, scope | T8; t/049 (d) in T10 |
| I14 upgrade installs, catalog, reloption | R3, R22; t/050 (a), (c) |
| I15 RED vs preservation; helpers; entropy | "Test kinds", "Shared test helpers"; each task's Step 1 |
| I16 measurements | T5 (WAL, footprints R25, autovacuum totals, standby validity, symmetric sampling, absolute peak, per-transaction attribution) |
| I17 every tokenizer; profile build | T5 `analyzers.SHIPPED`; T6 Steps 2–3; T7 Step 5 |
| I18 other regressions | T7 and T11 added rows with explicit limits; R24 |
| I19 commands | "Environment" (config rewrite, `CHECK18`/`CHECK17`); T6 Step 2; T5 smoke definitions |
