# Write path (analyze at insert, read only what's new, merge in bounded steps) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** steady inserts stop costing searches.
- Inserters store each row already analyzed.
- Readers build only the records that are new since they last looked, as parts that compact in
  memory.
- Inserters do one bounded flush and, once per `IndexInfo`, at most one capped merge of segments
  with no exclusions.
- No inserter queues on a lock of the AM's that a VACUUM holds.

Every new behaviour is behind a switch registered off. The gate judges whole tuples
(`pending_analyzed`, `enable_pending_reuse`, `merge_on_insert`, threshold), never single switches.
No default is assumed for the two options that carry the insert trade: a cost that remains goes to
the owner with both columns measured.

**Revision 3.** This revision answers round 2 of the adversarial review
(`/Volumes/ExternalData/esd-logs/write-path-plan-codex-review-2.md`) under the parent's grading,
against spec 46206c7. Round 1's fixes that round 2 credited (C3, C6, C8, I1, I11, I13) are kept. The
table at the end maps every round-2 finding to what changed.

**Architecture:**
- *Engine (`src/`).*
  - A new `analyzed.rs` holds:
    - `AnalyzedField`;
    - `RowAnalyzer::analyze_row`, which shares `field_tokens` with `add_row`;
    - the analyzed section's encoding;
    - `decode_analyzed`, which validates a section completely (R21).
  - It adds `Builder::add_analyzed`, `Merge::finish` (extracted from `Merge::write_to`'s in-memory
    path) and a public `Segment::write_to`.
  - `Merge::memory_needed` and the budget check use the output schema and every live buffer, and
    the estimate stops on interrupt (R14).
  - A property test proves segments built by `add_row` and by `add_analyzed` equal byte for byte.
    A counting-allocator test proves a merge's peak heap stays within `memory_needed`.
  - Segment format, scoring and planner are untouched.
- *Extension (`pg/`).*
  - **Records.**
    - `pending.rs` flags a pre-analyzed record in bit 31 of the entry head's `paths` field (§4.1).
    - A record's columns are counted from its own path prefix, sub-columns included (§4.1).
    - The encoded-record limit is enforced while encoding. `read_chain` allocates only as it walks.
    - The `pending_analyzed` reloption chooses the kind.
  - **One descriptor per build.** Every pending build decodes under the descriptor its view
    captured (§4.1). This also fixes W0's serial race.
  - **Positions.** A backend's pending cache is trusted only while (generations since its last
    validation + 1) × the index's recorded block count stays under 2^31 (R16). This holds whatever
    binary wrote the list, so there is no cap and no writer assumption.
  - **Parts.**
    - `view.rs` keeps W0's unchanged-endpoint reuse in both modes.
    - With `bitbm25.enable_pending_reuse`, it adds per-backend parts:
      - a pure planner returns the parts to drop and keep and the ranges to read;
      - the engine's `merge_plan`, on the parts' actual row counts, picks what to compact (R20).
    - Each part caches its row count and serialized length.
    - `scan/exec/parallel.rs` ships the leader's parts under a complete claim contract. Counts are
      kept in the DSM's existing counters.
  - **Merging.**
    - A new `merge.rs` holds:
      - the merge lock;
      - candidate generation shared with VACUUM;
      - the inserter's eligibility and execution;
      - the merge-and-swap body.
    - The inserter merge runs in `aminsertcleanup`, scoped by `IndexInfo.ii_AmCache` (R5). It
      never takes an input with exclusions.
    - Its memory and scratch are budgeted from the output schema, and it is refused before any
      chain ID or claim (R14).
    - On interrupt, its chain writer is abandoned and exactly that writer's pages are released
      (R7).
    - Its counters are read by `bitbm25.backend_merges()`.
  - **Locks.**
    - `page/manifest.rs` gets a polling structure-lock take.
    - `ReplaceSegments` and `ReplaceExclusions` re-check their inputs, atomically and in both race
      directions (R8).
- *open-search-bench.*
  - `bench/writes.py` runs equal-work write phases. It records:
    - schedule lateness and per-transaction counter deltas;
    - the index's own WAL, from WAL block references (XLOG full-page images plus Generic records),
      with all-resource-manager totals beside it;
    - reader CPU and memory;
    - autovacuum debt, captured before any manual cleanup;
    - the standby, with validity rules.
  - `bench/writepath.py` measures:
    - single-row INSERT, UPDATE and upsert for every shipped tokenizer, steady state and first use;
    - COPY and its debt, and builds;
    - static-list reads;
    - maintenance waits, timed directly;
    - concurrent writers.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates.
- The engine tests use their own xorshift generator, as `tests/query_shape.rs` does: no proptest.
  The allocator test uses a `#[global_allocator]` wrapper in its own test binary.
- Python 3.12 runs through `uv run`.
- TAP tests are Perl. Isolation specs run through `pg/check.sh`.

**Spec:** `docs/superpowers/specs/2026-12-12-write-path-design.md` (46206c7, `specs-wave34`).
- It is the authority, and "Your direction" governs every call. Where a ruling here and the spec
  disagree, the spec wins.
- Read it whole before any task. § numbers below are its sections.
- Evidence: open-search-bench `research/fts/write-path-techniques.md` and `write-path-checks.md`
  (main worktree, untracked), and `.superpowers/sdd/2026-12-04-execution-scale/d3.md` in bitbm25.
- Where the code and the spec differ in names, the code wins (see "Interfaces verified").

## Global Constraints

- **Branches and worktrees.**
  - bitbm25: `piece-wp`, cut from `piece-es-d` at `3896a05` ("W0"), in
    `/Volumes/ExternalData/repos/bitbm25-wp`
    (`git -C /Volumes/ExternalData/repos/bitbm25 worktree add -b piece-wp /Volumes/ExternalData/repos/bitbm25-wp 3896a05`).
  - open-search-bench: `wp-bench`, cut from `es-bench`'s tip (`0d63f16` when this plan was
    written), in `/Volumes/ExternalData/repos/open-search-bench-wp`.
  - Never commit to `main`, `es-bench` or `piece-es-d`, and never push. Merges happen only on the
    parent's go.
- **Environment.** Every command line starts with
  `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5;`
  (tool calls keep no shell state).
  - `pgrx-wp` is an APFS clone (`/bin/cp -cR`) of a pgrx home that no session uses (ask the parent
    which). The clone's `config.toml` still names the source home's `pg_config` paths, so it is
    rewritten whole:
    - `base_port = 29700` and `base_testing_port = 33700`;
    - `[configs]` `pg17` and `pg18` set to
      `/Volumes/ExternalData/XDG/pgrx-wp/17.12/pgrx-install/bin/pg_config` and
      `.../18.7/pgrx-install/bin/pg_config`.
  - Before the first install, check and ledger:
    - `cargo pgrx info pg-config pg18` prints the clone's path;
    - that `pg_config`'s `--bindir`, `--pkglibdir` and `--sharedir` lie inside `pgrx-wp`;
    - no `postmaster.pid` exists under `pgrx-wp`.
  - pgrx servers listen on 29717/29718, its tests on 33717/33718.
  - **Check commands.** `check.sh`'s port fallback is `288$v`, so every run names its port. These
    two names are used everywhere below:
    - `CHECK18` = `cd pg && PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18`;
    - `CHECK17` = the same with `PGPORT=29717 ./check.sh 17`.
  - Every `cargo pgrx install` runs from a `pg/` package directory (`gate-wp/src/pg`,
    `bitbm25-wp/pg`), never from a repository root.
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
  - Test tables stay at or below 50k rows, except the wide-schema memory test (Task 9), which needs
    about 300 MB at its largest setting and runs alone.
  - Gates and benchmarks run only on the parent's go (see "Gate protocol").
- **Test boundaries** (I15). Each test says which of three kinds it is.
  - **Rust pg tests** (`#[pg_test]`, `cfg(any(test, feature = "pg_test"))`):
    - each runs inside one transaction, so no `VACUUM`, no committed concurrency and no top-level
      abort;
    - flushes go through `pending::flush_all` under `structure_lock`, cleanup through
      `test_helpers::cleanup(index)`, and bulk deletes through
      `test_helpers::bulk_delete(index, dead)`;
    - `aminsertcleanup` runs at every SPI statement's end with that statement's own `IndexInfo`;
    - a `DO` block with `EXCEPTION` gives a subtransaction rollback.
  - **TAP** (`t/*.pl`) and **isolation specs** (`pg/specs`). The extension is installed with
    `injection_points`, so they call the SQL test functions in `testing.rs` (compiled under
    `cfg(any(feature = "pg_test", feature = "injection_points"))`, lib.rs:82). They never call Rust
    helpers. Anything needing VACUUM proper, autovacuum, a crash, a standby, a top-level abort or
    two sessions goes here.
  - **SQL test functions** shared by both kinds live in `testing.rs`:
    - `test_entropy_text(seed int, bytes int) -> text`;
    - `test_search_bits(index oid, query text, k int) -> text`;
    - `test_twin_bits(a oid, b oid, queries text[]) -> text`;
    - `test_reference_check(index oid, query text) -> text`.

    Rust helpers in `test_helpers.rs` wrap them.
- **Test commands.**
  - Engine: `cargo test --test write_path --test merge_memory`. Once per engine task, also
    `cargo test --test write_path --features icu,jieba,chinese-convert,lindera-ja,lindera-ko` (the
    shipped set: every analysis feature except `lindera-zh`).
  - Extension: `cd pg && cargo pgrx test pg18 <name>`, then `pg17`.
  - TAP and isolation: `CHECK18`, then `CHECK17`.
  - Python: `uv run --quiet pytest tests/<file>`.
- **Test kinds** (I15).
  - Each Step 1 lists **RED** tests, each naming the assertion that fails before the step's code.
  - It lists **preservation** tests apart. They pass at W0 too, and each has a positive control in
    the same test: the same check with the behaviour switched on, which must change the observed
    value.
  - A counter is tested only in or after the task that adds it.
  - Fixtures that inspect raw record text pin `pending_analyzed = false` in their `WITH`.
  - Fixtures that need a flush or an overflow use `test_entropy_text`. They assert the record kind
    and size, and that the injection point they wait for was reached.
  - Task 11 audits every existing size-dependent fixture before any default changes (t/009:16–25,
    t/047:40 and 126, t/048:68 and 204, `pending_tests.rs`, `pending2_tests.rs`), and runs every
    suite after the flip.
- **Shared Rust test helpers** (`pg/src/test_helpers.rs`, new, `cfg(any(test, feature =
  "pg_test"))`):
  - `cleanup(index)`;
  - `bulk_delete(index, dead)`. Today's `vacuum_tests.rs:33–40` copy hardcodes `t_idx`.
  - `pd_table`, `pd_answers` and `pd_equals_fresh`, moved from `scale_tests.rs:620–633` with the
    private `rows` helper they use;
  - `entropy_text(seed, bytes)`, `twin_bits(a, b, queries)` and `reference_ok(index, queries)`,
    wrapping the SQL functions above;
  - `twin_tables(a, b, queries)`: two tables that got the same statements, each with one bitbm25
    index. Each query runs on both through SQL. `EXPLAIN (FORMAT JSON)` must name that table's
    index, and the answers compare as (id column, `float4send(score)`).

  The private copies in `scale_tests.rs` and `vacuum_tests.rs` are deleted, and their tests call
  these.
- **File ownership** (this piece is alone on the write path):
  - Engine:
    - `src/analyzed.rs` (new);
    - `src/seg.rs` (`add_analyzed`; a `commit` helper both paths share; `Segment::write_to`);
    - `src/lib.rs` (exports, `Merge::finish`, the schema-aware `merge_needs`);
    - `src/analyzer.rs` (only what `RowAnalyzer` needs);
    - `src/column.rs` (only `merge_column_needs` for absent columns);
    - `tests/write_path.rs` and `tests/merge_memory.rs` (new).
  - Extension, in `pg/src/`:
    - `pending.rs`, `row.rs`, `view.rs`, `verify.rs`, `am.rs`, `vacuum.rs`, `merge.rs` (new),
      `options.rs`;
    - `descriptor.rs` (`column_count_for`, `field_count_for`, the polling `extend`,
      `with_row_analyzer`);
    - `page/manifest.rs`, `page/meta.rs` (`serial_cmp`), `page/alloc.rs` (`RELEASED_OWNER`,
      `release`), `page/chain.rs` (`read_chain`'s allocation, `abandon`, `on_first_claim`);
    - `scan/exec/parallel.rs` (pending shipping, claims, DSM counters);
    - `scan/exec.rs` (`HostCounters` fields only);
    - `cache.rs` (the wait event, `map_existing`);
    - `scale.rs` (the reuse default only);
    - `sql.rs` (two functions);
    - `testing.rs` (the helpers named per task), `inspect.rs` (`ERROR_PAGES` rows), `diag.rs`
      (an `ENGINE_IDS` row);
    - `lib.rs` (`mod merge; mod write_path_tests; mod test_helpers;`);
    - `write_path_tests.rs` and `test_helpers.rs` (new);
    - the callers and fixtures Task 2 migrates: `pending_tests.rs`, `pending2_tests.rs`,
      `scale_tests.rs`, `vacuum_tests.rs`, `diag_tests.rs`, `parallel_tests.rs`.
  - Extension tests and docs:
    - `pg/specs/insert_merge.spec` with `expected/insert_merge.out`;
    - `pg/t/049_insert_waits.pl`, `050_pending_records.pl`, `051_insert_merge.pl`,
      `052_segment_accounting.pl`, `053_pending_parts.pl` (all new);
    - new cases in `t/010_crash.pl`, `t/020_replica.pl` and `t/042_concurrently.pl`;
    - `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (new, R22) and `pg/Cargo.toml`'s version;
    - `pg/README.md`, new pages in `pg/docs/errors/` with their rows in `pg/docs/errors/README.md`,
      `pg/docs/functions/`, and `docs/llms.txt`.
  - open-search-bench:
    - `bench/writes.py`;
    - new: `bench/writepath.py`, `bench/writepath_rows.py`, `bench/analyzers.py`,
      `bench/footprint.py`, `bench/walattr.py`, `bench/tuples.py`;
    - `tests/test_writes.py`, `tests/test_writepath.py` (new), `bench/reports/write-path.md` (new).
  - Gate scripts: `/Volumes/ExternalData/gate-wp/` (new, outside any repository).
  - Existing tests this plan turns around are named in the task that turns them.
- **Contract.** `pg/` calls only the engine's public API. A missing capability is added in `src/` by
  an engine step of the task that needs it.
- **Exactness** (spec anti-goal; §7). "Equal" means every matching id and every score's
  `f32::to_bits`, in order.
  - **Pending representation.** Parts, compaction, shipping, the endpoint cache and the age rule
    are checked by `test_reference_check(index, query)`.
    - It runs the query twice in the same backend: once as built, and once with the pending rows as
      one segment built fresh in one `Builder` from [head, tail). The second run uses the same
      manifest, exclusions, captured descriptor and endpoints, through a test-only switch in
      `testing.rs`.
    - It compares the full answers.
    - If the generation or the endpoints move between the two runs, it retries three times, then
      reports `unstable`.
  - **Twins** (I10). `test_twin_bits` opens each named index directly by OID (`test_search_bits`,
    the `test_search` path at testing.rs:504–512, returning `id:bits`), so no planner can pick the
    same index twice. SQL-path features (policy rescoring, partition statistics, covered values)
    use `twin_tables`, which asserts the index each query used.
  - **Negative controls.** `twin_bits_detects_difference` gives twins `k1` 1.2 and 1.3, and
    `reference_check_detects_difference` leaves one pending record out of the reference. Both must
    report a difference.
  - **Record kinds** (raw against analyzed) are checked by twin indexes on one table.
  - **Inserter merges** are checked by twin indexes, `merge_on_insert` on and off, with the same
    rows and exclusions.
  - **The equality contract** (§4.3). With the same manifest and exclusions, merge on and merge off
    give the same scores, bit for bit. After later VACUUMs the statistics may differ, as W0's do
    under different timing. `equality_contract_after_vacuum` (Task 10) demonstrates both halves,
    and the README states it.
  - **Fresh-index comparisons** (`pd_equals_fresh`) are used only where nothing was deleted or
    aborted, so a fresh index has the same statistics.
  - The existing `test_check` (1e-5 tolerance) stays where it is used, and is kept beside the
    bit-exact checks in crash tests as an independent heap-based oracle. It proves nothing about
    bits.
- **No silent failures** (the user's rule):
  - A corrupt or malformed record raises `index-corrupted`. Decode validates completely, so
    `bitbm25.verify` sees it (R21).
  - A refused merge swap is counted once, by `merge_run`, and logged at `LOG`. A refused exclusion
    swap raises (R8).
  - Every inserter merge attempt ends in exactly one counted outcome, an ERROR included (R7).
  - An encoded record whose body doesn't fit 31 bits is refused while it is encoded
    (`pending-record-too-large`, R23).
  - An expired pending cache is counted.
- **No regression** (§6; R17, R26, R27).
  - Every new switch is registered off.
  - The gate judges whole tuples, decides eligibility before choosing, re-judges every fallback
    by the same rules, and confirms in full after any code change.
  - A missing, failed or inconclusive row means "not eligible". A failed all-off tuple blocks
    shipping.
- **No new durable state** (spec anti-goal).
  - The record flag lives in the entry head's existing `paths` field.
  - Released claims use an owner sentinel inside the existing in-flight records (R7).
  - There is no metapage field and no `layout_version` bump.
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
  - WAL is attributed with `pg_walinspect.pg_get_wal_block_info`.
  - No background worker, no preload, no shared memory.
- **Bounded, interruptible loops; checked conversions.**
  - Every loop over records, parts, manifest entries, terms or tokens checks for interrupts at
    least every 4,096 iterations or 1 MB, with one of:
    - `check_for_interrupts`;
    - the engine's interrupt;
    - inside the inserter merge's held region, the pending-flag check.
  - `RowAnalyzer`'s callback runs every 4,096 tokens.
  - No `as u16`/`as u32` on a count that can overflow.
- **Diagnostics.**
  - Every refusal goes through `diag::Diag` (pg) or `crate::refused` (engine). Each one gets:
    - a stable id;
    - a real SQLSTATE;
    - a HINT ending `See bitbm25 error <id>.`;
    - a page `pg/docs/errors/<id>.md` with its row in `pg/docs/errors/README.md` (the diagnostic
      tests enforce that index);
    - an `ERROR_PAGES` row;
    - an `llms.txt` line;
    - for a new engine id, its `ENGINE_IDS` row.
  - The new ids are `analyzed-row-invalid` (engine), `pending-record-too-large` and
    `exclusions-refused`.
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
    - 29710/29711: paired instruction servers (G4, CREATE INDEX, REINDEX).
  - **Builds.** Release builds decide every row. Paired instrumented builds of W0 and head
    (`--release --features "pg18 injection_points icu jieba chinese-convert lindera-ja
    lindera-ko"`, so `testing.rs`'s functions exist on both) produce diagnostics only:
    - count passes;
    - the swap trace;
    - pending build time;
    - part memory.
  - **Instruction rows** follow exec-scale R1's noise rule. A spread above 0.5% means rerun to ten
    pairs, and a result still unclear is "inconclusive".
  - **Wall-clock rows** alternate W0 and head runs (ABAB…) and compare medians.
    - If the limit lies inside the range of the per-pair ratios, rerun to ten pairs (four for
      write-benchmark runs).
    - A result still inside the range is "inconclusive", which makes the tuple ineligible.
  - **"Worse beyond noise"** (R27): a ratio above 1.0 whose whole per-pair range lies above 1.0.
  - **Equal committed work** (C6).
    - Every write-benchmark run is an equal-work run: its write phase ends when the writers have
      committed the run's rows. That is 960,000 rows (1,600 rows/s × 600 s), with a hard stop at
      900 s.
    - Each transaction records its scheduled start, actual start, commit, and lateness (commit
      minus scheduled start).
    - Each run reports achieved rows/s, completed transactions and backlog (scheduled minus
      completed at the end).
    - A run that reaches the hard stop with work uncommitted fails the throughput rows for its
      tuple.
    - Its reads are still compared at equal committed work: the reads in W0's run up to the same
      committed row count.
  - **Goal runs** are the specified benchmark unchanged: 8 writers × 8 top-10 readers. Counts,
    aggregates and parallel top 10 run as separate mixed-reader runs (I18).
  - **Standby rows** run at `fsync = on` and `off` (R13).
  - **Workloads and options** (§6).
    - Every workload names the options it needs (a tokenizer, positions, `partition_by`) and leaves
      out only the options under test (`pending_analyzed`, `merge_on_insert`,
      `max_mutable_segment_size`). The tuple's GUC is set per session.
    - Measuring a tuple on a binary whose registered defaults differ from it is done with
      `ALTER INDEX .. SET` on the options under test, and the ledger says so.
    - The optionless workload is `CREATE INDEX .. USING bitbm25 (body)` with no `WITH` clause
      (`rd_options` NULL, default analyzer). It runs the single-row INSERT and the write benchmark.
  - **Time.** A full judgement of one tuple takes about 14 hours of exclusive machine time:
    - A10 rows, 2 h;
    - single-row rows for every analyzer, 4 h;
    - COPY and builds, 1 h;
    - write-benchmark and mixed-reader runs at both fsync settings against both W0 baselines, 4 h;
    - standby, partitioned, positions, static, maintenance and concurrent-writer runs, 3 h.

    Task 7 judges four tuples. Task 11 screens 18, then fully judges K0, the owner's column and the
    default candidates. The parent schedules them.
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-14-write-path/progress.md` in the bitbm25 worktree (tracked,
  as the exec-scale ledger is). It records:
  - each task's commit;
  - every ruling;
  - every interface found different;
  - every gate number.

## Interfaces verified at 3896a05

Each location was re-read at `3896a05`, and drift from the spec's citations is noted. Task 0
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
      - `exts[f] = max(p + 1)` (3121);
      - an extent is recorded only when it exceeds dl (3157–3158). So stacked tokens can leave the
        actual extent below dl, and the segment's effective extent is then dl.
    - `pub struct Segment(pub(crate) Arc<Index>)` (1147) has no public writer. `Index::write_to`
      (1848) is crate-internal.
    - `Segment::info` (1211–1218) calls `file_bytes()`, which builds the file parts and CRCs
      (1773–1779, 1822–1825; `len_crc` 2461–2465). That is a cost per call.
  - `analyzer.rs`:
    - `ANALYSIS_VERSION = 2`;
    - `stack_width` (169–179): n-gram tokenizers and jieba search mode put several tokens at one
      position;
    - `pub fn field_tokens(a, gaps, value: TextValue, f)` (193–199).
  - `lib.rs`:
    - statistics sums over parts (1441–1456);
    - `merge_plan(&[SegmentStats], f64)` (2650–2665): the longest newest run whose oldest holds no
      more live rows than all newer;
    - `pub struct Merge` (2671–2678): `new`, `in_schema`, `memory_needed` (2717–2719, calling
      `merge_needs(views, threads)` without the schema), `threads`, `memory`, `scratch`,
      `interrupt`;
    - `write_to` (2751–2777):
      - checks the budget with `merge_needs` (2756–2761) **before** it takes the stop callback
        (2763);
      - without scratch, `merged(..).finish()` is an in-memory `Index` (2764–2766);
      - with scratch, it assembles a file, then calls `io::copy` (2774);
    - `merge_needs` (2780–2825) charges per row, lexicon, postings, the largest column and 8 MB
      fixed. It walks every input term with no interrupt, and never sees the output schema;
    - `merged` (2830–) builds per **output** field a `dl: Vec<u32>`, nulls and extents over every
      live row (2904–2916), fields absent from every input included.
- **Extension.**
  - `pending.rs`:
    - head of 24 bytes: tid (8), `schema.base` (8), `schema.paths` (4), length (4);
    - `OVERFLOW = 1 << 31` (30), `OVERFLOW_REF = 20` (33);
    - `append` (40–63) writes `body.len() as u32 | OVERFLOW` unchecked (53);
    - `link` (74–138) calls `free_now` under the metapage's exclusive lock (87);
    - `corrupt` raises `index-corrupted` (141–146);
    - `FLUSHES` (149), `FLUSH_ROWS = 16_384` (151);
    - `maybe_flush` (157–170);
    - `flush_all` (181–228) decodes under the descriptor of the metapage it read under the
      structure lock (186–193);
    - `decode_rows` (231–245) checks `schema.base`, then `schema.paths > desc.paths.len()` →
      `corrupt`, before any body decode;
    - `read_pending` (249–252) reads the **current** metapage's descriptor;
    - `read_pending_under` (257–259) takes one;
    - `scan` (285–345) reads every overflow chain (320–332) before decoding.
  - `row.rs`:
    - `MAX_JSON_PATHS = 1000` (211);
    - `from_datums` (286): a path's keyword column, then Int and Float for a number or Bool for a
      Boolean (334–352); a value not of the kind is pushed to `impure` (345);
    - `add_to` (372);
    - `encode` (383–405): texts, then values ascending by column (394–398), then impure (400–403);
    - `decode` (408–429);
    - `read_varint` (443–452) accepts a tenth byte whose payload exceeds one bit, dropping the high
      bits;
    - `value_in` (535–557).
  - `descriptor.rs`:
    - `SchemaId { base, paths: self.paths.len() as u32 }` (549);
    - `with_paths` caps paths at `MAX_JSON_PATHS` (631–638);
    - `path_columns` (642–649): Keyword, plus Int and Float for a number, Bool for a Boolean;
    - `field_count` (653–655), `column_count` (658–660), `column_kind(col)` (663–677),
      `path_column` (681–690);
    - `engine_schema_of(&Arc<Descriptor>)`, a weak-pointer cache (821–835);
    - `read_descriptor` (792); `extend` takes the structure lock blocking (892).
  - `view.rs`:
    - `thread_local!` (21); `struct PendingCache` (31);
    - `fn between` (42–45): tuple order, not wrap-safe;
    - `build_pending` (49–52) reads the descriptor of the meta it was given;
    - `pending_builder` (59–66);
    - `pending_segments` (73–110): reuses the cached segment whenever both endpoints are unchanged,
      with or without `enable_pending_reuse`. It decodes through `read_pending` (90, 102, 108),
      under the current metapage's descriptor;
    - `View` (113–125) has `pending: Vec<Segment>` and only the overall `pending_at`;
    - `all_parts` (137–141);
    - `PendingSource` (205–213), `pending_bytes` (217–224), `pending_from_entries` (227–230),
      `segment_from_bytes` (243–248);
    - `open_entries` (255–268), `segment_part` (271–286);
    - `open` (288–311) captures `desc` (290) and passes `meta` to `pending_segments`.
  - `verify.rs` (33–40) reads the pending list through `read_pending` (37).
  - `scan/exec/parallel.rs`:
    - `Shared` (39–72): `nparts`, `pending_kind`, `pending_ref`, `counters: [AtomicU64; 12]` (71);
    - `to_counters` and `from_counters` (184–199); `put` (242);
    - `claim` (270–276);
    - `part` (279–293) returns `view.pending.first()` for every index past the entries, or builds
      from entries once per participant;
    - `all_parts` (295–299) calls `part` for every index, so every rescoring participant builds the
      pending part;
    - `publish` (363–410) calls `s.info()` for row counts (369);
    - the workers' counters are summed (480–492);
    - `start` (501–) is the participant entry;
    - `claim_hits` (608–) records `at.among(i)` (625).
  - `scan/exec.rs`: `HostCounters` (301–308).
  - `scan/count.rs`: `PASSES` (26) counts full passes in every build (487, 502, 547, 576). Its
    accessor `test_count_passes` (testing.rs:138–142) exists only with the testing module.
  - `scale.rs`: `MAX_PARALLEL_WORKERS` default 0 (35), `PARALLEL_MIN_MATCHES` 45,000 (41),
    `PARALLEL_PENDING_BYTES` (46).
  - `scan/plan.rs`: `workers_possible` (1344–1349), `add_partial_paths` (1393–1399).
  - `page/meta.rs`:
    - `LAYOUT_VERSION = 2`;
    - `PendingPos { block, ordinal: u32, offset: u16 }` (17); `PendingRef { head, tail, rows,
      bytes }` (27–32);
    - `Meta` (35–48), where `blocks` is the blocks handed out or recorded (45–46). It only grows:
      `extend` sets it to `max(blocks, last + 1)` (alloc.rs:263), and nothing truncates the file;
    - `read_meta` (144–), `update_meta` (195–208), `new_chain_id` (213–226).
  - `page/manifest.rs`:
    - `SegmentEntry::stats()` (34–37);
    - `read_manifest` (186–193) calls `read_chain`;
    - `Swapped { recycled }` (227–229);
    - `swap` (234–354):
      - `ReplaceExclusions` skips a missing segment silently (251–261);
      - `ReplaceSegments` ignores a missing input silently (262–276);
      - `Recycle` returns early when nothing is due (284);
      - `ReclaimInFlight` frees a finished owner's claim (296–307) and returns early when there is
        none (306);
      - the pending owner's claims are swept (311), and published claims' written pages leave the
        free list (313–315);
      - the generation rises by one on every swap that publishes (334);
      - the head moves only with a flush's swap (337–340);
    - `structure_lock(rel, wait)` (364–376); the `HELD` counter (362).
  - `page/alloc.rs`:
    - `PENDING_OWNER` is `InvalidTransactionId` (129), `VACUUM_OWNER` is `FrozenTransactionId`
      (135);
    - `owner()` (142–152);
    - `claim_within` (167–192) holds the metapage exclusively through `update_meta` and calls
      `free_now` (196–200), which calls `read_manifest`, which calls `read_chain`;
    - `record` (215–222) merges every claim of one owner into one record.
  - `page/chain.rs`:
    - `ChainWriter` (58–73) keeps its claims private;
    - `new` (84–110) claims nothing; `next_block` (113–127) claims as pages are written;
    - `put` (132–152) logs each page with `log_newpage_buffer` (150), an `RM_XLOG_ID`/`XLOG_FPI`
      record;
    - `finish` (164–180) returns the claims but completes the chain; `write` (182–203);
    - `Drop` (210–215) frees only the access strategy. No abort exists;
    - `walk` (249–273) checks the byte count after the callbacks;
    - `read_chain` (277–289) allocates `r.bytes` before walking, and can index past its buffer
      when a chain holds more bytes than declared (285).
  - `am.rs`: `#[pg_guard] aminsert` (183–217) ignores its `IndexInfo`; `descriptor::extend` is
    called at 206. There is no `aminsertcleanup`.
  - `vacuum.rs`:
    - `bulk_delete` (26–76): structure lock (36), `bitbm25-bulkdelete-before-swap` (64), swap
      (65–67);
    - `cleanup` (83–108) releases its flush's structure lock before `merge_all` (90–95);
    - `budget()` (119–129) converts kB to bytes (128);
    - `merge_all` (146–218): dynamic target trimming over `count`, the skipped set, all-dead runs
      dropped; publication by install, swap, `published()`, then `dirs.sync()` after the lock
      (200–210);
    - `merge_groups` (224–237) maps every segment for its bounds;
    - `merge` (244–272) calls `memory_needed()` (250) and `new_chain_id` (255) before `write_to`.
  - `options.rs`:
    - `TOKENIZERS` (83–85) and `ANALYSIS` (94–116): SQL option names (`unicode`, `ngram_min`,
      `regex_pattern`, `stemmer = 'en'`);
    - `flush_bytes` (397–401) returns a hard-coded `4 << 20` when `rd_options` is NULL;
    - `register` (436–455; `max_mutable_segment_size` 131,072–`i32::MAX` at 441);
    - `from_relation` (730–745).
  - `cache.rs`:
    - `EVENT_IDS: [AtomicU32; 2]` and `register_events` (80–106);
    - `Build::{WaitForBuilder, Alone}` (284–299); `ensure` (309–);
    - `Draft`, with a 1 MiB `BufWriter` (395–415, at 404);
    - `install` (494–511);
    - `Installed` (516–545), with `published() -> DirSync` (525–531). Its drop removes unpublished
      files.
  - `diag.rs`: `engine_interrupt` services interrupts and returns false (618–625); `ENGINE_IDS`
    (252).
  - `testing.rs`: `test_count_passes` (138–142), `test_page_accounting` (148), `test_check` (247),
    `test_pending_json` (365–375), `test_search` (504–512).
- **Postgres** (17.12 and 18.7 sources under `/Volumes/ExternalData/XDG/pgrx-w2/`):
  - `index_insert_cleanup` calls `aminsertcleanup` unconditionally (indexam.c:241–248).
  - `ExecCloseIndices` calls it once per `IndexInfo` (execIndexing.c:236–262), and `validate_index`
    calls it too (catalog/index.c:3437/3491).
  - BRIN keeps insert state in `ii_AmCache`, allocated in `ii_Context`, and clears the pointer first
    in cleanup (PG18 brin.c:318–325, 512–521).
  - `errfinish` resets `InterruptHoldoffCount` on ERROR (elog.c:534).
  - `pg_locks.page` is `int4`, so block 0xFFFFFFFF shows as −1 (lockfuncs.c:270–274).
  - `pg_walinspect`:
    - `pg_get_wal_block_info(start, end, show_data)` returns one row per block reference, with the
      relation's tablespace, database and filenode, the resource manager, and `record_length`
      (`XLogRecGetTotalLen`) (pg_walinspect--1.0--1.1.sql:13–39);
    - an end past the flushed LSN is clamped to it (pg_walinspect.c:72–90).
  - Both installs ship `pg_stat_statements` and `pg_walinspect`. Only pgrx's has `injection_points`.
- **Tooling.**
  - `check.sh` installs with `--features "pg$v injection_points"` and defaults `PGPORT` to
    `288$v`.
  - `bench/det/backend_ab.py` sends the same workload file to both sides (41–56, 68–81).
  - `writes.py`'s index statement names `tokenizer = 'whitespace'` (218–220).

## Interface contract (one shape that compiles together)

Task 0 checks this contract against W0: names, argument types, and the callers listed below. It
ledgers each difference before Task 1 starts. Tasks refer to it instead of repeating it. Each item
names the W0 code it changes or extends.

```rust
// ---- engine (src/), re-exported from lib.rs
pub struct AnalyzedField { pub dl: u32, pub extent: u32 /* effective: max(actual, dl) */ /* + private terms, ends, tfs, positions */ }
impl AnalyzedField {
    pub fn len(&self) -> usize;
    pub fn term(&self, i: usize) -> (&[u8], u32 /* tf */, &[u32] /* positions; empty without */);
}
pub struct RowAnalyzer { /* Arc<Schema>, scratch reused across rows, shrunk to 1 MiB after a row that grew it past */ }
impl RowAnalyzer {
    pub fn new(schema: Arc<Schema>) -> RowAnalyzer;
    pub fn interrupt(&mut self, f: impl Fn() -> bool + 'static);            // every 4,096 tokens
    /// Appends one section (unframed) for `texts`, one per schema field (None = NULL), refusing
    /// with `pending-record-too-large` as soon as `out` would pass `limit` bytes.
    pub fn analyze_row(&mut self, texts: &[Option<TextValue>], limit: usize, out: &mut Vec<u8>) -> io::Result<()>;
    pub fn retained_bytes(&self) -> usize;                                 // scratch capacity kept
}
/// Decodes exactly `section`, written under a record with `record_fields` fields, into `out`
/// resized to `schema.fields.len()` (fields past `record_fields` are None). Validates everything
/// R21 lists, with no allocation beyond the input's remaining bytes. Errors: InvalidData,
/// refusal id `analyzed-row-invalid`.
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], out: &mut Vec<Option<AnalyzedField>>) -> io::Result<()>;
impl Builder { pub fn add_analyzed(&mut self, id: u64, fields: &[Option<AnalyzedField>], values: &[Value]) -> io::Result<()>; } // seg.rs:3030's sibling
impl Merge {
    pub fn finish(self) -> io::Result<Segment>;                            // lib.rs:2764–2766, no scratch, no budget
    /// lib.rs:2717 extended: from the output schema (in_schema's, else the inputs'), every output
    /// field's dl/nulls/extents over the live rows, every output column, the row maps, postings,
    /// lexicon and FIXED; calls the stop callback every 4,096 terms.
    pub fn memory_needed(&self) -> io::Result<usize>;                      // Err(Interrupted) when stopped
    /// Upper bound on the bytes `write_to` writes (and its scratch file): the inputs' file bytes
    /// plus, per input, its live rows × the all-NULL encoding of each output field and column it
    /// lacks. No term walk.
    pub fn output_bound(&self) -> u64;
}
impl Segment { pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64>; }   // Index::write_to (seg.rs:1848)

// ---- pg/src/pending.rs (pending.rs:24–63, 231–259, 285–345)
const ANALYZED_PATHS: u32 = 1 << 31;                                     // §4.1
const _: () = assert!(crate::row::MAX_JSON_PATHS < ANALYZED_PATHS as usize);
pub(crate) const MAX_BODY: usize = (1 << 31) - 1;                          // the 31-bit length
pub(crate) enum RecordKind { Raw, Analyzed }
struct Head { tid: u64, schema: bitbm25::SchemaId /* paths without the flag */, kind: RecordKind, len: u32 /* 31 bits */, overflow: bool }
impl Head {
    fn parse(b: &[u8; HEAD]) -> Head;                                      // the only reader of head bytes
    fn encode(&self, out: &mut Vec<u8>);
}
pub(crate) enum PendingBody {
    Raw(OwnedRow),
    Analyzed { fields: Vec<Option<bitbm25::AnalyzedField>>, values: Vec<bitbm25::Value<'static>>, impure: Vec<u16> },
}
pub(crate) struct PendingRow { pub(crate) tid: u64, pub(crate) schema: bitbm25::SchemaId, pub(crate) body: PendingBody }
impl PendingRow {
    pub(crate) fn values(&self) -> &[bitbm25::Value<'static>];             // routing, index-only output
    pub(crate) fn raw(&self) -> Option<&OwnedRow>;                         // raw records only (inspection)
    pub(crate) fn add_to(&self, b: &mut bitbm25::Builder) -> std::io::Result<()>; // mark_impure, then add_row or add_analyzed
}
/// As today: packs `tid` itself and returns the list as the append left it. The body is encoded
/// against `body_limit()` before any overflow chain is claimed or any entry linked.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, desc: &Arc<Descriptor>, analyzed: bool) -> PendingRef;
fn body_limit() -> usize;                                                  // MAX_BODY; lowered by test_set_body_limit (test builds)
pub(crate) fn maybe_flush(index: &PgRelation, pending: &PendingRef) -> bool; // true iff this call published a flush
/// Every build decodes under the descriptor its view captured (§4.1). `read_pending` is removed;
/// its callers (view.rs:90, 102, 108; verify.rs:37; testing.rs:370; the tests) pass a descriptor.
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Descriptor) -> Vec<PendingRow>;
pub(crate) static FLUSHED_SEGMENTS: AtomicU64; pub(crate) static FLUSHED_BYTES: AtomicU64;  // process-local, beside FLUSHES (149)

// ---- pg/src/descriptor.rs (descriptor.rs:642–660)
impl Descriptor {
    pub(crate) fn field_count_for(&self, paths: usize) -> usize;           // base fields + paths
    pub(crate) fn column_count_for(&self, paths: usize) -> usize;          // base columns + Σ path_columns(p).len() over paths[..paths]
}
pub(crate) fn with_row_analyzer<T>(desc: &Arc<Descriptor>, f: impl FnOnce(&mut bitbm25::RowAnalyzer) -> T) -> T; // beside engine_schema_of (821–835)

// ---- pg/src/row.rs: encode = encode_texts ++ encode_values, byte for byte as today (383–405)
impl OwnedRow {
    pub(crate) fn encode_texts(&self, out: &mut Vec<u8>);
    pub(crate) fn encode_values(&self, out: &mut Vec<u8>);
    pub(crate) fn encoded_len(&self) -> usize;                             // exact, computed before encoding
}
/// The values half of an analyzed record, written under `record_columns` columns
/// (`column_count_for(head.paths)`): columns strictly ascending and below `record_columns`, each
/// value of its column's kind (`column_kind`, 663–677); impure references distinct, each a path's
/// Int, Float or Bool sub-column below `record_columns`; later columns NULL.
pub(crate) fn decode_values(desc: &Descriptor, record_columns: usize, b: &[u8]) -> Option<(Vec<Value<'static>>, Vec<u16>)>;
fn read_varint(r: &mut &[u8]) -> Option<u64>;                              // 443–452: a tenth byte above 1 is refused

// ---- pg/src/options.rs: registration and the rd_options-NULL branch read the same constants (397–401, 436–455)
pub(crate) const FLUSH_BYTES_DEFAULT: i32 = 4 << 20;
pub(crate) const PENDING_ANALYZED_DEFAULT: bool = false;
pub(crate) const MERGE_ON_INSERT_DEFAULT: bool = false;
pub(crate) fn pending_analyzed(index: &PgRelation) -> bool;
pub(crate) fn merge_on_insert(index: &PgRelation) -> bool;

// ---- pg/src/page/meta.rs (17)
impl PendingPos { pub(crate) fn serial_cmp(&self, other: &PendingPos) -> std::cmp::Ordering; }  // valid inside R16's window

// ---- pg/src/page/chain.rs (58–289)
impl ChainWriter<'_> {
    pub(crate) fn on_first_claim(&mut self, f: impl FnOnce() + 'static);    // runs inside next_block (113–127)
    /// Ends the chain without writing more: its claims, every page in them (written or not) unused.
    pub(crate) fn abandon(self) -> Vec<Claim>;
}
/// As today, but allocates only as it walks (at most min(r.bytes, 1 MiB) up front, then per page)
/// and returns `Length` before copying a page that would take the total past `r.bytes`. It reads
/// no metapage, so `claim_within → free_now → read_manifest` under the metapage lock stays legal.
pub(crate) fn read_chain(rel: &PgRelation, r: &ChainRef, kind: Kind) -> Result<AlignedBytes, ReadError>;

// ---- pg/src/page/alloc.rs (129–222; R7)
pub(crate) const RELEASED_OWNER: pg_sys::TransactionId = pg_sys::BootstrapTransactionId;
/// One metapage update: removes exactly these claims' pages from their owner's record (record()
/// merges an owner's claims, 215–222) and adds them to RELEASED_OWNER's.
pub(crate) fn release(rel: &PgRelation, claims: &[Claim]);

// ---- pg/src/page/manifest.rs (227–354; R7, R8)
pub(crate) struct MergeInput { pub(crate) chain_id: u64, pub(crate) exclusion: Option<u64> /* its chain id, as read */ }
pub(crate) struct ExclusionUpdate { pub(crate) segment: u64, pub(crate) replaces: Option<u64>, pub(crate) chain: ChainRef, pub(crate) excluded: u64, pub(crate) crc: u32 }
// Delta::ReplaceSegments { inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<Claim> }
// Delta::ReplaceExclusions { exclusions: Vec<ExclusionUpdate>, claims: Vec<Claim> }
pub(crate) struct Swapped { pub(crate) recycled: Vec<Retired>, pub(crate) refused: bool }
// swap: RELEASED_OWNER's records are taken first, before Recycle's (284) and ReclaimInFlight's
// (306) early returns, and published wholly unused; their presence alone makes the swap publish;
// ReclaimInFlight's loop skips them.
/// ConditionalLockPage; if busy, WaitLatch 10 ms under Bitbm25StructureLock, then the interrupt
/// check; None as soon as `abandon` says so; waits otherwise.
pub(crate) fn structure_lock_polling<'a>(rel: &'a PgRelation, abandon: Option<&dyn Fn() -> bool>) -> Option<StructureGuard<'a>>;

// ---- pg/src/cache.rs
/// Never builds, never waits; keeps ensure's stamp-file check and the header check of
/// Segment::open (309–). None if no good file exists.
pub(crate) fn map_existing(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Option<bitbm25::Segment>;
pub(crate) fn structure_wait_event() -> u32;                              // registers all three events first (80–106)

// ---- pg/src/view.rs (21–311)
pub(crate) struct PendingPart { pub(crate) from: PendingPos, pub(crate) to: PendingPos, pub(crate) rows: u64, pub(crate) len: u64 /* serialized bytes */, pub(crate) segment: Segment }
// View.pending: Vec<PendingPart> (was Vec<Segment>, 113–125), oldest first and contiguous over pending_at
pub(crate) enum Validity { Same, Moved, Expired }
pub(crate) fn cache_validity(cached: (u64 /* incarnation */, u64 /* generation validated */), now: (u64, u64, u32 /* meta.blocks */)) -> Validity; // R16
pub(crate) struct RangePlan { pub(crate) keep: Vec<usize>, pub(crate) drop: Vec<usize>, pub(crate) read: Vec<(PendingPos, PendingPos)> }
pub(crate) fn plan_ranges(parts: &[(PendingPos, PendingPos)], head: PendingPos, tail: PendingPos) -> RangePlan; // pure, no counts
pub(crate) enum PendingSource<'a> { None, Parts(Vec<(PendingPos, PendingPos, u64, &'a [u8])>), Entries(PendingRef) } // 205–213

// ---- pg/src/scan/exec.rs: HostCounters (301–308) gains, summed over participants through the DSM (parallel.rs:71, 184–199, 480–492)
//   pending_parts (parts searched), pending_built (pending segments this participant built),
//   pending_bytes (pending segment bytes held), pending_peak (compaction peak bytes), pending_rewritten (rows rewritten by compaction)

// ---- pg/src/merge.rs (new)
pub(crate) struct MergeGuard<'a>;                                          // LockPage(index, InvalidBlockNumber, ExclusiveLock) (R6)
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>>; // asserts HELD == 0; times a blocking take
pub(crate) enum Who { Vacuum, Inserter }
pub(crate) struct Run { pub(crate) group: usize, pub(crate) members: Vec<usize> /* manifest positions, ascending */, pub(crate) bytes: u64, pub(crate) live: u64 }
/// vacuum.rs:160–176's static part: merge_plan per group, then split_by_cap into runs of two or more
/// (groups of one kept for VACUUM's rewrites). VACUUM's dynamic count, target trimming and
/// skipped set stay in merge_all's loop (178–216).
pub(crate) fn candidates(entries: &[SegmentEntry], groups: &[Vec<usize>], cap: Option<u64>, threshold: f64, who: Who) -> Vec<Run>;
pub(crate) enum Reason { OverCap, Excluded, NotCached, Barrier, OutputOverCap, OverBudget }
/// The inserter's check of one run, newest first; the first run that passes is merged.
pub(crate) fn eligible(run: &Run, entries: &[SegmentEntry], cap: u64, map: &mut dyn FnMut(&SegmentEntry) -> Option<bitbm25::Segment>) -> Result<Vec<bitbm25::Segment>, Reason>;
pub(crate) enum Outcome { Merged, Refused, OverBudget, Interrupted }
pub(crate) const AM_BUFFERS: usize = (1 << 20) /* Draft's BufWriter, cache.rs:404 */ + 2 * pg_sys::BLCKSZ as usize /* chain page, copy */;
pub(crate) fn merge_run(index: &PgRelation, desc: &Arc<Descriptor>, entries: &[SegmentEntry], parts: Vec<bitbm25::Part>, run: &Run, budget: usize, who: Who, held: &MergeGuard) -> Outcome;
#[repr(C)] struct InsertState { flushed: bool }                            // ii_AmCache, palloc'd in ii_Context (R5)
#[pg_guard] pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo);
pub(crate) struct Counters {                                               // process-local
    pub(crate) attempts: u64,              // = merges + no_run + skipped_busy + over_budget + interrupted + refused + errored
    pub(crate) merges: u64, pub(crate) no_run: u64, pub(crate) skipped_busy: u64,
    pub(crate) over_budget: u64, pub(crate) interrupted: u64, pub(crate) refused: u64, pub(crate) errored: u64,
    pub(crate) left_over_cap: u64, pub(crate) left_excluded: u64, pub(crate) left_not_cached: u64, pub(crate) left_barrier: u64, // rejected runs, summed
    pub(crate) publish_wait_us: u64, pub(crate) plan_us: u64, pub(crate) merge_lock_wait_us: u64, // the last: blocking takes (VACUUM, validation)
}

// ---- pg/src/am.rs: aminsert (183–217) passes its IndexInfo; marks ii_AmCache when maybe_flush returns true; amroutine gains aminsertcleanup

// ---- pg/src/sql.rs (public, release builds; reached by ALTER EXTENSION UPDATE, R22)
#[pg_extern(volatile, parallel_restricted)]
fn backend_merges() -> TableIterator<'static, (name!(attempts, i64), name!(merges, i64), name!(no_run, i64), name!(skipped_busy, i64),
    name!(over_budget, i64), name!(interrupted, i64), name!(refused, i64), name!(errored, i64), name!(left_over_cap, i64),
    name!(left_excluded, i64), name!(left_not_cached, i64), name!(left_barrier, i64), name!(publish_wait_ms, f64), name!(plan_ms, f64),
    name!(merge_lock_wait_ms, f64), name!(flushed_segments, i64), name!(flushed_bytes, i64))>;
#[pg_extern(stable, parallel_safe)]
fn segment_count(index: PgRelation) -> i64;                                // the manifest's count; index_info's privilege check
```

Callers to migrate in Task 2:
- `pending2_tests.rs:17–19`, `pending_tests.rs:92, 202, 271`, `testing.rs:370–375` and
  `verify.rs:37` call `read_pending` and destructure `(u64, SchemaId, OwnedRow)`. They move to
  `read_pending_under` with a captured descriptor and to `PendingRow::raw()`, with fixtures pinned
  raw.
- `view.rs`'s `build_pending`, `pending_builder`, `pending_bytes` and `pending_from_entries`.
- `flush_all`'s range routing (pending.rs:202–206).
- `parallel.rs`'s claimant build.

## Plan rulings

Each ruling is the smallest change that keeps the spec's intent where the spec can't be built as
written, or a decision where the spec is silent. Round 2's judgement of each is noted where it
changed the ruling.

- **R1. `analyze_row` lives on a schema-level `RowAnalyzer`, cached per descriptor `Arc`.**
  - Why: an `Analyzer` knows one tokenizer chain. A row's analysis also needs each field's gaps mode
    and positions flag, which live in `Schema.fields`.
  - What:
    - `with_row_analyzer(&Arc<Descriptor>, ..)` keeps one `RowAnalyzer` per descriptor in the same
      weak-pointer cache as `engine_schema_of` (descriptor.rs:821–835). A dropped descriptor frees
      its analyzer.
    - After a row that grew its scratch past 1 MiB, the scratch shrinks back to 1 MiB, so a large
      document leaves no lasting peak.
  - Cost if wrong: a shrink per oversized row.
- **R2. Three engine additions beyond the spec's list, each from existing code:**
  - `Merge::finish` is the extracted no-scratch path of `Merge::write_to` (lib.rs:2764–2766).
    `write_to`'s no-scratch branch then becomes `finish()` followed by `Segment::write_to`, so the
    two can't diverge.
  - `Segment::write_to` exposes `Index::write_to` (seg.rs:1848) as `Builder::write_to` does.
  - `decode_analyzed`.

  Cost if wrong: three more public items to keep stable.
- **R3. "The previous release's binary" is W0 (`3896a05`), installed with tests enabled.**
  Round 2: partly stands; the catalog binding was missing.
  - The upgrade pair runs on pgrx's own Postgres 18.7 build. `BITBM25_PREV_INSTALL` names a copy
    of `$PGRX_HOME/18.7/pgrx-install` with W0 installed by
    `cd gate-wp/src/pg && cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config <copy>/bin/pg_config`
    (`check.sh`'s own feature set).
  - A physical copy keeps W0's catalog. So after the binary swap, t/050 does three things:
    - runs `ALTER EXTENSION pg_bitbm25 UPDATE` for the public functions (R22);
    - creates the test bindings it calls that W0's catalog lacks, with
      `CREATE FUNCTION bitbm25.test_reference_check(oid, text) RETURNS text LANGUAGE c AS '$libdir/pg_bitbm25', 'test_reference_check_wrapper'`
      (the symbol pgrx generates, checked with `nm` in Task 2 Step 4), and likewise for
      `test_search_bits`;
    - checks `pg_extension.extversion` and the two public functions' signatures.
  - Without the variable, t/050's old-binary cases are a TAP `skip` with that reason in the output,
    never a pass. Task 2 runs them with it set and ledgers the output. Task 11 runs them again on
    the final code.
  - Cost if wrong: a CI run without the variable doesn't exercise them.
- **R4. The inserter merge's install-and-swap takes the structure lock by polling** (the same loop
  as the 4× wait and `extend`).
  - Why: a blocking take would queue behind cleanup's flush or `Recycle` in an autovacuum worker
    and, past `deadlock_timeout`, cancel it, which breaks §4.3.
  - The wait is measured (`publish_wait_ms`) and tested with an autovacuum worker parked in its
    cleanup flush (t/049 (d)). A cancel during that wait abandons the merge (R7).
  - Cost if wrong: none to correctness. `lock_timeout` doesn't bound this wait either; the README
    says so.
- **R5. The statement's flush mark lives in `IndexInfo.ii_AmCache`, as BRIN keeps its insert
  state.**
  - What:
    - `aminsert` palloc0s an `InsertState` in `info->ii_Context` the first time `maybe_flush`
      returns true for that `IndexInfo`, and sets `flushed`.
    - `aminsertcleanup` reads the pointer, sets `ii_AmCache = NULL` before anything else, and
      merges only if `flushed` and `merge_on_insert`.
  - Scope: once per `IndexInfo` an executor opened (§4.3).
    - Each routed partition, each index and each nested trigger statement has its own.
    - A statement that errors never reaches cleanup, and its mark goes with its memory context.
  - Cost if wrong: one merge per `IndexInfo`, not per SQL statement.
- **R6. Merge-lock tag:** `LockPage(index, InvalidBlockNumber, ExclusiveLock)`. Block 0xFFFFFFFF is
  never a page. `pg_locks.page` shows it as −1, which the tests query. Cost if wrong: none known.
- **R7. An interrupted inserter merge abandons its writer and releases exactly its pages.**
  Round 2: did not stand as written; reworked.
  - **The held region.** From planning to the swap, the merge runs under `HOLD_INTERRUPTS`. It
    checks `QueryCancelPending || ProcDiePending || TransactionTimeoutPending` at each of these:
    - the engine's estimate, every 4,096 terms (`memory_needed` takes the stop first; lib.rs:2763
      today takes it after the walk);
    - the engine's assembly, between term batches;
    - the AM's output writer, on every write. `io::copy` writes at most 8 kB at a time, so that is
      a check every 8 kB;
    - every structure-lock poll (`abandon`);
    - after install, and just before the swap.
  - **The error kind.** The AM's writer stops with `io::Error::other(Cancelled)`, never
    `ErrorKind::Interrupted`, which `write_all` and `io::copy` retry. The engine's own stop error
    is mapped to `Cancelled` by the caller.
  - **Abandoning:**
    - the draft is dropped;
    - an installed file goes with the still-armed `Installed` guard;
    - `ChainWriter::abandon` returns the writer's claims without writing more;
    - `alloc::release` moves exactly those pages from the transaction's record to
      `RELEASED_OWNER`'s, in one metapage update with no heavyweight lock. Other pages of the same
      transaction stay where they are.
  - **Freeing.**
    - The next swap of any kind publishes released records wholly unused. It takes them before
      `Recycle`'s and `ReclaimInFlight`'s early returns, publishes because they exist, and is the
      only place they are processed.
    - W0's `ReclaimInFlight` frees them too, since an owner of 1 is never in progress.
  - **Servicing.** Then `RESUME_INTERRUPTS` and `CHECK_FOR_INTERRUPTS`.
  - **Errors.** An ERROR inside the region resets the holdoff count itself (elog.c:534), so the
    guard resumes only on the normal path. An `Attempt` guard counts `errored` in its drop when
    the ERROR unwinds. So `attempts` always equals the sum of outcomes.
  - **Injection points**, one at each stage:
    - `bitbm25-insert-merge-assembly` (first `stop` call; no claim yet);
    - `-after-claim` (`on_first_claim`);
    - `-copy` (after 64 kB written);
    - `-before-lock`;
    - `-installed`;
    - `-before-publish`.
  - Cost if wrong:
    - released pages stay out of the free list until the next swap (one flush away while inserts
      continue);
    - harmless interrupts wait for one capped merge;
    - another ERROR mid-merge leaves its claim to `ReclaimInFlight`, as VACUUM's merges do today.
- **R8. Swaps re-check their inputs, atomically, in both race directions.**
  - **`ReplaceSegments`.**
    - The check: every `MergeInput` must be present with the exclusion chain id the merge read.
    - On refusal: no segment changes; every claimed page is published unused in that same swap; and
      `Swapped.refused` is set.
    - `merge_run` alone counts the refusal and logs it at `LOG`, naming the inputs and what
      changed.
    - The `Installed` guard is dropped armed, removing the output's file.
  - **`ReplaceExclusions`.**
    - Each update names the exclusion chain it replaces.
    - A missing segment or a different exclusion refuses the whole delta (today it skips silently,
      manifest.rs:251–261), and `bulk_delete` raises `exclusions-refused` (XX000).
    - That is safe: the heap frees TIDs only after every index's bulk delete returns.
  - **Publication sequence**, the same for success, refusal and cancellation:
    1. lock;
    2. install;
    3. swap;
    4. `published()` on success, or drop armed on refusal;
    5. release the lock;
    6. `DirSync::sync()` on success.

    This is vacuum.rs:200–210's order.
  - Cost if wrong: one extra manifest write per refused merge, and a failed VACUUM on a lock bug.
- **R9. Goals never flip a switch.**
  - A tuple that meets a goal but fails a row is ineligible.
  - Among eligible tuples, G2 can narrow the threshold choice (R10). A missed goal stays open, in
    the README with its number and in Task 12's inputs.
  - Cost if wrong: an approved default misses a goal, visibly.
- **R10. The threshold is part of the tuple, chosen only among eligible tuples.** Round 2: partly
  stood; the selection was circular.
  - Thresholds are never picked before eligibility. Each candidate tuple carries its own threshold
    and is judged whole.
  - Among the eligible, no-cost tuples with the same switches, the default takes the largest
    threshold that meets G2. If none meets G2, it takes 4 MB when that tuple is eligible and
    cost-free, and G2 is recorded unmet.
  - Screening runs can only remove tuples (R17).
  - Cost if wrong: a smaller unit that would have helped reads doesn't ship without G2.
- **R11. Reads during inserts: preservation against the same setting, improvement against both.**
  - The all-off tuple at reuse off (K0) is compared with W0 at reuse off. The all-off tuple at reuse
    on (K0r) is compared with W0 at reuse on (§5).
  - Every tuple offered for reads during inserts (any with `pending_analyzed` or `merge_on_insert`
    on), and every tuple considered as the default, is also compared with the other W0 baseline. A
    new default must not lose to W0's default.
  - Comparisons are at equal committed work, at `fsync = on` and `off`, for top 10, counts,
    aggregates and parallel top 10.
  - Limits, for every class: QPS ≥ 1.0×, p99 ≤ 1.0×, and count retries no more than W0's (R24).
  - Cost if wrong: the gate rejects a tuple the other rows allow.
- **R12. G4 runs before Design 1's gate** (Task 6). §8 allows "any time after step 2". Cost if
  wrong: none.
- **R13. Standby rows run at `fsync = on` and `off`, for every tuple fully judged.**
  - The runs are dedicated, W0 against head, each with one local streaming standby.
  - The goal runs carry no standby.
  - Cost if wrong: twice the standby runs.
- **R14. The inserter merge's memory and scratch are budgeted from the output schema** (§4.3).
  Round 2: did not stand; reworked.
  - **Engine.**
    - `merge_needs` takes the output schema. It adds, for every output field over the live rows:
      - `dl` at 4 bytes;
      - nulls at 1 byte;
      - the extents of rows that carry one.

      It also takes every output column's `merge_column_needs` (absent columns included) and the
      row maps.
    - It calls the stop callback every 4,096 terms.
    - The tuning constants stay; the test below enforces them.
  - **AM.**
    - The budget is `maintenance_work_mem` in kB × 1024 (as vacuum.rs:128) minus `AM_BUFFERS` (the
      draft's 1 MiB `BufWriter` and two pages).
    - `memory_needed()` is checked **before** `new_chain_id` and before any claim. Over budget, or
      `output_bound()` above the insert cap, is `over_budget`, with nothing taken.
    - `write_to` gets the same budget. It re-checks with the same estimate, so the work is done
      twice; that cost is recorded as plan time.
  - **Bound.**
    - At most one inserter merge per index runs (the merge lock), and one per backend (its
      `IndexInfo`s close in turn).
    - So inserter merges hold at most min(inserting backends, indexes with `merge_on_insert`) ×
      `maintenance_work_mem` of heap, and the same count × the insert cap of scratch.
    - Mapped inputs are page cache.
  - **Proof.**
    - `tests/merge_memory.rs` wraps the global allocator, records the peak, and runs narrow and
      wide merges, the latter being old narrow segments under a schema widened to 1,000 jsonb
      paths. The peak must stay within `memory_needed()`.
    - The written bytes must stay within `output_bound()`.
  - Cost if wrong: wide merges wait for VACUUM, and the estimate walks the terms twice.
- **R15. The pre-analyzed flag is bit 31 of the entry head's `paths` field** (now §4.1's own text).
  - No W0 writer sets it: paths are capped at `MAX_JSON_PATHS = 1000` (descriptor.rs:631–638), and a
    compile-time assert keeps that true.
  - The length keeps 31 bits. Its bit 31 stays `OVERFLOW`.
  - Downgrade, exactly as W0 checks it:
    - W0 reads the body first, following an overflow chain at its true length;
    - then it rejects the record on its path count, before decoding it (pending.rs:238–240);
    - so the allocation is the record's real size, never a misread one.
  - Tests use an inline record and an overflow record (t/050 (c)).
  - Cost if wrong: a reader that bypassed `Head::parse` would see 2^31 + n paths and fail loudly.
- **R16. Pending positions are provably ordered, whatever binary wrote the list** (C4). Round 2:
  partly stood; the old proof needed every writer to be capped. Reworked with no cap.
  - **The facts.**
    - The list's pages are distinct blocks of the index, so its span (tail ordinal minus head
      ordinal) is below `meta.blocks`.
    - `meta.blocks` never decreases within an incarnation (alloc.rs:263; nothing truncates an
      index). A reset or rebuild changes the incarnation (meta.rs:213–226).
    - Every head move is a flush's swap, which raises the generation by one (manifest.rs:334–340).
      This holds for W0's writers too.
  - **The window.** A cache validated at generation g, with the head then at h, and revisited at g′
    with blocks B′ (the current count, at least every earlier one):
    - the old parts lie in [h, h + B′];
    - the head moved at most (g′ − g) × B′;
    - the new tail lies within B′ of the new head;
    - so every position compared lies within (g′ − g + 1) × B′ of h.
  - **The rule.** `cache_validity` returns:
    - `Expired` if the incarnation changed, g′ < g, or (g′ − g + 1) × B′ ≥ 2^31 (computed in
      u128);
    - `Same` if g′ = g;
    - `Moved` otherwise.

    Inside the window `serial_cmp` is exact. Expired drops the cache and counts it
    (`PENDING_EXPIRED`), even when positions look equal. A trusted revisit records g′.
  - **What it means.**
    - A 16 GiB index (2^21 blocks) trusts a cache across 1,023 swaps. An index of 16 TiB or more
      never caches its pending rows.
    - It needs no writer cooperation, so W0 primaries and mixed-version standbys are covered: no
      list cap, and no `pending-list-full` error.
    - The same rule closes W0's latent aliasing in its endpoint cache.
  - Cost if wrong: a backend idle past its window rebuilds once.
- **R17. Approval is per tuple; defaults are chosen by one procedure** (§6). Round 2: partly stood;
  the threshold escaped its tuple and fallback skipped the filter. Reworked.
  - **Tuples** (a, r, m, t) = (`pending_analyzed`, `enable_pending_reuse`, `merge_on_insert`,
    threshold):
    - K0 = (off, off, off, 4 MB);
    - K0r = (off, on, off, 4 MB);
    - Design 1 adds (on, off, off, 4) and (on, on, off, 4);
    - Design 2 adds every (a, on, m, t) with a, m ∈ {off, on} and t ∈ {1, 2, 4, 8} MB.

    That is 18 tuples in all.
  - **Screening** (Task 11): one equal-work write run per tuple at each fsync setting. A tuple that
    fails any write-benchmark row there is removed. That is the conservative direction: noise can
    only drop a tuple.
  - **Eligible:** every applicable row measured for that tuple passes its limit (R26), on the binary
    being judged. Unjudged, missing, failed or inconclusive means not eligible.
  - **Cost-free:** eligible, and no row (cost rows included, R27) is worse than W0 beyond noise.
  - **The procedure:**
    1. K0 is always fully judged. If K0 isn't cost-free, shipping stops and the parent takes it to
       the owner.
    2. Preference order, fixed now:
       - more of a, m, r on first, in the order (a, m, r) = (on, on, on), (off, on, on),
         (on, off, on), (off, off, on), (on, off, off), K0;
       - then the threshold, by R10.
    3. Survivors are fully judged in preference order. The first eligible tuple is the
       **searches column**. The first cost-free tuple is the **default**.
    4. If the searches column isn't the default, it carries a cost. The owner gets both tuples'
       numbers side by side, and the default ships until the owner decides.
    5. **A fallback** (a confirmation failure) removes that tuple and reruns steps 1–4 on the
       confirmation's numbers. It is never a step down that skips them.
  - **Confirmation.** On the final binary, with the defaults flipped, every row is judged again for
    the default, K0 and the searches column. That includes the optionless workload. Any code change
    after judging, Step 12's fixes included, repeats it.
  - Cost if wrong: long gates (see "Time").
- **R18. G3 under option B: exact accounting, no closed form** (§4.3). Round 2: did not stand.
  - G3 is reported unmet.
  - The report uses the accounting identity per VACUUM interval:

    C_end = C_start + Σ segments added by flushes − Σ (inputs removed − outputs added) by merges

    Exclusion, recycle, reclaim and schema swaps change no count.
  - Every term comes from the swap trace: `bitbm25.test_trace`, in instrumented builds only, logs
    each published swap's kind, who made it, the count before, and added and removed. The trace
    must close the identity exactly; the counters are only for comparison.
  - The unconditional upper bound is C_start plus all additions.
  - There is no claim about which segments can be inputs: a 0.6-cap and a 0.3-cap segment do merge.
    The pg test `copy_64_flushes_target_128` shows the spec's example of 64 segments.
  - Cost if wrong: none to correctness.
- **R19. An inserter merge tries the merge lock before anything else, plans from entry statistics,
  and maps only what it may merge.** Round 2: partly stood; partition grouping could map the whole
  index.
  - Under the lock it reads the manifest and generates candidates from `SegmentEntry::stats()` and
    chain bytes.
  - **Grouping under `partition_by`.**
    - It reads bounds from segments this backend already has mapped (view.rs:21's `SEGMENTS`), and
      from `map_existing` for entries at or under the insert cap, which are the only possible
      inputs.
    - An entry above the cap with no mapped segment has unknown bounds and is a **barrier**. No run
      may span it in manifest order (`left_barrier`).
    - The work per attempt is one `map_existing` (open, mmap, header check) per entry at or under
      the cap. `plan_ms` records it.
  - **Eligibility**, run by run, newest first:
    - an excluded member, an over-cap run, a missing file, a barrier or an output over the cap
      rejects that run with its reason;
    - the next run is tried, so a missing file in one run never ends the attempt.
  - VACUUM keeps `merge_all`'s dynamic loop (count, target trimming, skipped set) and `Build::Alone`
    mapping.
  - Cost if wrong: a run behind an unmapped big segment waits for VACUUM.
- **R20. Parts are planned in two steps; the engine's `merge_plan` picks compactions** (§4.2; round
  2's simpler design 1).
  - `plan_ranges` (pure) returns:
    - the parts to drop (entirely before the head);
    - the parts to keep (after the head);
    - the ranges to read:
      - a straddled part's [h, b);
      - the new tail [newest end, tail);
      - [head, tail) when nothing is kept.
  - The ranges are read and built first. Then `bitbm25::merge_plan` runs on every part's actual row
    count (excluded 0, threshold 0.0) and the run it names is merged. This repeats until it names
    none.
  - What this guarantees: every part holds more rows than all newer parts together. So there are
    at most ⌊log₂(rows / smallest)⌋ + 2 parts, and each row is rewritten O(log rows) times
    (lib.rs:2645–2665).
  - Each part keeps its row count and its serialized length, set when the part is built or
    compacted. Framing, claim counts and EXPLAIN use them, and never call `Segment::info`. Tests
    check the cached length against actual serialization.
  - Cost if wrong: more rewrites than pairwise on some batch shapes. Task 7 records compaction work
    per row added.
- **R21. The analyzed section is framed and validated completely in decode** (I9). Round 2: did not
  stand as written; reworked.
  - **Extent.** The record stores the effective extent, max(actual, dl), as the varint `extent −
    dl`. That is never negative, and is 0 when the segment records none (seg.rs:3157–3158).
    `AnalyzedField.extent` is that effective extent.
  - pg's analyzed body is a varint section length, the section, then the values half.
  - `decode_analyzed` rejects:
    - truncation, trailing bytes, a varint past 10 bytes, and a tenth byte above 1 (u64 overflow);
    - a field count above the record's own field count, field ids not strictly ascending, and a
      field id at or past the record's field count;
    - `extent < dl` (not encodable), and an extent above 2^32 − 1;
    - a term count above the bytes left, since each term takes at least two bytes;
    - a suffix longer than the bytes left;
    - a shared prefix longer than the previous term, and a reconstructed term over 2,692 bytes
      (the largest `max_token_bytes`, options.rs:94–116), which bounds reconstructed bytes by
      terms × 2,692;
    - terms not strictly ascending;
    - tf 0, a tf above the bytes left when positions are stored (each position takes at least one
      byte, checked before any allocation), and Σ tf overflowing u32 or ≠ dl;
    - positions present for a field without them, or absent for one with them;
    - a position sum overflowing u32, positions decreasing, and any position at or past the
      extent.

    It accepts zero position gaps (stacked tokens).
  - `decode_values` takes the record's column count, `column_count_for(paths)`, not paths alone
    (C9). It rejects:
    - columns not strictly ascending, which also catches duplicates;
    - a column at or past the count;
    - a value whose tag doesn't fit its column's kind;
    - a duplicate impure reference, or one that isn't a path's Int, Float or Bool sub-column below
      the count.
  - `read_varint` refuses a tenth byte above 1, for both record kinds. W0 never wrote one, so this
    rejects only corruption.
  - `verify` decodes every record through these, so nothing is left to the builder.
  - Cost if wrong: one varint per record.
- **R22. The two public SQL functions arrive through an extension version step.** Round 2: stands
  with qualification.
  - `pg/Cargo.toml` goes 0.1.0 → 0.1.1, with `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` creating
    `backend_merges()` and `segment_count(regclass)`.
  - Test-only functions are never in it. A restored test cluster binds them explicitly (R3).
  - Task 10 checks that `cargo pgrx install` copies `sql/` upgrade scripts, and the install step
    copies it if not.
  - The number is the owner's (0.1.1 is the placeholder).
  - Cost if wrong: a renamed file.
- **R23. The limit is on the encoded record, enforced while it is encoded** (§4.1). Round 2: stands
  with qualification.
  - A raw body's exact length (`encoded_len`) is checked before its buffer is allocated.
  - An analyzed body is checked as `analyze_row` writes it, so it stops one term past the limit.
  - A raw record that fits can have an analyzed record that doesn't. That is refused only with
    `pending_analyzed` on.
  - The refusal (`pending-record-too-large`, 54000) comes before any overflow chain is claimed or
    entry linked. So no oversized entry or chain is ever published.
  - A descriptor extension for the same row (a new jsonb path) may already have been published.
    The README says so.
  - Tested through `test_set_body_limit` at small limits.
  - Cost if wrong: such a row errors at insert instead of corrupting the list (W0 truncates it,
    pending.rs:53).
- **R24. Count and aggregate retries are counted, in paired instrumented builds** (round 2's simpler
  design 3). Round 2: R24's proxies did not stand.
  - W0 already counts full passes in every build (count.rs:26, 487, 502, 547, 576). The accessor
    `test_count_passes` exists in both instrumented builds.
  - Each count or aggregate reader reads it after every query. Retries are passes beyond one.
  - The limit is a retry rate no higher than W0's in the paired run. Release builds still decide
    the latency rows.
  - Cost if wrong: one extra pair of instrumented runs per judged tuple.
- **R25. Reader memory: exact counters decide, footprint corroborates.** Round 2: partly stood; a
  lifetime peak couldn't isolate the pending view or workers.
  - **Decisive.** EXPLAIN ANALYZE's summed counters give `pending_bytes` and `pending_peak` (the
    compaction peak) over every participant, workers included. They are compared with the bytes of
    one fresh pending segment for the same list, which is what W0 holds.
    `test_pending_single_bytes(index)` in the instrumented head build measures it; by the property
    test it equals W0's.
  - **Corroborating.** macOS `proc_pid_rusage(RUSAGE_INFO_V4)` `ri_phys_footprint` deltas, taken
    per query on warmed reader backends and paired against W0. Lifetime peaks are reported, not
    judged.
  - Cost if wrong: macOS-only corroboration.
- **R26. Generous limits apply only to tuples with the option that earns them.**
  - The single-row INSERT limits (1.5× `standard`, 3.0× others), the 10-row transaction limit
    (1.15×) and the WAL limits (1.10×, 1.25× with positions) exist because `pending_analyzed`
    moves analysis into inserts. They apply only to tuples with it on.
  - The `merge_on_insert` WAL limit (1.5× against the same tuple with merge off) applies only to
    tuples with merge on.
  - For a tuple with the option off, the same rows are held to "not worse than W0 beyond noise".
    That includes K0.
  - Cost if wrong: an all-off tuple that loses 1% beyond noise is ineligible.
- **R27. Rows without a spec limit that can show a new cost are cost rows.**
  - Cost rows decide no eligibility. Any ratio worse than W0 beyond noise is a remaining cost (R17).
  - They are:
    - first-use INSERT time per analyzer (the dictionary load moves from first read to first
      insert);
    - lifetime footprint peaks;
    - all-resource-manager WAL;
    - the share of p99 transactions that flushed or merged.
  - Cost if wrong: the owner sees more costs.

## Calls left to the builder (§10), made here

- **Record layout.** The engine owns the section; G4 may change it, and the property test and
  `decode_analyzed` follow.
  1. a varint count of present fields;
  2. per field, ascending: varint field number, varint `dl`, varint `extent − dl` (the effective
     extent, R21), varint term count;
  3. per term: varint shared-prefix length, varint suffix length, the suffix bytes, varint tf;
  4. when the field stores positions, each term's tf positions as varint gaps (zero allowed).

  pg frames it (R21) and puts `OwnedRow`'s values and impure columns after it, encoded as today.
- **Compaction rule:** R20.
- **Merge-lock tag:** R6.
- **Counter function:** `bitbm25.backend_merges()` with the contract's columns, process-local like
  `backend_flushes`. Beside it, `bitbm25.segment_count(index regclass)` reads the manifest only.
- **Buffer reuse:** one `RowAnalyzer` per descriptor per backend (R1), and `append`'s body buffer,
  both shrunk after an oversized row.
- **Test instruments:** the GUC `bitbm25.test_trace` and the GUC `bitbm25.test_pause_chain`. The
  latter makes the new point `bitbm25-chain-after-first-page-of` fire only for that chain id. Both
  are test builds only.
- **Test files:** as listed under "Files".
- **`ambulkdelete` and missing cache files:** unchanged. It still builds them under the structure
  lock (`Build::Alone`), and now under the merge lock too. Task 11's maintenance-wait rows measure
  the waits this causes.

## Open for the owner

1. **The default when a cost remains** (§6). R17 gives the procedure; what remains is the owner's
   choice between two columns:
   - **Favour searches**: the first eligible tuple in preference order, likely (on, on, on, t*).
   - **Favour single-row inserts**: the first cost-free tuple, likely K0r or K0.

   The second ships until the owner chooses. *Recommendation:* keep the cost-free tuple as the
   default unless G4 brings the INSERT and first-use costs within noise. Ship the searches tuple
   documented as the `fastupdate`-like choice. A flip later is one constant plus a confirmation
   (Task 11, Step 9).
2. **The extension version for the catalog step** (R22).
   - Choices: 0.1.1, or fold the functions into 0.1.0 with no upgrade path (it is unreleased).
   - *Recommendation:* 0.1.1. The physical-upgrade test needs a step, and a released 0.1.0 would
     need one anyway.
3. **G3 is unmet under option B** (R18). §4.3 routes it to option A.
   - Choices: write option A's spec after Task 11's accounting, or accept B's measured counts.
   - *Recommendation:* write it from Task 11's numbers. The swap trace shows where the segments come
     from (per-flush additions against merges skipped), which is what option A must change.
4. **Gate time.** About 14 hours per fully judged tuple, plus 18 screening runs.
   - Choices: judge in preference order and stop at the first cost-free tuple (the plan), or judge
     every survivor.
   - *Recommendation:* the plan's order. It satisfies §6, since unjudged tuples are simply
     ineligible.

## Review Focus

1. **Record columns and descriptors** (C9, C12).
   - What: `column_count_for` against `path_columns`, one captured descriptor per build, and the
     race test.
   - Tests: `jsonb_typed_columns_exact`, `decode_values_refusals` (Task 2), t/050 (d) (Task 3).
2. **Merge memory** (C10, R14).
   - What: schema-aware `memory_needed`, `output_bound`, the refusal before chain id or claim, and
     the allocator proof.
   - Tests: `merge_peak_within_estimate` (Task 9), `wide_schema_over_budget` (Task 9),
     `over_budget_left` (Task 10).
3. **Interrupts** (R7):
   - `abandon` and `release` of exact pages;
   - the sweep before early returns;
   - the non-retryable error kind;
   - `errored` counting;
   - the six injection points.

   Tests: t/051 (a), t/049 (d), `released_pages_exact` (Task 10).
4. **WAL attribution** (I16).
   - What: block references by relfilenode, XLOG FPI plus Generic, each record once, flushed
     boundaries, the drain.
   - Tests: `test_walattr_*` (Task 5).
5. **Default selection** (C5, R17, R26, R27): eligibility before choice, the same rules on
   fallback, confirmation after any change.
6. **Positions** (C4, R16).
   - What: the blocks-based window, W0-written lists, mixed-version standby.
   - Tests: `cache_validity_rule`, `endpoint_cache_across_wrap` (Task 3), t/050 (e) (Task 4).
7. **Parallel claims** (C2).
   - What: one search claim with one logical segment for kind 2, DSM-summed counters, rescoring
     across the cap.
   - Tests: `parallel_parts_*` (Task 4).

---

## Files

Engine (`src/`):
- `analyzed.rs` (new: T1, T6), `seg.rs` (T1, T4), `lib.rs` (T1, T4, T9), `analyzer.rs` (T1, T6),
  `column.rs` (T9);
- `tests/write_path.rs` (new: T1, T4, T6), `tests/merge_memory.rs` (new: T9).

Extension (`pg/`):
- `src/pending.rs` (T2, T3, T8, T10), `src/row.rs` (T2), `src/view.rs` (T2, T3, T4), `src/verify.rs`
  (T2), `src/am.rs` (T2, T10), `src/vacuum.rs` (T9, T10), `src/merge.rs` (new: T9, T10);
- `src/options.rs` (T2, T10, T11), `src/descriptor.rs` (T2, T8);
- `src/page/manifest.rs` (T8, T9, T10), `src/page/meta.rs` (T3), `src/page/alloc.rs` (T10),
  `src/page/chain.rs` (T2, T10);
- `src/scan/exec/parallel.rs` (T2, T4), `src/scan/exec.rs` (T4), `src/cache.rs` (T8, T10);
- `src/scale.rs` (T11), `src/sql.rs` (T10), `src/testing.rs` (T2, T3, T4, T9, T10), `src/inspect.rs`
  (T1, T2, T9), `src/diag.rs` (T1), `src/lib.rs` (T2, T9);
- `src/write_path_tests.rs` and `src/test_helpers.rs` (new: T2 onward);
- migrated callers and fixtures:
  - `src/pending_tests.rs`, `src/pending2_tests.rs`, `src/vacuum_tests.rs` (T2);
  - `src/diag_tests.rs` (T1, T2);
  - `src/scale_tests.rs` (T2, T4: the `pending_delta_*` tests are turned around);
  - `src/parallel_tests.rs` (T4);
- `specs/insert_merge.spec` and `expected/insert_merge.out` (new: T10);
- TAP, new:
  - `t/049_insert_waits.pl` (T8, T10);
  - `t/050_pending_records.pl` (T2, T3, T4, T10);
  - `t/051_insert_merge.pl` and `t/052_segment_accounting.pl` (T10);
  - `t/053_pending_parts.pl` (T4);
- `t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl` (T10);
- `sql/pg_bitbm25--0.1.0--0.1.1.sql` (new) and `Cargo.toml`'s version (T10);
- docs:
  - `README.md` (T2, T4, T8, T10, T11);
  - `docs/errors/*` and `docs/errors/README.md` (T1, T2, T9);
  - `docs/functions/backend_merges.md` and `segment_count.md` (new: T10);
  - `docs/llms.txt`.

open-search-bench (`wp-bench`):
- T5:
  - `bench/writes.py`;
  - new: `bench/writepath.py`, `bench/writepath_rows.py` (ported from bitbm25-wpcheck's
    `bench/wpcheck/gen_rows.py` and `cjk_rows.py`), `bench/analyzers.py`, `bench/footprint.py`,
    `bench/walattr.py`, `bench/tuples.py`;
  - `tests/test_writes.py`, `tests/test_writepath.py` (new).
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
  - `pg/src/diag.rs` (the `ENGINE_IDS` row, line 252), `pg/src/diag_tests.rs` (its id list);
  - `pg/docs/errors/analyzed-row-invalid.md` and its row in `pg/docs/errors/README.md`;
  - `pg/src/inspect.rs` (`ERROR_PAGES`), `docs/llms.txt`.

**Interfaces:** the engine block of the contract.
- `analyze_row` tokenizes through `field_tokens` for every field, the single-field Collapse case
  included.
  - It computes `dl` and tf as `commit` does, and the effective extent max(max(p + 1), dl).
  - It sorts and de-duplicates per field.
  - It checks `limit` after each term.
- `add_row`'s own path stays as it is (REINDEX's row in §5 guards it).
- `add_analyzed` re-checks what `commit` guarantees: terms ascending, tf ≥ 1, positions below the
  extent, and positions present exactly when the field stores them.

- [ ] **Step 1: Write the failing tests** (`tests/write_path.rs`, the xorshift `Rng` of
  `tests/query_shape.rs`). All RED, because the items don't exist.
  - `analyzed_rows_build_identical_segments` (§4.1's property test). The cases:
    - **Analyzers:** every analyzer in `tests/analysis.rs::every_tokenizer()` (353–369) for the
      build, copied into the file. Each also runs with ` stop=english stem=english` and
      ` case=preserve` where they parse; a refused form is skipped by name.
    - **Stacked tokens.** The n-gram analyzers and `jieba` search mode stack tokens, so cases occur
      where the actual extent < dl and where zero position gaps appear. The test asserts that both
      occur.
    - **Positions** on and off.
    - **Schemas:** one field; three fields, one of them `Many` under each gaps mode; and one with
      covered values and an impure column.
    - **Rows:** each case is 300 random rows from a vocabulary that mixes ASCII, accents, CJK,
      Hangul and emoji. The rows always include:
      - zero-term fields (`''`, `' '`, stop words only, `ARRAY[]`, `ARRAY['']`, `ARRAY[NULL]`, an
        over-long token under `long=discard`);
      - repeated terms;
      - NULL fields, and every field NULL.
    - **Check:** segment A is built by `add_row`. Segment B is built by `analyze_row`, then
      `decode_analyzed`, then `add_analyzed`. The `write_to` bytes must be equal.
    - Seeds 0..8. The whole run stays under 90 s at the test profile.
  - `analyzed_section_round_trips`: `decode_analyzed(analyze_row(x))` gives fields whose
    `term(i)`s and `dl` equal those derived from `field_tokens` directly. `extent` equals
    max(actual extent, dl), the segment's effective extent.
  - `analyzed_section_under_wider_schema`: a section written under 2 fields decodes under 4 with
    fields 2 and 3 None. It builds a segment byte-equal to `add_row` with those fields NULL.
  - `analyzed_section_refusals`: each case of R21's list for `decode_analyzed` gives `InvalidData`
    with id `analyzed-row-invalid`.
    - These cases each return promptly, with the test's allocation counter below 64 kB:
      - a term count of 2^60;
      - a tf of 2^31 with positions and three bytes left;
      - a 10-byte varint ending in 0x02;
      - a front-coded run whose reconstructed term would pass 2,692 bytes.
    - Zero position gaps decode.
  - `analyze_row_limit`: `limit = 1000` on a 10 kB row gives `pending-record-too-large` with `out`
    at most 1000 bytes plus one term.
  - `analyze_row_interrupts`: a 1M-token text with `interrupt(|| true)` gives `Interrupted`. The
    callback was called every 4,096 tokens (counted).
  - `row_analyzer_retains_little`: after a 50 MB row and then a 100-byte row, `retained_bytes()`
    ≤ 1 MiB.
  - Preservation: `diag_tests`'s id coverage and the errors README index pass with the new id
    listed (positive control: removing the README row fails it).
- [ ] **Step 2: Run** `cargo test --test write_path` → fails (no such items).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test write_path`, then with the shipped features (check disk
  first). Then run the existing engine suites (`cargo test`) and `cd pg && cargo pgrx test pg18
  diag_` → pass.
- [ ] **Step 5: Commit** `engine: RowAnalyzer::analyze_row and Builder::add_analyzed, proven equal to add_row`.

### Task 2 (pg): Records in `aminsert`, the flush, readers' full builds, upgrade and downgrade

**Files:**
- Modify:
  - `pg/src/pending.rs`: `Head`, `ANALYZED_PATHS`, `body_limit`, `PendingRow`, `scan`, `append`,
    `decode_rows`, `flush_all`; `read_pending` removed;
  - `pg/src/row.rs`: split `encode`, `encoded_len`, `decode_values`, `read_varint`'s tenth byte;
  - `pg/src/descriptor.rs`: `field_count_for`, `column_count_for`, `with_row_analyzer`;
  - `pg/src/am.rs`: analyze in `aminsert`;
  - `pg/src/view.rs`, `pg/src/verify.rs`, `pg/src/scan/exec/parallel.rs`: full builds and
    claimants from `PendingRow`, under the captured descriptor;
  - `pg/src/options.rs`: the `pending_analyzed` reloption, the three default constants, and the
    NULL branches;
  - `pg/src/page/chain.rs`: `read_chain` allocates as it walks and checks excess bytes before
    copying;
  - `pg/src/testing.rs`:
    - new: `test_pending_kinds`, `test_pending_bodies`, `test_rewrite_pending_body`,
      `test_append_head`, `test_field_stats`, `test_read_chain`, `test_set_body_limit`;
    - new, shared with TAP: `test_entropy_text`, `test_search_bits`, `test_twin_bits`;
    - `test_pending_json` moved to `PendingRow`;
  - `pg/src/inspect.rs`, the error page `pending-record-too-large` and its README row;
  - `pg/src/lib.rs`: `mod write_path_tests; mod test_helpers;`;
  - `pg/src/scale_tests.rs`, `vacuum_tests.rs`: private helpers deleted, calls moved to
    `test_helpers`;
  - `pg/src/pending_tests.rs`, `pending2_tests.rs`: callers migrated, fixtures pinned raw;
  - `pg/README.md` ("How it stores and maintains the index": records, the encoded-record limit,
    the upgrade note);
  - `docs/llms.txt`.
- Create: `pg/src/write_path_tests.rs`, `pg/src/test_helpers.rs`, `pg/t/050_pending_records.pl`.

**Interfaces:** the contract's `pending.rs`, `descriptor.rs`, `row.rs`, `chain.rs` and `options.rs`
blocks. Test helpers (test builds):
```rust
fn test_pending_kinds(index: pg_sys::Oid) -> Vec<String>;              // 'raw' | 'analyzed', '+overflow' when long
fn test_pending_bodies(index: pg_sys::Oid) -> Vec<Vec<u8>>;
fn test_rewrite_pending_body(index: pg_sys::Oid, n: i32, body: &[u8]); // inline entry n, CRC recomputed
fn test_append_head(index: pg_sys::Oid, len_field: i64, paths_field: i64, chain_bytes: &[u8], chain_pages: i32); // a raw head as given
fn test_field_stats(index: pg_sys::Oid, field: i32) -> (i64 /* rows with the field */, i64 /* Σ dl */); // segments + pending
fn test_read_chain(index: pg_sys::Oid, first: i64, chain_id: i64, bytes: i64, pages: i32) -> (String /* ok | the ReadError */, i64 /* peak bytes allocated */);
fn test_set_body_limit(bytes: i64);                                    // this backend; 0 restores MAX_BODY
fn test_entropy_text(seed: i32, bytes: i32) -> String;                 // random distinct hex words
fn test_search_bits(index: pg_sys::Oid, query: &str, k: i32) -> String; // "id:bits,..." through that index's own view
fn test_twin_bits(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>) -> String; // 'ok' | the first difference
```
How the pieces behave:
- `aminsert` analyzes after the final descriptor is known (after `extend` and the second
  conversion), through `with_row_analyzer(&desc, ..)`.
- The body is built against `body_limit()` before `link` takes any buffer lock and before any
  overflow chain is claimed.
- `Head::parse` is the only reader of head bytes.
- A record's field count is `field_count_for(head.paths)` and its column count is
  `column_count_for(head.paths)`.
- Raw records decode with W0's `OwnedRow::decode`, unchanged except `read_varint`.
- Analyzed records decode as follows:
  - the framed section goes through `decode_analyzed`;
  - the rest goes through `decode_values`;
  - every byte must be consumed.
- A decode failure of either kind raises `index-corrupted`, with the engine's message as detail.
  `verify` decodes every record.
- Every full build decodes under the descriptor its view captured:
  - `open`'s `desc` is passed into `pending_segments`;
  - `verify` uses the descriptor of the meta it read;
  - the parallel claimant uses the leader's.
- `p.bytes` still counts body bytes. The flush routes by `PendingRow::values()`, unchanged.

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`; `max_mutable_segment_size =
  67108864` unless stated).
  - RED:
    - `analyzed_records_exact`:
      - Two indexes on one table, `pending_analyzed` false and true; 300 inserts.
      - `test_pending_kinds` is all `analyzed` on the second.
      - `twin_bits` over 20 queries is equal.
      - Then `flush_all` on both: equal again, and equal to a fresh index (no deletes).
      - Positions off and on, under:
        - `tokenizer = 'unicode'`;
        - `tokenizer = 'whitespace'`;
        - `tokenizer = 'unicode', stemmer = 'en', stopwords = 'en'`;
        - `tokenizer = 'ngram', ngram_min = 1, ngram_max = 3`.
    - `mixed_lists_exact`: batches of 50, with `ALTER INDEX .. SET (pending_analyzed = ..)` toggled
      between them. Kinds alternate per batch. The raw twin is equal before and after `flush_all`.
    - `zero_term_rows_exact`:
      - a table with `body text` and `tags text[]`, holding the zero-term values beside NULLs and
        normal rows;
      - `test_field_stats` for both fields equals the raw twin's and a fresh index's;
      - `twin_bits` is equal.
    - `jsonb_typed_columns_exact` (C9). An index on `doc jsonb` with no declared covered columns,
      `pending_analyzed` true, and a raw twin.
      - Rows `{"a": 1}`, `{"b": true}`, `{"c": "x"}`, then `{"a": "text"}`, a number path holding a
        string, which marks Int and Float impure.
      - Later rows add path `d` after records exist.
      - For each record, `column_count_for(paths)` equals 3, 5, 6, 7 as the paths appear. The test
        prints them.
      - Every record decodes. `twin_bits` is equal, including typed filters (`doc.a > 0`), and
        covered output of `doc.a` and `doc.b` through `twin_tables`.
      - `flush_all` succeeds. A `partition_by` on a number path routes the analyzed records to the
        same ranges as raw.
      - At W0's rule (columns = base + paths), the second record's typed columns would be refused.
        This test fails there.
    - `decode_values_refusals`: for each `decode_values` case of R21, `test_rewrite_pending_body`
      with a recomputed CRC. A query gives `index-corrupted`, and so does `bitbm25.verify`.
    - `analyzed_overflow_round_trip`: a 200 kB `entropy_text` body with positions gives
      `analyzed+overflow` (asserted). The twin is equal, and `flush_all` takes it.
    - `analyzed_overflow_crc_checked`: corrupting one byte of that record's chain (as
      `pending2_tests::overflow_crc_checked`) → `index-corrupted`.
    - `malformed_records_refused`: for each `decode_analyzed` case of R21, a rewritten body with a
      recomputed CRC.
      - A query gives `index-corrupted` with the engine's message, and so does `bitbm25.verify`.
      - A valid record with zero position gaps reads.
    - `head_fixtures` (§4.1), through `test_append_head`:
      - (i) A W0-style raw overflow head whose length has bit 30 set (`len = 2^30 + 5 | OVERFLOW`,
        `paths = 3`) over a real one-page chain. `Head::parse` gives raw, length 2^30 + 5, paths 3.
        A read raises `index-corrupted` (the chain's `Length`), and `test_read_chain`'s peak
        allocation stays under 2 MB.
      - (ii) A flagged head (`paths = 3 | 2^31`) parses as analyzed with paths 3.
      - (iii) `paths = 2^31 - 1` without the flag is raw and refused by the paths check.
    - `read_chain_bounds` (C11), through `test_read_chain`:
      - a plausible oversized reference (bytes = 1 GiB, pages = 3, over a real 3-page chain) →
        `Length`, with peak allocation under 2 MB;
      - a short chain (declared bytes above what the pages hold) → `Length`;
      - excess data (declared bytes below what the pages hold) → `Length` with no panic;
      - a page count past the chain's end → `StampMismatch`.
    - `claim_through_large_manifest` (C11): on an index whose manifest chain spans three pages
      (many segments from small flushes), a flush (`claim_within`, then `free_now`, then
      `read_manifest`, then `read_chain`, under the metapage lock) succeeds. A metapage
      re-acquisition inside `read_chain` would self-deadlock here.
    - `jsonb_paths_between_records`: following `pending2_tests::insert_discovers_path`, records
      written before a new jsonb path decode NULL for it. The twin is equal on the new and old
      paths.
    - `partition_by_flush_from_records`: a `partition_by` index whose analyzed records span three
      ranges. `flush_all` writes one segment per range touched, and the twin is equal.
    - `body_limit_refused` (R23), through `test_set_body_limit`:
      - with the limit at 4,000 bytes, a raw record of 3,900 encoded bytes is written;
      - the same row under `pending_analyzed` with `tokenizer = 'ngram', ngram_min = 1, ngram_max
        = 3` (about 3× expansion) raises `pending-record-too-large` (54000);
      - afterwards `test_pending_kinds` and the overflow-chain count are unchanged, and
        `test_page_accounting` shows nothing in flight;
      - a raw record of 4,100 bytes is refused before allocation (`encoded_len`);
      - with the limit at 4,000, `MAX_BODY` passes `(1 << 31) - 1` (a unit check of
        `body_limit`).
    - `twin_bits_detects_difference` (I10): twins with `k1 = 1.2` and `k1 = 1.3` report a
      difference.
    - `option_defaults_without_reloptions`: on an index with no `WITH` (`rd_options` NULL),
      - `pending_analyzed()` equals `PENDING_ANALYZED_DEFAULT`;
      - `flush_bytes()` equals `FLUSH_BYTES_DEFAULT`;
      - after `ALTER INDEX .. SET`, they read the set values.
  - Preservation:
    - `raw_records_unchanged_when_off`: with the option false, each body is byte-equal to
      `OwnedRow::encode` of the same row. A row of 300 kB (overflow) is included. The positive
      control is the same row with the option true, whose body differs.
    - The existing `pending_tests` and `pending2_tests` pass, raw pinned.
  - `t/050_pending_records.pl` (R3):
    - (a) **Upgrade** (§7; skip without `BITBM25_PREV_INSTALL`):
      1. A node on W0 builds an index and appends raw records, one of them an overflow.
      2. A backup is restored on the new binary (`init_from_backup`). The test bindings are
         created (R3).
      3. It sets `pending_analyzed = true` and inserts more.
      4. It answers exactly over the mixed list: Task 3 adds `test_reference_check`; until then
         the raw twin is used.
      5. Then VACUUM, and `verify`. Task 10 adds the catalog step.
    - (b) **Standby**: a streaming standby answers exactly over analyzed records, inline and
      overflow, before and after the primary flushes them.
    - (c) **Downgrade** (§4.1; skip without the variable):
      1. The new node writes, in two indexes, an inline analyzed record in one and an overflow
         analyzed record in the other.
      2. Then `ALTER INDEX .. RESET (pending_analyzed)` (W0 then meets no unknown option, while the
         flagged records stay pending), and `CHECKPOINT`.
      3. A backup is restored on W0's install. Each index's query fails with `index-corrupted`
         whose DETAIL names 2147483648 + paths (W0's message, pending.rs:239).
      4. Checks: `pg_postmaster_start_time()` is unchanged, the log has no "out of memory" and no
         "terminated by signal", and `SELECT 1` answers after each.
- [ ] **Step 2: Run** `cargo pgrx test pg18 analyzed_` (and the rest by name) → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.**
  - The new tests and the pending, pending2, row, partition_by, parallel and verify suites, on 18
    and 17.
  - `CHECK18` with `BITBM25_PREV_INSTALL` unset.
  - t/050 once with the variable set to `gate-wp/pgrx-prev` → pass. Ledger t/050 (c)'s errors
    verbatim.
  - Check the bound symbols with `nm -gU <pkglibdir>/pg_bitbm25.dylib | grep _wrapper`.
  - `pgrx-prev` is made as follows:
    - `/bin/cp -cR $PGRX_HOME/18.7/pgrx-install /Volumes/ExternalData/gate-wp/pgrx-prev`;
    - `cd /Volumes/ExternalData/gate-wp/src/pg` at `3896a05`;
    - `cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config /Volumes/ExternalData/gate-wp/pgrx-prev/bin/pg_config`.

    Task 5 turns this into `setup.sh install prev`.
- [ ] **Step 5: Commit** `pg: pre-analyzed pending records behind pending_analyzed`.

### Task 3 (pg): The exactness reference, ordered positions, the endpoint cache in both modes, the captured descriptor

**Files:**
- Modify:
  - `pg/src/page/meta.rs`: `serial_cmp`;
  - `pg/src/view.rs`:
    - the cache records the generation it was validated at;
    - `cache_validity` (R16);
    - W0's endpoint reuse is kept in both modes;
    - `between` is replaced by `serial_cmp`;
    - the injection point `bitbm25-pending-before-decode` goes after the view's capture and before
      its records are decoded;
  - `pg/src/testing.rs`:
    - `test_reference_check` and its switch;
    - `test_set_pending_ordinal`, `test_advance_generation`, `test_pending_counters`,
      `test_pending_single_bytes`;
    - the GUC `bitbm25.test_trace`;
  - `pg/src/write_path_tests.rs`, `pg/t/050_pending_records.pl` (d).

**Interfaces:**
```rust
// view.rs (the contract's Validity and cache_validity)
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))] pub(crate) static PENDING_EXPIRED: AtomicU64;
// testing.rs (test builds)
fn test_reference_check(index: pg_sys::Oid, query: &str) -> String;     // 'ok' | 'unstable' | the first difference
fn test_set_pending_ordinal(index: pg_sys::Oid, ordinal: i64);          // needs a used, empty list (head == tail, tail.block != 0):
                                                                        // rewrites the tail page's stamp ordinal and the metapage's
                                                                        // head and tail ordinals in one Generic WAL record
fn test_advance_generation(index: pg_sys::Oid, n: i64);                 // meta.generation += n
fn test_pending_counters() -> (i64 /* builds */, i64 /* part builds */, i64 /* rows added */, i64 /* compactions */, i64 /* rows rewritten */, i64 /* expired */, i64 /* build µs */);
fn test_pending_single_bytes(index: pg_sys::Oid) -> i64;                // one fresh segment over [head, tail): W0's pending segment size
// GUC bitbm25.test_trace (bool, SUSET, test builds): LOG lines
//   "bitbm25 swap: index=<oid> generation=<g> kind=<flush|merge|exclusions|recycle|reclaim|schema> who=<inserter|vacuum|other> before=<n> added=<a> removed=<r>"
//   "bitbm25 insert merge: index=<oid> selected=<chain ids> pages=<runs>"     (Task 10 emits this one)
```
How it behaves:
- **Off** (`enable_pending_reuse = off`): W0's reuse of the cached segment while both endpoints
  are unchanged (view.rs:82–85), under R16. When the endpoints move, the whole list is rebuilt
  from records.
- **On**: this task keeps W0's base-plus-delta under R16. Task 4 replaces it with parts.

- [ ] **Step 1: Write the failing tests.**
  - RED:
    - `serial_cmp_wraps`:
      - (u32::MAX, 5) < (0, 0) < (1, 0);
      - (7, 3) < (7, 4);
      - positions 2^31 − 1 pages apart order correctly in both directions;
      - equal positions compare equal.
    - `cache_validity_rule` (pure):
      - the same generation → `Same`;
      - B = 2^21, age 1,023 → `Moved`; age 1,024 → `Expired`, also when the positions are equal;
      - B = 100, age 21,474,835 → `Moved`; age 21,474,836 → `Expired`;
      - B = 2^31 at age 0 → `Expired`;
      - g′ < g → `Expired`;
      - another incarnation → `Expired`.
    - `idle_reader_rebuilds`:
      - one query builds the cache;
      - `test_advance_generation(n)`, with n computed from the index's `meta.blocks` to land just
        past the window, then a query: `expired` +1, builds +1, reference `ok`;
      - at n just inside the window: builds +0.
    - `endpoint_cache_across_wrap`:
      - insert one row and `flush_all`: the list is used and empty, with a real tail page;
      - `test_set_pending_ordinal(idx, 4294967293)`;
      - batches crossing four pages, each followed by `test_reference_check` `ok` on 20 queries;
      - then `flush_all`, more batches, `ok`.
    - `reference_check_detects_difference`: with the reference told to leave out its last pending
      record (a test switch), `test_reference_check` reports a difference.
    - `trace_logs_swaps`: with `bitbm25.test_trace` on, a flush logs one swap line with `added`
      equal to the flush's segments. Its positive control: off logs none.
    - `t/050` (d), **the captured descriptor** (C12). Session A, a reader with reuse off and then
      on, parks at `bitbm25-pending-before-decode`:
      1. Session B inserts a row with a new jsonb path, publishing descriptor D+1, and commits.
      2. A wakes. Its build decodes under D, and its answer equals `test_reference_check`'s
         reference.
      3. Run for raw records and for analyzed ones, and for the full build and the parallel
         claimant build. Task 4 adds incremental and straddling builds.
      4. At W0's rule (`read_pending` under the current descriptor), raw records reach the
         builder with more fields than its schema, and the engine refuses them. The test fails
         there.
  - Preservation:
    - `static_list_built_once`: 300 inserts, then 50 queries. Builds rise by exactly 1, with reuse
      off and with it on. The positive control is one more insert, after which builds rise by 1
      again.
    - `scale_tests::pending_delta_*` still pass (Task 4 turns them around).
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests, `scale_tests` and the pending suites on 18 and 17, then
  `CHECK18` (t/009, t/050) → pass.
- [ ] **Step 5: Commit** `pg: exactness reference, blocks-bounded pending positions, endpoint reuse in both modes, one descriptor per build`.

### Task 4 (engine + pg): Per-backend parts and the parallel claim contract

**Files:**
- Modify:
  - `src/lib.rs`: `Merge::finish` (R2);
  - `src/seg.rs`: `Segment::write_to`;
  - `tests/write_path.rs`;
  - `pg/src/view.rs`: `PendingPart`, `plan_ranges`, the parts cache, `View.pending`,
    `PendingSource::Parts`, `open_entries`;
  - `pg/src/scan/exec/parallel.rs`: `publish`, `start`, `part`, `all_parts`, the frame, and the
    DSM counters (39–72, 184–199, 480–492);
  - `pg/src/scan/exec.rs`: the `HostCounters` fields. EXPLAIN ANALYZE gains "Pending Parts",
    "Pending Built", "Pending Bytes", "Pending Peak" and "Pending Rewritten"; the expected outputs
    that list host counters are updated, each ledgered;
  - `pg/src/testing.rs`: `test_pending_parts`;
  - `pg/src/write_path_tests.rs`, `pg/src/parallel_tests.rs`;
  - `pg/README.md`: the `bitbm25.enable_pending_reuse` row (line 464).
- Create `pg/t/053_pending_parts.pl`. Add to `pg/t/050_pending_records.pl` (e).
- Turn around: `scale_tests::pending_delta_equals_fresh`, `pending_delta_across_flush` and
  `pending_reuse_off` (base-plus-delta counters), replaced by the tests below.

**Interfaces:** the contract's `view.rs` and `HostCounters` blocks, plus:
```rust
fn test_pending_parts(index: pg_sys::Oid) -> Vec<(i64 /* rows */, i64 /* cached len */, i64 /* actual Segment::write_to len */)>; // oldest first
// parallel.rs: pending_kind 0 none; 1 parts: u32 count, per part from (10 bytes), to (10), u64 rows, u64 len, bytes;
// 2 entries: one search claim at index = entries.len(), one logical segment built from the leader's [head, tail)
```
How the parts are kept (reuse on):
1. **On a revisit**, `cache_validity` (R16) decides. `Expired` drops every part.
2. `plan_ranges` names the parts to drop and keep and the ranges to read. Each range is read under
   the view's captured descriptor and built into one part:
   - analyzed records through `add_analyzed`;
   - raw ones through `add_row`.

   Its rows and its serialized length are recorded.
3. **Compaction** (R20). While `merge_plan` over the parts' row counts names a run, the run is
   merged by `Merge::in_schema(captured schema, ..).finish()`, with its rows and length recorded.
   `pending_rewritten` adds the run's rows, and `pending_peak` the live bytes during the merge.
4. **A generation bump alone** (merge, exclusion swap, `Recycle`, descriptor extension) keeps every
   part, within R16.

Off: Task 3's endpoint cache.

The parallel contract (C2):
1. **Shipping.** When parts are needed (`!matcher || rescores`), the leader frames its parts from
   their cached lengths: 4 + Σ (36 + len). It compares that with `parallel_pending_bytes` before
   any DSA allocation.
   - At or under the cap: kind 1, with its parts serialized oldest first by `Segment::write_to`,
     and `nparts = entries + count`.
   - Over it: kind 2, and `nparts = entries + 1`.
2. **Claims.** `Parallel::part(i)`:
   - i < entries → the entry's part;
   - kind 1 → pending part i − entries;
   - kind 2 → only i = entries.
3. **Kind 2's one logical segment.** Every participant that needs the pending rows builds the same
   single segment from the leader's [head, tail) under the leader's descriptor, at most once
   (`self.pending`). That covers:
   - the claimant of i = entries;
   - every rescoring participant through `all_parts`;
   - the leader, whose own parts aren't used for kind 2.

   `pending_built` counts these builds, which may repeat across participants. Each participant's
   pending index i = entries names the same rows, so `RowAt::among(i)` agrees.
4. **Order.** The leader and every worker hold the kind-1 parts in the shipped order: the leader
   from its own view, workers from the frame. A worker checks that the frame's positions run
   contiguously from the leader's head to its tail, and raises an internal error otherwise.
5. **Counting.** `part_search` counts every claim with i ≥ entries as pending. The counters are
   summed through `Shared.counters` (now 17 wide), so the leader's EXPLAIN sees the workers'.

- [ ] **Step 1: Write the failing tests.**
  - Engine, RED:
    - `merge_finish_equals_write_to`: `Merge::finish` then `write_to` gives the same bytes as
      `Merge::write_to`.
    - `segment_write_to_equals_builder`: a built segment's `write_to` bytes equal
      `Builder::write_to`'s.
  - pg, reuse on, RED:
    - `plan_ranges_cases` (pure). Each case asserts keep, drop and read:
      - no parts gives [head, tail);
      - the head inside the first of [a, b) and [b, c) drops it, keeps [b, c), and reads [h, b) and
        [c, tail);
      - every part before the head gives [head, tail);
      - all of this across the ordinal wrap.
    - `pending_parts_reference_exact`: eight batches of 50, each followed by
      `test_reference_check` `ok` on 20 queries.
      - `test_pending_parts` rows read [50], [100], [100, 50], [200], [200, 50], [200, 100],
        [200, 100, 50], [400].
      - Every cached length equals the actual one.
      - Rows added rise by exactly 50 per batch.
    - `parts_descending_batches`: batches of 180, 179, …, 1, which is 16,290 rows (under the
      16,384-row trigger; 64 MB threshold).
      - The part count never exceeds ⌊log₂ 16,290⌋ + 2 = 15. The pairwise rule keeps 180.
      - Every 20th batch is reference-exact.
    - `parts_irregular_batches`: seeded random batch sizes 1–500. The bound holds after each batch,
      and the answers are reference-exact.
    - `parts_survive_generation_bump`: between batches, `bitbm25.test_republish` and a bulk
      delete's exclusion swap. Neither raises part builds nor rows added, and the answers are
      exact.
    - `parts_across_ordinal_wrap`: Task 3's used-empty-list set-up near `u32::MAX`; batches across
      the wrap; a flush; more batches; exact throughout.
    - `parts_idle_reader_expire`: parts built, then `test_advance_generation` past the window. The
      next query counts one expiry, rebuilds every row, and is exact.
    - `parts_over_toggled_records`, `parts_with_new_jsonb_paths` (§7): reference-exact.
  - pg, preservation: `reuse_off_endpoint_cache`, Task 3's behaviour with the parts code present.
    Positive control: reuse on adds parts.
  - `parallel_tests.rs`, RED. Every test sets `bitbm25.max_parallel_workers = 2`,
    `max_parallel_workers_per_gather = 2`, `bitbm25.parallel_min_matches = 0`,
    `parallel_setup_cost = 0` and `parallel_tuple_cost = 0`. Each asserts from EXPLAIN (ANALYZE,
    FORMAT JSON) a Gather, Workers Launched ≥ 1, and "Pending Parts" equal to the expected count.
    Each batch gets its own vocabulary, so a part searched twice or missed changes the answer.
    - `parallel_parts_disjoint_terms`: ordered (top 10) and unordered scans are reference-exact.
    - `parallel_parts_duplicate_sensitive_count`: `count(*)` of a term in every part equals the
      reference.
    - `parallel_parts_rescoring`: a rescoring policy is exact to the bit.
    - `parallel_parts_rescan`: a nested-loop rescan (`ReInitializeDSM`) is exact.
    - `parallel_rescoring_across_cap` (C2). A rescoring query, with `parallel_leader_participation`
      on and off:
      - at a cap of the framed size − 1 (kind 2), "Pending Built" ≤ participants and the answer is
        exact;
      - at a cap of the framed size (kind 1), "Pending Built" = 0 and the answer is exact.
    - `parallel_parts_across_wrap`.
    - Preservation: `parallel_pending_from_entries` (cap 0).
  - `t/053_pending_parts.pl` (I10), **the real straddle**:
    1. Session A's flush parks at `bitbm25-flush-after-write`. It has written its output and holds
       the structure lock.
    2. Session B appends a second batch.
    3. Reader R, with reuse on, queries. Its part spans both batches, since the head hasn't moved.
    4. A wakes, and the flush publishes.
    5. R queries again: it drops the straddled part, rebuilds [h, b) and compacts.
       `test_reference_check` is `ok`, and every surviving row's score bits equal the reference.

    Repeat with mixed record kinds, a new jsonb path in batch 2, covered values (`twin_tables`
    output), and a partitioned index's global statistics. Then run Task 3's t/050 (d) schedule
    with R building incrementally and straddling.
  - `t/050` (e), **mixed versions** (C4; skip without `BITBM25_PREV_INSTALL`):
    1. A W0 primary, and a standby on the new binary made by `pg_basebackup` from it.
    2. The primary inserts, flushes and inserts again, many times.
    3. On the standby, a session with reuse on queries after each catch-up.
    4. With writes paused and replay caught up, the standby's `(id, float4send(score))` for 20
       queries equals the primary's.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suite, the new tests, `scale_tests` and `parallel_tests` on 18 and
  17, then `CHECK18` (t/009, t/040, t/050, t/053) → pass.
- [ ] **Step 5: Commit** `pg: per-backend pending parts (ranges then merge_plan) and the parallel claim contract`.

### Task 5 (open-search-bench + gate scripts): Measurements for both gates

**Files:**
- open-search-bench `wp-bench`:
  - Modify `bench/writes.py`, `tests/test_writes.py`.
  - Create `bench/writepath.py`, `bench/writepath_rows.py`, `bench/analyzers.py`,
    `bench/footprint.py`, `bench/walattr.py`, `bench/tuples.py`, `tests/test_writepath.py`.
- Create `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}`, copied from
  `gate-esd/` with this plan's ports, paths and the shipped analysis features.

**Interfaces:**
```python
# bench/tuples.py
@dataclass(frozen=True)
class Tuple: analyzed: bool; reuse: bool; merge: bool; threshold_mb: int
ALL: list[Tuple]                     # R17's 18
PREFERENCE: list[Tuple]              # R17 step 2's order
def eligible(rows: dict[str, Verdict]) -> bool: ...          # every applicable row passes; missing/inconclusive fails
def cost_free(rows: dict[str, Verdict]) -> bool: ...         # eligible, and no row worse beyond noise (R27)
def choose(judged: dict[Tuple, dict[str, Verdict]]) -> Choice: ...  # R17 steps 1-4: default, searches column, or blocked
# bench/walattr.py
def index_wal(dsn: str, start: str, end: str, relfilenode: int, db: int, spc: int) -> WalAttr:
    """Σ record_length over DISTINCT start_lsn of pg_get_wal_block_info(start, end, false) rows naming
    the index (resource_manager XLOG or Generic), plus all-rmgr bytes (end − start) and Generic-only."""
# bench/writes.py
@dataclass
class Mix:  # reader classes, each its own connections
    top10: int = 8; counts: int = 0; aggs: int = 0; parallel_top10: int = 0
def run(dsn: str, *, work_rows: int = 960_000, max_seconds: int = 900, writers: int = 8, rate: int = 200,
        mix: Mix = Mix(), rows: int = 500_000, batch: int = 10, churn: float = 0.1, seed: int = 0,
        table: str = "writes_docs", index_options: str | None = ", tokenizer = 'whitespace'", tuple_: Tuple | None = None,
        partition_by: str | None = None, standby_dsn: str | None = None, standby_readers: int = 0,
        server_log: str | None = None, instrumented: bool = False) -> dict: ...
def accounting(trace_lines: list[str]) -> list[Interval]: ...   # R18: per VACUUM interval, start, added, removed, end; asserts identity
def autovacuum_runs(log_text: str, table: str) -> list[AutovacuumRun]:   # elapsed, cancelled
# bench/footprint.py
def footprint(pid: int) -> tuple[int, int]:   # (ri_phys_footprint, ri_lifetime_max_phys_footprint), proc_pid_rusage V4
def cpu_ns(pid: int) -> int:                  # ri_user_time + ri_system_time
# bench/analyzers.py
@dataclass(frozen=True)
class Analyzer: name: str; engine_form: str; sql_options: str; corpus: str
SHIPPED: list[Analyzer]          # every_tokenizer() for the shipped features, plus high-expansion forms
# bench/writepath.py  (CLI: python -m bench.writepath insert|update|upsert|firstuse|copy|build|static|vacuum|concurrent --dsn .. --out .. [--smoke])
def insert_p50(dsn: str, analyzer: Analyzer, n: int = 2000, runs: int = 5, fts: bool = False, tuple_: Tuple | None = None) -> dict: ...
def first_use(dsn: str, analyzer: Analyzer, backends: int = 20, tuple_: Tuple | None = None) -> dict: ...
```
**What `writes.py` adds:**
- **Per transaction** (C6), read after its commit and outside the timed window:
  - scheduled start, actual start, commit;
  - service ms and lateness ms;
  - the deltas of `backend_flushes()` and, where it exists, `backend_merges()`' outcomes,
    `flushed_bytes` and `flushed_segments`. W0 lacks `backend_merges()`, so those are `None`.
- **Equal work:** each writer stops after its share of `work_rows`, and readers stop with them. A
  run that reaches `max_seconds` first is marked incomplete.
- **Every second**, the sampler records:
  - `bitbm25.index_info`'s segment count, on both binaries alike;
  - `pg_relation_size`;
  - `vacuum_count + autovacuum_count`;
  - `pg_current_wal_flush_lsn()`;
  - with a standby, `replay_lag` and replay LSN.
- **WAL** (I16).
  - The boundaries are flushed LSNs only.
  - At phase end the run captures `pg_current_wal_insert_lsn()` and waits until the flush LSN
    passes it (the drain).
  - After the run, `walattr.index_wal` attributes the retained WAL between consecutive boundaries.
    It checks that the intervals chain with no gap from the first to the drained LSN, and that the
    run's WAL fits `wal_keep_size = 8GB`; a run that doesn't is invalid.
  - The row is index WAL (XLOG full-page records plus Generic records naming the index's
    relfilenode, each record once) per committed row. All-resource-manager bytes and Generic-only
    bytes are reported beside it.
- **Debt** (I18), captured before any manual cleanup:
  - segment count above the after-build count;
  - pending bytes;
  - retired pages;
  - autovacuum runs completed and cancelled (from `server_log`, `log_autovacuum_min_duration = 0`);
  - total autovacuum seconds.

  Then a manual `VACUUM`, and the size after it.
- **Readers.**
  - Each reader's `cpu_ns` and `footprint` at connect, after warm-up, and at the end.
  - Per query, the footprint delta on warmed backends (R25).
  - In instrumented runs:
    - count readers read `test_count_passes()` after each query (R24);
    - top-10 readers read `test_pending_counters()` at the end (build µs, rows rewritten);
    - a 1-in-20 sample runs `EXPLAIN (ANALYZE, FORMAT JSON)` for the pending counters.
- **Parallel top-10 readers** set Task 4's parallel controls. A 1-in-20 sample asserts Gather,
  launched workers and "Pending Parts" > 0; a run where the sample shows none is invalid.
- **Planning:** `pg_stat_statements.track_planning = on` gives each reader query's mean plan time.
- **Swap trace:** in instrumented runs, `bitbm25.test_trace = on`. `accounting()` parses the server
  log, and a trace that doesn't close the identity fails the run.

**`summarize` adds:**
- achieved rows/s, completed transactions, backlog, incomplete;
- lateness p50, p99 and max; service p50 and p99;
- at-flush and at-merge p99 and max (transactions whose deltas show a flush or a merge);
- the share of p99 transactions that flushed or merged;
- `g1_ratio`, and `g2_p99_ms` on lateness;
- G3: peak segment count per VACUUM interval, with the accounting terms;
- index WAL per row, all-rmgr WAL per row, Generic-only;
- `size_after_vacuum` and `peak_size_abs`;
- debt;
- reader CPU: the sum over the 8 top-10 readers, and the build share (Σ build µs ÷ Σ CPU);
- reader memory: `pending_bytes`, `pending_peak` against `test_pending_single_bytes`, and footprint
  deltas;
- per reader class: QPS, p50, p99, errors, retries (R24); mean plan time;
- standby:
  - replay-lag p99 over valid samples (non-null, fresher than 2 s), with coverage of at least 90%
    of seconds;
  - catch-up seconds after the phase;
  - standby query p99;
  - 40001 count and the exactness of each retry.

**`writepath.py`:**
- **`insert`, `update`, `upsert`** (I17, I19).
  - One psycopg connection per run, with prepared statements:
    - `t(id bigint PRIMARY KEY, body text)`, recreated per run;
    - 200 warm-up statements with ids from 10,000,001, on that same connection;
    - `backend_flushes()` is read before and after; a delta other than 0 makes the run invalid;
    - then 2,000 statements, each timed with `perf_counter_ns`.
  - p50 per run, then the median of 5.
  - UPDATE and upsert act on existing ids.
  - The FTS reference is a `tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED`
    column with a GIN index.
- **`firstuse`** (R27): 20 fresh backends. Each connects, times its first INSERT (which includes any
  dictionary load), and disconnects. It reports the median and the max.
- **Analyzers:** `analyzers.SHIPPED` holds every tokenizer of `every_tokenizer()` for the shipped
  features, each as SQL options, for example:
  - `standard` = `tokenizer = 'unicode'`;
  - `ngram ngram=1,3` = `tokenizer = 'ngram', ngram_min = 1, ngram_max = 3`;
  - `regex regex=.` = `tokenizer = 'regex', regex_pattern = '.'`;
  - English stemming and stops = `stemmer = 'en', stopwords = 'en'`;
  - plus the high-expansion forms on long words.

  Rows come from `writepath_rows.py`: English, source code, and zh/ja/ko for the CJK analyzers.
- **`copy`:** COPY of 200k rows into a 500k-row index (rows/s), then the segment count right after
  it, and the seconds autovacuum takes to bring the count back to its after-VACUUM level.
- **`build`:** CREATE INDEX and REINDEX wall clock, each its own row.
- **`static`** (I18). The list is 0.9 × the tuple's threshold, left by a stopped writer.
  - Warm readers have read during the writes and keep their parts after the writer stops. Fresh
    readers are new backends.
  - 8 readers × 1,000 queries each way: per-query p50, QPS, and the first query's time.
- **`vacuum`** (I18). During a write phase:
  - 20 manual `VACUUM`s, each in a session that reads its own `backend_merges().merge_lock_wait_ms`
    delta;
  - 10 `CREATE INDEX CONCURRENTLY` and 10 `REINDEX INDEX CONCURRENTLY`, the same way, each
    reporting its validation wait apart from its build;
  - wall clock and wait p50 and p99 per kind. W0 has no counter, so its waits are 0 by
    construction, and its wall clock is the baseline.
- **`concurrent`:** 8 writers, each on its own table and index with the tuple's options. Each
  writer's footprint delta and peak, and their sum.

**Gate scripts:**
- `setup.sh`:
  - `install base|head <rev>` builds release installs from `gate-wp/src/pg` with
    `--features "pg18 icu jieba chinese-convert lindera-ja lindera-ko"`;
  - `install base-i|head-i <rev>` adds `injection_points` (the instrumented pair);
  - `install prev` makes Task 2's `pgrx-prev`;
  - `data` sets up A10 on 29707, as gate-esd's does.
- `gate.sh`:
  - `judged` runs the A10 query instruction gate;
  - `build create` and `build reindex` each run `backend_ab.py` with their own workload file, for
    two separate instruction rows (I18).
- `writes.sh`:
  - a fresh initdb on 29708, with gate-esd's settings plus `log_autovacuum_min_duration = 0`,
    `shared_preload_libraries = 'pg_stat_statements'`, `pg_stat_statements.track_planning = on`
    and `wal_keep_size = 8GB`;
  - `fsync` as an argument;
  - `--standby` adds `pg_basebackup -R` to 29709 and starts it;
  - `--partitioned` makes a `partition_by` index of 8 ranges;
  - `--optionless` makes the optionless index;
  - `--tuple a,r,m,t` sets the tuple's options and GUC.
- `writepath.sh` uses port 29706.
- **Smoke:** every script and subcommand accepts `--smoke`. Each smoke is defined:
  - `writes.sh`: 20,000 rows, `work_rows` 20,000, 2 writers, 2 readers, a 60 s cap;
  - `writepath.sh insert|update|upsert`: 1 run × 200 rows × 2 analyzers;
  - `firstuse`: 2 backends × 2 analyzers;
  - `copy`: 20k into 20k;
  - `build`: 20k rows;
  - `static`: a 200 kB list, 2 readers × 20 queries;
  - `vacuum` and `concurrent`: 2 writers for 30 s, 2 VACUUMs;
  - `gate.sh judged --smoke` and `build --smoke`: one pair.

- [ ] **Step 1: Write the failing tests** (no server). All RED:
  - `test_writes.py`:
    - `test_writes_verdicts`: synthetic per-transaction records give, as computed by hand:
      - achieved, backlog, incomplete and lateness, charged from the schedule;
      - at-flush and at-merge p99, and the p99 attribution share;
      - `g1_ratio` and `g2_p99_ms`;
      - `peak_size_abs`;
      - the footprint delta;
      - standby p99 over valid samples only.
    - `test_equal_work_stop`: writers stop at their share; a hard stop marks the run incomplete.
    - `test_accounting_identity`: trace lines for two VACUUM intervals (flushes adding 1 and 8
      segments, an inserter merge 3→1, a VACUUM merge 5→1, an exclusion swap, a recycle) give the
      hand-computed terms. A trace missing one line fails the identity.
    - `test_autovacuum_runs`: two runs of the table, one of another, one cancellation.
    - `test_standby_validity`: null and stale samples are excluded, and coverage is computed.
  - `test_writepath.py`:
    - `test_inventory_matches_engine`: reads `bitbm25/tests/analysis.rs`'s `every_tokenizer()` and
      compares it with `SHIPPED`'s engine forms.
    - `test_sql_options_translate`: each `sql_options` parses under the option names in
      `pg/src/options.rs:83–116`, read from the file.
    - `test_rows_deterministic`.
    - `test_smoke_args`: every subcommand parses `--smoke`.
    - `test_walattr_counts_records_once`: synthetic block-info rows, with one record touching two
      index blocks, one heap record, and one FPI of the index, give the hand-computed bytes.
    - `test_walattr_gap_detected`.
    - `test_tuples_choose`: synthetic verdicts for each R17 case give the expected outcome:
      - K0 failing → blocked;
      - the first eligible carrying a cost → searches column and default differ;
      - a confirmation failure → re-chosen by the same rules;
      - a missing row → not eligible.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_writes.py tests/test_writepath.py` → fails.
- [ ] **Step 3: Implement**, including the gate scripts.
- [ ] **Step 4: Run** → pass. Then, on the parent's go only, run every script's `--smoke` against
  `gate-wp/pg-base`. On the smoke server:
  - create one index per `SHIPPED` analyzer and check that `bitbm25.index_info`'s field-0 analyzer
    form equals `engine_form`;
  - check that `walattr` on a known 100-row insert attributes non-zero XLOG and Generic bytes to
    the index;
  - ledger both.
- [ ] **Step 5: Commit** (open-search-bench) `bench: write-path measurements (tuples, equal work, index WAL, reader CPU and memory, analyzers, first use)`.

### Task 6 (engine): G4, cut `analyze_row`'s cost

**Files:** Modify `src/analyzed.rs`, `src/analyzer.rs` (only for borrowing token bytes),
`tests/write_path.rs`, and open-search-bench `bench/reports/write-path.md` (a G4 section).

- [ ] **Step 1: Ask the parent before measuring.**
- [ ] **Step 2: Baseline.** Install head release builds with the shipped features into
  `gate-wp/pg-head`.
  - **Instructions per single-row INSERT** through `bitbm25/bench/det/backend_ab.py`:
    - Two independently initialized data directories from that install: `gate-wp/data-g4-off`
      (port 29710) and `data-g4-on` (29711).
    - Each side is selected by a database setting:
      - `ALTER DATABASE postgres SET wp.analyzed = 'off'` on one side and `'on'` on the other;
      - the shared workload builds its `CREATE INDEX` with
        `SELECT format(.., current_setting('wp.analyzed')) \gexec`;
      - it prints `reloptions`, which the run checks.
    - Workload file:
      - `DROP TABLE IF EXISTS t; CREATE TABLE t (id bigint PRIMARY KEY, body text)`, the index
        with the analyzer's `sql_options` and `max_mutable_segment_size = 67108864`;
      - 200 warm-up inserts with ids from 10,000,001, then 2,000 single-row INSERTs with ids
        1–2,000;
      - a final `SELECT bitbm25.backend_flushes()` that must read 0.
    - The table is recreated every repetition, so keys and pending size are identical each time.
    - The open file is the same without the 2,000 inserts.
    - It runs for every analyzer of `SHIPPED`.
  - **Wall-clock p50** from `writepath.sh insert`, off and on, and `firstuse`.
  - Ledger the on ÷ off ratios. These are what G4 cuts.
- [ ] **Step 3: Profile.**
  - Use macOS `sample` on a backend running the INSERT workload.
  - The build is
    `cd gate-wp/src/pg && cargo pgrx install --release --features "pg18 icu jieba chinese-convert lindera-ja lindera-ko bitbm25/prof"`
    (the shipped features plus `prof`, which keeps hot functions out of line), into its own
    `gate-wp/pg-prof`.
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
  5. Any function outside the tokenizer and its filters that the profile shows at ≥ 2% of the
     on-minus-off cost.
- [ ] **Step 5: Stop rule** (I17). Stop only when both hold:
  - every candidate above has been tried;
  - in the latest profile, every function outside `for_each_token` and its callees holds < 2% of
    the remaining on-minus-off cost, or ≥ 90% of that cost lies inside them (work a reader pays
    today on every build).

  Ledger before and after per analyzer, steady state and first use, and the profile that ends it.
  Write the report's G4 section.
- [ ] **Step 6: Commit** (bitbm25 and open-search-bench) `engine: cheaper analyze_row (G4)`.

### Task 7: Design 1's gate: judge four tuples (nothing flips)

**Files:** open-search-bench `bench/reports/write-path.md` (Design 1), and the ledger. No default
changes here.

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Installs.** `gate-wp/setup.sh install base 3896a05`, `install head <piece-wp
  HEAD>`, and the instrumented pair `install base-i 3896a05`, `install head-i <piece-wp HEAD>`.
  Then `setup.sh data base|head`.
- [ ] **Step 3: Tuples:** K0, K0r, (on, off, off, 4) and (on, on, off, 4). Rows apply with R26's
  per-tuple limits.
- [ ] **Step 4: Instruction rows** for each tuple:
  - A10 (`gate.sh judged`): judged top 10 and count × OR and AND × clean and churned, two-field and
    sparse → ≤ 1.005;
  - their planning → ≤ 1.005;
  - `gate.sh build create` → ≤ 1.03 and `gate.sh build reindex` → ≤ 1.03, as separate rows.
- [ ] **Step 5: Single-row and bulk rows** (`writepath.sh`), each tuple against W0, ABAB, 5 runs:
  - INSERT p50 for every analyzer of `SHIPPED`, with the FTS reference beside it. With
    `pending_analyzed` on: `standard` ≤ 1.5×, every other ≤ 3.0×. Off: not worse beyond noise;
  - UPDATE and upsert p50, the same limits;
  - `firstuse` per analyzer (a cost row, R27);
  - COPY ≥ 0.95×;
  - CREATE INDEX and REINDEX wall clock ≤ 1.03×;
  - the optionless single-row INSERT, by the same rules.
- [ ] **Step 6: Write benchmark** (`writes.sh`).
  - Equal-work goal runs (8 writers × 8 top-10 readers) and, separately, mixed-reader runs (8
    writers; 4 top 10, 2 counts, 2 aggregates, 2 parallel top 10), at `fsync` off and on.
  - Two runs per tuple, ABAB against W0 with reuse off and with reuse on (R11).
  - Each tuple also runs at `fsync = off` with `positions = true`, `--partitioned`, and
    `--optionless`.
  - Rows and limits (R26 decides which limit applies):
    - 10-row transaction p50 (service): ≤ 1.15× with `pending_analyzed`, else not worse;
    - achieved rows/s ≥ 1.0×, completed transactions ≥ 1.0×, backlog ≤ 1.0×, lateness p99
      ≤ 1.0×, and no incomplete run;
    - at-flush p99 and max ≤ 1.0×;
    - index WAL per row: ≤ 1.10× with `pending_analyzed` (≤ 1.25× with positions), else not worse;
    - size after VACUUM ≤ 1.02×; peak ≤ 1.5× its own after-VACUUM size and ≤ 1.5× W0's;
    - autovacuum per-run median ≤ 1.0×, total seconds ≤ 1.0×, cancellations ≤ W0's, debt ≤ 1.0×;
    - reader memory (R25): `pending_peak` ≤ 1.5× `test_pending_single_bytes`, and footprint
      deltas ≤ 1.5× W0's;
    - reads during inserts (R11), per class: QPS ≥ 1.0×, p99 ≤ 1.0×, errors ≤ W0's, and count
      retries ≤ W0's (R24, from the instrumented pair);
    - mean plan time ≤ 1.0×.
- [ ] **Step 7: Standby runs** (R13), each tuple at `fsync = on` and `off`, two runs each:
  - replay-lag p99 ≤ 1.1×;
  - standby query p99 ≤ 1.1×;
  - 40001 rate ≤ W0's, with every retry exact;
  - catch-up ≤ 1.1×.
- [ ] **Step 8: Static-list rows** (`writepath.sh static`), warm and fresh readers, against both W0
  baselines: p50 ≤ 1.0×, QPS ≥ 1.0×, first query ≤ 1.0×.
- [ ] **Step 9: Record** each tuple's rows and verdict (`tuples.eligible`, `tuples.cost_free`):
  - G1–G3 from the goal runs, G3 with the accounting terms (R18);
  - part counts, compaction work per row added (`pending_rewritten`), and reader CPU and its build
    share.

  If K0 fails a row, it is fixed before Design 2, the parent is told, and K0 is judged again in
  full.
- [ ] **Step 10:** Write the report's Design 1 section and commit (both repositories) `write path: Design 1 gate (four tuples judged)`.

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
- **Registration:** `structure_lock_polling` calls `structure_wait_event()` before its first
  `ConditionalLockPage`.
  - That registers all three events through `register_events`, keeping D3's failure handling.
  - Callers hold no buffer lock and are in no critical section there.
- `maybe_flush`'s `structure_lock(index, over(pending, 4))` becomes a conditional take below 4×, and
  `structure_lock_polling(index, None)` at or past it.
- `extend` (descriptor.rs:892) polls too. VACUUM's own takes stay blocking.
- **Scope:** the guarantee covers the AM's own locks:
  - the structure lock;
  - the merge lock, which inserters only ever try;
  - the cache builder lock (D3).

  Heap truncation's `AccessExclusiveLock` can still queue an INSERT before the AM runs. The README
  says so, and every fixture here sets `vacuum_truncate = off`.

- [ ] **Step 1: Write the failing test** `t/049_insert_waits.pl`, in t/048 (c)'s form.
  - Set-up: `autovacuum_naptime = 1s`, `deadlock_timeout = 20ms`, injection points preloaded,
    `max_mutable_segment_size = 131072`, the table at `vacuum_truncate = off`.
  - (a) An autovacuum worker parks at `bitbm25-bulkdelete-after-flush`. A fresh session inserts
    `test_entropy_text` rows past 4 × 131072 bytes.
    - The first assertion is bounded so it fails at W0 within 2 s: no `canceling autovacuum task`
      in the log for 2 s. W0 logs it after 20 ms.
    - Then, polled for up to 10 s, `pg_stat_activity` shows the INSERT on `Bitbm25StructureLock`.
      The backend is fresh, so this proves registration before the first poll.
    - After the wakeup: the worker's `autovacuum_count` rises, the INSERT returns, and
      `backend_flushes()` in that session shows its flush.
  - (b) An INSERT whose row brings a new jsonb path waits in `extend` with no cancel. After the
    wakeup it returns and `index_info`'s jsonb path count is one higher.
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

### Task 9 (engine + pg): Merge memory from the output schema; the merge lock, lock order, input checks, candidates

**Files:**
- Engine:
  - `src/lib.rs`: `merge_needs` takes the output schema and the stop callback; `memory_needed`
    returns `io::Result`; `output_bound`;
  - `src/column.rs`: `merge_column_needs` for absent columns;
  - create `tests/merge_memory.rs`.
- Create `pg/src/merge.rs`: the merge lock, `candidates`, `eligible`, and `merge_run` (VACUUM's
  path first).
- Modify:
  - `pg/src/vacuum.rs`:
    - `bulk_delete` takes the merge lock, waiting and timed, before the structure lock, holds it
      for the call, and raises `exclusions-refused` on a refused `ReplaceExclusions`. A test-only
      switch, `bitbm25.test_unlock_before_exclusion_swap`, releases the structure lock at the new
      point `bitbm25-bulkdelete-unlocked` and retakes it before the swap;
    - `merge_all` takes the merge lock, waiting, and its loop uses `candidates(.., Who::Vacuum)`
      with its own dynamic count, target trimming and skipped set kept;
    - `merge` uses `merge_run`, which checks `memory_needed()` before `new_chain_id`;
    - the comment at 131–134 is rewritten;
  - `pg/src/page/manifest.rs`: `MergeInput`, `ExclusionUpdate`, the atomic checks, a refused swap's
    claims published unused, `Swapped.refused`;
  - the `ReplaceSegments` callers in `pg/src/testing.rs:321` and `pg/src/page/tests.rs:130`;
  - `pg/src/lib.rs`: `mod merge;`;
  - `pg/src/testing.rs`: `test_manifest`, `test_retired`, `test_merge_run`, `test_widen_paths`;
  - `pg/src/write_path_tests.rs`;
  - `pg/docs/errors/exclusions-refused.md` and its README row, `ERROR_PAGES`, `docs/llms.txt`.

**Interfaces:** the contract's engine `Merge`, `manifest.rs` and `merge.rs` blocks.
```rust
// testing.rs (test builds)
fn test_manifest(index: pg_sys::Oid) -> Vec<(i64 /* chain id */, Option<i64> /* exclusion id */, i64 /* rows */, i64 /* excluded */, i64 /* bytes */, String /* pages */)>;
fn test_retired(index: pg_sys::Oid) -> Vec<(i64 /* chain id or 0 */, i64 /* horizon */, String /* pages */)>;
fn test_merge_run(index: pg_sys::Oid, inputs: Vec<i64>, stale_exclusions: bool, budget: i64) -> String; // "<outcome> chain_ids_taken=<n> claims=<n>"
fn test_widen_paths(index: pg_sys::Oid, n: i32);                       // publishes n new number paths (descriptor growth only)
```
Lock order everywhere: merge lock, then structure lock.
- `merge_lock` asserts this backend holds no structure lock (`HELD == 0`).
- Cleanup's flush, `Recycle` and `ReclaimInFlight` take only the structure lock, and cleanup
  releases it before `merge_all` (vacuum.rs:90–95).

- [ ] **Step 1: Write the failing tests.**
  - Engine (`tests/merge_memory.rs`, its own binary with a counting `#[global_allocator]` that
    records the peak), RED:
    - `merge_peak_within_estimate`. Merges with scratch, each with `memory(memory_needed())`; the
      peak heap measured across `write_to` must be ≤ `memory_needed()`, and the bytes written
      ≤ `output_bound()`. The cases:
      - narrow: two 10,000-row segments, one field;
      - wide: the same two segments under `in_schema` with 1,000 extra fields and 3,000 extra
        columns.

      At W0 the wide case's peak exceeds the estimate by more than the dl vectors (about 76 MiB).
    - `memory_needed_interrupts`: a stop returning true makes `memory_needed()` return
      `Interrupted` after at most 4,096 terms (counted).
  - pg (`write_path_tests.rs`, with `test_helpers::bulk_delete(index, dead)`), RED:
    - `wide_schema_over_budget` (C10):
      - two flushed segments of 10,000 rows each;
      - `test_widen_paths(idx, 1000)`;
      - `test_merge_run` at budget 64 MB gives `OverBudget chain_ids_taken=0 claims=0`;
      - at 512 MB gives `Merged`;
      - the reference answers are exact after.
    - `replace_segments_refuses_changed_exclusion`:
      1. Build three flushed segments.
      2. Read the `MergeInput`s of two.
      3. Exclude rows from one with `bulk_delete`.
      4. Swap the stale `ReplaceSegments` with a real claim.

      Then:
      - `Swapped.refused` is true and the segments are unchanged (`test_manifest`);
      - `test_page_accounting` shows the claim's pages free, none in flight, none unaccounted;
      - `test_retired` lists no run twice;
      - the excluded rows stay out of `test_search`.
    - `replace_segments_refuses_missing_input`: an input replaced by an earlier swap → refused, and
      nothing is retired twice.
    - `replace_exclusions_refuses_missing_segment`: a `ReplaceExclusions` naming a segment a merge
      replaced → refused, and the manifest is unchanged. Through `bulk_delete`'s path it raises
      `exclusions-refused`.
    - `replace_exclusions_refuses_changed_exclusion`.
    - `merge_run_refused_cleans`: `test_merge_run` with stale exclusions gives `Refused`.
      - One LOG line names the inputs.
      - The installed cache file is gone; the publication sequence ran with the guard armed.
      - Page accounting is exact.

      Counters are Task 10's.
    - `candidates_structured`:
      - multi-range grouping;
      - a custom `max_merged_segment_size` cap;
      - groups of one kept for `Who::Vacuum` and dropped for `Who::Inserter`;
      - for `Who::Vacuum`, the same groups and runs as W0's `merge_all` static part (vacuum.rs:
        160–176) on a table of manifests.
    - `merge_all_dynamic_kept`: `target_segment_count`, an all-dead run and a skipped (over-budget)
      run give the same merges and final manifest as W0 on the same inputs (a table of cases).
    - `merge_lock_after_structure_lock_refused`: a test helper taking the merge lock under the
      structure lock gets the assertion's internal error.
  - Preservation: the existing `vacuum_tests` and `partition_by_tests` pass. The positive control
    is `merge_all_still_merges`, where segment counts drop as the existing tests expect.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suites (`cargo test`), then the new tests, `vacuum_tests`,
  `scale_tests`, `page::tests` and `partition_by_tests` on 18 and 17. Then `CHECK18` (t/010,
  `vacuum.spec`, `count_stale`, `facet_stale`) → pass.
- [ ] **Step 5: Commit** `engine + pg: merge memory from the output schema; a merge lock before the structure lock; swaps that re-check their inputs both ways`.

### Task 10 (pg): `merge_on_insert`: one capped merge per `IndexInfo`, abandoned cleanly on interrupt, counted

**Files:**
- Modify:
  - `pg/src/options.rs`: the `merge_on_insert` reloption, its constant and NULL branch;
  - `pg/src/am.rs`: `aminsert` passes its `IndexInfo` and marks `ii_AmCache`; `aminsertcleanup` in
    the handler;
  - `pg/src/pending.rs`: `maybe_flush` returns whether it published; `FLUSHED_SEGMENTS` and
    `FLUSHED_BYTES`;
  - `pg/src/merge.rs`: `aminsertcleanup`, eligibility, the held region, the `Attempt` guard, the
    counters;
  - `pg/src/page/alloc.rs`: `RELEASED_OWNER`, `release`;
  - `pg/src/page/manifest.rs`: the released sweep first in `swap`;
  - `pg/src/page/chain.rs`: `on_first_claim`, `abandon`;
  - `pg/src/cache.rs`: `map_existing`;
  - `pg/src/vacuum.rs`: injection point `bitbm25-cleanup-before-merge` before `merge_all`;
  - `pg/src/page/chain.rs`: `bitbm25-chain-after-first-page-of` under `bitbm25.test_pause_chain`;
  - `pg/src/sql.rs`: two functions;
  - `pg/Cargo.toml` (version) and `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (R22);
  - `pg/src/testing.rs`: `test_skip_merge_lock`, `test_in_flight`, `test_free_pages`,
    `test_swap_recycle`, `test_last_merge`;
  - `pg/t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl`, `t/049_insert_waits.pl` (d),
    `t/050_pending_records.pl` (the catalog step);
  - `pg/README.md`:
    - "Index options";
    - "How it stores and maintains the index": inserter merges, the memory bound, the equality
      contract, the counters, `ALTER EXTENSION .. UPDATE`;
  - `docs/llms.txt`.
- Create:
  - `pg/specs/insert_merge.spec` and `pg/expected/insert_merge.out`;
  - `pg/t/051_insert_merge.pl`, `pg/t/052_segment_accounting.pl`;
  - `pg/docs/functions/backend_merges.md`, `segment_count.md`.

**Interfaces:** the contract's `merge.rs`, `alloc.rs`, `chain.rs`, `manifest.rs`, `cache.rs`,
`am.rs` and `sql.rs` blocks.
```rust
// testing.rs (test builds)
fn test_skip_merge_lock(on: bool);   // this backend neither takes nor tries the merge lock (the mutations)
fn test_in_flight(index: pg_sys::Oid) -> Vec<(i64 /* owner xid */, String /* pages */)>;
fn test_free_pages(index: pg_sys::Oid) -> String;                     // the manifest's free runs
fn test_swap_recycle(index: pg_sys::Oid);                             // swap(Delta::Recycle) under the structure lock
fn test_last_merge() -> (String /* outcome */, i64 /* chain ids taken */, String /* claimed pages */); // this backend's last inserter merge
```
`aminsertcleanup(index, info)`, step by step (§4.3; R5, R7, R14, R19):
1. Read `info->ii_AmCache` and set it to NULL first. Return unless it was set and
   `merge_on_insert(index)`.
2. Start an `Attempt` guard: `attempts` and the outcome are counted together, and `errored` in its
   drop on unwind.
3. Try the merge lock (R6). If it is busy, the outcome is `skipped_busy`, and no view was opened.
4. `HOLD_INTERRUPTS`. Under the lock, read the metapage and manifest, group (R19) and run
   `candidates(.., cap = min(4 × flush_bytes, max_merged_segment_size), .., Who::Inserter)`.
5. Newest first, `eligible(run, .., map_existing)`:
   - add each rejection's reason to its counter;
   - the first eligible run proceeds;
   - if none is eligible, the outcome is `no_run`.

   `plan_us` sums steps 4–5.
6. `merge_run(.., budget = maintenance_work_mem kB × 1024 − AM_BUFFERS, Who::Inserter)`:
   - `Merge::in_schema(current schema, parts).memory(budget).scratch(dir)`, with a `stop` that
     checks the pending flags;
   - `memory_needed()?` and `output_bound()` checked first. Over budget or over the cap is
     `over_budget`, with no chain id and no claim;
   - `new_chain_id`, then the output through a writer that makes its `ChainWriter` (with
     `on_first_claim`), checks the flags on every write (`Cancelled` on a pending one), and tees
     the cache draft;
   - the draft finished, then WAL flushed;
   - `structure_lock_polling(index, Some(&pending))` (R4), with the wait summed into
     `publish_wait_us`;
   - R8's publication sequence.
7. On `Cancelled` at any point: abandon (R7), and the outcome is `interrupted`. Otherwise
   `merged`, `over_budget` or `refused` (with the LOG line).
8. `RESUME_INTERRUPTS`, then `CHECK_FOR_INTERRUPTS`.

Injection points: R7's six for the inserter merge. VACUUM's merges keep theirs:
- `bitbm25-merge-after-write`;
- `bitbm25-merge-before-swap`;
- `bitbm25-merge-locked`;
- `bitbm25-merge-installed`;
- `bitbm25-merge-after-swap`.

The new `bitbm25-insert-merge-after-swap` is used only by t/010. With `bitbm25.test_trace` on,
`-assembly` is preceded by the "insert merge: selected" LOG line.

- [ ] **Step 1: Write the failing tests.**
  - pg tests (`write_path_tests.rs`; `max_mutable_segment_size = 131072`, `merge_on_insert = true`
    unless said). RED:
    - `insert_merge_once_per_statement`: one `INSERT .. SELECT` of 40,000 `entropy_text` rows.
      `backend_flushes()` rises ≥ 2; `attempts` and `merges` rise by exactly 1. Reference-exact.
    - `insert_merge_scores_bit_equal` (§4.3):
      - Two indexes on one table, `merge_on_insert` true and false.
      - The rows later deleted have a different term distribution: long documents repeating `zz`
        and `yy`. They are deleted, and `bulk_delete` excludes them in both indexes, with
        `dead_percent_threshold` high.
      - Then flushing statements. The first index merges (`merges` ≥ 1). The excluded segment's
        chain id survives there with its exclusion, and `left_excluded` ≥ 1.
      - `twin_bits` over 20 queries is equal after every statement.
      - The same holds after a `DO` block whose flushing INSERT merged and then raised (a
        subtransaction rollback; the swap survives).
    - `equality_contract_after_vacuum` (§4.3, C1). Two indexes on one table, merge on and off, with
      `dead_percent_threshold = 0.2`:
      - Two 100-row segments; the merge-on index merges them (`segment_count` 1 and 2).
      - 30 rows of the first are deleted and excluded in both (`bulk_delete`). `twin_bits` is still
        equal: same exclusions, same statistics.
      - `test_helpers::cleanup` on both. The merge-off index merges and drops the 30 rows (70
        ≤ 100). The merge-on index keeps its 15%-excluded segment.
      - The test asserts that `twin_bits` now reports a difference, and that each index is
        reference-exact on its own: the documented divergence. The README sentence is the spec's.
    - `insert_merge_respects_cap`:
      - the 2 MB segment has few long rows; later flushes have many short ones, so `merge_plan`'s
        tail group contains it;
      - it is never an input (its chain id survives), and `left_over_cap` ≥ 1.
    - `insert_merge_off`: with the option off, `attempts` stays 0 across flushes. Positive
      control: on, the same statements give `attempts` 1.
    - `no_flush_no_merge`: a statement that doesn't flush leaves `attempts` unchanged. Positive
      control: a flushing statement gives +1.
    - `caught_error_no_merge` (R5). In a `DO` block, an INSERT flushes, then fails on a later row
      inside `BEGIN .. EXCEPTION`: `attempts` is unchanged. The next non-flushing INSERT: still
      unchanged.
    - `nested_statement_scope`: a row trigger on table `a` inserts flushing rows into `b`. A
      non-flushing `INSERT INTO b` whose trigger cascade runs a flushing nested INSERT into `b`
      gives exactly one attempt, from the nested statement's own `IndexInfo`.
    - `two_indexes_one_statement`: two bitbm25 indexes on a table; one flushing statement →
      `attempts` += 2.
    - `routed_partitions`: a partitioned table of three partitions, each with its own index. An
      `INSERT .. SELECT` that flushes two of them → `attempts` += 2.
    - `copy_one_merge`: `COPY .. FROM PROGRAM 'seq 1 40000'` → `backend_flushes` ≥ 2,
      `attempts` = 1.
    - `over_budget_left`: `SET maintenance_work_mem = '1MB'` gives `over_budget` 1, and
      `test_last_merge()` is `('over_budget', 0, '')`: no chain id and no claim.
    - `wide_output_left`: after `test_widen_paths(idx, 1000)`, at `maintenance_work_mem = 64MB`,
      `over_budget` is 1 with nothing taken. At `1GB` it merges.
    - `kb_conversion`: with `maintenance_work_mem = '64MB'`, the budget `merge_run` receives is
      67,108,864 − `AM_BUFFERS` (asserted through `test_last_merge`'s trace).
    - `not_cached_tries_next`: the newest run's input cache file is removed (`cache::remove`). An
      older eligible run is merged (`merges` 1, `left_not_cached` ≥ 1), and the cache file count
      rose only by the output's.
    - `partition_barrier`: a `partition_by` index whose unmapped segment above the cap sits
      between two small segments of one range. `left_barrier` ≥ 1, and no run spans it. Positive
      control: after this backend maps that segment, the run is merged.
    - `released_pages_exact` (R7, I2). A pg test can't park at an injection point, so the session
      sets a test switch (`bitbm25.test_cancel_after_bytes = 65536`, test builds) that makes the
      AM writer return `Cancelled` after 64 kB:
      - the outcome is `interrupted`;
      - `test_in_flight` shows `RELEASED_OWNER` holding exactly `test_last_merge()`'s claimed
        pages;
      - after `test_swap_recycle`, `test_free_pages` contains exactly those pages, and
        `RELEASED_OWNER` holds none;
      - an earlier overflow claim of the same transaction is untouched.
    - `released_survive_early_return`: with released pages and nothing to recycle,
      `test_swap_recycle` still publishes (the generation rises) and frees them. A second call
      publishes nothing.
    - `errored_counted`: an ERROR forced inside planning (test switch) leaves `attempts` = the sum
      of outcomes, with `errored` 1.
    - `counters_invariant`: after the tests above in one session, `attempts` equals the sum of the
      seven outcomes.
    - `segment_count_reads_manifest`: equals `index_info`'s `segments.count` through flushes and
      merges.
    - `merge_option_default_without_reloptions`: `merge_on_insert()` equals
      `MERGE_ON_INSERT_DEFAULT` on an index with no `WITH`.
    - `copy_64_flushes_target_128` (R18): `target_segment_count = 128` and a COPY of 64 flushes end
      with 64 segments, and `segment_count` equals the swap trace's identity.
  - `insert_merge.spec`, the four §7 lock cases (I3). The inserter's session uses
    `injection_points_set_local`, the table has `vacuum_truncate = off`, and the inputs are named
    by the trace line at `-assembly`.
    1. **`ambulkdelete` waits behind an inserter merge.**
       - Dead rows are committed before s1 starts.
       - s1's flushing INSERT parks at `bitbm25-insert-merge-assembly`, holding the merge lock.
       - s2 runs `VACUUM (INDEX_CLEANUP on)`.
       - `pg_locks` shows s2's pid waiting (`granted = false`) on `locktype = 'page'`, `page =
         -1`, `mode = 'ExclusiveLock'`, and `bitbm25-bulkdelete-after-flush` hasn't been reached.
       - s3 wakes s1. s1's swap lands, then s2 finishes. `verify` passes.
    2. **`merge_all` waits behind an inserter merge**: the same, with no dead rows, so no bulk
       delete runs. s2 reaches `bitbm25-cleanup-before-merge`, then waits on page −1.
    3. **Inserters skip while VACUUM holds the merge lock.** s2's VACUUM parks at
       `bitbm25-merge-before-swap` inside `merge_all`. s1's flushing INSERT returns at once, with
       `skipped_busy = 1`.
    4. **A COPY that flushes many times does one merge**: `attempts = 1`, `merges = 1`.
    5. **An inserter merge raced against an `ambulkdelete` whose rows it covers**:
       - the deletion of rows in segment S1 commits before s1 starts;
       - s1 parks at `-assembly`, and the trace names S1 and S2 as its selected inputs;
       - s2's VACUUM blocks on the merge lock (page −1);
       - s1 wakes and swaps: S1 is gone, and s2's bulk delete excludes from the merged output
         (`test_manifest`);
       - `test_search` returns none of the deleted TIDs.
  - `t/051_insert_merge.pl`:
    - (a) **Interrupts at each stage** (R7). For each of R7's six points × {`pg_cancel_backend`,
      `statement_timeout = '300ms'`}, the session runs `BEGIN; SELECT pg_current_xact_id();
      <flushing INSERT>`.
      - At `-assembly`: `test_in_flight` has no record of that xid. At `-after-claim` and `-copy`:
        at least one, whose pages are recorded. From `-installed` on, the output's cache file
        exists.
      - Send the interrupt, wake, and check:
        - the error is 57014, or the statement-timeout error;
        - `test_in_flight` has no record of that xid, and `RELEASED_OWNER` holds exactly the
          recorded pages;
        - after `test_swap_recycle`, `test_free_pages` contains exactly them;
        - the abandoned output's cache file doesn't exist;
        - `verify` passes.
      - Then the next flushing statement merges the trace's run.
    - (b) **Top-level abort** (R5): a statement that flushes, then errors on a later row, makes no
      attempt. The next transaction's non-flushing INSERT makes none either.
    - (c) **A swap survives its transaction** (§4.3, §7): two indexes, `merge_on_insert` true and
      false. `BEGIN; <flushing INSERT>; ROLLBACK`. The merge stays (`segment_count`), `verify`
      passes, `test_reference_check` is `ok`, and `test_twin_bits` is equal.
    - (d) **Counters are per backend.** A session that merged reports `merges` ≥ 1 before it
      disconnects. A new session reports zeros.
    - (e) **The forward mutation** (§7), with `test_skip_merge_lock(true)` in s1 and s2 and a
      one-page table:
      1. The deletion of rows in S1 commits before s1 starts, and their TIDs are recorded.
      2. s1 parks at `-assembly`. The trace names S1 among its inputs.
      3. s2's VACUUM publishes an exclusion on S1 (`test_manifest` shows the change), then parks at
         `bitbm25-cleanup-before-merge`, after its heap pass.
      4. A replacement row with a distinguishable body takes a deleted row's TID (asserted by
         `ctid`).
      5. s1 wakes. Its swap is refused:
         - the LOG line names S1 and the exclusion change;
         - `refused` = 1 in s1's session;
         - the manifest is unchanged but for S1's new exclusion;
         - the released pages are exact;
         - the output's cache file doesn't exist.
      6. `test_search` for the deleted rows' term returns none of their TIDs, the reused one
         included. `verify` passes.
    - (f) **The inverse mutation** (I5). s2 runs with
      `bitbm25.test_unlock_before_exclusion_swap = on`, and both sessions skip the merge lock.
      1. s1 flushes and parks at `-before-lock`, with its merge of S1 and S2 assembled.
      2. s2's VACUUM takes the structure lock, flushes, builds S1's exclusion, releases the lock,
         and parks at `bitbm25-bulkdelete-unlocked`.
      3. s1 wakes and publishes its merge.
      4. s2 wakes, retakes the lock, and its `ReplaceExclusions` is refused atomically: the
         manifest is unchanged (`test_manifest`), and the VACUUM fails with
         `exclusions-refused`.
      5. A normal VACUUM then excludes the deleted rows from the merged output. They never return
         (`test_search`), and `verify` passes.
    - (g) **A held old snapshot** (I7):
      1. Session A begins REPEATABLE READ and reads through the index, taking its snapshot.
      2. An inserter merge swaps. The trace names its inputs, and `test_manifest` before it gives
         their exact pages.
      3. VACUUM twice: those pages stay in `test_retired`, not free.
      4. A answers exactly, and commits.
      5. `SELECT pg_current_xact_id()` in another transaction advances the horizon. VACUUM frees
         exactly those pages, and later inserts reuse some (they appear in new chains). The
         answers stay exact.
    - (h) **Three indexes merging at once** (R14):
      - three sessions, each inserting into its own table, park at `-assembly`;
      - `pg_locks` shows three granted page locks at page −1;
      - all wake, and all three swap; `verify` passes on each.
  - `t/052_segment_accounting.pl` (R18):
    - eight concurrent inserters (merges skipped busy), a `partition_by` index of 8 ranges, and a
      1 MB `max_merged_segment_size`;
    - with `bitbm25.test_trace` on, the identity closes exactly against `segment_count` at each
      sample;
    - over four times the flushes the count grows, documenting that B has no constant bound.
  - `t/049` (d): **the publication wait** (R4):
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
    - Each runs under `stop('immediate')`, and separately with the inserting backend killed (`kill
      'KILL'` on its pid, then waiting for the postmaster's crash restart).
    - At the park, the trace's selected inputs and `test_manifest`'s pages for them are captured.
    - After recovery:
      - before-swap points: those inputs are present and no output exists. The claim is on record
        if durable, and VACUUM frees it.
      - durable `-after-swap`: the output is present, those inputs are gone, and their exact pages
        are in `test_retired`, not free, until the first VACUUM after restart.
      - at once `-after-swap`: either complete state is accepted. A partial state fails the test.
    - The loop's checks stay:
      - W0's heap-based `test_check` (the independent oracle);
      - `test_reference_check`, which is bit-exact over pending rows;
      - `verify`, VACUUM, and every page accounted for.
  - `t/020_replica.pl` (§7 standby; I6). The existing handshake is kept: poll
    `pg_stat_replication.backend_xmin` per feedback setting (020:83–85). The index has
    `merge_on_insert = true`.
    - The standby query pauses at `bitbm25-chain-after-first-page-of` with `bitbm25.test_pause_chain`
      set to input S1's chain id. The standby reads S1 from its chain on first use, since it has
      no cache file yet.
    - The primary's inserter merge replaces S1; the trace confirms it.
    - **Feedback on:**
      - `test_retired` on the primary holds S1's pages;
      - two VACUUMs leave them retired;
      - the paused query resumes and answers for its snapshot exactly;
      - after it ends, VACUUM recycles them.
    - **Feedback off:**
      1. `pg_current_xact_id()` and two VACUUMs recycle S1's pages.
      2. Inserts reuse a page of S1 past its first: the intersection with a new chain's pages,
         from `test_manifest`, is non-empty.
      3. Wait for replay; resume.
      4. Expect 40001, and the retry is exact.
    - The same with a parallel claimant paused instead (parallel controls set, two workers).
    - An analyzed overflow record read on the standby is exact.
    - Counts and aggregates on the standby overtaken by an inserter merge give the exact answer, or
      40001 and then an exact retry.
  - `t/042_concurrently.pl`: its CIC and REINDEX CONCURRENTLY cases run again with
    `merge_on_insert = true`, `max_mutable_segment_size = 131072` and concurrent flushing
    inserters.
    - `validate_index`'s own `IndexInfo` merges at most once.
    - ID digests match, `test_reference_check` is `ok` at the end, and `verify` passes.
  - `t/050` (a) gains the catalog step:
    - after the binary swap, `ALTER EXTENSION pg_bitbm25 UPDATE`;
    - `extversion` is 0.1.1;
    - `\df bitbm25.backend_merges` and `segment_count` show the contract's signatures;
    - both answer.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.** Check whether `cargo pgrx install` copies `sql/` upgrade scripts, and
  ledger the answer (R22).
- [ ] **Step 4: Run** every pg suite on 18 and 17, `CHECK18` and `CHECK17`, and
  `every_function_has_page` → pass.
- [ ] **Step 5: Commit** `pg: merge_on_insert: one capped merge per IndexInfo, budgeted, abandoned cleanly, counted`.

### Task 11: Design 2's gate: screen, judge, choose, flip, confirm, README

**Files:**
- Modify `pg/src/options.rs` (the default constants: `merge_on_insert`, `pending_analyzed`,
  `max_mutable_segment_size`) and `pg/src/scale.rs` (`ENABLE_PENDING_REUSE`'s default), with the
  tests that assert them, each named in the ledger.
- Modify `pg/README.md`:
  - "Index options";
  - "Feature cost and switches", with the table "Favour searches | Favour single-row inserts";
  - TIN's `tin.index_maintenance_mode` mapping;
  - the upgrade note;
  - `lock_timeout` and the scope (Task 8);
  - the memory bound (R14);
  - the equality contract;
  - G3's verdict.
- Modify `docs/llms.txt` and open-search-bench `bench/reports/write-path.md` (Design 2).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Install** head (Task 10) release and instrumented. W0's pair stays.
- [ ] **Step 3: Screen** (R17): all 18 tuples, one equal-work goal run each at `fsync` off and on.
  A tuple failing any write-benchmark row there is removed, and the ledger records which rows
  failed. Task 7's verdicts don't carry over, since the code changed.
- [ ] **Step 4: Judge in full, in preference order** (R17 step 3).
  - K0 first, then the survivors in `tuples.PREFERENCE` order. Stop when the default is found and
    the searches column is known.
  - Every tuple judged gets every applicable row on this binary:
    - Task 7's Steps 4–8;
    - index WAL with `merge_on_insert`: ≤ 1.5× against the same tuple with it off (R26), all-rmgr
      beside it;
    - at-merge p99 and max ≤ W0's at-flush p99 and max;
    - the cold-cache row: after a cache wipe, INSERT p99 with `merge_on_insert` (attempts rejected
      `NotCached`, plan time included) ≤ W0's at-flush p99;
    - inserter plan time (`plan_ms`) on the partitioned run, reported and folded into at-merge
      latency;
    - maintenance waits (`writepath.sh vacuum`): manual VACUUM, CIC and REINDEX CONCURRENTLY wall
      clock ≤ 1.0× each, and each kind's `merge_lock_wait_ms` p99 ≤ head's at-merge p99 (one
      capped merge);
    - segment count right after a 200k-row COPY ≤ 1.0× W0's, and autovacuum's time to clear it
      ≤ 1.0×;
    - 8 writers on 8 separate indexes: each writer's footprint peak ≤ W0's + `maintenance_work_mem`,
      and their sum ≤ W0's + 8 × `maintenance_work_mem` (R14);
    - a wide-schema write run (a jsonb index that has discovered 500 paths): at-merge latency and
      footprint within the same limits;
    - standby rows at both fsync settings;
    - A10 instruction rows.
- [ ] **Step 5: Goals and profiles.**
  - G1–G3 for each judged tuple, at both fsync settings. G3 by the accounting identity (R18) on
    adversarial workloads, reported unmet as a hard bound:
    - a COPY of many flushes;
    - 32 inserters;
    - partitioned;
    - a 1 MB cap;
    - `target_segment_count = 128`.
  - **Reader CPU** (for Task 12's shared-tail trigger): from the goal runs of the searches column
    and the default, the CPU summed over the 8 top-10 readers, and the share spent building parts
    (instrumented `test_pending_counters` build µs ÷ CPU). Also a `sample` profile of two readers.
- [ ] **Step 6: Choose** (`tuples.choose`, R17 steps 1–4, R10, R26, R27).
  - K0 not cost-free → stop. Shipping is blocked, and the parent takes it to the owner.
  - Record the default and the searches column. If they differ, both columns' numbers go to the
    owner, and the default ships meanwhile.
- [ ] **Step 7: Flip** the default constants to the chosen tuple (registration and NULL branches
  read the same ones), and update the tests that assert them.
  - Audit the size-dependent fixtures named under "Test kinds", and convert any that relied on
    raw sizes.
  - Build the final binary and install it, release and instrumented.
- [ ] **Step 8: Confirm** (R17). On the final binary:
  - every row is judged again for the default, K0 and the searches column, the optionless workload
    included;
  - the full test suites run on 18 and 17 (`cargo pgrx test`, `CHECK18`, `CHECK17`).

  On any missing, failed or inconclusive row, the fallback reruns Step 6 on the confirmation's
  numbers, with that tuple removed, then Steps 7–8.
- [ ] **Step 9: Owner flip, if chosen later.** If the owner picks the searches column, flip its
  constants, rebuild, and run Step 8 for it.
- [ ] **Step 10:** Run t/050 with `BITBM25_PREV_INSTALL` on the final code (R3).
- [ ] **Step 11: README.**
  - **The table "Favour searches | Favour single-row inserts"**, with both columns' confirmed
    numbers:
    - absolute times and ratios;
    - reads during inserts ÷ reads alone;
    - insert p50, and p99 (service and schedule-charged);
    - single-row INSERT p50 for `standard` with the FTS reference, the worst analyzer, and
      first-use times;
    - G3's accounting;
    - index WAL per row.

    The actual default tuple is stated beside it.
  - **The TIN mapping:** `background` and `foreground` → `merge_on_insert = on`, `manual` → off.
    VACUUM merges in every mode.
  - **The equality contract** sentence (§4.3).
  - **The upgrade note:** upgrade standbys before the primary, then run `ALTER EXTENSION
    pg_bitbm25 UPDATE`.
  - Any missed goal, with its number. G3's verdict.
- [ ] **Step 12: Whole-plan review.** A fresh reviewer checks the diff against §§4–7. Fix blocking
  findings. Any code change here sends the work back to Step 8 for the full confirmation.
- [ ] **Step 13:** Ledger every ratio and decision, write the report's Design 2 section, and commit
  (both repositories) `write path: Design 2 gate, confirmed defaults, README`. Merge only on the
  parent's go.

### Task 12: The follow-on designs' inputs (§8 step 8; nothing implemented)

**Files:** Create `.superpowers/sdd/2026-12-14-write-path/follow-on-inputs.md` on `piece-wp`.

- [ ] **Step 1:** For each §8 follow-on, record the trigger the spec names, the gate numbers that
  bear on it, the task that produced each number, and whether the trigger is met.
  - **Design 1 option c**, if parts leave reader overhead above noise. Inputs:
    - G1's ratio at the default and in the searches column (T11 Step 5);
    - the readers' build share of CPU (T11 Step 5);
    - part counts, average and peak, from EXPLAIN's "Pending Parts" samples (T5, T11);
    - compaction work per row added (`pending_rewritten`, T7 and T11);
    - query p99 during writes ÷ reads alone.
  - **Design 2 option A**, if B's insert p99 sits above a few ms, and for G3 (R18). Inputs, per
    fsync setting:
    - insert p99, service and schedule-charged;
    - at-flush and at-merge p99 and max;
    - the share of p99 transactions that flushed or merged;
    - the flush p50;
    - G3's accounting: additions by flushes, removals by inserter and VACUUM merges, and misses by
      reason.
  - **A shared pending tail through `GetNamedDSMSegment`**, if reader CPU at 8 readers still
    matters. Input: Task 11 Step 5's summed reader CPU and build share, against the checks'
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
| Direction: work is no reason to stop; no regression; Postgres mechanisms | Global Constraints; R9, R11, R17, R26, R27; T12 |
| §2 G1–G4 | T7, T11 (R9, R18); T6 |
| §4.1 records: build-time analyzers; head and CRC; body fields; empty vs NULL; covered and impure as today; jsonb rule | T2 (`with_row_analyzer`, `PendingRow`), T1 (layout, R21) |
| §4.1 a record's columns include path sub-columns | T2 (`column_count_for`, `jsonb_typed_columns_exact`) |
| §4.1 one descriptor per pending build | T2 (full builds, verify, claimant), T3 (t/050 (d)), T4 (parts, straddle) |
| §4.1 format hook in `paths`; encoded-record limit; nothing oversized published; no `layout_version` bump | T2 (R15, R23, `body_limit_refused`, `read_chain_bounds`) |
| §4.1 W0 fails loudly, as it checks; inline and overflow tests; upgrade note | T2 (t/050 (c)), T10 (catalog step, R22), T11 (README) |
| §4.1 engine API and the property test | T1 (R1, R2) |
| §4.1 standbys read the primary's terms; `p.bytes` | T2 (t/050 (b)) |
| §4.2 parts keyed by position; new part per tail; compaction with `Merge`; after a flush; wrap-safe positions | T3 (R16), T4 (R20, t/053) |
| §4.2 exact statistics; the parallel leader ships parts; larger lists built by claimants | T3 (reference), T4 (contract) |
| §4.2 the switch: off keeps endpoint reuse; a static list built once per backend | T3 (`static_list_built_once`), T4, T7 |
| §4.3 flush unit; the threshold from {1, 2, 4, 8} MB | T11 (R10, R17) |
| §4.3 the 4× wait and `extend` poll; wait event; cancel and `statement_timeout`; no `lock_timeout`; README | T8, R4 |
| §4.3 one capped merge per `IndexInfo`; `ii_AmCache`; plan per range; the insert cap; newest run; try-lock | T10 (R5, R19), T9 (`candidates`) |
| §4.3 never an input with exclusions; VACUUM alone changes statistics | T9 (`eligible`), T10 (`insert_merge_scores_bit_equal`, t/051 (c)) |
| §4.3 what equality means; README | T10 (`equality_contract_after_vacuum`), T11 (README) |
| §4.3 merge memory from the output schema; refused before chain ID or claim | T9 (R14, `merge_peak_within_estimate`, `wide_schema_over_budget`), T10 (`over_budget_left`, `wide_output_left`) |
| §4.3 lock order; `ambulkdelete` and `merge_all` take the merge lock; input check | T9 (R6, R8) |
| §4.3 what VACUUM still does; retire-then-recycle | T9, T10 (t/051 (g), t/010) |
| §4.3 segment accounting from swaps; G3 unmet where no hard bound | R18; T10 (`copy_64_flushes_target_128`, t/052), T11 |
| §4.3 interrupts: abandon, release the claim, then service; other errors raise; swap survives abort | T10 (R7; t/051 (a)–(c)) |
| §4.3 counters; segment count function; the benchmark reads counters | T10, T5 |
| §5 every row, including index WAL by block reference and the reads row's two baselines | T5, T7, T11; R11, R26 |
| §5 the added matched gates with limits; equal committed work | T7, T11; Gate protocol; R24, R25, R27 |
| §5 goals as gates; the one trade | T7, T11 (R9) |
| §6 switches; tuples judged whole; eligibility first; fallbacks re-judged; confirmation after any change; workloads keep needed options; one optionless | R17, R26, R27; T5 (`tuples.py`), T7, T11 |
| §6 README table; TIN mapping | T11 |
| §7 exactness: property test; n parts against an independent reference with `to_bits`; scores before and after an inserter merge incl. rollback; mixed lists; jsonb; `partition_by` | T1; T3, T4; T10; T2 |
| §7 crash | T10 (t/010) |
| §7 interrupts | T10 (t/051 (a)) |
| §7 locks: four cases and the mutation | T10 (`insert_merge.spec`; t/051 (e), (f)) |
| §7 no autovacuum cancel | T8 (t/049), T10 (t/049 (d)) |
| §7 upgrade | T2, T10 (t/050 (a), (c)), T4 (t/050 (e)) |
| §7 standby | T2 (t/050 (b)), T10 (t/020) |
| §8 order 1–7 | T1, T2, T3–T4, T7, T8–T10, T11, T6 (R12) |
| §8 step 4's instrumentation | T3 (trace), T4 (EXPLAIN counters), T5 (producers) before T7 |
| §8 step 8, inputs only | T12, with each input's producer named |
| §10 calls | "Calls left to the builder" |

## Review findings (round 2), where each is fixed

| Finding | What changed |
|---|---|
| C9 JSONB typed columns | `column_count_for` from `path_columns`; `decode_values` validates against it and fills later columns NULL; `jsonb_typed_columns_exact` (T2) |
| C10 merge memory | R14 reworked: schema-aware `merge_needs`, `output_bound`, the kB conversion, `AM_BUFFERS`, refusal before chain id or claim; allocator proof and wide-schema tests (T9, T10) |
| I16 WAL gate (Critical) | `walattr.py`: block references by relfilenode, XLOG FPI plus Generic, each record once, flushed boundaries with a drain; all-rmgr beside it; merge on against merge off (T5, T7, T11) |
| C5 default selection | R17 reworked into tuples, screening that only removes, eligibility before choice, the same rules on fallback, and confirmation after any change; R26 per-tuple limits; R27 cost rows; the optionless workload; `tuples.py` tests (T5, T11) |
| C11 allocation, lock recursion | `read_chain` allocates as it walks and checks excess before copying, with no metapage read; `read_chain_bounds`, `claim_through_large_manifest` (T2) |
| C12 two descriptors | `read_pending` removed; every build uses the captured descriptor; t/050 (d) race test (T3), straddle variant (T4) |
| C1 equality contract | §4.3's contract; `equality_contract_after_vacuum` (T10); README sentence (T11) |
| C2 parallel claims | kind 2 = one search claim and one logical segment per participant that needs it; DSM-summed `HostCounters`; `parallel_rescoring_across_cap` (T4) |
| C4 legacy lists | R16 reworked with no cap: the window uses `meta.blocks`, which every writer obeys; mixed-version standby t/050 (e) (T4) |
| C7 G3 formula | R18 reworked: exact swap accounting from the trace, no closed form; `copy_64_flushes_target_128`, t/052 (T10) |
| I2 claim release | `ChainWriter::abandon`, exact-page `release`, the sweep before early returns, the non-retryable error kind, the stop checked in estimation, the `errored` outcome, `#[pg_guard]`; exact page-set tests (T10) |
| I3 forward lock test | page −1 with pid and mode; separate bulk-delete and cleanup cases; inputs named by the trace (T10 spec cases 1, 2, 5) |
| I4 / I12 candidates | candidate generation, per-run eligibility and execution separated; VACUUM's dynamic loop kept; partition barriers; `map_existing` only at or under the cap; `plan_ms` and the cold-cache row (R19; T9, T10, T11) |
| I5 inverse mutation | a test-only unlock before the exclusion swap; t/051 (f) reaches the race (T9, T10) |
| I6 standby | the handshake is kept; feedback on asserts retirement and protection; feedback off proves reuse of an unread page; a chain-specific pause; a parallel claimant (T10) |
| I7 snapshot and crash | t/051 (g) uses a held snapshot with no chain pause; the trace names the inputs; the heap oracle is kept in t/010 (T10) |
| I8 part planner | R20: `plan_ranges` without counts, then `merge_plan` on actual counts; `View.pending` keeps boundaries; `publish`, `start` and `open_entries` named (T4) |
| I9 validation | R21: the effective extent; varint, sum, allocation and front-coding bounds; value kinds and impure refs; `verify` decodes (T1, T2) |
| I10 oracle | `test_twin_bits` by index OID; `twin_tables` asserts the index used; negative controls; `bulk_delete(index, ..)`; the real straddle t/053 (T2, T4) |
| I14 upgrade catalog | explicit test bindings after restore; install from `src/pg`; version, signatures and continuity checked (R3; T2, T10) |
| I15 tests | test boundaries stated; SQL-callable helpers for TAP; helpers moved with their privates; counters tested after they exist; positive controls; the fixture audit; the errors README (Global Constraints; T1–T11) |
| I17 / I19 analyzers | `Analyzer.sql_options` with translation tests; side selection by database setting; same-backend warm-up with no flush; `firstuse`; the G4 stop rule needs evidence (T5, T6) |
| I18 gates | count passes from the instrumented pair (R24); parallel controls asserted; static lists sized per tuple, warm and fresh; exact reader memory (R25); direct wait timing; debt before cleanup; retained-scratch bound; goal runs kept 8×8 (T5, T7, T11) |
| M1 R15 vs spec | §4.1 now names the paths flag; R15 states W0's real check order |
| M2 R23 | the encoded-record limit is enforced during encoding; nothing oversized published; descriptor caveat; injectable limit (T2) |
| M3 drift | `Build::Alone`, `start`, release `PASSES`, the kB conversion, the 4,096-token callback, and `published()` with the sync in the publication sequence (Interfaces verified; R8, R14) |
| Section 4 gaps | reader CPU owned by T11 Step 5; CREATE INDEX and REINDEX instruction rows separate (T5 `gate.sh build`, T7 Step 4); §8 step 4's instrumentation lands in T3–T5, before T7 |
| Rulings R7, R14, R18, R21, R24 | reworked as above |
| Rulings R3, R10, R16, R17, R19, R25 | repaired as above |
| Rulings R15, R22, R23 | qualifications applied |
| Round 1 items credited fixed | C3, C6 (incomplete runs now fail), C8, I1, I11, I13: kept unchanged |
