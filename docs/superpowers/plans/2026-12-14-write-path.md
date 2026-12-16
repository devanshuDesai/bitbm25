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
No default is assumed for the options that carry the insert trade: a cost that remains goes to the
owner with both columns measured.

**Revision 5.** This revision answers round 4 of the adversarial review
(`/Volumes/ExternalData/esd-logs/write-path-plan-codex-review-4.md`) under the parent's rulings.
It is checked against the spec at 06ddc24 plus this revision's spec edits (§4.3's polling wait and
§9's trade 5, see "Spec edits"). Fixes credited in round 4 (I16, I17, I26, M2, M5, and M4 with its
qualification) and earlier rounds (C1, C6, C8, C9, C12, I1, I3, I5, I8, I11, I13, I14, M1, M3) are
kept. The table at the end maps every round-4 finding to what changed.

**Architecture:**
- *Engine (`src/`).*
  - A new `analyzed.rs` holds:
    - `RowAnalyzer::analyze_row`, which shares `field_tokens` with `add_row` and writes into a
      bounded buffer;
    - the analyzed section's encoding;
    - `decode_analyzed`, one streaming decoder that validates a section completely and feeds a
      sink: the builder, or a check-only sink for `verify` (R21).
  - Callers that ask for neither preparation nor limits keep W0's direct merge path unchanged:
    builds, VACUUM and in-memory compaction. Only the inserter's budgeted merge calls
    `Merge::prepare`, a sizing pass that allocates no output-sized storage. Its `PreparedMerge`
    holds each overlapping live set, and execution consumes it, so admission and execution can't
    disagree (R14).
  - A prepared merge takes an output limit and a scratch limit. An output larger than the cap
    stops before its first byte leaves the engine, so before any page is claimed.
  - `Segment::checksum` lets the AM verify a mapping against the manifest's CRC (R31).
  - Long loops, checksums and copies poll the stop at bounded intervals. Worker threads see an
    atomic flag, never PostgreSQL's (R7).
  - Positions and term counts are checked before they are narrowed (I21).
  - Segment format, scoring and planner are untouched.
- *Extension (`pg/`).*
  - **Records.**
    - `pending.rs` flags a pre-analyzed record in bit 31 of the entry head's `paths` field (§4.1).
    - Each descriptor gets a column table, built once: the column count of every path prefix, and
      every column's kind. Raw and analyzed records validate their values against their own
      prefix through it.
    - The encoded-record limit is enforced while encoding, exactly, at the inclusive boundary
      (R23).
    - The chain walker validates every link before reading it (C11).
  - **One descriptor per build.** Every pending build decodes under the descriptor its view
    captured (§4.1).
  - **Positions** (R16):
    - an unchanged incarnation and generation means the list only grew: a fast path for any index
      size;
    - across generations, the cache is trusted only inside the blocks-bounded window;
    - a standby's range read is accepted only if that window still holds when it finishes.
  - **Parts.**
    - `view.rs` keeps W0's unchanged-endpoint reuse in both modes.
    - With `bitbm25.enable_pending_reuse`, it adds per-backend parts: a pure range planner, then
      the engine's `merge_plan` on actual counts (R20).
    - `scan/exec/parallel.rs` ships the leader's parts under a complete claim contract, with
      counters that separate preparation, builds and claims (C2).
  - **Merging.**
    - A new `merge.rs` holds:
      - the merge lock;
      - candidate generation shared with VACUUM;
      - the inserter's selection, which respects `target_segment_count`, records every rejection,
        and bounds its file mapping;
      - one `Publication` guard that owns the claims until the swap commits;
      - the merge-and-swap body.
    - The inserter merge runs in `aminsertcleanup`, scoped by `IndexInfo.ii_AmCache` (R5).
    - A mapping is verified against the manifest's CRC before any maintenance operation uses
      its contents: the inserter's merge, and VACUUM's exclusions, grouping and merges (R31).
    - Its memory is budgeted from the overlapping live sets of the engine and the AM; its output
      is measured against the cap before any chain ID or claim (R14).
    - Its claims move through an explicit state machine. A cancel releases exactly its pages; an
      ERROR leaves them recorded for `ReclaimInFlight` (R7).
- *Builds.*
  - A `measure` cargo feature carries read-only observers (pass counts, heap high-water, pending
    counters, the swap trace) for paired runs on the release server.
  - Every mutation helper and test GUC compiles only in test builds. A checked release condition
    proves they are absent from the production package (R30).
- *open-search-bench.*
  - `bench/writes.py` runs equal-work write phases and records schedule lateness and per-transaction
    counter deltas.
  - `bench/walattr.py` attributes the index's WAL in one scan between insert positions.
  - `bench/tuples.py` implements the verdict rules (R28) and the default-selection procedure
    (R17).
  - `bench/writepath.py` measures:
    - single-row INSERT, UPDATE and upsert per tokenizer, steady state and first use;
    - COPY, builds and static lists;
    - maintenance waits, waiting inserts, wide schemas and disk outside the relation.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates.
- The engine tests use their own xorshift generator, as `tests/query_shape.rs` does: no proptest.
- The allocator test uses a `#[global_allocator]` wrapper in its own test binary, run with
  `--test-threads=1`.
- Python 3.12 runs through `uv run`.
- TAP tests are Perl. Isolation specs run through `pg/check.sh`.

**Spec:** `docs/superpowers/specs/2026-12-12-write-path-design.md` (`specs-wave34`: 46206c7 plus this
revision's §5 edit).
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
  - `piece-wp-w0m`, cut from `3896a05`: W0 plus the `measure` feature's read-only observers that W0
    can supply (Task 5). It is only ever installed as the paired W0 measurement build. It is
    never merged.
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
- **Disk.** The drive held about 41 GB free when revision 3 was written.
  - Every step that builds starts with `/bin/df -h /Volumes/ExternalData`. Under 20 GB free, stop
    and ask the parent.
  - Builds with the analysis features (Tasks 1, 2, 5, 6, 7, 11) need more room, because the
    lindera dictionaries are embedded. Ask the parent before the first one.
  - Each worktree has one `target/`. The gate's installs build in one detached worktree,
    `gate-wp/src`, as `gate-esd/setup.sh` does.
- **Machine.** 16 GB, and it falls over under swap.
  - At most three code-running sessions machine-wide, and one cargo build or `cargo pgrx test` at a
    time here.
  - Run `memory_pressure | tail -1` before heavy steps.
  - Test tables stay at or below 50k rows. The wide-schema tests (Task 9) need about 400 MB at
    their largest setting and run alone.
  - Gates and benchmarks run only on the parent's go (see "Gate protocol").
- **Four kinds of build** (I18, I25; R30). Each is named wherever it is used.
  - **Release:** `--release --features "pg18 icu jieba chinese-convert lindera-ja lindera-ko"` on
    the release Postgres (`/Volumes/ExternalData/XDG/pg-bench/18.7`, which has
    `USE_INJECTION_POINTS` undefined, pg_config.h:697). Every timing, throughput, WAL, size, lag
    and footprint row is decided here. The production package is this build.
  - **Measure:** the release features plus `measure`, on the same release Postgres. Head is built
    from `piece-wp`, W0 from `piece-wp-w0m`.
    - `measure` adds only read-only observers: SQL functions `bitbm25.measure_*`, the GUC
      `bitbm25.trace_swaps`, and a counting global allocator.
    - It has no injection point and no mutation.
    - Measure builds decide the rows that count things: retries (R24), heap high-water (R25),
      page accounting and the swap trace (R18). They also decide the waiting-insert row, because
      both sides carry the same wait observer (R29). No other timing is decided on them.
    - Which observer exists on which binary is fixed by the observer matrix (Task 5). `writes.py`
      calls only the observers its side has.
  - **Test:** `pg_test` or `injection_points` (each implies `measure`) on pgrx's Postgres, which is
    built with `--enable-cassert --enable-injection-points` (pgrx-w2 pg_config.h:679, 697). Tests
    only, never a gate row.
  - **Diagnostic:** a release build of head with the feature `diag_skip_input_crc`, which compiles
    R31's input check out. It is used only to attribute an autovacuum cost (R31), is never
    packaged, and is one of R30's negative controls.
- **Test boundaries** (I15). Each test says which of three kinds it is.
  - **Rust pg tests** (`#[pg_test]`, `cfg(any(test, feature = "pg_test"))`):
    - each runs inside one transaction, so no `VACUUM`, no committed concurrency and no top-level
      abort;
    - flushes go through `pending::flush_all` under `structure_lock`, cleanup through
      `test_helpers::cleanup(index)`, and bulk deletes through
      `test_helpers::bulk_delete(index, dead)`;
    - `aminsertcleanup` runs at every SPI statement's end with that statement's own `IndexInfo`;
    - a `DO` block with `EXCEPTION` gives a subtransaction rollback;
    - a pg test can't park at an injection point. It uses the test GUCs named per test instead.
  - **TAP** (`t/*.pl`) and **isolation specs** (`pg/specs`). The extension is installed with
    `injection_points`, so they call the SQL test functions in `testing.rs` (compiled under
    `cfg(any(feature = "pg_test", feature = "injection_points"))`, lib.rs:82). They never call Rust
    helpers. Anything needing VACUUM proper, autovacuum, a crash, a standby, a top-level abort or
    two sessions goes here.
  - **Polling waits go to TAP** (I15). The isolation tester recognizes lock and injection-point
    waits only, and retries an outstanding step after each later step, so a step that waits in the
    AM's polling loop can't be scheduled reliably there. Every schedule with such a wait is a TAP
    test with independent connections. It observes the wait in `pg_stat_activity`
    (`wait_event = 'Bitbm25StructureLock'` for that pid, raising after 10 s) before it wakes the
    holder.
  - **SQL functions returning rows** declare `TableIterator` with named columns, as
    `test_page_accounting` does (testing.rs:148). Every helper a TAP test calls is a
    `#[pg_extern]` in `testing.rs`, compiled under `injection_points`.
  - **Test GUCs** are pgrx's `i32`, `bool` or string GUCs. A value past `i32` (such as
    `bitbm25.test_validity_blocks`) is a string GUC parsed as a checked `u64`.
  - **A commit-time failure** (a deferred constraint) can't run inside a `#[pg_test]` transaction,
    so it is a TAP test.
- **Test commands.**
  - Engine: `cargo test --test write_path` from Task 1; from Task 9 also
    `cargo test --test merge_memory --features oracle -- --test-threads=1` (the `oracle` feature
    exposes the work counters `bitbm25::oracle::{TERM_WALKS, WORK}`). Once per engine task, also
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
  - Interrupt tests check cancellation and cadence apart (I15.7). A callback that returns true
    stops the work. A counting callback that returns false measures how often it is called.
  - **The fixture audit.** Task 11 audits every size-dependent fixture before any default changes.
    Repeated text compresses to a few terms in an analyzed record, so each is converted to
    `test_entropy_text` or pinned raw. The fixtures:
    - `t/009:16–25`, `t/010_crash.pl:20–29`, `t/047:40` and `126`, `t/048:68` and `204`;
    - `specs/vacuum.spec:52–53` (`repeat('a ', 70000)`, `repeat('b ', 300000)`), and the
      permutation Task 8 moves into t/049;
    - `pending_tests.rs`, `pending2_tests.rs`.

    Every suite runs again after the flip.
- **Shared Rust test helpers** (`pg/src/test_helpers.rs`, new, `cfg(any(test, feature =
  "pg_test"))`):
  - `cleanup(index)`;
  - `bulk_delete(index, dead)`. Today's `vacuum_tests.rs:33–40` copy hardcodes `t_idx`.
  - `pd_table`, `pd_answers` and `pd_equals_fresh`, moved from `scale_tests.rs:620–633` with the
    private `rows` helper they use;
  - `entropy_text(seed, bytes)`, `twin_bits(a, b, queries)` and `reference_ok(index, queries)`,
    wrapping the SQL functions below;
  - `twin_tables(a, b, queries)` (I10): two tables that got the same statements, each with one
    bitbm25 index.
    - Each query runs on both through SQL.
    - `EXPLAIN (FORMAT JSON)` must name that table's index and the bitbm25 scan node.
    - Every projected column is compared: the id, `float4send(score)`, and each covered or typed
      output in its text form.

  The private copies in `scale_tests.rs` and `vacuum_tests.rs` are deleted, and their tests call
  these.
- **File ownership** (this piece is alone on the write path):
  - Engine:
    - `src/analyzed.rs` (new);
    - `src/seg.rs` (`add_analyzed`, the checked span count, `Segment::write_to`,
      `Segment::checksum`, scratch and output accounting);
    - `src/lib.rs` (exports, `Merge::prepare`, `PreparedMerge`, the limits, the stop cadence);
    - `src/analyzer.rs` (the checked position in `place`, `max_term_bytes`, borrowing for
      `RowAnalyzer`);
    - `src/column.rs` (scratch accounting and the stop cadence only);
    - `tests/write_path.rs` and `tests/merge_memory.rs` (new).
  - Extension, in `pg/src/`:
    - `pending.rs`, `row.rs`, `view.rs`, `verify.rs`, `am.rs`, `vacuum.rs`, `merge.rs` (new),
      `options.rs`;
    - `measure.rs` (new);
    - `descriptor.rs` (`ColumnTable`, the polling `extend`, `with_row_analyzer`);
    - `page/manifest.rs`, `page/meta.rs` (`serial_cmp`), `page/alloc.rs` (`RELEASED_OWNER`,
      `release`), `page/blocks.rs` (new: `Walk`, `check_free`), `page/chain.rs` (`abandon`, the
      `-after-claim` point inside `next_block`), `mutations.rs` (new: the inventory);
    - `scan/exec/parallel.rs` (pending shipping, claims, DSM counters);
    - `scan/exec.rs` (`HostCounters` fields only);
    - `scan/count.rs` (the `CORRECTIONS` counter only);
    - `cache.rs` (the wait event, `map_existing`, input verification);
    - `scale.rs` (the reuse default only);
    - `sql.rs` (two functions);
    - `testing.rs` (the helpers named per task), `inspect.rs` (`ERROR_PAGES` rows), `diag.rs`
      (`ENGINE_IDS` rows);
    - `lib.rs` (`mod merge; mod measure; mod write_path_tests; mod test_helpers;`);
    - `write_path_tests.rs` and `test_helpers.rs` (new);
    - the callers and fixtures Task 2 migrates: `pending_tests.rs`, `pending2_tests.rs`,
      `scale_tests.rs`, `vacuum_tests.rs`, `diag_tests.rs`, `parallel_tests.rs`.
  - Extension tests and docs:
    - `pg/specs/insert_merge.spec` with `expected/insert_merge.out`; `pg/specs/vacuum.spec`'s last
      permutation, moved to t/049 (f) (Task 8);
    - `pg/t/049_insert_waits.pl`, `050_pending_records.pl`, `051_insert_merge.pl`,
      `052_segment_accounting.pl`, `053_pending_parts.pl`, `054_release_boundary.pl`,
      `055_block_access.pl`, `056_deferred_commit.pl` (all new);
    - new cases in `t/010_crash.pl`, `t/020_replica.pl` and `t/042_concurrently.pl`;
    - `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (new, R22), `pg/Cargo.toml`'s version and its `measure`
      feature;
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
  `f32::to_bits`, in order, plus every projected value where the query projects any.
  - **Pending representation.** Parts, compaction, shipping, the endpoint cache and the age rule
    are checked by `test_reference_check(index, query)` (I10).
    - Inside one view it runs the query as built.
    - Then, in the same view, it runs the query again with the pending rows as one segment built
      fresh in one `Builder` from that view's [head, tail), under that view's captured descriptor.
    - It compares the full answers. It never re-reads the metapage, so there is no retry and no
      "unstable" result.
  - **Twins** (I10).
    - `test_twin_bits` opens each named index directly by OID. `test_search_bits` searches through
      that index's own view with `Search::in_schema(view schema, parts, pred)` (lib.rs:827), so mixed
      schema identities work and no planner can pick the same index twice.
    - It takes field-0 queries only.
    - Typed jsonb filters, covered values, policy rescoring and partition statistics go through
      `twin_tables`, which compares every projected column.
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
  - A malformed chain link raises `index-corrupted` (on a standby, a reused page raises the retry
    as today) before any buffer is read for it (C11).
  - A mapping that fails its CRC is never used for a durable decision: no merge, exclusion or
    grouping reads it. It is evicted and logged; VACUUM rebuilds it from the pages and replaces
    every reference it holds (R31).
  - A refused merge swap is counted once, by `merge_run`, and logged at `LOG`. A refused exclusion
    swap raises (R8).
  - Every inserter merge attempt ends in exactly one counted outcome, an ERROR included (R7). A
    cancel whose release finds no metapage room, and every ERROR that leaves claims to
    `ReclaimInFlight`, is counted (`release_deferred`).
  - An analyzed record the reader would refuse is refused by the writer first, before it is
    linked (R21).
  - An encoded record past the 31-bit body is refused while it is encoded
    (`pending-record-too-large`, R23).
  - An expired pending cache is counted.
- **No regression** (§6; R17, R26, R27, R28).
  - Every new switch is registered off.
  - The gate judges whole tuples, decides eligibility before choosing, re-judges eligibility and
    cost on every confirmation and fallback, and confirms in full after any code change.
  - Both existing configurations (K0 at reuse off, K0r at reuse on) must be preserved, or shipping
    stops.
  - A missing, failed or inconclusive row means "not eligible".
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
    `lazy_truncate_heap` polls for its lock). Each poll resets the latch and exits on postmaster
    death (`WL_EXIT_ON_PM_DEATH`).
  - Inserters only try the merge lock, as `ginInsertCleanup` tries its metapage lock
    (ginfast.c:827).
  - WAL is attributed with `pg_walinspect.pg_get_wal_block_info`.
  - No background worker, no preload, no shared memory.
- **Bounded, interruptible loops; checked conversions.**
  - Every loop over records, parts, manifest entries, terms, postings or tokens checks for
    interrupts at least every 4,096 iterations or 1 MiB of data, with one of:
    - `check_for_interrupts`;
    - the engine's stop callback;
    - inside the inserter merge's held region, the pending-flag check.
  - The engine merge calls its stop every 4,096 terms, every 2^20 postings or positions decoded,
    sorted, encoded or copied, every 1 MiB checksummed or copied between files, and every 65,536
    column rows. A single sort over more than 2^20 elements is split into sorted runs merged with a
    stop between runs (R7; I29).
  - The stop closure runs on the backend thread only. Engine worker threads read an
    `AtomicBool` that the backend's stop sets; PostgreSQL's flags are never read off the backend
    thread.
  - `RowAnalyzer`'s callback runs every 4,096 tokens.
  - No `as u16`/`as u32` on a count or position that can overflow (I21). Memory and size sums use
    checked `u64` arithmetic, and an overflow is "over budget".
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
  - The new ids are:
    - engine: `analyzed-row-invalid`, `row-too-large`, `merge-scratch-limit`;
    - pg: `pending-record-too-large`, `exclusions-refused`.

    The engine's existing `builder-limit` gains the position and span cases.
  - New public SQL functions get a page in `pg/docs/functions/` and an `llms.txt` line
    (`every_function_has_page`). Each `measure_*` function is named as `` `bitbm25.measure_…` `` in
    `pg/docs/functions/internal.md` (functions_tests.rs:858–864), marked as measurement builds
    only, in the task that introduces it.
- **Gate protocol** (C5, C6, I16, I18, I22–I24, I26; R17, R24–R29).
  - **Isolation.** Gates run only on the parent's go, with every other code-running session paused,
    under `/Volumes/ExternalData/bench.lock` (`mkdir` and `owner.txt`, as `gate-esd/gate.sh` does).
  - **Servers.** Copies of the release Postgres in `/Volumes/ExternalData/gate-wp/`. The ports:
    - 29706: single-row, COPY, build and static-list runs;
    - 29707: A10 data;
    - 29708: write-benchmark primary;
    - 29709: its standby;
    - 29710/29711: paired instruction servers (G4, CREATE INDEX, REINDEX).
  - **Which build decides which row:** see "Three kinds of build". A row whose producer is missing
    on either side is "missing", which makes the tuple ineligible. It is never estimated.
  - **Verdicts** follow R28: the spec's limits kept hard, predeclared sample counts with correctly
    computed confidence, capped noise floors from A/A calibration (an A/A pair beyond its cap
    invalidates the calibration), zeros by metric direction, count rows as exposure-matched rates,
    and cost classified separately from eligibility.
  - **The row table** (R28) lists every row's unit, direction, sample, baseline, applicability and
    limit. Each result is recorded with its binary identity, tuple and role (R17).
  - **Equal committed work** (C6).
    - Every write-benchmark run is an equal-work run: its write phase ends when the writers have
      committed the run's rows. That is 960,000 rows (1,600 rows/s × 600 s), with a hard stop at
      900 s.
    - Each transaction records its scheduled start, actual start, commit, and lateness (commit
      minus scheduled start).
    - Each run reports achieved rows/s and backlog (scheduled minus completed at the end).
    - A run that reaches the hard stop with work uncommitted is incomplete. Its tuple fails the
      throughput rows.
    - Reads are compared at equal committed work: the reads in W0's run up to the same committed
      row count.
  - **Goal runs** are the specified benchmark unchanged: 8 writers × 8 top-10 readers. Counts,
    aggregates and parallel top 10 run as separate mixed-reader runs (I18).
  - **Standby rows** run at `fsync = on` and `off` (R13).
  - **Workloads and options** (§6; I24).
    - Every workload names the options it needs (a tokenizer, positions, `partition_by` on a
      declared covered column) and leaves out only the options under test (`pending_analyzed`,
      `merge_on_insert`, `max_mutable_segment_size`).
    - Screening and judging set the tuple explicitly: `ALTER INDEX .. SET` for the options under
      test, and the GUC per session. The ledger says so.
    - The optionless workload, `CREATE INDEX .. USING bitbm25 (body)` with no `WITH`, runs only in
      confirmation, on the binary whose registered defaults are the candidate default. It is the
      only way to exercise the registered defaults.
  - **Time.** A full judgement of one tuple takes about 24 hours of exclusive machine time:
    - A10 rows, 2 h;
    - single-row rows for every analyzer, first use and sparse jsonb, 5 h;
    - COPY, builds and the wide-schema VACUUM, 2 h;
    - write-benchmark and mixed-reader runs, 4 pairs at each fsync setting against both W0
      baselines, and the measure-build pair, 9 h;
    - standby, partitioned, positions, static, policy, maintenance, waiting-insert, outcome and
      concurrent-writer runs, 6 h.

    Task 7 judges four tuples. Task 11 screens 18, judges K0, K0r and the candidates it needs, and
    runs the confirmation with its neighbours (R17). The parent schedules them.
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-14-write-path/progress.md` in the bitbm25 worktree (tracked,
  as the exec-scale ledger is). It records:
  - each task's commit;
  - every ruling;
  - every interface found different;
  - the frozen W0 values Task 0 records (R14);
  - the noise floors and the measurement tolerance (R28);
  - every gate number, with its binary identity, tuple and role (R17).

## Interfaces verified at 3896a05

Each location was re-read at `3896a05`, and drift from the spec's citations is noted. Task 0
re-checks them at the worktree's base, and a mismatch goes into the ledger as
`Ruling (refresh): <assumed> is <actual>`.

- **Engine.**
  - `seg.rs`:
    - `pub struct Builder` (2873); `Builder::new` (2910); `finish` (2979); `write_to` (2984–2987).
    - `add_row` (3030). With one field under Collapse it calls `for_each_token` and narrows
      `last as u32` itself (3046–3053); otherwise it calls `field_tokens`.
    - `fn commit` (3085):
      - interrupts every 1,024 rows;
      - narrows `spans.len() as u32` into the sort permutation (3104);
      - `lens[f]` counts emitted terms with a checked add (`builder-limit`, 3113);
      - `exts[f] = max(p.saturating_add(1))` (3115–3116);
      - an extent is recorded only when it exceeds dl (3157–3158). So stacked tokens can leave the
        actual extent below dl, and the segment's effective extent is then dl.
    - `Segment::from_bytes` and `open` (1178–1192) check the header only. Unchecked bytes "may give
      errors or wrong results and … panics". `verify` reads every byte (1194–1199).
    - `Segment::info` (1211–1218) calls `file_bytes()`, which builds the file parts and CRCs.
    - `Index::write_to` (1848) is crate-internal.
    - `Assembler::new` (2614–2627) keeps the `FieldInput`s and clones every field's `dl` twice
      (`wid`, `dl`).
    - `to_file` (2628–2654) uses 1 MiB `BufWriter`s and a spill directory.
    - `field_arrays` (2703–2722) builds every field's packed lengths together (`Column::new(dl, 2)`:
      width from the largest value), plus block classes, NULL bitmaps and unzipped extents.
  - `column.rs`: column sinks with `MERGE_BUFFER` writers in a scratch directory (2185–2195).
  - `analyzer.rs`:
    - `ANALYSIS_VERSION = 2`;
    - `stack_width` (169–179);
    - `field_tokens` (193–199) and `place` (201–213): position kept in an `i64`, narrowed by
      `last as u32` (212), with 100 positions between array elements under Preserve;
    - `maxtoken`: SQL-created analyzers have 4–2,692 (options.rs:112–113), and the text form
      fills `maxtoken` 256 for every tokenizer (362–377). The engine's bare `whitespace` is
      `maxtoken=none` and emits a 5,000-byte token in its own test (analyzer.rs:310–311).
    - Only `Chain::emit` applies the long-token policy (analysis/mod.rs:290–318). `push_gram`
      (`ngram`, 247–252) emits each gram of the folded value as it is, and `push_stacked`
      (`edge_ngram`, 254–268) filters an edge prefix and emits it uncut. `ngram_min` and
      `ngram_max` are 1–255 characters (options.rs:98–99), and `max_token_bytes` can't be set for
      either n-gram tokenizer (155). TIN's analysis calls `field_tokens` at tin.rs:1479 and 1500.
  - `lib.rs`:
    - statistics sums over parts (1441–1456);
    - `Search::new` refuses mixed schema identities (505–509); `Search::in_schema` (827);
    - `merge_plan(&[SegmentStats], f64)` (2650–2665);
    - `pub struct Merge` (2671–2678): a builder with `new` (2684), `in_schema` (2710),
      `memory_needed` (2717–2719) calling `merge_needs(views, threads)` without the schema,
      `threads`, `memory` (an admission check against `memory_needed()`, scratch required),
      `scratch`, `interrupt` (the stop callback);
    - `write_to(self, out) -> io::Result<SegmentInfo>` (2751–2777) estimates memory only when
      `memory` was set (2756–2761), before it takes the stop callback (2763). Without scratch it
      is an in-memory `Index` (2764–2766). With scratch it assembles a file, then calls `io::copy`
      (2774). Builds call it unbudgeted (build.rs:681–694);
    - the stop callback is `Fn() -> bool + Send`, called on the calling thread only;
    - `merge_needs` (2780–2825) walks every input term with no interrupt;
    - `merged` (2830–) builds per output field a `dl: Vec<u32>`, nulls and extents over every live
      row (2904–2916).
- **Extension.**
  - `pending.rs`:
    - head of 24 bytes: tid (8), `schema.base` (8), `schema.paths` (4), length (4);
    - `OVERFLOW = 1 << 31` (30); `append` (40–63) writes `body.len() as u32 | OVERFLOW` unchecked
      (53);
    - `link` (74–138) locks the metapage, then the old tail page (79–83), then calls `free_now`,
      which reads the manifest chain, while both are held (87). It writes into the metapage's
      tail block without checking that block's identity. An overflow chain's claim passes to
      `PENDING_OWNER` there (99–101);
    - `FLUSH_ROWS = 16,384` (151): a flush also triggers on the row count;
    - `flush_all` (181–228) decodes under the descriptor of the metapage it read under the
      structure lock;
    - `decode_rows` (231–245) checks `schema.paths > desc.paths.len()` before any body decode;
    - `read_pending` (249–252) reads the current metapage's descriptor; `read_pending_under`
      (257–259) takes one;
    - `scan` (285–345) allocates `Vec::with_capacity(r.rows)` from the metapage (287), starts at
      `r.head` unchecked, and follows each page's `next` unchecked.
  - `row.rs`:
    - the texts half (186–205, 408–425) is decoded with any non-zero `many` byte, repeated field
      numbers, and field numbers inside the current descriptor but past the record's own prefix;
      a duplicate overwrites;
    - `MAX_JSON_PATHS = 1000` (211); `json_paths` (215–232) walks objects only, so each path occurs
      once per document;
    - `from_datums` (286): a path's keyword column, then Int and Float for a number or Bool for a
      Boolean (334–352); impure columns are pushed once per (path, kind) (345);
    - `encode` (383–405): texts, then values ascending, then impure;
    - `decode` (408–429) sizes the row from the current descriptor and accepts any impure
      reference;
    - `read_varint` (443–452) accepts a tenth byte above 1;
    - `value_in` (535–572): a Bool is any non-zero byte (552); range flags take any byte (558); a
      `Multi` takes any count up to the bytes left (563–568). W0's `value_out` writes 0 or 1 for a
      Bool (492).
  - `descriptor.rs`:
    - `ColumnDesc { column, kind: ColumnKind, pg_type, typmod, collation, multi }` (33–39): `multi`
      is the array multiplicity and `kind` the element kind;
    - `SchemaId { base, paths }` (549); `with_paths` clones the descriptor and pushes paths, capped
      at `MAX_JSON_PATHS` (631–638);
    - `path_columns` (642–649), `field_count` (653), `column_count` (658), `column_kind(col)`
      (663–677), `path_column` (681–690): each walks the paths;
    - the descriptor cache keeps one entry per relation (792–817);
    - `engine_schema_of`, a weak-pointer cache whose dead entries are swept on a later miss
      (821–835);
    - `extend` takes the structure lock blocking (892).
  - `view.rs`:
    - `thread_local!` (21) holds `SEGMENTS` (mapped `Segment`s by key) and `EXCLUSIONS`;
      `segment_part` (272–286) clones a cached `Segment` into each `Part`, so removing a file
      leaves existing mappings in use;
    - `between` (42–45) is not wrap-safe;
    - `pending_segments` (73–110) reuses the cached segment while both endpoints are unchanged
      (80–85), in both modes. It decodes through `read_pending` (90, 102, 108);
    - `View` (113–125); `open` (288–311) captures `desc` (290); `open_entries` (255–268).
  - `verify.rs` reads the pending list through `read_pending` (37) and checks every cache file's
    CRC against `header_crc` (49–56).
  - `scan/exec/parallel.rs`:
    - `Shared` (39–72) with `counters: [AtomicU64; 12]` (71);
    - `to_counters` and `from_counters` (184–199);
    - `part` (279–293), `all_parts` (295–299), `publish` (363–410, `s.info()` at 369), `start`
      (501–);
    - `shutdown` (468–494) takes the workers' sums only if every launched worker reported, so a
      LIMIT that stops early can discard them;
    - `part_search` (514–524) recognizes the pending part as `i == parts.len()`;
    - a matcher without rescoring searches heap batches and neither opens nor claims the pending
      parts; W0 skips kind-1 serialization then (363–398).
  - `sql.rs`: the text-search operator is `==>` (13–26). `backend_flushes()` returns a count only
    (130–135).
  - `scan/plan.rs` and `cost.rs`: no partial path unless `est.segments − 1 > 0` (cost.rs:625, 740;
    plan.rs:1393–1399).
  - `scan/count.rs`: `PASSES` (26) counts full passes in every build. `newly_excluded` (588–608)
    corrects a count without a new pass. `test_count_passes` swaps the counter to 0
    (testing.rs:138–142).
  - `page/meta.rs`:
    - `PendingPos { block, ordinal: u32, offset: u16 }` (17); `PendingRef { head, tail, rows,
      bytes }` (27–32);
    - `Meta.blocks` (45–46) only grows: `extend` sets `max(blocks, last + 1)` (alloc.rs:263), and
      nothing truncates the file;
    - `has_room` (180); `update_meta` (195–208); `new_chain_id` (213–226).
  - `page/manifest.rs`:
    - `SegmentEntry` (20–31): `chain.bytes` is the segment's length, and `header_crc` is the CRC32
      of its bytes;
    - `read_manifest` (186–193) calls `read_chain`, and returns an empty manifest when the
      reference's `pages` is 0;
    - `chain_pages` (198–210), used to retire a chain, preallocates `c.pages` and reads stamps
      with `read_stamp` directly;
    - `swap` (234–354): the Recycle and ReclaimInFlight early returns (284, 306); arms assign
      `published = claims` (316–349); the generation rises on every published swap (334).
  - `page/alloc.rs`:
    - `PENDING_OWNER` (129), `VACUUM_OWNER` (135);
    - `RESERVE = 512` bytes of metapage kept for swaps (139);
    - `owner()` is `GetCurrentTransactionId()`, a subtransaction's own id inside one (142–152);
    - `claim_within` (167–192) calls `free_now` under the metapage lock;
    - `record` (215–222) keeps one record per owner.
  - `page/chain.rs`:
    - `ChainRef { first, chain_id, bytes, pages }` (17–22);
    - `ChainWriter` (58–73); `next_block` (113–127) claims pages, so a small chain's first claim
      can happen inside `finish`; `put` logs pages with `log_newpage_buffer` (150); `finish`
      (164–180) consumes the writer and returns `(ChainRef, crc, Vec<Claim>)`;
    - `walk` (249–273) reads `found.next` unchecked into `Buf::read` (page/mod.rs:25–33).
      `InvalidBlockNumber` is `P_NEW` (bufmgr.h:191), so a bad link can extend the relation;
    - `read_chain` (277–289) allocates `r.bytes` before walking;
    - `stamp_mismatch_error` (322–338): 40001 during recovery, else `index-corrupted`.
  - `am.rs`: `#[pg_guard] aminsert` (183–217); `descriptor::extend` at 206.
  - `vacuum.rs`:
    - `bulk_delete` (26–76) opens a view and builds exclusions from each `part.segment`'s row ids
      (36–66) with no CRC check; `cleanup` (83–108) releases its flush's structure lock before
      `merge_all` (90–95);
    - `budget()` (119–129) converts kB to bytes (128);
    - `merge_all` (146–218): partition grouping reads bounds from mapped segments (146–163); plans
      are built per partition group; with `target_segment_count`, a run whose merge would leave
      fewer segments merges only its newest `count + 1 − target` members (saturating), or none if
      that is under two (177–185). Under `partition_by` the target stops no merge (152–155);
    - `merge` (244–272) admits by `merge.memory_needed() > budget` (249).
  - `cache.rs`:
    - `check_stamp_file` wipes the cache directory on a stamp mismatch (227–242);
    - `ensure` (300–) opens with the header check only and rebuilds a file that fails to open;
    - `Draft`'s 1 MiB `BufWriter` (404);
    - `install<'g>(held: &'g StructureGuard, wal: &WalFlushed, drafts) -> Installed<'g>` (494):
      `Installed` borrows the structure guard; `published() -> DirSync` (516–545).
  - `options.rs`: `TOKENIZERS` (83–85), `ANALYSIS` (94–116); the SQL analyzer's text form fills
    TIN's defaults, case, accents and `maxtoken` 256, for every tokenizer (362–377);
    `flush_bytes` (397–401); `register` (436–455).
  - `inspect.rs`: `index_info` reports `retired` as the index's Boolean status (251), `generation`
    (260), and cache files and bytes (266).
  - `testing.rs`: `test_page_accounting` (148), `test_check` (247), `test_search` (504–512).
  - `pg/Cargo.toml` features (12–24): `pg_test` and `injection_points` both turn on
    `bitbm25/oracle`; `injection_points` adds test SQL.
  - `functions_tests.rs:855–867`: `every_function_has_page` accepts a function without a page only
    if `internal.md` names it as `` `bitbm25.<name>` `` (or it is `test_*`).
  - pgrx 0.20.1's integer GUCs are `i32` (guc.rs:330–335).
- **Postgres** (17.12 and 18.7 sources under `/Volumes/ExternalData/XDG/pgrx-w2/`):
  - `index_insert_cleanup` calls `aminsertcleanup` unconditionally (indexam.c:241–248).
    `ExecCloseIndices` calls it once per `IndexInfo` (execIndexing.c:236–262), and so does
    `validate_index` (catalog/index.c:3437/3491).
  - BRIN keeps insert state in `ii_AmCache`, in `ii_Context` (PG18 brin.c:318–325, 512–521).
  - `errfinish` resets `InterruptHoldoffCount` on ERROR (elog.c:534).
  - `pg_locks.page` is `int4` filled with `UInt32GetDatum`, so block 0xFFFFFFFF shows as −1
    (lockfuncs.c:273).
  - `pg_walinspect`: `pg_get_wal_block_info(start, end, show_data)` returns one row per block
    reference with the relation's tablespace, database and filenode, the resource manager, and
    `record_length` (pg_walinspect--1.0--1.1.sql:13–39). It starts at the first record at or after
    `start` and returns records ending at or before `end`, clamped to the flush position
    (pg_walinspect.c:72–90, 328–350).
  - The isolation tester treats a step annotated `(*)` as waiting on its first call
    (isolationtester.c:837–850).
- **Tooling.**
  - `check.sh` installs with `--features "pg$v injection_points"`.
  - `bench/det/backend_ab.py` defaults `PGDATABASE` to `gate` (20), and runs each workload under
    `\o /dev/null` (41–49), so the workload's own output is never seen.
  - `writes.py`'s index statement names `tokenizer = 'whitespace'` (218–220).
  - `tests/analysis.rs::every_tokenizer()` lists bare engine forms (353–369).

## Interface contract (one shape that compiles together)

Task 0 checks this contract against W0: names, argument types, and the callers listed below. It
ledgers each difference before Task 1 starts. Tasks refer to it instead of repeating it. Each item
names the W0 code it changes or extends.

```rust
// ---- engine (src/), re-exported from lib.rs
pub struct BoundedBuf { /* Vec<u8>, limit */ }                              // M2
impl BoundedBuf {
    pub fn new(limit: usize) -> BoundedBuf;
    pub fn push(&mut self, b: u8) -> io::Result<()>;                        // refusal `row-too-large` past the limit
    pub fn extend(&mut self, b: &[u8]) -> io::Result<()>;
    pub fn len(&self) -> usize; pub fn into_inner(self) -> Vec<u8>;
}
pub struct RowScratch { /* token, span and term buffers, reused across rows */ }   // M4: one per backend
impl RowScratch { pub fn new() -> RowScratch; pub fn retained_bytes(&self) -> usize; pub fn shrink_to(&mut self, bytes: usize); }
pub struct RowAnalyzer { /* Arc<Schema>, per-field analyzer, gaps and positions: immutable */ }
impl RowAnalyzer {
    pub fn new(schema: Arc<Schema>) -> RowAnalyzer;
    /// Appends one section (unframed) for `texts`, one per schema field (None = NULL).
    /// `stop` runs every 4,096 tokens (Err(Interrupted) when it says so). Every limit the decoder
    /// checks (term length against `max_term_bytes`, the whole-row span total, counts) is checked
    /// here as the section is encoded; a violation is refusal `analyzed-row-invalid` and nothing
    /// is appended (C14).
    pub fn analyze_row(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], out: &mut BoundedBuf, stop: &dyn Fn() -> bool) -> io::Result<()>;
}
/// The longest term this analyzer's emission path can produce (C14): `emit`'s `max_token` where
/// every term goes through `emit`; for `ngram`, 4 × `ngram_max` (checked: characters of the folded
/// value, at most 4 UTF-8 bytes each); `None` for `edge_ngram` (filters can lengthen a prefix)
/// and for `maxtoken=none`. Writer and decoder use this one function.
impl Analyzer { pub fn max_term_bytes(&self) -> Option<usize>; }
/// Called by the decoder for each field present, then each of its terms, in order.
pub trait AnalyzedSink {
    fn field(&mut self, field: usize, dl: u32, extent: u32 /* effective: max(actual, dl) */) -> io::Result<()>;
    fn term(&mut self, term: &[u8], tf: u32, positions: &[u32] /* empty without */) -> io::Result<()>;
}
pub struct CheckOnly;                                                       // impl AnalyzedSink: validates, keeps nothing
/// Decodes exactly `section`, written under `record_fields` fields, streaming: one term buffer
/// (at most the field's `max_term_bytes`, else the section's length, since a term is a shared
/// prefix of the previous term plus a suffix of the bytes left) and one positions buffer of at
/// most the bytes left. Validates everything R21 lists, including the whole-row span total;
/// sums are checked u64. Errors: InvalidData, refusal id `analyzed-row-invalid`.
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], sink: &mut impl AnalyzedSink) -> io::Result<()>;
impl Builder {
    /// seg.rs:3030's sibling: the builder is the sink. It stages the row's postings and commits
    /// them only when the decoder returns Ok; on Err the staging is dropped and the builder is
    /// unchanged (I21).
    pub fn add_analyzed(&mut self, id: u64, record_fields: usize, section: &[u8], values: &[Value]) -> io::Result<()>;
}
impl Merge {                                                                // the builder at lib.rs:2671–2777
    pub fn memory_needed(&self) -> usize;                                   // unchanged: W0's merge_needs
    /// Unchanged W0 path (I27): without `prepare`, `write_to` and `finish` run exactly W0's code,
    /// with W0's `memory` admission when `memory` is set; no extra term walk.
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>;
    pub fn finish(self) -> io::Result<Segment>;                             // W0's no-scratch path (lib.rs:2764–2766), extracted
    /// The sizing pass (R14). Reads each input's term dictionary headers, posting and position
    /// counts, field widths, extent counts and column metadata; allocates per input, field and
    /// column only, never per row or per term. Stop every 4,096 terms. Err(Interrupted) when stopped.
    pub fn prepare(self) -> io::Result<PreparedMerge>;
}
pub enum Phase { Inputs, Terms, Finalize }
pub struct PreparedMerge { /* parts, output schema, live rows, per-field widths, per-phase live sets, limits, stop */ }
impl PreparedMerge {
    /// Live bytes of the largest phase, every vector at its reserved capacity: execution reserves
    /// exactly the prepared sizes. None on overflow (= over budget).
    pub fn peak_heap(&self) -> Option<u64>;
    pub fn phases(&self) -> &[(Phase, u64)];
    pub fn live_rows(&self) -> u64;
    pub fn output_pages_max(&self, page_data: u64) -> u64;                  // ⌈output_limit / page_data⌉, for the AM's own work (R14)
    /// Live bytes under the scratch directory, counted as each file grows and shrinks; past it:
    /// refusal `merge-scratch-limit`, every file removed, nothing written to `out`.
    pub fn scratch_limit(self, bytes: u64) -> PreparedMerge;
    /// The assembled segment's length, checked before its first byte is written to `out`.
    pub fn output_limit(self, bytes: u64) -> PreparedMerge;
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>; // no admission of its own: the caller decided
}
impl Segment {
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64>;        // Index::write_to (seg.rs:1848)
    /// The length and CRC32 of the bytes this mapping holds; stop every 1 MiB.
    pub fn checksum(&self, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)>;   // R31
}
#[cfg(feature = "oracle")] pub mod oracle { pub static TERM_WALKS: AtomicU64; pub static WORK: AtomicU64; } // tests only

// ---- pg/src/descriptor.rs (642–690, 792–835)
/// A column's decoding shape (I9): its element kind and whether it is an array (ColumnDesc.multi,
/// 33–39). An array's elements may each be NULL; a scalar column holds no Multi.
pub(crate) struct ColKind { pub(crate) element: ColumnKind, pub(crate) multi: bool, pub(crate) impure_ok: bool }
pub(crate) struct ColumnTable { prefix_columns: Vec<u32> /* [k] = columns of paths[..k]; len paths+1 */, kinds: Vec<ColKind> }
impl Descriptor {
    /// Built in every constructor, `with_paths` (631–638) and catalog decode included, from the
    /// final column list; a descriptor is immutable after construction.
    pub(crate) fn columns(&self) -> &ColumnTable;
    pub(crate) fn field_count_for(&self, paths: usize) -> Option<usize>;    // None past the descriptor's paths
}
impl ColumnTable {
    pub(crate) fn count_for(&self, paths: usize) -> Option<usize>;          // one checked lookup
    pub(crate) fn kind(&self, col: usize) -> Option<&ColKind>;
}
/// One RowAnalyzer per descriptor in the weak cache beside engine_schema_of; one RowScratch per
/// backend, shrunk to 1 MiB after a row that grew it.
pub(crate) fn with_row_analyzer<T>(desc: &Arc<Descriptor>, f: impl FnOnce(&RowAnalyzer, &mut RowScratch) -> T) -> T;

// ---- pg/src/row.rs (383–452, 535–572)
impl OwnedRow {
    pub(crate) fn encode_texts(&self, out: &mut BoundedBuf) -> io::Result<()>;
    pub(crate) fn encode_values(&self, out: &mut BoundedBuf) -> io::Result<()>;
    pub(crate) fn values_len(&self) -> usize;                               // exact
    pub(crate) fn encoded_len(&self) -> usize;                              // exact
    /// The texts half strictly (I9): field numbers strictly ascending, no repeats, each below
    /// `desc.field_count_for(record_paths)`; the `many` byte 0 or 1, and 0 with exactly one item
    /// (row.rs:297–299, 336). The values half through decode_values with the record's own prefix.
    pub(crate) fn decode(desc: &Descriptor, record_paths: usize, b: &[u8]) -> Option<OwnedRow>;
}
/// Shared by both record kinds (I9): columns strictly ascending and below `columns.count_for(record_paths)`;
/// each value valid for its column's kind (value_in_strict); impure references distinct, impure_ok
/// and below the count; later columns NULL.
pub(crate) fn decode_values(desc: &Descriptor, record_paths: usize, r: &mut &[u8]) -> Option<(Vec<Value<'static>>, Vec<u16>)>;
/// value_in with: a Bool byte of 0 or 1; range flag bits above 4 refused, and an empty or infinite
/// bound must be Null; a Multi only when kind.multi, its elements of kind.element or Null; no
/// Multi inside a Multi.
fn value_in_strict(r: &mut &[u8], depth: u32, kind: &ColKind) -> Option<Value<'static>>;
fn read_varint(r: &mut &[u8]) -> Option<u64>;                               // a tenth byte above 1 refused

// ---- pg/src/pending.rs (24–63, 231–259, 285–345)
const ANALYZED_PATHS: u32 = 1 << 31;                                       // §4.1
const _: () = assert!(crate::row::MAX_JSON_PATHS < ANALYZED_PATHS as usize);
pub(crate) const MAX_BODY: usize = (1 << 31) - 1;
pub(crate) enum RecordKind { Raw, Analyzed }
struct Head { tid: u64, schema: bitbm25::SchemaId /* paths without the flag */, kind: RecordKind, len: u32, overflow: bool }
impl Head { fn parse(b: &[u8; HEAD]) -> Head; fn encode(&self, out: &mut Vec<u8>); }  // the only reader and writer of head bytes
pub(crate) enum PendingBody {
    Raw(OwnedRow),
    Analyzed { section: Box<[u8]> /* validated by CheckOnly at decode */, values: Vec<bitbm25::Value<'static>>, impure: Vec<u16> },
}
pub(crate) struct PendingRow { pub(crate) tid: u64, pub(crate) schema: bitbm25::SchemaId, pub(crate) body: PendingBody }
impl PendingRow {
    pub(crate) fn values(&self) -> &[bitbm25::Value<'static>];
    pub(crate) fn raw(&self) -> Option<&OwnedRow>;
    pub(crate) fn add_to(&self, b: &mut bitbm25::Builder) -> std::io::Result<()>;  // mark_impure, then add_row or add_analyzed
}
/// The body is encoded in full against body_limit(), exactly (R23), before any overflow chain is
/// claimed or any entry linked.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, desc: &Arc<Descriptor>, analyzed: bool) -> PendingRef;
fn body_limit() -> usize;                                                   // MAX_BODY; test builds: bitbm25.test_body_limit
pub(crate) fn maybe_flush(index: &PgRelation, pending: &PendingRef) -> bool; // true iff this call published a flush
/// `read_pending` is removed; its callers (view.rs:90, 102, 108; verify.rs:37; testing.rs:370;
/// the tests) pass the captured descriptor and the captured position bound.
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Descriptor, capture: Capture) -> Vec<PendingRow>;
/// The view's metapage, and whether the reading began during recovery (RecoveryInProgress() at
/// capture; a parallel worker captures its own, R16).
pub(crate) struct Capture { pub(crate) incarnation: u64, pub(crate) generation: u64, pub(crate) blocks: u32, pub(crate) began_in_recovery: bool }
pub(crate) static FLUSHED_SEGMENTS: AtomicU64; pub(crate) static FLUSHED_BYTES: AtomicU64;
pub(crate) static STRUCTURE_WAITS: AtomicU64; pub(crate) static STRUCTURE_WAIT_US: AtomicU64;    // polling waits (I23)

// ---- pg/src/options.rs (397–401, 436–455)
pub(crate) const FLUSH_BYTES_DEFAULT: i32 = 4 << 20;
pub(crate) const PENDING_ANALYZED_DEFAULT: bool = false;
pub(crate) const MERGE_ON_INSERT_DEFAULT: bool = false;
pub(crate) fn pending_analyzed(index: &PgRelation) -> bool;
pub(crate) fn merge_on_insert(index: &PgRelation) -> bool;

// ---- pg/src/page/meta.rs (17)
impl PendingPos { pub(crate) fn serial_cmp(&self, other: &PendingPos) -> std::cmp::Ordering; }  // valid inside R16's window

// ---- pg/src/page/blocks.rs (new; C11): the one checked block access
// ReadError gains: Link { ordinal: u32, block: BlockNumber, why: &'static str } (block 0, InvalidBlockNumber,
// at or past the bound, a page whose stamp is not the expected kind, chain and ordinal) and Shape
// { why: &'static str } (pages 0 with bytes, pages past the bound, bytes above pages × page
// capacity, a page past the bytes left, more pages walked than declared).
pub(crate) struct Walk { kind: Kind, chain_id: u64, bound: u32 /* the captured meta.blocks */, pages: u32, terminated: bool /* complete immutable chain */ }
impl Walk {
    /// Checks `block` against the bound, then reads its stamp and checks kind, chain and ordinal;
    /// past `pages` steps it refuses. For a terminated walk the last page's `next` must be the
    /// terminator and no earlier page's may be; a pending walk ends at its captured endpoint and
    /// never applies the terminator rule.
    pub(crate) fn step(&mut self, rel: &PgRelation, block: BlockNumber) -> Result<Stamp, ReadError>;
}
/// The callers, all through Walk (ledgered in Task 2): read_chain, copy_chain, manifest::chain_pages
/// (retirement), read_manifest (pages 0 with bytes refused), pending::scan's r.head and each link
/// (ending at the captured tail), and pending::link's old tail (checked under its exclusive lock:
/// a pending page of the current list, its offset in range).
pub(crate) fn read_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32) -> Result<AlignedBytes, ReadError>; // allocates as it walks: at most min(bytes, 1 MiB) up front
pub(crate) fn copy_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, w: &mut impl Write) -> Result<io::Result<()>, ReadError>;
/// Before alloc hands out a free block, checks it is not any live endpoint (pending head or tail,
/// manifest first page); a hit is index-corrupted, raised before the page is touched.
pub(crate) fn check_free(meta: &Meta, block: BlockNumber) -> Result<(), ReadError>;
impl ChainWriter<'_> {
    pub(crate) fn abandon(self) -> Vec<Claim>;                               // ends without writing more
}

// ---- pg/src/page/alloc.rs (129–222; R7)
pub(crate) const RELEASED_OWNER: pg_sys::TransactionId = pg_sys::BootstrapTransactionId;
pub(crate) enum Released { Released, Deferred /* no room: left in the owner's record */ }
/// One metapage update: moves exactly these claims' pages from their owner's record to RELEASED_OWNER's,
/// if the result leaves RESERVE free (has_room); otherwise changes nothing and returns Deferred.
pub(crate) fn release(rel: &PgRelation, claims: &[Claim]) -> Released;

// ---- pg/src/page/manifest.rs (227–354; R7, R8)
pub(crate) struct MergeInput { pub(crate) chain_id: u64, pub(crate) exclusion: Option<u64> }
pub(crate) struct ExclusionUpdate { pub(crate) segment: u64, pub(crate) replaces: Option<u64>, pub(crate) chain: ChainRef, pub(crate) excluded: u64, pub(crate) crc: u32 }
// Delta::ReplaceSegments { inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<Claim> }
// Delta::ReplaceExclusions { exclusions: Vec<ExclusionUpdate>, claims: Vec<Claim> }
pub(crate) struct Swapped { pub(crate) recycled: Vec<Retired>, pub(crate) refused: bool }
// swap: RELEASED_OWNER's pages are added to the swap's unused set after every arm's own assignment of
// `published` (316–349), and before the Recycle and ReclaimInFlight early returns (284, 306); their
// presence alone makes the swap publish; ReclaimInFlight's loop skips them.
pub(crate) fn structure_lock_polling<'a>(rel: &'a PgRelation, abandon: Option<&dyn Fn() -> bool>) -> Option<StructureGuard<'a>>;

// ---- pg/src/cache.rs (227–345; R19, R31)
/// Never builds, never waits, never wipes: a stamp mismatch is None. Opens and maps one file.
pub(crate) fn map_existing(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Option<bitbm25::Segment>;
/// A mapping proved to hold the manifest entry's bytes (C13, C15). It owns the Segment (an Arc of
/// one mmap), so the proof lives exactly as long as the mapping; replacing the file can't reach it.
pub(crate) struct Verified { seg: bitbm25::Segment, chain_id: u64, header_crc: u32 }
impl Verified { pub(crate) fn segment(&self) -> &bitbm25::Segment; }
pub(crate) enum Verify { Ok(Verified), Mismatch, Stopped }
/// Segment::checksum against (e.chain.bytes, e.header_crc). A result is stored on the mapping's
/// SEGMENTS slot (view.rs:21) beside the Segment, never by path: a later call on the same mapping
/// returns it without reading; a new mapping starts unverified.
pub(crate) fn verify(e: &SegmentEntry, seg: bitbm25::Segment, stop: &dyn Fn() -> bool) -> Verify;
/// On Mismatch: removes the SEGMENTS slot and the file, logs `cache-file-mismatch`, and returns a
/// mapping built from the chain and verified (VACUUM), or None (the inserter, which never builds).
pub(crate) fn replace_mismatched(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, build: bool) -> Option<Verified>;
pub(crate) fn structure_wait_event() -> u32;                               // registers all three events first (80–106)

// ---- pg/src/view.rs (21–311)
pub(crate) struct PendingPart { pub(crate) from: PendingPos, pub(crate) to: PendingPos, pub(crate) rows: u64, pub(crate) len: u64, pub(crate) segment: Segment }
// View.pending: Vec<PendingPart> (was Vec<Segment>, 113–125), oldest first and contiguous over pending_at; View.capture: Capture
pub(crate) enum Validity { Same, Moved, Expired }
pub(crate) fn cache_validity(cached: (u64 /* incarnation */, u64 /* generation */), now: (u64, u64, u32 /* meta.blocks */)) -> Validity; // R16
/// R16's in-progress rule, for a capture with began_in_recovery: after the range is read, re-reads
/// the metapage. Same incarnation and generation: accepted at any size. A different incarnation,
/// or a generation below the capture's: replica-page-reused (40001). A generation advance d:
/// raised iff (d + 1) × blocks_now ≥ 2^31, computed in checked u128.
pub(crate) fn accept_range(rel: &PgRelation, capture: &Capture);
pub(crate) struct RangePlan { pub(crate) keep: Vec<usize>, pub(crate) drop: Vec<usize>, pub(crate) read: Vec<(PendingPos, PendingPos)> }
pub(crate) fn plan_ranges(parts: &[(PendingPos, PendingPos)], head: PendingPos, tail: PendingPos, v: Validity) -> RangePlan; // pure

// ---- pg/src/scan/exec.rs: HostCounters (301–308) gains (C2):
//   pending_prepared (pending segments the leader built preparing its view), pending_built (built by a
//   participant for a kind-2 claim or rescoring), pending_claims (pending part claims searched),
//   pending_bytes (held), pending_peak (compaction peak), pending_rewritten (rows rewritten).
//   Shared.counters (parallel.rs:71) grows to 18: sums for counts; pending_peak by fetch_max; every
//   participant's peak, not their sum. A rescan adds counts and keeps the max of peaks.
//   EXPLAIN ANALYZE prints "Pending Accounting: complete|incomplete" from parallel.rs:468–494's test.

// ---- pg/src/merge.rs (new)
pub(crate) struct MergeGuard<'a>;                                           // LockPage(index, InvalidBlockNumber, ExclusiveLock) (R6)
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>>; // asserts HELD == 0; times a blocking take
pub(crate) enum Who { Vacuum, Inserter }
/// Singleton: a run of one segment, after any cap split or target trimming (I12).
pub(crate) enum Reason { OverCap, Excluded, Barrier, UnderTarget, Singleton, NotCached, Damaged, OverBudget }
pub(crate) struct Run { pub(crate) group: usize, pub(crate) members: Vec<usize>, pub(crate) newest: usize, pub(crate) bytes: u64, pub(crate) live: u64, pub(crate) rejected: Option<Reason> }
/// Shared by VACUUM and the inserter (moved here in Task 9): vacuum.rs:160–185's static part,
/// merge_plan per group, split_by_cap, VACUUM's target trimming (the newest count + 1 − target
/// members by saturating subtraction; UnderTarget if fewer than two). For Who::Inserter every
/// rejected run is kept with its Reason, and runs are ordered globally by `newest` (the newest
/// manifest member), newest first (I4).
pub(crate) fn candidates(entries: &[SegmentEntry], groups: &Groups, cap: Option<u64>, threshold: f64, target: usize, who: Who) -> Vec<Run>;
pub(crate) struct Groups { pub(crate) members: Vec<Vec<usize>>, pub(crate) barriers: Vec<usize> } // R19
pub(crate) enum Outcome { Merged, NoRun, DeferredPlanning, SkippedBusy, OutputOverCap, Interrupted, Refused, Errored }
/// The AM's own live memory for one attempt (R14; C10): Draft's 1 MiB BufWriter (cache.rs:404),
/// two page buffers, the claim and run vectors for output_pages_max pages, the decoded manifest
/// and its re-encoding, and the planning arrays, per entry.
pub(crate) fn am_heap(entries: usize, output_pages_max: u64) -> Option<u64>;
pub(crate) const AM_PER_ENTRY: u64 = 2 * std::mem::size_of::<SegmentEntry>() as u64 + 64;      // decoded + re-encoded + plan
pub(crate) const AM_PER_PAGE: u64 = std::mem::size_of::<Claim>() as u64 + 8;                    // claim + run endpoint
pub(crate) const INSERT_MAP_LIMIT: usize = 64;                              // new mappings per attempt (I20)
pub(crate) const INSERT_PREPARE_LIMIT: usize = 4;                           // Merge::prepare calls per attempt
/// Bytes examined per attempt (checksums plus sizing reads): at most 2 × the cap.
pub(crate) fn examine_budget(cap: u64) -> u64;
/// R7's states. Each holds exactly the claims the merge has made; the transition functions
/// consume one state and return the next, so a claim can't be dropped or held twice.
pub(crate) enum Publication<'a> {
    Writing(ChainWriter<'a>),                                               // claims from the first next_block, finish's included
    Finished { chain: ChainRef, crc: u32, claims: Vec<Claim>, draft: Draft },
    Locked { chain: ChainRef, crc: u32, claims: Vec<Claim>, draft: Draft, guard: StructureGuard<'a> }, // the structure lock, taken once
}
impl<'a> Publication<'a> {
    pub(crate) fn finish(self) -> io::Result<Publication<'a>>;              // Writing → Finished
    pub(crate) fn lock(self, abandon: &dyn Fn() -> bool) -> Result<Publication<'a>, Publication<'a>>; // Finished → Locked, or back on cancel
    /// Locked only: install (the Installed borrow ends before the guard), check for cancel one last
    /// time (Err: Finished, file removed, lock released), then the non-abandonable swap. Claims
    /// pass to the delta exactly once; no cleanup stays armed after the metapage commit.
    pub(crate) fn publish(self, attempt: &mut Attempt, delta: impl FnOnce(&ChainRef, Vec<Claim>) -> Delta) -> Result<Swapped, Publication<'a>>;
    /// Ordinary cancel before the swap: removes the draft and calls alloc::release explicitly.
    /// Never called from Drop.
    pub(crate) fn release(self) -> Released;
}
/// Armed for one attempt. Its Drop, when unwinding an ERROR, only removes the draft path and adds
/// to the errored and release_deferred atomics: nothing that can raise (R7). `disarm` runs at the
/// metapage commit.
pub(crate) struct Attempt { draft: Option<std::path::PathBuf>, outcome: Option<Outcome> }
impl Attempt { pub(crate) fn disarm(&mut self); pub(crate) fn end(self, o: Outcome); }
pub(crate) fn merge_run(index: &PgRelation, desc: &Arc<Descriptor>, entries: &[SegmentEntry], prepared: bitbm25::PreparedMerge, run: &Run, who: Who, held: &MergeGuard) -> Outcome;
#[repr(C)] struct InsertState { flushed: bool }                             // ii_AmCache, palloc'd in ii_Context (R5)
#[pg_guard] pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo);
pub(crate) struct Counters {                                                // process-local
    pub(crate) attempts: u64,  // = merges + no_run + deferred_planning + skipped_busy + output_over_cap + interrupted + refused + errored
    pub(crate) merges: u64, pub(crate) no_run: u64, pub(crate) deferred_planning: u64, pub(crate) skipped_busy: u64, pub(crate) output_over_cap: u64,
    pub(crate) interrupted: u64, pub(crate) refused: u64, pub(crate) errored: u64,
    pub(crate) left_over_cap: u64, pub(crate) left_excluded: u64, pub(crate) left_barrier: u64, pub(crate) left_under_target: u64,
    pub(crate) left_singleton: u64, pub(crate) left_not_cached: u64, pub(crate) left_damaged: u64, pub(crate) left_over_budget: u64,  // rejected runs, summed
    pub(crate) release_deferred: u64, pub(crate) maps: u64, pub(crate) prepares: u64, pub(crate) examined_bytes: u64, pub(crate) scratch_peak_bytes: u64,
    pub(crate) publish_wait_us: u64, pub(crate) plan_us: u64, pub(crate) merge_lock_wait_us: u64,
}

// ---- pg/src/am.rs: aminsert (183–217) passes its IndexInfo and marks ii_AmCache when maybe_flush returns true;
//      amroutine gains aminsertcleanup

// ---- pg/src/sql.rs (public, release builds; reached by ALTER EXTENSION UPDATE, R22)
#[pg_extern(volatile, parallel_restricted)]
fn backend_merges() -> TableIterator<'static, (name!(attempts, i64), name!(merges, i64), name!(no_run, i64), name!(deferred_planning, i64), name!(skipped_busy, i64),
    name!(output_over_cap, i64), name!(interrupted, i64), name!(refused, i64), name!(errored, i64),
    name!(left_over_cap, i64), name!(left_excluded, i64), name!(left_barrier, i64), name!(left_under_target, i64),
    name!(left_singleton, i64), name!(left_not_cached, i64), name!(left_damaged, i64), name!(left_over_budget, i64), name!(release_deferred, i64),
    name!(maps, i64), name!(prepares, i64), name!(examined_bytes, i64), name!(scratch_peak_bytes, i64), name!(publish_wait_ms, f64), name!(plan_ms, f64), name!(merge_lock_wait_ms, f64),
    name!(flushed_segments, i64), name!(flushed_bytes, i64), name!(structure_waits, i64), name!(structure_wait_ms, f64))>;
#[pg_extern(stable, parallel_safe)]
fn segment_count(index: PgRelation) -> i64;                                 // the manifest's count; index_info's privilege check

// ---- pg/src/measure.rs (new; cfg(feature = "measure"); read-only; R30). Each is named in internal.md.
// bitbm25.measure_count_passes() -> int8                 swaps count.rs:26's PASSES to 0 (as testing.rs:138–142)
// bitbm25.measure_count_corrections() -> int8            swaps the new CORRECTIONS (newly_excluded's corrected counts, count.rs:588–608)
// bitbm25.measure_pending_counters() -> TABLE(builds, part_builds, rows_added, compactions, rows_rewritten, expired, build_us)
// bitbm25.measure_heap_scope(begin bool) -> int8          begin: resets this process's scoped high-water to current live bytes
//                                                        and returns them; end: returns the scoped high-water (I22)
// bitbm25.measure_pending_peaks(index regclass, query text) -> TABLE(participant int4, pid int4, parts_peak, single_peak, parts_len, single_len, complete bool)
//                                                        head only: W0 has no parts; on W0m the single-segment column comes from measure_heap_scope
// bitbm25.measure_page_accounting(index regclass)        test_page_accounting's columns, read-only
// bitbm25.measure_manifest_state(index regclass) -> TABLE(generation int8, segments int8)   metapage and manifest only; opens no segment (R18)
// bitbm25.measure_waits() -> TABLE(waits int8, wait_us int8, flushes int8, flush_us int8)
//                                                        both sides (W0m too): blocking or polling structure-lock waits and flush durations (R29)
// bitbm25.measure_scratch_peak() -> int8                 the largest bytes under this backend's scratch directories since the last call (I23)
// bitbm25.measure_hold_structure_lock(index regclass, ms int4)   takes the structure lock blocking, sleeps, releases; changes no data;
//                                                        both sides (W0m too); the matched contention schedule (R29)
// GUC bitbm25.trace_swaps (bool, SUSET): LOG lines
//   "bitbm25 swap: index=<oid> incarnation=<i> generation=<g> lsn=<swap record end lsn> kind=<flush|merge|exclusions|recycle|reclaim|schema> who=<inserter|vacuum|other> op=<maintenance op id or 0> before=<n> added=<a> removed=<r>"
//   "bitbm25 maintenance: index=<oid> op=<id> phase=<start|bulkdelete-start|bulkdelete-end|cleanup-start|cleanup-end|end> generation=<g> segments=<n>"
//   "bitbm25 insert merge: index=<oid> selected=<chain ids> pages=<runs> budget=<bytes> claim_lsn=<claim record end lsn>"
```

Callers to migrate in Task 2:
- `pending2_tests.rs:17–19`, `pending_tests.rs:92, 202, 271`, `testing.rs:370–375` and
  `verify.rs:37` call `read_pending` and destructure `(u64, SchemaId, OwnedRow)`. They move to
  `read_pending_under` with a captured descriptor and `Capture`, and to `PendingRow::raw()`, with
  fixtures pinned raw.
- `view.rs`'s `build_pending`, `pending_builder`, `pending_bytes` and `pending_from_entries`.
- `flush_all`'s range routing (pending.rs:202–206).
- `parallel.rs`'s claimant build.
- Every block walk moves to `Walk` (`grep -n "read_chain\|copy_chain\|read_stamp\|\.next\b"
  pg/src`, ledgered): `read_chain`, `copy_chain`, `chain_pages`, `read_manifest`, `scan` and
  `link`. Each passes its captured `meta.blocks`.
- `field_tokens`'s callers, TIN's at tin.rs:1479 and 1500 included, keep W0's signature; the
  span check is inside the builder, not at the call sites (R21).

`Merge::memory_needed()`, `Merge::write_to` and `Merge::finish` keep W0's signatures, meanings and
code path, so their callers (`tests/contract.rs:860`, `tests/covering_memory.rs:61–77`,
`tests/memory.rs:111`, `vacuum.rs:249`, build.rs:681–694) need no migration (I27).

## Plan rulings

Each ruling is the smallest change that keeps the spec's intent where the spec can't be built as
written, or a decision where the spec is silent. Round 3's judgement of each is noted where it
changed the ruling.

- **R1. `analyze_row` lives on a schema-level `RowAnalyzer`; scratch is one per backend** (M4).
  Round 3: stands with qualification.
  - Why: an `Analyzer` knows one tokenizer chain. A row's analysis also needs each field's gaps mode
    and positions flag, which live in `Schema.fields`.
  - What:
    - `with_row_analyzer` keeps one immutable `RowAnalyzer` per descriptor `Arc`, in the same
      weak-pointer cache as `engine_schema_of`.
    - That cache sweeps a dead entry on a later miss (descriptor.rs:821–835), not when the
      descriptor drops. The descriptor cache keeps one entry per relation (792–817).
    - All analyzers share one backend-wide `RowScratch`, shrunk to 1 MiB after a row that grew it
      past that.
  - Bound: retained scratch ≤ 1 MiB per backend, plus each live `RowAnalyzer`'s own allocation:
    ≤ 256 B + 32 B per schema field. That counts the struct and its per-field vector (gaps mode,
    positions flag, a shared reference to the field's analyzer). It excludes the `Arc<Schema>`
    and the analyzers themselves (dictionaries, stemmers), which the descriptor already holds.
    Task 1's `row_analyzer_own_bytes` measures it with the oracle allocator (M4).
  - Cost if wrong: one shrink per oversized row.
- **R2. Engine additions beyond the spec's list, each from existing code:**
  - `Merge::finish`: the extracted no-scratch path of `Merge::write_to` (lib.rs:2764–2766),
    unchanged;
  - `Merge::prepare` and `PreparedMerge` with `scratch_limit` and `output_limit`, for the
    inserter's budgeted merge only (R14);
  - `Segment::write_to`, exposing `Index::write_to` (seg.rs:1848);
  - `decode_analyzed` with its sink;
  - `Segment::checksum`;
  - `BoundedBuf`.

  Round 3: stands. Cost if wrong: more public items to keep stable.
- **R3. "The previous release's binary" is W0 (`3896a05`), installed with tests enabled.** Round 3:
  stands with qualification.
  - The upgrade pair runs on pgrx's own Postgres 18.7 build. `BITBM25_PREV_INSTALL` names a copy
    of `$PGRX_HOME/18.7/pgrx-install` with W0 installed by
    `cd gate-wp/src/pg && cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config <copy>/bin/pg_config`.
  - A physical copy keeps W0's catalog. After the binary swap, t/050 does three things:
    - runs `ALTER EXTENSION pg_bitbm25 UPDATE` for the public functions (R22);
    - creates every test binding it calls that W0's catalog lacks: `test_reference_check`,
      `test_search_bits`, `test_twin_bits`, `test_entropy_text`, `test_pending_kinds` and
      `test_set_pending_ordinal`. Each is created as `CREATE FUNCTION bitbm25.<name>(<args>)
      RETURNS <type> LANGUAGE c AS '$libdir/pg_bitbm25', '<name>_wrapper'`, with each symbol
      checked with `nm` in Task 2 Step 4;
    - checks `pg_extension.extversion` and the two public functions' signatures.
  - Without the variable, t/050's old-binary cases are a TAP `skip` with that reason, never a pass.
  - Cost if wrong: a CI run without the variable doesn't exercise them.
- **R4. The inserter merge's install-and-swap takes the structure lock by polling** (the same loop
  as the 4× wait and `extend`). Round 3: stands.
  - Why: a blocking take would queue behind cleanup's flush or `Recycle` in an autovacuum worker
    and, past `deadlock_timeout`, cancel it, which breaks §4.3.
  - The wait is measured (`publish_wait_ms`) and tested with an autovacuum worker parked in its
    cleanup flush (t/049 (d)). A cancel during that wait releases the merge's claims (R7).
  - Waiters' added latency is an ordinary gated row with no allowance (R29).
- **R5. The flush mark lives in `IndexInfo.ii_AmCache`; the guarantee is per cleanup invocation**
  (M5). Round 3: stands with qualification.
  - `aminsert` palloc0s an `InsertState` in `info->ii_Context` the first time `maybe_flush` returns
    true for that `IndexInfo`. `aminsertcleanup` reads the pointer, sets `ii_AmCache = NULL` first,
    and merges only if `flushed` and `merge_on_insert`.
  - Per invocation:
    - an error before this `IndexInfo`'s cleanup means no merge for it;
    - a merge this cleanup published stays published, whatever fails afterwards: a later index's
      cleanup, a deferred constraint, or the transaction's abort. The swap survives abort, as
      GIN's cleanup does (§4.3).
  - Cost if wrong: one merge per `IndexInfo`, not per SQL statement.
- **R6. Merge-lock tag:** `LockPage(index, InvalidBlockNumber, ExclusiveLock)`. `pg_locks.page`
  shows it as −1. Round 3: stands.
- **R7. Cancellation: an explicit state machine owns the claims until the swap commits.** Round 4:
  did not stand (I2, now Critical; I29). Reworked as the parent ruled.
  - **States** (`Publication`, contract). Each transition consumes its state and returns the next,
    so a claim can't be dropped or held twice. No `Drop` does PostgreSQL work.
    - `Writing(ChainWriter)`: the writer records every claim from its first `next_block`,
      including one made inside `finish` when the buffered last page is written
      (chain.rs:113–127, 164–180).
    - `Finished { chain, crc, claims, draft }`, from `finish`.
    - `Locked { .., guard }`: the structure lock, taken once by polling (R4).
    - `publish` consumes `Locked`. Inside one function body: install (`cache::install(&guard, ..)`,
      whose `Installed<'_>` borrows the local guard and is declared after it, so it drops first);
      one last cancellation check (a pending cancel drops `Installed`, which removes the file, and
      returns `Err(Finished)` with the lock released); then the non-abandonable interval.
  - **The non-abandonable interval** is the swap (manifest encoding, the manifest's own chain
    writes, the metapage update), then `published()` or the refusal's drop of `Installed`, lock
    release and `DirSync`. No check runs inside it. Claims pass into the delta exactly once. Every
    cleanup is disarmed at the metapage commit, for success and for refusal.
    - Its work is O(manifest bytes) and is measured (`publish_wait_ms` covers the wait, and the
      at-merge rows cover the rest).
    - An interrupt that arrives inside it is serviced right after, with the merge published and
      counted `merged`.
  - **Checks.** From planning to the swap the merge runs under `HOLD_INTERRUPTS`. The backend
    thread reads `QueryCancelPending || ProcDiePending || TransactionTimeoutPending` at:
    - planning: every 64 manifest entries, and each map, verification and preparation (R19);
    - the engine's stop, at the intervals in Global Constraints: every 4,096 terms; every 2^20
      postings or positions decoded, sorted, encoded or copied; every 1 MiB checksummed or copied
      between files; every 65,536 column rows (I29);
    - the AM's output writer, on every write (≤ 8 kB);
    - every structure-lock poll;
    - in `publish`, after install.
  - **Workers.** Engine worker threads never read PostgreSQL's flags. The stop closure, on the
    backend thread, stores into an `AtomicBool` that the workers poll at the same intervals; a
    worker that sees it returns `Cancelled`, and the backend joins the workers before it returns.
  - **The error kind.** The AM's writer stops with `io::Error::other(Cancelled)`, never
    `ErrorKind::Interrupted`, which `write_all` and `io::copy` retry. The engine's stop error is
    mapped to `Cancelled`.
  - **An ordinary cancel** (a check found a flag set, before the swap): `merge_run` calls
    `Publication::release` explicitly, in normal control flow. It removes the draft and calls
    `alloc::release` on the state's claims (`abandon()` first while `Writing`).
    - `release` moves exactly those pages to `RELEASED_OWNER` in one metapage update, if the
      result still leaves `RESERVE` free.
    - Otherwise it changes nothing, returns `Deferred`, and `release_deferred` counts it. The
      pages stay in the (sub)transaction's record; the cancel aborts that owner, so the next
      VACUUM's `ReclaimInFlight` frees them, as it frees any aborted writer's claim today.
    - Then `RESUME_INTERRUPTS` and `CHECK_FOR_INTERRUPTS`, which raises the cancel. The outcome
      is counted `interrupted` before that.
  - **An ERROR** (anything that raises inside the region): only nonthrowing cleanup runs. An
    `Attempt` guard, armed for the attempt, does two things in its `Drop` when unwinding: it removes
    this attempt's draft path (`std::fs::remove_file`, result ignored; an `Installed` drops by its
    own W0 `Drop`), and it adds to the `errored` and `release_deferred` atomics. It takes no lock,
    touches no buffer and never calls `release`. The claims stay recorded under the aborted
    (sub)transaction for `ReclaimInFlight`. The guard is disarmed at the metapage commit, so an
    ERROR after it removes nothing. The ERROR resets the holdoff count itself (elog.c:534).
  - **Freeing.** The next swap of any kind adds released pages to its unused set after its arm's
    own `published` assignment. Their presence alone makes it publish.
  - **What is promised** (parent ruling (a)): a pending cancel or timeout is serviced at the next
    check after the current I/O or system call completes, and between checks the work is bounded
    by the intervals above. There is no wall-clock bound during one call.
  - **Injection points**, one per stage:
    - `bitbm25-insert-merge-assembly` (first stop; no claim yet);
    - `-after-claim` (inside `ChainWriter::next_block` on its first claim, test builds);
    - `-copy` (after 64 kB written);
    - `-finished` (after `finish`, all claims made);
    - `-before-lock`;
    - `-installed` (inside `publish`, before the last check);
    - `-in-publish` (after the manifest chain is written, before the metapage update);
    - `-after-swap`.
  - Cost if wrong: released pages wait for the next swap, or for VACUUM when deferred or on ERROR.
- **R8. Swaps re-check their inputs, atomically, in both race directions.** Round 3: stands with
  qualification.
  - **`ReplaceSegments`** refuses unless every `MergeInput` is present with the exclusion chain id
    the merge read.
    - A refusal changes no segment, publishes every claimed page unused in that swap, and sets
      `Swapped.refused`.
    - `merge_run` alone counts it and logs it at `LOG`.
  - **`ReplaceExclusions`** names the exclusion chain each update replaces. A missing segment or a
    different exclusion refuses the whole delta, and `bulk_delete` raises `exclusions-refused`
    (XX000).
  - **Publication sequence**, the same for success and refusal (vacuum.rs:200–210's order):
    1. lock (`Publication::lock`, before `publish`);
    2. inside `publish`: install, then the last cancellation check (R7);
    3. swap; the metapage commit disarms the attempt's cleanup;
    4. `published()` on success, or drop the still-armed `Installed` on refusal;
    5. release the lock;
    6. `DirSync::sync()` on success.
- **R9. Goals never flip a switch.** A tuple that meets a goal but fails a row is ineligible. G2 can
  narrow the threshold choice (R10). A missed goal stays open in the README. Round 3: stands.
- **R10. The threshold is chosen inside the selection order, which proves "largest".** Round 3:
  partly stood; reworked.
  - Within a switch set, thresholds are judged in descending order (8, 4, 2, 1 MB).
  - The default's threshold, within its switch set (R17), is the first that is cost-free and meets
    G2. That is the largest such, because of the order. If none meets G2, it is 4 MB when that is
    cost-free, else the largest cost-free threshold. G2 is then recorded unmet.
  - The searches column uses the same rule over eligible tuples.
  - Screening can only remove tuples.
- **R11. Reads: preservation against the same setting, improvement against both** (spec §5). Round
  3: stands in principle; both preservation cases are now mandatory (R17).
  - K0 = (off, off, off, 4) is compared with W0 at reuse off, and K0r = (off, on, off, 4) with W0
    at reuse on. Each is fully judged, and each must be cost-free, or shipping stops.
  - Every tuple offered for reads during inserts, and every candidate default, is also compared
    with the other W0 baseline.
- **R12. G4 runs before Design 1's gate** (Task 6). §8 allows "any time after step 2". Round 3:
  stands.
- **R13. Standby rows run at `fsync = on` and `off`, for every tuple fully judged.** Round 3: stands.
  The runs are dedicated, W0 against head, each with one local streaming standby.
- **R14. Only the inserter's merge is prepared; its admission counts the engine's and the AM's
  overlapping live memory; its output is measured against the cap** (§4.3). Round 4: did not stand
  (C10, I27). Reworked as the parent's design 1.
  - **W0's path stays.** A `Merge` that is not prepared runs W0's code: `write_to` with W0's
    `memory` admission when `memory` is set, and `finish` (the extracted no-scratch branch). Builds
    (build.rs:681–694), VACUUM's merges (vacuum.rs:249, `memory_needed` as today) and in-memory
    parts compaction (R20) take it. No sizing pass runs and no term is walked twice there.
  - **The sizing pass** (`Merge::prepare`, the inserter only). It reads per input: the term
    dictionary once, without decoding postings (doc frequency and position count per term), each
    field's stored statistics and length width, the id width, and each column's encoded size. It
    keeps counters per input, field and column, never per row or per term, and polls the stop every
    4,096 terms. From them it fixes the output schema, live rows, per-field widths, and an upper
    bound for each component below. Task 9 Step 1 ledgers the source of each quantity.
  - **Live sets** (overlapping, every vector at the capacity execution reserves; execution
    reserves exactly the prepared sizes, so capacity can't double):
    - `Inputs`: every output field's `dl` (4 B/row), nulls (1 B/row) and extents (8 B each); the
      column inputs; ids (8 B/row); row maps; the inputs' own decoders.
    - `Terms`: `Inputs`, plus the file writers, live from `to_file`'s start through finalization
      (one or two 1 MiB `BufWriter`s and the column sinks, seg.rs:2638, column.rs:2186), plus the
      `wid` and `dl` clones (seg.rs:2614–2627), the lexicon writer, the positions of every field
      but field 0 (held in memory, seg.rs:2632–2635), packed ids, and per worker thread its encoded
      batches, reusable posting and position vectors and sort workspace. A worker's batch is
      bounded by the largest term's postings and positions plus the batch limit; the threads are
      the builder's count.
    - `Finalize`: `Inputs`, the file writers, packed ids, section metadata, every field's packed
      lengths at its exact width, block classes, NULL bitmaps and unzipped extents
      (seg.rs:2703–2722), and the column encoders' buffers.
  - **The AM's share** (`am_heap`, R19's planning included): Draft's 1 MiB `BufWriter`, two page
    buffers, the claim and run vectors for `output_pages_max` pages, the decoded manifest, its
    re-encoding and the planning arrays (`AM_PER_ENTRY` per manifest entry). It is checked once,
    before planning, against the manifest's entry count; over budget there ends the attempt
    `no_run` with every run `OverBudget`.
  - **Admission.** The attempt fits iff `am_heap + peak_heap() ≤ maintenance_work_mem` kB × 1024,
    in checked `u64`; None or overflow is over budget. Over budget is `left_over_budget` before any
    chain ID or claim, and the next candidate is tried (R19).
  - **Output.** The inserter sets `output_limit(cap)` and `scratch_limit(2 × cap)`.
    - Scratch is counted as files grow, summed over every live file, and released as files are
      removed. Past the limit, or with an assembled length over the cap, the merge stops with
      `merge-scratch-limit` before the first byte reaches the AM's writer; every file is removed
      and the attempt ends `output_over_cap`.
    - The AM's writer takes its chain ID and first claim only on that first byte, so nothing is
      taken for an output over the cap.
    - No width is guessed: one input's long document or large TID widens a column, and the
      measured length catches it.
  - **VACUUM's admission is unchanged.** VACUUM keeps W0's `memory_needed()` and budget, so it
    merges exactly what W0 merges. The wide-schema VACUUM row (R28) proves it. That W0's estimate
    undercounts wide schemas stays owner item 5.
  - **Bound.** At most one inserter merge per index runs (the merge lock), and one per backend. So
    inserter merges hold at most min(inserting backends, indexes with `merge_on_insert`) × the
    budget of heap, and the same count × 2 × the insert cap of scratch.
  - **Proof** (parent ruling (d)): fit is decided only by measured high-water marks.
    - `tests/merge_memory.rs` records the allocator's high-water per live set. Cases: narrow; wide
      (1,000 extra fields); widened lengths (one row with dl 70,000); TIDs above 2^32; positions in
      three fields; 2,000 columns; 2^20 distinct short terms; one term with 2^22 positions in one
      row; threads 1 and 4. Each live set's peak ≤ its prediction, and the whole ≤ `peak_heap()`.
      The sizing pass's own high-water ≤ 64 KiB + 64 B × (inputs × fields + columns).
    - The scratch high-water ≤ the scratch limit; every refusal leaves the scratch directory empty.
    - W0's path: `memory_needed()` equals the values Task 0 froze from W0 (mixed one-field and
      widened inputs, where execution promotes a one-field input's keys); W0's invalid-input
      (`memory` without `scratch`) and insufficient-budget (`merge-memory-budget`) outcomes are
      unchanged; `oracle::TERM_WALKS` for an unprepared `write_to` and for `CREATE INDEX` equals
      W0's count frozen in Task 0, and outputs are byte-identical to W0's.
    - In PostgreSQL, `insert_merge_attempt_peak` (measure build) brackets a whole attempt with
      `measure_heap_scope`: planning, manifest, claims and publication, rejected attempts
      included, on a fragmented manifest of 2,000 entries. Each attempt ≤ the budget.
    - The gate measures heap (measure builds) and footprint and scratch (release builds) on wide
      and narrow write runs (R28).
  - Cost if wrong: an inserter merge of a wide schema waits for VACUUM.
- **R15. The pre-analyzed flag is bit 31 of the entry head's `paths` field** (§4.1). Round 3:
  stands.
  - No W0 writer sets it: paths are capped at 1,000, and a compile-time assert keeps that true.
  - The length keeps 31 bits. Its bit 31 stays `OVERFLOW`.
  - Downgrade: W0 reads the body first, following an overflow chain at its true length, then
    rejects the record on its path count (pending.rs:238–240).
- **R16. Pending positions: a fast path, a revisit window and an in-progress check.** Round 3:
  partly stood; reworked.
  - **The facts.**
    - The list's pages are distinct blocks, so its span is below `meta.blocks`.
    - `meta.blocks` never decreases within an incarnation, and recovery leaves it an upper bound.
    - Every head move is a flush's swap, which raises the generation. Appends move the tail
      without raising it.
    - Ordinals are handed out one per appended page (pending.rs:111).
  - **Fast path** (round 3 design 3).
    - If the incarnation and generation are unchanged, the head has not moved: the list only grew,
      and its tail ordinal can't have wrapped onto itself, since the span stays below 2^32.
    - So `cache_validity` returns `Same` whatever the block count, and `plan_ranges` keeps every
      part and reads only [newest end, tail), with no ordinal comparison.
    - A static list is reused on an index of any size.
  - **The revisit window** (generation moved, g′ > g, current blocks B′).
    - Old parts lie in [h, h + B′]. The head moved at most (g′ − g) × B′. The new tail lies within
      B′ of the new head.
    - So every compared position lies within (g′ − g + 1) × B′ of h.
    - `cache_validity` returns `Moved` iff (g′ − g + 1) × B′ < 2^31, computed in u128. Otherwise,
      or if g′ < g or the incarnation changed, it returns `Expired`.
    - For B′ = 2^21 (a 16 GiB index), ages up to 1,022 are trusted and age 1,023 expires.
    - `Expired` drops the cache and counts it (`PENDING_EXPIRED`).
  - **The in-progress check** (parent ruling (b): fixed whatever the frequency). Round 4: did not
    stand (C4); reworked.
    - On a standby, replay can retire and reuse pending pages while a read is suspended. Pending
      pages all carry chain ID 0.
    - A page leaves the list only by a flush's swap, and is reused only after a later `Recycle`
      swap. Every swap raises the generation. So with the incarnation and generation unchanged at
      completion, no page of the captured range can have been reused: `accept_range` accepts,
      whatever the block count. A static standby index of any size is read.
    - With the generation advanced by d ≥ 1: a reused block can carry the expected ordinal again
      only after at least 2^32 pages were appended since it was. Pages appended since capture are
      fewer than (d + 1) × B_end, and the captured span adds fewer than B. So `accept_range`
      raises `replica-page-reused` (40001, as stamp mismatches do today) iff (d + 1) × B_end ≥
      2^31, in checked u128. A generation below the capture's, or a different incarnation, raises.
    - **Who checks.** `Capture.began_in_recovery` is fixed when the read captures its metapage. A
      read that began in recovery is checked at completion even if the server was promoted
      meanwhile. A read that began on a primary needs no check: its snapshot holds the horizon,
      and retired pages are recycled only past it (manifest.rs Recycle).
    - It runs for serial builds, part builds, `verify`, and the kind-2 claimant. The claimant
      checks against the leader's capture (`Shared.pending_capture`, `began_in_recovery`
      included), and also if its own `RecoveryInProgress()` was true when it started.
  - Cost if wrong: a backend idle past its window rebuilds once. A standby query suspended across
    about 2^31/B flushes retries.
- **R17. Approval is per tuple, chosen by one procedure, re-run on every confirmation** (§6). Round
  3: did not stand; reworked.
  - **Tuples** (a, r, m, t) = (`pending_analyzed`, `enable_pending_reuse`, `merge_on_insert`,
    threshold):
    - K0 = (off, off, off, 4) and K0r = (off, on, off, 4);
    - Design 1 adds (on, off, off, 4) and (on, on, off, 4);
    - Design 2 adds every (a, on, m, t) with a, m ∈ {off, on} and t ∈ {1, 2, 4, 8} MB.

    That is 18 tuples.
  - **Screening** (Task 11): one equal-work run per tuple at each fsync setting, with the tuple set
    explicitly. A tuple that fails a write-benchmark row there is removed. K0 and K0r are never
    removed by screening.
  - **Results** (I28). Every verdict is recorded as (binary, tuple, role, row, verdict, pairs).
    `binary` is the commit SHA plus build kind and feature set; `role` is one of `preservation`,
    `control`, `candidate`, `neighbour`. A verdict counts only for its own key. Raw runs may serve
    two roles on the same binary and tuple, but each role's verdict uses its own baselines.
  - **Three separate questions.**
    - **Preservation:** K0 against W0 at reuse off, and K0r against W0 at reuse on (R11). Each
      must be cost-free, or shipping stops and the parent takes it to the owner. A preservation
      verdict never qualifies a tuple as a default.
    - **Controls:** the merge-off counterpart (same a, r, t) of each judged merge-on tuple, for
      R26's WAL row. Run even if screened out; never a candidate.
    - **Qualification:** a candidate is judged against both W0 baselines (R11), every row.
  - **Eligible:** every applicable row passes its limit (R28) as a candidate on the binary being
    judged. Unjudged, missing, failed or inconclusive means not eligible.
  - **Cost-free:** eligible, and every ratio row, cost rows included, is classified "no cost" by
    R28, against both baselines.
  - **The ordered set**, deduplicated: the 18 tuples in this order, each once. Switch sets (a, m,
    r) = (on, on, on), (off, on, on), (on, off, on), (off, off, on), (on, off, off), (off, off,
    off); within a set, thresholds descend (R10). K0r is (off, off, on) at 4 MB, K0 is the last
    set's only tuple, and (on, off, off) has only 4 MB.
  - **The procedure:**
    1. **Preservation**, as above.
    2. **Judging.** Survivors are judged as candidates in order until both are known:
       - the default: the first cost-free tuple (its threshold by R10 within its set);
       - the searches column: the first eligible tuple (likewise).
    3. **Owner.** If the searches column is not the default, it carries a cost. The owner gets
       both tuples' numbers side by side, and the default ships until the owner decides. An owner
       who accepts a named trade gets an **exception record**: (tuple, row, binary, the measured
       verdict, the decision). It exempts that row for that tuple only; every other limit and
       cost rule still applies, and the procedure then treats the tuple as cost-free on that row.
       A new binary carries the exception only if the row's verdict there is no worse than the
       recorded one.
  - **Confirmation**, on the final binary with the defaults flipped:
    - Every row is measured again for the default and the searches column (as candidates) and
      K0 and K0r (as preservation, with explicit settings).
    - **Every higher-priority alternative** the final choice depends on is rejudged on this
      binary: each tuple earlier in order than the default or the searches column, screened out
      or found not cost-free (or not eligible) earlier. First the rows that disqualified it are
      re-measured; if they still disqualify, it stays out; otherwise it is fully judged.
    - Only the default runs optionless (on this binary it is the default); every other tuple
      runs with its settings explicit.
    - **Neighbours:** configurations users with existing overrides land in after the flip (I23):
      - the default with the other reuse setting;
      - the default's switches at an explicit threshold of 4 MB (W0's default), 128 KiB (the
        minimum) and 64 MB;
      - combined: the other reuse setting with each of those thresholds, and each with the
        index options `target_segment_count = 128` and `partition_by` set.

      Each is compared with W0 under the same overrides on the neighbour rows: the goal run at
      `fsync = off`; single-row INSERT, UPDATE and upsert for `standard` under the threshold policy
      (not the no-flush isolation, R28); static list; a top-10 read and a count read during
      inserts; manual VACUUM; COPY. Each must be cost-free there.
    - Then steps 1–3 run again on the confirmation's verdicts. If any outcome changed (a tuple no
      longer eligible, a cost that appeared, a neighbour with a cost, an alternative that now
      wins), that is a fallback.
  - **Fallback.** The failed tuple is removed, steps 1–3 run on the latest verdicts, any tuple
    they need that lacks a verdict on the final binary is judged first, in order, and
    confirmation runs again.
  - **Any code change** after judging, Step 12's fixes included, repeats confirmation.
  - Cost if wrong: long gates (see "Time" and owner item 4).
- **R18. G3 under option B: exact accounting from a trace that proves itself complete** (§4.3).
  Round 3: stands mathematically; completeness added.
  - G3 is reported unmet.
  - **Maintenance operations** (C7). One VACUUM of the index is one operation: zero or more
    `ambulkdelete` calls, then one `amvacuumcleanup`. It starts at the first callback that receives
    `stats == NULL` (PostgreSQL passes NULL to the first call of each VACUUM), which allocates the
    AM's stats with a new op id (pid and a per-backend counter); every later callback of that
    VACUUM receives that stats struct back. It ends when `amvacuumcleanup` returns. The trace logs
    `phase=start` and `phase=end` with the generation and segment count read under the structure
    lock, and every swap the operation publishes carries its `op`.
  - The identity per operation:

    C_end = C_start + Σ added by flushes − Σ (inputs removed − outputs added) by merges

    Exclusion, recycle, reclaim and schema swaps change no count.
  - The trace is `bitbm25.trace_swaps` (measure builds), set in `postgresql.conf` so autovacuum
    workers log too. It is complete only if all of these hold:
    - every published generation from the run's first to its last appears exactly once, per
      incarnation, ordered by generation across backends. A missing line of any kind, a zero-delta
      one included, is a gap;
    - every operation has exactly one `start` and one `end`, in that order, and every swap with
      `who=vacuum` names an operation open at its generation;
    - each independent observation reconciles: `writes.py` samples `measure_manifest_state`
      (one metapage read and its manifest: generation g and segment count c); replaying the
      trace's deltas from the nearest anchored generation to g must give c. Anchors are the
      operations' `start` and `end` lines, so no sample needs to fall on an anchor.
  - The sampler opens no segment. `index_info` is not used, since it builds cache files
    (inspect.rs:232–235). Task 5's smoke asserts `cache_bytes()` is unchanged by a sample, and a
    sampler-on, sampler-off pair reports its effect on autovacuum time apart.
  - `trace_gaps_detected` (Task 5) removes, from a recorded trace, an operation's `start`, its
    `end`, all of one operation's lines, and one interior generation; each is reported incomplete.
  - Cost if wrong: none to correctness.
- **R19. Inserter selection: target, rejections and bounded planning, all before execution** (§4.3).
  Round 3: did not stand as written; reworked.
  - **Order.** Under the merge lock: read the manifest once; check `am_heap` (R14); group
    (below); then `candidates(.., target, Who::Inserter)`, sorted globally by each run's newest
    manifest member, newest first (I4). `candidates` is shared with VACUUM and lands in Task 9.
  - **Target.** As VACUUM (vacuum.rs:177–185): without `partition_by`, a run whose merge would
    leave fewer than `target_segment_count` segments keeps only its newest
    `(count + 1).saturating_sub(target)` members. `UnderTarget` applies when fewer than two
    remain. Under `partition_by` the target stops no merge. So 64 segments under a target of 128
    merge nothing.
  - **Grouping under `partition_by`.**
    - Bounds come only from verified mappings (R31): segments this backend already has mapped and
      verified, and `map_existing` plus verification for entries at or under the cap.
    - An entry not verified within the attempt's budgets, or above the cap with no verified
      mapping, has unknown bounds and is a barrier.
    - `map_existing` never builds and never wipes. A stamp mismatch is None.
  - **Rejections are kept**, each with its reason: `OverCap`, `Excluded`, `Barrier`,
    `UnderTarget`, and `Singleton` for a run of one segment left by a cap split or trimming (sizes
    [6, 6, 4] with cap 10 leave [6] and [6, 4]: the first is `Singleton`). So each counter sees what
    it counts.
  - **Checks before execution**, per candidate in order, until one passes:
    1. input reasons (above);
    2. every member mapped, else `NotCached`;
    3. every mapping verified, else `Damaged` (R31);
    4. `prepare`, then `am_heap + peak_heap()` within the budget, else `OverBudget`.

    The first candidate that passes is executed. If none passes, the outcome is `no_run`.
  - **Bounded planning** (I20). Per attempt: at most `INSERT_MAP_LIMIT` = 64 new mappings, at most
    `INSERT_PREPARE_LIMIT` = 4 preparations, and at most `examine_budget(cap)` = 2 × cap bytes
    examined (checksums plus sizing reads). Mappings already held and verified cost nothing. When
    a budget runs out before a candidate passes, the attempt ends `deferred_planning`: no merge,
    nothing claimed. Verification results stay on their mappings (R31), so the next attempt
    resumes where this one stopped.
  - **Claims read the manifest.** Each claim decodes the manifest's free list (`free_now`,
    alloc.rs:191–196). The writer claims `CLAIM.max(pages / 4)` pages at a time (chain.rs:121), so
    a capped output makes at most 2 + ⌈log₁.₂₅(output_pages_max / CLAIM)⌉ claims. One decoded
    manifest at a time is counted in `am_heap`, and t/052 records the claim count.
  - **After execution starts**, only the measured output can end the attempt: `output_over_cap`
    (R14). That costs at most one assembly per attempt, so no older candidate is tried then.
  - **Cost** per attempt: one manifest read, planning over its entries (O(entries), within
    `am_heap`), and the budgets above. `plan_ms`, `maps` and the outcome counters record it, and
    the per-outcome rows, `deferred_planning` included, gate it (R28).
  - VACUUM keeps `merge_all`'s dynamic loop and `Build::Alone` mapping, and verifies before use
    (R31).
- **R20. Parts are planned in two steps; the engine's `merge_plan` picks compactions** (§4.2). Round
  3: stands with qualification.
  - `plan_ranges` (pure) returns:
    - **Same:** keep all, read [newest end, tail) if it differs from the newest end;
    - **Moved:** drop the parts entirely before the head and keep the parts after it. If any part
      is kept, read a straddled part's [h, b) and the new tail [newest end, tail). If none is kept,
      read exactly [head, tail), with no suffix or tail read beside it;
    - **Expired:** drop all, read [head, tail).
  - The ranges are read (and accepted, R16) and built. Then `bitbm25::merge_plan` runs on the
    parts' actual row counts (excluded 0, threshold 0.0), and the run it names is merged, until it
    names none.
  - Each part holds more rows than all newer parts together. So there are at most
    ⌊log₂(rows / smallest)⌋ + 2 parts, and each row is rewritten O(log rows) times.
  - Each part keeps its row count and serialized length, set when it is built or compacted. Tests
    check the length against actual serialization.
  - Cost if wrong: more rewrites on some batch shapes. Task 7 records compaction work per row.
- **R21. One strict, streaming validation for every record** (I9). Round 3: partly stood; reworked.
  - **Extent.** The record stores the effective extent, max(actual, dl), as the varint `extent −
    dl` (0 when the segment records none, seg.rs:3157–3158).
  - **Values, both kinds.** Raw and analyzed records validate their values half through one
    `decode_values`, against the record's own path prefix (`ColumnTable::count_for(head.paths)`):
    - columns strictly ascending, below the count;
    - each value valid for its column through `value_in_strict` (a Bool byte of 0 or 1, known range
      flag bits only, Null bounds for empty or infinite ranges, a `Multi` only where `ColKind.multi`,
      its elements of the element kind or Null);
    - impure references distinct, `impure_ok`, below the count;
    - every byte consumed.
  - **Texts, raw records** (I9): field numbers strictly ascending, each below the record's own
    field prefix; the `many` byte 0 or 1, and 0 with exactly one item.
  - **Column metadata** (I9): `ColKind` keeps the element kind and the array multiplicity
    (`ColumnDesc.multi`). The table is built from the final column list in every descriptor
    constructor, `with_paths` and catalog decode included.

    W0's writer satisfies every one of these rules (row.rs:383–405, 492; impure once per (path,
    kind), since `json_paths` yields each path once), so W0-written records still read. t/050 (a)
    proves it.
  - **The analyzed section** is decoded streaming by `decode_analyzed`, which rejects:
    - truncation, trailing bytes, a varint past 10 bytes or with a tenth byte above 1;
    - a field count above the record's field count, field ids not strictly ascending, or at or past
      the record's field count;
    - `extent < dl`, or an extent past 2^32 − 1;
    - a term count above the bytes left (each term takes at least two bytes);
    - a suffix longer than the bytes left;
    - a shared prefix longer than the previous term;
    - a reconstructed term longer than the field's `max_term_bytes()`, which is derived from the
      analyzer's emission path, not its options (C14): `max_token` where every term passes
      through `Chain::emit`; 4 × `ngram_max` for `ngram` (a gram is up to `ngram_max` characters
      of the folded value, each at most 4 UTF-8 bytes; `push_gram` never cuts); `None` for
      `edge_ngram` (`push_stacked` filters a prefix and never cuts, and a filter can lengthen it)
      and for `maxtoken=none`. `None` leaves the previous-term rule and the section length as the
      bound;
    - terms not strictly ascending;
    - tf 0, a tf above the bytes left when positions are stored, and Σ tf overflowing u32 or ≠ dl;
    - a whole-row span total (Σ dl over the row's fields) above 2^32 − 1, the builder's
      permutation limit (seg.rs:3105). The ordinary builder gets the same checked total in place
      of its truncating cast, so both paths refuse the same rows (I21);
    - positions present for a field without them, or absent for one with them;
    - a position sum overflowing u32, positions decreasing, or any position at or past the extent.

    It accepts zero position gaps (stacked tokens).
  - **Allocation.** Decoding holds one term buffer and one positions buffer: at most the term limit
    and 4 × the bytes left. Nothing is materialized per record. The builder takes each term as the
    sink into a staging area committed only when the decoder returns Ok, so a refused row leaves
    the builder unchanged; its growth is the same as for the same terms from text.
  - **One contract for writer and reader.** `analyze_row` checks every rule above as it encodes,
    with the same `max_term_bytes`, and refuses (`analyzed-row-invalid`) before anything is
    appended. So a record the reader would refuse is never linked.
  - `verify` runs `CheckOnly` over every record.
  - Cost if wrong: one varint per record. `max_term_bytes` must hold for every emission path,
    which Task 1's SQL round trips and property test check across the options' full ranges.
- **R22. The two public SQL functions arrive through an extension version step.** Round 3: stands.
  `pg/Cargo.toml` goes 0.1.0 → 0.1.1 with `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql`. Test and measure
  functions are never in it. The number is the owner's (0.1.1 is the placeholder).
- **R23. The limit is on the whole encoded body, enforced exactly while it is encoded** (§4.1; M2).
  Round 3: partly stood; completed.
  - Body = varint section length + section + values half (analyzed), or texts + values (raw).
  - **Raw:** `encoded_len()` is exact and checked before allocating.
  - **Analyzed:**
    - `values_len()` is computed exactly first.
    - The section is written into a `BoundedBuf` of `body_limit − values_len − 1`, which stops at
      most one term past that.
    - Then the exact check: section + varint length of the section + `values_len` ≤
      `body_limit`.
    - A body of exactly the limit is accepted; one byte more is refused.
  - A raw record that fits can have an analyzed record that doesn't. That is refused only with
    `pending_analyzed` on.
  - The refusal (`pending-record-too-large`, 54000) comes before any overflow chain is claimed or
    entry linked. A descriptor extension for the same row may already be published (README).
  - Cost if wrong: such a row errors at insert instead of corrupting the list.
- **R24. Count and aggregate retries are counted under a query contract** (I26). Round 3: partly
  stood; completed.
  - Counted in the measure pair (`measure_count_passes`, swapped to 0 on read).
  - The contract:
    - each count or aggregate reader drains the counter after warm-up;
    - it asserts once, at start, through `EXPLAIN (FORMAT JSON)`, that its statement runs exactly
      one `bitbm25 count` (or aggregate) node;
    - it reads the counter on the same connection immediately after each statement. Sampled
      EXPLAINs run on a separate connection.
  - Per statement, retries = passes − 1. A statement with 0 passes makes the run invalid.
  - Corrections without a new pass (`newly_excluded`) are counted apart (`measure_count_corrections`)
    and reported. So are standby 40001 retries.
  - The row is retries per statement, head ≤ W0, as a count row (R28).
- **R25. Reader memory: two measured rows, both decisive** (spec §5's row). Round 4: did not stand
  (I22); reworked.
  - **The spec's row** (release builds): every reader class (top-10, count, aggregate, ordered,
    rescoring, during inserts) runs in a fresh backend per pair. Its footprint lifetime peak
    (`ri_lifetime_max_phys_footprint`) is read once, at the end. A fresh process starts from the
    same base on both sides, so no subtraction is needed. Head ≤ 1.5× W0's same reader class under
    the same workload.
  - **Heap high-water** (measure builds), scoped:
    - `measure_heap_scope(true)` sets each participant's scoped high-water to its current live
      bytes and returns them (the baseline); `measure_heap_scope(false)` returns the scoped peak.
      The measured allocation is peak − baseline, per participant.
    - `measure_pending_peaks` runs the query with parts, then, in the same backend, frees this
      query's pending parts (the cached parts are dropped from the backend's view before the
      reference), opens a fresh scope, and builds the single-segment reference over the same
      captured descriptor and endpoints. So retained parts are charged to neither the reference
      nor its baseline. It returns one row per participant (leader 0, workers by number).
    - **Per participant**, parts peak ≤ 1.5× that participant's own single peak, on every sampled
      query of every reader class; participants are compared before any summary, and the row
      reports the worst ratio.
    - **Retained memory**: after each query, the backend's live bytes minus the pre-query
      baseline (the parts it keeps for the next query) ≤ 1.5× the single segment's retained size.
    - A sample whose accounting is incomplete is invalid. More than 10% invalid makes the run
      invalid.
  - Serialized lengths are reported beside these, never as memory.
- **R26. Each limit applies to the tuples whose option earns it** (§5). Round 4: partly stood
  (I24); the WAL rows reworked as the parent ruled.

  | Row | `pending_analyzed` on | off |
  |---|---|---|
  | Single-row INSERT, UPDATE, upsert, `standard` | ≤ 1.5× W0 | no cost (R28) |
  | Same, other analyzers | ≤ 3.0× W0 | no cost |
  | 10-row transaction p50 | ≤ 1.15× W0 | no cost |
  | Index WAL per row, merge off | ≤ 1.10× W0 (1.25× with positions) | no cost |
  | Index WAL per row, merge on: eligibility | ≤ 1.5× its merge-off control (same a, r, t), which passes the row above | same |
  | Index WAL per row, merge on: against W0 | to be a default, ≤ 1.10× W0 (1.25× with positions); always classified cost or no cost (R28) | to be a default, no cost |

  - So merge-on can be eligible, as an option, with WAL up to 1.5× its control. It can be a
    default only if its WAL against W0 also meets the merge-off limit against W0, and a cost-free
    default only if that row is also classified no cost, like every ratio row (R28). A merge-on
    tuple between those is offered as an option; making it the default is the owner's named
    trade (R17's exception record).
  - A ceiling row that passes can still be a cost (R28), so it can't make a tuple cost-free.
- **R27. Rows without a spec limit that can show a new cost are cost rows.** Round 3: partly stood;
  completed.
  - Cost rows decide no eligibility. Any "cost" classification (R28) is a remaining cost (R17), on
    every confirmation too.
  - They are:
    - first-use INSERT per analyzer;
    - all-resource-manager WAL per row;
    - the share of p99 transactions that flushed or merged;
    - the threshold policy (I23, I24): single-row INSERT, UPDATE and upsert p50 and p99 at the
      tuple's own threshold with flushes, and the static list under it. Its list is built to
      reach 90% of the byte threshold while staying under 16,384 rows (rows sized to bytes /
      14,000 or more), and the run asserts the achieved bytes and rows before measuring;
    - reader CPU.
  - The lifetime footprint peak is no longer a cost row. It is R25's decisive row.
- **R28. Row verdicts** (C5, I24). Round 4: did not stand; reworked as the parent ruled.
  - **The spec's limits stay hard.** Autovacuum stays ≤ 1.0× W0 and reads stay ≥ 1.0× W0; every
    ceiling is the spec's number. Each is judged with one predeclared measurement tolerance τ per
    row class, the same for every candidate, never derived from a run, and stated in the README.
  - **Row classes**, each with its tolerance, sampling unit and predeclared sample counts. A pair
    is one run on each side, interleaved head, base, base, head on one machine, each side
    restarted cold before its run.

    | Class | Rows | τ | Pair statistic | n₁ → n₂ |
    |---|---|---|---|---|
    | I | instruction counts | 0.005 | the run's count per query or build | 5 → 10 |
    | B | bytes: WAL, sizes, memory, scratch | 0.01 | the run's total or peak per exposure unit | as its run |
    | F | foreground latency, throughput, wall clock | 0.02 | the run's p50, p99, max, or rate | 5 → 10 |
    | G | goal and mixed-reader runs, standby, autovacuum | 0.03 | the run's statistic | 4 → 8 |
    | C | counts and rates | — | events and exposure | as its run |

  - **Normalized ratio.** Per pair i, q_i = head / base for lower-is-better rows and base / head for
    higher-is-better rows, so q > 1 is always worse. Zeros follow the same orientation: 0/0 = 1,
    x/0 = ∞ and 0/x = 0 for x > 0. So for a higher-is-better row, base 0 and head > 0 is q = 0 (an
    improvement), and base > 0 and head 0 is q = ∞; for a lower-is-better row it is the reverse.
  - **Bounds.** With n pairs sorted, m is the median. U = q_(n) at n₁ and U = q_(n−1) at n₂.
    - P(q_(n) < median) = 2^−n and P(q_(n−1) < median) = (n + 1) · 2^−n, for independent pairs.
    - The rerun makes n depend on the data, so the false-pass probability is bounded by the union
      over both stages: 2^−5 + 11 · 2^−10 ≤ 0.042 for 5 → 10 (≥ 95.8%), and 2^−4 + 9 · 2^−8 ≤
      0.098 for 4 → 8 (≥ 90.2%).
    - Screening uses one pair, so it decides nothing in a tuple's favour: it only removes, and
      never removes K0 or K0r.
  - **Limit rows.** The judged limit L′ is the spec's ceiling L when L > 1 (the spec's own
    allowance, e.g. 1.005 for A10, 1.03 for builds), and 1 + τ when the limit is exactly 1.0
    (autovacuum, reads, and every "n/c" row):
    - pass iff U ≤ L′;
    - fail iff m > L′;
    - otherwise inconclusive at n₁: run to n₂ and recompute; still inconclusive is ineligible.
  - **Count and rate rows.** Each names its event and exposure (statements, transactions, attempts,
    standby query seconds, autovacuum runs). Pass iff Σ head events / Σ head exposure ≤ Σ base
    events / Σ base exposure; both zero passes. A row expected to be zero under correct execution
    (orphan files, incomplete runs, errors) passes only at zero events.
  - **Cost classification**, for every ratio row of an eligible tuple, ceiling and cost rows
    included: "no cost" iff U ≤ 1 + τ; "cost" iff m > 1 + τ; otherwise run to n₂, and if still
    unresolved, "cost". A rate row is a cost iff its head rate exceeds its base rate. For example,
    ratios 0.99, 1.40, 1.40, 1.40, 1.40 have m = 1.40: a cost, though a 1.5× ceiling passes.
  - **Calibration checks noise; it never sets a tolerance.** Task 5 Step 4 runs an A/A pair set
    (5 pairs; 4 for class G) per row class: W0 against W0 for every class W0 produces, and for
    head-only rows (at-merge, outcomes, merge-lock wait) the judged binary and tuple against
    itself, before its first verdict on them. The class's noise ε = max |q_i − 1|. If ε > τ, the
    calibration is invalid: the machine or method is investigated and fixed and the calibration
    rerun. τ never widens.
  - **Missing is not zero.** An observation whose observer did not report, or a run that hit its
    invalid condition (Task 5's row definitions: incomplete equal work, a flush in a no-flush
    row, sampler gaps, an observer absent on that binary), makes the run invalid and it is rerun;
    two invalid runs for one pair make the tuple ineligible. An event that did not occur in a valid
    run is an observed zero.
  - **Verdict tests** (Task 5, `test_tuples_*`): calibration 1.00, 1.01, 0.99, 1.02, 1.40 is
    invalid at τ = 0.02, and no verdict is issued from it; a candidate at a constant 1.20 over 5
    pairs is "cost" and fails an n/c row; the zero cases above in both directions; a 1.5×
    ceiling with ratios 1.51 at τ = 0.02 is inconclusive at n₁; the union bounds as computed.
  - **Equal work** makes completed transactions equal, so that row is gone. "Incomplete" is a
    count row.
  - **Executable definitions.** Each row's applicability predicate, exposure, pair statistic,
    baseline and invalid-run condition is a record in `bench/tuples.py`'s `ROWS`, which
    `writes.py` and the verdict code both read (Task 5). The table below is its summary.
  - **No-flush isolation and threshold policy are separate rows** (I24). The single-row INSERT,
    UPDATE and upsert rows set `max_mutable_segment_size` to 64 MB on both sides and keep the list
    under 16,384 rows; a run that flushes is invalid. The threshold-policy rows run at the tuple's
    own threshold with flushes, and are cost rows (R27), as are the neighbours' INSERT rows.
  - **The row table** (applies to every judged tuple unless "applies" says otherwise; "n/c" means
    L = 1, judged as above):

    | Row | Class | Unit, direction | Baseline | Applies | Limit |
    |---|---|---|---|---|---|
    | A10 judged query and planning instructions | I | instructions, lower | W0, same reuse | all | ≤ 1.005 |
    | CREATE INDEX instructions; REINDEX instructions (two rows) | I | instructions, lower | W0 | all | ≤ 1.03 |
    | CREATE INDEX, REINDEX wall clock | F | s, lower | W0 | all | ≤ 1.03 |
    | Single-row INSERT, UPDATE, upsert p50 per analyzer (no-flush isolation) | F | µs, lower | W0 | all | R26 |
    | Sparse jsonb INSERT and read p50 at 10, 100, 500, 1,000 paths, old records under the wide descriptor included | F | µs, lower | W0 | all | R26 for INSERT; n/c for reads |
    | 10-row transaction p50 (service) | F | ms, lower | W0 | all | R26 |
    | Achieved rows/s; lateness p99 | G | rows/s higher; ms lower | W0 | all | n/c |
    | Incomplete runs; backlog | C | count per run | 0 | all | zero |
    | At-flush p99 and max | G | ms, lower | W0 at-flush | all | n/c |
    | At-merge p99 and max | G | ms, lower | W0 at-flush | m on | n/c |
    | Statements with an attempt, per outcome (merged, no_run, deferred_planning, skipped_busy, output_over_cap, interrupted): p99 and max, from the outcome workload (Task 11) | F | ms, lower, client-side | W0's flushing statements | m on | n/c |
    | Attempts ending refused or errored | C | per attempt | 0 | m on | zero |
    | Waiting inserts: completion p99 and max, matched schedules (R29) | F | ms, lower | W0's waiting inserts, same observer | all | n/c |
    | Index WAL per row | B | bytes, lower | W0 or control | all | R26 |
    | Size after VACUUM; peak size | B | bytes, lower | W0; own after-VACUUM | all | ≤ 1.02; ≤ 1.5 |
    | Bytes outside the relation: peak scratch plus cache (instrumented file high-water); cache after the last VACUUM | B | bytes, lower | W0 | all | ≤ 1.5; ≤ 1.02 |
    | Orphan scratch or cache files after cancelled merges | C | count | 0 | m on | zero |
    | Autovacuum per-run median, total s, debt before cleanup | G | s, lower | W0 | all | n/c (spec ≤ 1.0) |
    | Autovacuum cancellations | C | per autovacuum run | W0 | all | rate |
    | Standby replay lag p99, query p99, catch-up | G | s, lower | W0 | all | ≤ 1.1 |
    | Standby 40001s (each retry exact) | C | per standby query second | W0 | all | rate |
    | Reader memory (R25), both rows, per reader class | B | bytes, lower | W0 reader; own single peak | all | ≤ 1.5 |
    | Reads during inserts per class: QPS, p99 | G | higher; lower | W0 same reuse, and the other for candidates | all | n/c (spec ≥ 1.0) |
    | Count retries (R24); read errors | C | per statement | W0 | all | rate |
    | Mean plan time | F | ms, lower | W0 | all | n/c |
    | COPY rows/s | F | higher | W0 | all | ≤ 1/0.95 |
    | Segments right after COPY; autovacuum time to clear them | B; G | count; s | W0 | all | n/c |
    | Static list, same logical rows, order and captured row boundaries, no flush: p50, QPS, first query (warm and fresh readers) | F | lower; higher | W0 same reuse (both for candidates) | all | n/c |
    | Manual VACUUM, CIC, REINDEX CONCURRENTLY wall clock | F | s, lower | W0 | all | n/c |
    | Merge-lock wait p99 per kind | F | ms, lower | head at-merge p99 | m on | ≤ 1.0 + τ |
    | Wide-schema VACUUM: cleanup time; segments left; exclusions left; next read p50 | F; C; C; F | s; count; count; µs | W0 | all | n/c; ≤ W0; ≤ W0; n/c |
    | Concurrent writers' footprint peak, each and summed | B | bytes, lower | W0 (+ maintenance_work_mem each when m on) | all | n/c |
    | Wide-schema write run: at-merge p99, footprint | G; B | ms; bytes | W0 at-flush; W0 + budget | m on | n/c |
    | Cost rows (R27) | as listed | as listed | W0 | all | cost only |

    Exposure: per-row units are per row inserted for WAL and sizes, per statement for latency
    and errors, per attempt for outcomes. Applicability predicates: "all"; "m on"; "a on" where a
    row says so. A row that applies and has no valid observation is missing (above).
- **R29. Polling waits wake promptly, and the waiting-insert row has no allowance** (§4.3; I23).
  Round 4: did not stand; reworked as the parent ruled.
  - **No allowance.** The waiting-insert row is an ordinary n/c row (R28): completion p99 and max
    of inserts that waited for the structure lock, head against W0.
  - **The wake.** The loop is `ConditionalLockPage`; if busy, `WaitLatch(MyLatch, WL_LATCH_SET |
    WL_TIMEOUT | WL_EXIT_ON_PM_DEATH, d)` under the wait event, `ResetLatch`, then
    `CHECK_FOR_INTERRUPTS`. The sleep d starts at 1 ms and doubles to at most 10 ms, restarting at
    1 ms on each new wait. A release can't set the waiters' latches without shared memory, which
    the anti-goals rule out, so backoff is the mechanism. A wait of t ms costs about log₂ t + t/10
    polls, and ends at most min(10 ms, max(1 ms, t)) after the release. §4.3 said a fixed 10 ms;
    it is edited to this backoff in the same commit.
  - **Matched instrumentation.** Both sides carry the same observer (`measure_waits`, measure
    builds; W0m has it on W0's blocking `LockPage` path): per statement, whether it waited for the
    structure lock, and the wait's duration. The waiting-insert row runs on the measure pair (R30's
    measure builds decide this row) with a matched contention schedule on both sides: a holder
    session that takes the lock for durations drawn from one fixed seed (1–50 ms), and inserters
    past 4× the threshold, so W0's and head's waits arise from the same events. Flush durations
    come from the same observer (`flush_us`).
  - **Remaining cost** goes to the owner as a named trade: polling buys freedom from autovacuum
    cancellation (spec §9 trade 5). The plan grants no allowance; a "cost" verdict makes every
    tuple, K0 included, not cost-free, which stops shipping at preservation (R17) until the owner
    decides.
  - It applies to every tuple, K0 included, because polling has no switch.
  - Cost if wrong: waits happen only past 4× the threshold, or on a new jsonb path.
- **R30. The production boundary is a checked release condition** (I25; parent ruling (c)). New.
  - **Compile-time.** Every mutation helper, every `bitbm25.test_*` GUC, and every branch that reads
    one compiles only under `cfg(any(test, feature = "pg_test", feature = "injection_points"))`, at
    registration, at each call site, and at each branch. Each mutation SQL function also refuses
    non-superusers.
  - **Measure.** `measure` builds carry read-only observers only, plus
    `measure_hold_structure_lock`, which holds a lock and changes no data. A mutation needed for
    a diagnosis lives in a separately named build (`diag_skip_input_crc`, Global Constraints),
    never in `measure`.
  - **The inventory.** `pg/src/mutations.rs` lists every mutation: each test GUC, each test SQL
    function, each injection point, and each `cfg`-gated branch, by a marker string
    (`bitbm25-mutation:<name>`) compiled into that branch under its gate. t/054 reads the list.
  - **Release condition** (Task 11 Step 10, t/054), run on both PostgreSQL versions (17 and 18)
    against the exact packaged artifact (the tarball `cargo pgrx package` produced for release),
    installed into a clean data directory of a server built without test options. After `LOAD
    'pg_bitbm25'` (so every GUC is registered), each must be absent:
    - every `test_` and `measure_` SQL function, from the packaged extension SQL and from
      `pg_proc` after `CREATE EXTENSION`;
    - every `bitbm25.test_`, `bitbm25.measure_` and `bitbm25.trace_` setting, from `pg_settings`;
    - every inventory marker, from the packaged library's bytes (`strings`), which catches an
      unexported or inlined branch where `nm` can't;
    - every mutation feature, from `cargo tree -e features` for the release feature set.
  - **Placeholders.** For every test GUC in the inventory, `SET` creates only a placeholder, and
    a `merge_on_insert` flushing statement still ends `merged`; a concurrent session sees the merge
    lock taken.
  - **Negative controls**, both PostgreSQL versions: t/054 runs against a release build with the
    feature `negative_control`, which keeps one gated branch (`bitbm25-mutation:skip_merge_lock`)
    without exporting anything, and against `diag_skip_input_crc`. It must fail on each.
- **R31. Maintenance uses only verified mappings** (C13, C15). Round 4: did not stand; reworked as
  the parent's design 2.
  - **The proof lives on the mapping.** `cache::verify` checksums one mapped `Segment` against
    `(e.chain.bytes, e.header_crc)` and returns a `Verified` that owns that `Segment`. The result is
    stored in the mapping's own `SEGMENTS` slot, beside the `Segment`, never under a path. A later
    use of the same mapping reuses it; a new mapping (another process, or after eviction) starts
    unverified. Replacing the file at its path can't reach an existing mapping, and can't inherit
    its proof.
  - **A file built here is verified as it is built.** When a maintenance operation builds a cache
    file from the chain (`Build::Alone`), the copy computes the CRC of the bytes it writes and
    compares it with the entry's, so the new mapping starts verified without a second read.
  - **Every durable decision reads verified mappings only:**
    - VACUUM's `bulk_delete`, before it builds exclusions from a part's row ids
      (vacuum.rs:36–66);
    - VACUUM's partition grouping, before it reads bounds (vacuum.rs:146–163), and its merges;
    - the inserter's grouping and merge inputs (R19).
  - **On a mismatch** the operation evicts the `SEGMENTS` slot, removes the file, and logs
    `cache-file-mismatch` with the path:
    - VACUUM rebuilds it from the chain (`replace_mismatched(.., build = true)`), verified as it is
      built, and replaces every reference it holds: its view's `Part`, its grouping entry, its
      merge input. Then it continues. A second mismatch raises `index-corrupted`.
    - The inserter records `Damaged` and tries the next candidate. It never builds.
  - **Cost:** one CRC pass per existing file per process that uses it for maintenance. An
    autovacuum worker is a fresh process, so each run reads each segment it touches once more; files
    it builds cost nothing extra. Inserter inputs are at most the cap, within `examine_budget`.
    - The autovacuum rows measure it. The diagnostic build (`diag_skip_input_crc`, never packaged)
      attributes it.
    - If K0 fails only on autovacuum time and the diagnostic build shows the check is the cause,
      the parent takes it to the owner as a correctness-against-time trade (owner item 6). The plan
      doesn't drop the check on its own.
  - Queries keep W0's header-only open. Their exposure to damaged cache bytes is unchanged, and
    `verify` checks cache files as today.

## Calls left to the builder (§10), made here

- **Record layout.** The engine owns the section; G4 may change it, and the property test and
  `decode_analyzed` follow.
  1. a varint count of present fields;
  2. per field, ascending: varint field number, varint `dl`, varint `extent − dl`, varint term
     count;
  3. per term: varint shared-prefix length, varint suffix length, the suffix bytes, varint tf;
  4. when the field stores positions, each term's tf positions as varint gaps (zero allowed).

  pg frames it (R23) and puts the values half after it.
- **Compaction rule:** R20.
- **Merge-lock tag:** R6.
- **Counter function:** `bitbm25.backend_merges()` with the contract's columns, process-local like
  `backend_flushes`. Beside it, `bitbm25.segment_count(index regclass)` reads the manifest only.
- **Buffer reuse:** one `RowScratch` per backend (R1), and `append`'s body buffer, both shrunk
  after an oversized row.
- **Measurement:** the `measure` feature (R30).
- **Test instruments** (test builds only), all in `pg/src/mutations.rs`'s inventory (R30): the
  GUCs `bitbm25.test_pause_chain`, `test_body_limit`, `test_cancel_after_bytes`,
  `test_skip_merge_lock`, `test_unlock_before_exclusion_swap`, `test_validity_blocks` (string,
  parsed as u64), `test_skip_completion_check`, `test_error_in_cleanup`,
  `test_pending_target_block`, and the points `bitbm25-chain-after-first-page-of` and
  `bitbm25-pending-before-page`.
- **Test files:** as listed under "Files".
- **`ambulkdelete` and missing cache files:** unchanged. It builds them under the structure lock
  (`Build::Alone`), now also under the merge lock. Task 11's maintenance rows measure the waits.

## Open for the owner

1. **The default when a cost remains** (§6). R17 gives the procedure. The choice is between two
   columns:
   - **Favour searches:** the first eligible tuple in preference order.
   - **Favour single-row inserts:** the first cost-free tuple.

   The second ships until the owner chooses. *Recommendation:* keep the cost-free tuple unless G4
   brings the INSERT and first-use costs to "no cost". A later flip is one constant plus a
   confirmation.
2. **The extension version** (R22): 0.1.1, or fold the functions into the unreleased 0.1.0.
   *Recommendation:* 0.1.1, since the upgrade test needs a step.
3. **G3 is unmet under option B** (R18): write option A's spec, or accept B's measured counts.
   *Recommendation:* write it from Task 11's accounting.
4. **Gate time.**
   - About 24 hours per fully judged tuple, plus 18 screening runs, plus about 20 hours of
     neighbour runs and the rejudging of higher-priority alternatives per confirmation.
   - Choices: judge in preference order and stop when R17 step 3 is decided (the plan), or judge
     every survivor.
   - *Recommendation:* the plan's order.
5. **VACUUM's merge memory** (new, R14). W0's estimate undercounts wide schemas. On an index with
   hundreds of jsonb paths, a VACUUM merge can exceed `maintenance_work_mem` (Task 9's allocator
   test measures by how much). The plan keeps VACUUM unchanged, so it merges what W0 merges.
   - Choices:
     - (a) keep it;
     - (b) apply the per-phase budget to VACUUM too, which bounds memory but leaves some
       wide-schema merges undone at a given setting;
     - (c) (b) with a VACUUM budget multiple.
   - *Recommendation:* (a) now, and (b) as its own follow-on with a matched gate on cleanup
     completeness.
6. **The CRC check on VACUUM's mappings** (R31), now before bulk delete and grouping as well as
   merges, only if its cost alone fails K0's autovacuum row. *Recommendation:* keep the check,
   since without it a damaged cache file can exclude a live row permanently.
7. **The waiting-insert trade** (new, R29), only if the waiting-insert row measures a cost after
   the backoff wake. Polling keeps autovacuum workers from being cancelled; a lock queue wakes at
   release. The choices: accept the measured cost as a named trade, or ask for a design that
   shortens how long `ambulkdelete` holds the structure lock (spec §9's deferred alternative).
   *Recommendation:* decide on the measured numbers; the plan grants nothing.
8. **Merge-on as a default when its WAL exceeds W0's limit** (new, R26). Merge-on can be eligible
   at up to 1.5× its merge-off control, but a default must also meet the merge-off limit against
   W0. *Recommendation:* offer such a tuple as an option only, unless the owner names the trade.
9. **The measurement tolerances** (new, R28): τ = 0.005 for instruction counts, 0.01 for bytes,
   0.02 for foreground latency and throughput, 0.03 for goal runs, standby and autovacuum. Each
   is also the cap on that class's A/A noise. *Recommendation:* confirm them before Task 5 Step 4;
   a calibration that can't meet them is investigated, not widened.

## Review Focus

1. **Writer and reader agree** (C14, R21): `max_term_bytes` from the emission path.
   Tests: `ngram_terms_round_trip` (Task 1), `analyzer_options_round_trip` (Task 2).
2. **Verified mappings** (C13, C15, R31): proof on the mapping, verification before bulk delete,
   grouping and merges, replacement of every reference.
   Tests: `bulk_delete_damaged_tid`, `verified_survives_only_its_mapping` (Task 9).
3. **Merge memory and output** (C10, I27, R14): W0's path untouched, the sizing pass, overlapping
   live sets, the AM's share.
   Tests: `merge_live_set_peaks`, `unprepared_merge_is_w0` (Task 9),
   `insert_merge_attempt_peak` (Task 10).
4. **Cancellation** (I2, I29, R7): the state machine, nonthrowing ERROR cleanup, bounded gaps.
   Tests: `stop_gap_bounded` (Task 9), t/051 (a)–(f) (Task 10).
5. **Positions** (C4, R16): same-generation acceptance at any size, `began_in_recovery`, the
   reuse fixture.
   Tests: `accept_range_rule` (Task 3), t/050 (f) (Task 4).
6. **Block access** (C11): one `Walk` for every chain and list walk.
   Tests: `walk_refusals`, t/055 (Task 2).
7. **Verdicts and selection** (C5, I28, R17, R28): predeclared tolerances and sample counts, the
   deduplicated order, rejudging, exception records.
   Tests: `test_tuples_*` (Task 5).

---

## Files

Engine (`src/`):
- `analyzed.rs` (new: T1, T6), `seg.rs` (T1, T4, T9), `lib.rs` (T1, T4, T9), `analyzer.rs` (T1,
  T6), `column.rs` (T9);
- `tests/write_path.rs` (new: T1, T4, T6), `tests/merge_memory.rs` (new: T9).

Extension (`pg/`):
- `src/pending.rs` (T2, T3, T8, T10), `src/row.rs` (T2), `src/view.rs` (T2, T3, T4), `src/verify.rs`
  (T2), `src/am.rs` (T2, T10), `src/vacuum.rs` (T9, T10), `src/merge.rs` (new: T9, T10),
  `src/measure.rs` (new: T3 onward);
- `src/options.rs` (T2, T10, T11), `src/descriptor.rs` (T2, T8);
- `src/page/manifest.rs` (T2, T8, T9, T10), `src/page/meta.rs` (T3), `src/page/alloc.rs` (T2,
  T10), `src/page/chain.rs` (T2, T10), `src/page/blocks.rs` (new: T2);
- `src/mutations.rs` (new: T2, extended by every task that adds a mutation; read by T11);
- `src/scan/exec/parallel.rs` (T2, T3, T4), `src/scan/exec.rs` (T4), `src/scan/count.rs` (T3),
  `src/cache.rs` (T8, T9, T10);
- `src/scale.rs` (T11), `src/sql.rs` (T10), `src/testing.rs` (T2, T3, T4, T9, T10), `src/inspect.rs`
  (T1, T2, T9), `src/diag.rs` (T1, T9), `src/lib.rs` (T2, T3, T9);
- `src/write_path_tests.rs` and `src/test_helpers.rs` (new: T2 onward);
- migrated callers and fixtures:
  - `src/pending_tests.rs`, `src/pending2_tests.rs`, `src/vacuum_tests.rs` (T2);
  - `src/diag_tests.rs` (T1, T2, T9);
  - `src/scale_tests.rs` (T2, T4: the `pending_delta_*` tests are turned around);
  - `src/parallel_tests.rs` (T4);
- `specs/insert_merge.spec` and `expected/insert_merge.out` (new: T10); `specs/vacuum.spec` (T8,
  T11);
- TAP, new:
  - `t/049_insert_waits.pl` (T8, T10);
  - `t/050_pending_records.pl` (T2, T3, T4, T10);
  - `t/051_insert_merge.pl`, `t/052_segment_accounting.pl` (T10);
  - `t/053_pending_parts.pl` (T4);
  - `t/054_release_boundary.pl` (T11);
  - `t/055_block_access.pl` (T2, run from T3);
  - `t/056_deferred_commit.pl` (T10);
- `t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl` (T10);
- `sql/pg_bitbm25--0.1.0--0.1.1.sql` (new) and `Cargo.toml`'s version and `measure` feature (T3, T10);
- docs:
  - `README.md` (T2, T4, T8, T10, T11);
  - `docs/errors/*` and `docs/errors/README.md` (T1, T2, T9);
  - `docs/functions/backend_merges.md`, `segment_count.md` (new: T10); `docs/functions/internal.md`
    (each `measure_*` function, in the task that adds it: T3, T4, T5, T8);
  - `docs/llms.txt`.

`piece-wp-w0m` (T5): `pg/Cargo.toml` (`measure`), `pg/src/measure.rs` (W0's subset, per the
observer matrix), and its producer call sites: `pg/src/scan/count.rs` (passes and corrections),
`pg/src/view.rs` (pending build counters), `pg/src/descriptor.rs:892–899` and
`pg/src/pending.rs:151–165` (structure-lock waits and flush durations), `pg/src/lib.rs`.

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

- [ ] **Step 1:** Create the worktrees as in "Branches and worktrees". Check that `es-bench`'s tip is
  still `0d63f16`, and ledger it if not.
- [ ] **Step 2:** Clone the pgrx home (ask the parent which one is free). Rewrite its `config.toml`
  and run the checks in "Environment". Record `/bin/df -h /Volumes/ExternalData` (stop under
  20 GB).
- [ ] **Step 3:** Re-check every location in "Interfaces verified" at the worktree's base. Check
  the "Interface contract" against W0: names, argument types, and every caller it lists. Ledger
  each difference.
  - Ledger that `pg-bench/18.7`'s `pg_config.h` leaves `USE_INJECTION_POINTS` undefined and that
    pgrx's defines it.
- [ ] **Step 4:** Baseline at W0:
  - `cargo test --test analysis --test contract --test memory --test covering_memory` (engine);
  - `cd pg && cargo pgrx test pg18`;
  - `CHECK18`.

  Ledger every failure that predates this plan.
- [ ] **Step 5: Freeze W0's merge results** (R14; I27), with a test-only `examples/freeze_w0.rs`
  built at W0 that writes `tests/data/w0_merge.json` (committed with Task 9):
  - `memory_needed()` for: two one-field inputs; a one-field input merged with a three-field
    input under a four-field schema (keys promoted); 1,000 extra fields; 2,000 columns; threads 1
    and 4;
  - W0's error id and kind for `memory` without `scratch`, and for a budget one byte under
    `memory_needed()`;
  - the merged output's SHA-256 for each, and the number of term-dictionary entries visited per
    merge and per `CREATE INDEX` of the 10,000-row fixture (counted by a local patch to W0's
    loop, not committed).
- [ ] **Step 6: Commit** `write path: ledger and pre-flight`.

---

# Design 1: pre-analyzed records and per-backend parts

### Task 1 (engine): `analyze_row`, `add_analyzed`, the streaming decoder, checked positions, the property test

**Files:**
- Create `src/analyzed.rs`, `tests/write_path.rs`.
- Modify:
  - `src/seg.rs`: `add_analyzed`; the per-row posting push factored out of `commit`, so both paths
    share it; the checked span count (3104) and extent (3115–3116); the fast path's checked
    position (3046–3053);
  - `src/analyzer.rs`: `place` checks the position before narrowing (212); `max_term_bytes`;
  - `src/lib.rs`: `mod analyzed;` and the exports, `BoundedBuf`;
  - `pg/src/diag.rs` (`ENGINE_IDS` rows for `analyzed-row-invalid` and `row-too-large`),
    `pg/src/diag_tests.rs`;
  - `pg/docs/errors/analyzed-row-invalid.md`, `row-too-large.md` and their README rows;
  - `pg/src/inspect.rs` (`ERROR_PAGES`), `docs/llms.txt`.

**Interfaces:** the engine block of the contract.
- `analyze_row` tokenizes through `field_tokens` for every field, the single-field Collapse case
  included.
  - It computes `dl`, tf and the effective extent as `commit` does.
  - It sorts and de-duplicates per field in `RowScratch`.
  - It writes into the `BoundedBuf` term by term.
- **Positions** (I21):
  - `place` refuses with `builder-limit` ("a field's positions reach at most 2^32 − 2") when the
    next position would pass `u32::MAX − 1`, before narrowing;
  - `field_tokens` returns `io::Result<()>`, and its callers (analyzer.rs:421, query.rs:641,
    rescore.rs:159, 297, oracle.rs:273, highlight.rs:855, seg.rs:3060, 3903, tin.rs:1479, 1500)
    propagate the error, each named in the ledger. TIN's two callers return it from their query
    analysis, so a refused value fails the query instead of leaving it half analyzed;
  - the whole-row span total (I21): `commit` refuses with `builder-limit` ("a row holds at most
    2^32 − 1 terms") when `spans.len()` passes `u32::MAX`, before the permutation (seg.rs:3105);
    `analyze_row` and `decode_analyzed` keep the same checked total Σ dl across the row's fields;
  - the extent uses a checked add.

  Both builder paths therefore refuse the same rows at the same limits.
- `add_analyzed` stages the row's postings and commits them only on the decoder's Ok.
- `max_term_bytes()` follows the emission path (C14; analysis/mod.rs:245–318):
  - `Tokenizer::Ngram`: `Some(4 × ngram_max)` (checked), since `push_gram` emits a gram of
    `ngram_max` or fewer characters of the folded value uncut;
  - `Tokenizer::EdgeNgram`: `None`, since `push_stacked` filters a prefix and never cuts;
  - every other tokenizer, whose terms all pass through `Chain::emit`: `Some(max_token)`, or
    `None` for `maxtoken=none`.

- [ ] **Step 1: Write the failing tests** (`tests/write_path.rs`, the xorshift `Rng` of
  `tests/query_shape.rs`). All RED, because the items don't exist.
  - `analyzed_rows_build_identical_segments` (§4.1's property test):
    - **Analyzers:** every analyzer in `tests/analysis.rs::every_tokenizer()` (353–369), copied
      into the file. Each also runs with ` stop=english stem=english`, ` case=preserve` and
      ` maxtoken=none` where they parse; a refused form is skipped by name.
    - **Stacked tokens.** The n-gram analyzers and `jieba` search mode give cases where the actual
      extent < dl, zero position gaps, and one term repeated at one position. The test asserts all
      three occur.
    - **Positions** on and off.
    - **Schemas:** one field; three fields, one `Many` under each gaps mode; one with covered
      values and an impure column.
    - **Rows:** 300 random rows per case from a vocabulary of ASCII, accents, CJK, Hangul and
      emoji, always including zero-term fields (`''`, `' '`, stop words only, `ARRAY[]`,
      `ARRAY['']`, `ARRAY[NULL]`, an over-long token under `long=discard`), repeated terms, NULL
      fields, every field NULL, and a 5,000-byte token under `maxtoken=none`.
    - **Check:** segment A from `add_row`; segment B from `analyze_row`, then `add_analyzed`. The
      `write_to` bytes must be equal. Every emitted term is ≤ `max_term_bytes()` when Some.
    - Seeds 0..8, under 90 s at the test profile.
  - `ngram_terms_round_trip` (C14): for `ngram` with (min, max) ∈ {(2, 2), (1, 255), (255, 255)}
    and `prefix_only` on and off, and `edge_ngram` with (1, 255) under `case=fold` and folding
    filters that lengthen (`ß` → `ss`, `ﬃ` → `ffi`), over values of 4-byte characters (emoji),
    3-byte CJK and mixed text up to 300 characters, each with the text form's default
    `maxtoken=256`: `analyze_row`, then `CheckOnly`, then `add_analyzed` succeed, and the segment
    is byte-equal to `add_row`'s. A 255-character emoji gram (1,020 bytes) is among the terms.
    Positive control: with `max_term_bytes` hard-wired to `max_token`, the case fails.
  - `analyze_row_refuses_what_decode_refuses`: for each R21 limit the writer can reach (a term
    past a hand-set `max_term_bytes`, a span total past a test limit), `analyze_row` returns
    `analyzed-row-invalid` and leaves the `BoundedBuf` unchanged.
  - `row_span_total_two_fields` (I21; `--features oracle`): with the span limit lowered to 1,000
    by `oracle::set_span_limit`, two fields of 600 terms each: `add_row` and `add_analyzed` both refuse with
    `builder-limit` and the builder's row count is unchanged; two fields of 500 are accepted by
    both, byte-equal.
  - `row_analyzer_own_bytes` (M4): the oracle allocator's bytes for `RowAnalyzer::new` over
    schemas of 1, 10 and 1,000 fields, minus the schema already built, ≤ 256 + 32 × fields.
  - `analyzed_section_round_trips`: a test-only collecting `AnalyzedSink` over
    `decode_analyzed(analyze_row(x))` gives each field's terms, tfs, positions and `dl` as derived
    from `field_tokens` directly. `extent` = max(actual extent, dl).
  - `analyzed_section_under_wider_schema`: a section written under 2 fields decodes under 4, with
    fields 2 and 3 absent. It builds a segment byte-equal to `add_row` with those fields NULL.
  - `analyzed_section_refusals`: each case of R21's section list gives `InvalidData` with id
    `analyzed-row-invalid`, through `CheckOnly` and through `add_analyzed`.
    - These each return with the test's allocation counter below 64 kB:
      - a term count of 2^60;
      - a tf of 2^31 with positions and three bytes left;
      - a 10-byte varint ending in 0x02;
      - 10,000 terms each reconstructing 2,692 bytes from 3-byte suffixes, under an analyzer with
        `maxtoken=2692` (accepted: valid; the counter stays below 64 kB because nothing is
        materialized);
      - one term reconstructing 2,693 bytes under `maxtoken=2692` (refused);
      - the same 5,000-byte term under `maxtoken=none` (accepted).
    - Zero position gaps decode.
  - `analyze_row_limit`: a 10 kB row into `BoundedBuf::new(1000)` gives `row-too-large` with at
    most 1000 bytes plus one term written.
  - `analyze_row_cancels`: a 1M-token text with a stop returning true gives `Interrupted`.
  - `analyze_row_cadence`: the same text with a counting stop returning false completes, with
    the count between 1,000,000 / 4,096 and that + 1.
  - `row_scratch_retains_little`: after a 50 MB row and then a 100-byte row, with `shrink_to(1 << 20)`
    after each, `retained_bytes()` ≤ 1 MiB.
  - In-crate unit tests (`src/analyzer.rs`, `src/seg.rs` `#[cfg(test)]`):
    - `place_position_limit`: the pure position step at `u32::MAX − 2` → ok, the next → refused,
      under Collapse and Preserve, including Preserve's +99 array gap;
    - `span_count_limit`: the pure span-count check at `u32::MAX` → ok, `+1` → refused.
  - Preservation: `diag_tests`'s id coverage and the errors README index pass with the new ids
    listed (positive control: removing a README row fails it).
- [ ] **Step 2: Run** `cargo test --test write_path` and the unit tests → fail (no such items).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test write_path`, then with the shipped features (check disk
  first). Then run the existing engine suites (`cargo test`) and `cd pg && cargo pgrx test pg18
  diag_` → pass.
- [ ] **Step 5: Commit** `engine: RowAnalyzer::analyze_row, streaming decode_analyzed and add_analyzed, checked positions`.

### Task 2 (pg): Records in `aminsert`, the flush, readers' full builds, chain links, upgrade and downgrade

**Files:**
- Modify:
  - `pg/src/pending.rs`:
    - `Head`, `ANALYZED_PATHS`, `body_limit`, `PendingRow`, `append`, `decode_rows`, `flush_all`;
    - `scan` walks through `Walk` from `r.head` to the captured tail, with its allocation bound;
    - `link` computes `fits` from the metapage and calls `free_now` before it locks the tail
      page, then checks the tail under its exclusive lock (`Walk::step` with the pending kind,
      and the stored offset within the page);
    - `read_pending` removed;
  - `pg/src/page/blocks.rs` (new): `Walk`, `check_free`; `pg/src/page/chain.rs`: `read_chain`
    and `copy_chain` through `Walk`, allocating as they walk; `pg/src/page/manifest.rs`:
    `chain_pages` and `read_manifest` through `Walk`; `pg/src/page/alloc.rs`: `free_now` and
    `extend` call `check_free` on each block they hand out;
  - `pg/src/mutations.rs` (new): the inventory (R30), started with this task's test GUC and
    helpers;
  - `pg/src/row.rs`: `encode_texts`, `encode_values`, `values_len`, `encoded_len`, `decode` with
    the record's prefix and strict texts, `decode_values`, `value_in_strict`, `read_varint`'s
    tenth byte;
  - `pg/src/descriptor.rs`: `ColKind`, `ColumnTable` built in every constructor and `with_paths`,
    `field_count_for`, `with_row_analyzer` and the backend's `RowScratch`;
  - `pg/src/am.rs`: analyze in `aminsert`;
  - `pg/src/view.rs`, `pg/src/verify.rs`, `pg/src/scan/exec/parallel.rs`: full builds and
    claimants from `PendingRow`, under the captured descriptor and `Capture`;
  - `pg/src/options.rs`: the `pending_analyzed` reloption, the three default constants, the NULL
    branches;
  - `pg/src/testing.rs`:
    - new: `test_pending_kinds`, `test_pending_bodies`, `test_rewrite_pending_body`,
      `test_append_head`, `test_set_pending_rows`, `test_field_stats`, `test_read_chain`,
      `test_corrupt_chain_link`, `test_set_meta_endpoint`, `test_segment_sha`,
      `test_row_analyzer_bytes`, the GUCs `bitbm25.test_body_limit` and
      `bitbm25.test_strict_pending_walk`;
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
- Create: `pg/src/write_path_tests.rs`, `pg/src/test_helpers.rs`, `pg/t/050_pending_records.pl`,
  `pg/t/055_block_access.pl`, `pg/src/page/blocks.rs`, `pg/src/mutations.rs`.

**Interfaces:** the contract's `pending.rs`, `descriptor.rs`, `row.rs`, `chain.rs` and `options.rs`
blocks. Test helpers (test builds; mutations refuse non-superusers, R30):
```rust
fn test_pending_kinds(index: pg_sys::Oid) -> Vec<String>;                // 'raw' | 'analyzed', '+overflow' when long
fn test_pending_bodies(index: pg_sys::Oid) -> Vec<Vec<u8>>;
fn test_rewrite_pending_body(index: pg_sys::Oid, n: i32, body: &[u8]);   // inline entry n, CRC recomputed
fn test_append_head(index: pg_sys::Oid, len_field: i64, paths_field: i64, chain_bytes: &[u8], chain_pages: i32);
fn test_set_pending_rows(index: pg_sys::Oid, rows: i64);                 // overwrites the metapage's pending.rows
fn test_field_stats(index: pg_sys::Oid, field: i32) -> TableIterator<'static, (name!(rows, i64), name!(sum_dl, i64))>;
fn test_read_chain(index: pg_sys::Oid, first: i64, chain_id: i64, bytes: i64, pages: i32)
    -> TableIterator<'static, (name!(result, String), name!(peak_bytes, i64), name!(blocks_before, i64), name!(blocks_after, i64))>;
fn test_corrupt_chain_link(index: pg_sys::Oid, chain_id: i64, ordinal: i32, next: i64); // rewrites one page's stamp.next (Generic WAL)
/// Overwrites one metapage endpoint: 'pending_head', 'pending_tail', 'manifest_first' (Generic WAL).
fn test_set_meta_endpoint(index: pg_sys::Oid, which: &str, block: i64);
fn test_row_analyzer_bytes() -> i64;                                     // retained RowScratch + live RowAnalyzers' own bytes (R1)
fn test_segment_sha(index: pg_sys::Oid, n: i32) -> String;              // SHA-256 of manifest segment n's chain bytes
// GUC bitbm25.test_strict_pending_walk (bool, SUSET, test builds): applies the terminator rule to pending walks (t/055's control)
fn test_entropy_text(seed: i32, bytes: i32) -> String;
fn test_search_bits(index: pg_sys::Oid, query: &str, k: i32) -> String;  // "id:bits,..." through Search::in_schema on that index's view
fn test_twin_bits(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>) -> String;  // 'ok' | the first difference
// GUC bitbm25.test_body_limit (int, SUSET, test builds): 0 = MAX_BODY
```
How the pieces behave:
- `aminsert` analyzes after the final descriptor is known (after `extend` and the second
  conversion), through `with_row_analyzer(&desc, ..)`. The body is encoded in full against
  `body_limit()` before `link` takes any buffer lock and before any overflow chain is claimed.
- `Head::parse` is the only reader of head bytes. A record's field count is
  `field_count_for(head.paths)` and its column count `columns().count_for(head.paths)`. A head
  whose paths exceed the captured descriptor's is `index-corrupted`, as W0's check.
- **Raw records:** the texts half strictly (ascending, unrepeated field numbers within the
  record's own prefix; `many` 0 or 1, 0 with one item), then the values half through
  `decode_values` with the record's prefix (I9).
- **Analyzed records:** the framed section through `decode_analyzed` with `CheckOnly` at decode
  (stored as validated bytes), then `decode_values`. Every byte must be consumed. A failure of
  either kind raises `index-corrupted` with the engine's message. `verify` decodes every record.
- Every full build decodes under its view's captured descriptor and `Capture`.
- **Block access** (C11). Every walk goes through `Walk::step`, which refuses, before `Buf::read`:
  - block 0 (the metapage);
  - `InvalidBlockNumber` (which is `P_NEW`);
  - a block at or past the caller's captured `meta.blocks`;
  - a page whose stamp is not the expected kind, chain id and ordinal;
  - more steps than the reference's `pages`.

  For a complete immutable chain (segment, exclusion, manifest, overflow) it also refuses a
  terminator before the last page, a link after it, `pages == 0` with bytes (`read_manifest`
  included), `pages` past the bound, `bytes` above `pages` × the page capacity, and a page whose
  data would pass the bytes left. A pending walk starts at the metapage's `head`, checked like
  any link, and stops at the captured tail; a successor appended after the capture is never
  followed and is not an error.
  - `link` validates the tail under its exclusive lock before writing: `Walk::step` with the
    pending kind, and the stored offset within the page. A tail that names a segment page is
    refused before a byte is written.
  - `check_free` refuses a free block that is a live endpoint (pending head or tail, manifest
    first page) before alloc hands it out.
  - `scan` allocates at most min(`r.rows`, `r.bytes` / HEAD + 1, 65,536) rows up front. So no
    walk extends the relation or reads a buffer its caller holds: `link` holds only the metapage
    while the manifest is read, and the metapage is never a chain block.
- `p.bytes` still counts body bytes (§4.1). The flush routes by `PendingRow::values()`.

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`; `max_mutable_segment_size =
  67108864` unless stated).
  - RED:
    - `analyzed_records_exact`:
      - two indexes on one table, `pending_analyzed` false and true, 300 inserts;
      - `test_pending_kinds` is all `analyzed` on the second;
      - `twin_bits` over 20 queries is equal;
      - after `flush_all` on both: equal again, and equal to a fresh index;
      - positions off and on, under `tokenizer = 'unicode'`, `'whitespace'`, `'unicode', stemmer =
        'en', stopwords = 'en'`, and `'ngram', ngram_min = 1, ngram_max = 3`.
    - `mixed_lists_exact`: batches of 50 with `pending_analyzed` toggled between them. The raw twin
      is equal before and after `flush_all`.
    - `zero_term_rows_exact`: `body text` and `tags text[]` holding the zero-term values beside
      NULLs and normal rows. `test_field_stats` for both fields equals the raw twin's and a fresh
      index's, and `twin_bits` is equal.
    - `jsonb_typed_columns_exact` (C9; I10). An index on `doc jsonb` and a declared covered column
      `grp int`, `pending_analyzed` true, beside a raw twin table (`twin_tables`).
      - Rows `{"a": 1}`, `{"b": true}`, `{"c": "x"}`, then `{"a": "text"}`, which marks Int and
        Float impure. Later rows add path `d`.
      - For each record, `columns().count_for(paths)` is 4, 6, 7, 8 as the paths appear (`grp`
        included; printed).
      - Every record decodes; `twin_tables` compares every projected column for typed filters
        (`doc.a > 0`, `doc.b = true`) and for covered output of `doc.a`, `doc.b` and `grp`;
        `flush_all` succeeds. This is preservation: W0 reads these records too.
    - `record_prefix_enforced` (I10's RED; I9): the first record (written under one path) is
      rewritten by `test_rewrite_pending_body` with a recomputed CRC to set a column of path `d`
      (column 7, past its own prefix of 4), and separately to name text field 3 (past its field
      prefix). Each gives `index-corrupted` from a query and `verify`. At W0, which decodes under
      the current descriptor's counts, both read without error, so this fails at W0.
    - `raw_texts_refusals` (I9): raw bodies rewritten with a recomputed CRC: a `many` byte of 2;
      `many` 0 with two items; a repeated field number; descending field numbers. Each gives
      `index-corrupted`.
    - `values_shapes_both_kinds` (I9): both record kinds, raw twin compared, for: NULL; `''`;
      `ARRAY[]::text[]`; `ARRAY[NULL]::text[]`; `ARRAY['a', NULL, 'b']`; an int array column with a
      NULL element; a scalar column given a `Multi` by rewrite (refused); an array column's element
      of the wrong kind by rewrite (refused).
    - `analyzer_options_round_trip` (C14), each with `pending_analyzed` true beside a raw twin:
      `tokenizer = 'ngram'` with (`ngram_min`, `ngram_max`) = (2, 2), (1, 255) and (255, 255);
      `tokenizer = 'edge_ngram'` with (1, 255); over rows of emoji, CJK and mixed text up to 300
      characters (a 255-character emoji gram is 1,020 bytes, above the text form's `maxtoken=256`).
      Every insert succeeds; `twin_bits` is equal; `flush_all` succeeds and the flushed segment is
      byte-equal to the twin's (`test_segment_sha`); `VACUUM` succeeds; `verify` is clean.
    - `partition_by_flush_from_records`: `partition_by = 'grp'` (a declared covered column; a jsonb
      path is not a valid key). Analyzed records span three ranges. `flush_all` writes one segment
      per range touched, and `twin_tables` is equal on scores and partitioned statistics.
    - `decode_values_refusals` (raw and analyzed records alike): for each `decode_values` and
      `value_in_strict` case of R21, a body rewritten by `test_rewrite_pending_body` with a
      recomputed CRC: a query gives `index-corrupted`, and so does `bitbm25.verify`. The cases
      include a Bool byte 2, range flag bit 5, an empty range with a non-Null bound, a `Multi` in a
      scalar column, a duplicate impure reference and an impure Keyword column.
    - `w0_records_still_read` (preservation of the strict rules): every record kind W0's writer
      produces, including impure numbers, Booleans, ranges, arrays and covered values, decodes
      under the strict rules (raw twin, pinned raw). Positive control: the `decode_values_refusals`
      bodies are refused.
    - `analyzed_overflow_round_trip`: a 200 kB `entropy_text` body with positions gives
      `analyzed+overflow`. The twin is equal, and `flush_all` takes it.
    - `analyzed_overflow_crc_checked`: one corrupted byte in that record's chain gives
      `index-corrupted`.
    - `malformed_records_refused`: each `decode_analyzed` case of R21, rewritten with a recomputed
      CRC. A query and `bitbm25.verify` give `index-corrupted` with the engine's message. A valid
      record with zero position gaps reads.
    - `head_fixtures` (§4.1), through `test_append_head`:
      - (i) a W0-style raw overflow head with length bit 30 set (`len = 2^30 + 5 | OVERFLOW`,
        `paths = 3`) over a real one-page chain parses as raw, length 2^30 + 5, paths 3. A read
        raises `index-corrupted` (`Length` or `Shape`), and `test_read_chain`'s peak is under 2 MB;
      - (ii) `paths = 3 | 2^31` parses as analyzed with paths 3;
      - (iii) `paths = 2^31 − 1` without the flag is raw and refused by the paths check.
    - `walk_refusals` (C11), through `test_corrupt_chain_link`, `test_set_meta_endpoint` and
      `test_read_chain`. Each gives the named `ReadError` and `blocks_after = blocks_before`:
      - a link to block 0;
      - a link to `InvalidBlockNumber` before the last page (`Link`, early terminator);
      - a link past `meta.blocks`;
      - a link to a page of another chain (`Link`, stamp);
      - a last page linking onward (`Link`, late terminator);
      - a reference with `pages` past the bound, and a manifest reference with `pages` 0 and
        bytes > 0 (`Shape`);
      - bytes = 1 GiB over 3 real pages (`Shape`, peak under 2 MB);
      - declared bytes above and below what the pages hold (`Length`, no panic);
      - **first block:** the pending head set to 0, to `InvalidBlockNumber`, and to a segment
        page: a query and an INSERT give `index-corrupted`, and the relation doesn't grow;
      - **tail:** the pending tail set to a segment page: an INSERT gives `index-corrupted`
        before writing, and that segment's bytes (`test_segment_sha`) are unchanged;
      - **retirement:** a retired chain's second page relinked to another chain's page: the
        VACUUM that retires it gives `index-corrupted`, and no page of the other chain is freed;
      - **free list:** a manifest whose free list names the pending tail block: the next claim
        gives `index-corrupted` before touching the page.
    - `malformed_chain_keeps_size` (C11):
      - corrupt the manifest chain's second page to link to block 0, then to `InvalidBlockNumber`,
        then to the pending tail block;
      - an INSERT that needs a new pending page (so `link` calls `free_now`, which reads the
        manifest while holding the metapage) raises `index-corrupted` each time within 1 s;
      - `pg_relation_size` is unchanged;
      - after restoring the link, inserts proceed.
    - `claim_through_large_manifest` (C11): with a manifest chain of three pages, a flush succeeds.
    - `scan_allocation_bounded`: after `test_set_pending_rows(idx, 2^40)`, a query gives
      `index-corrupted` or the true rows, with the scan's peak allocation under 2 MB.
    - `jsonb_paths_between_records`: records written before a new jsonb path decode NULL for it.
      `twin_tables` is equal on the new and old paths.
    - `body_limit_exact` (R23; M2), with `SET bitbm25.test_body_limit`:
      - an analyzed body of exactly the limit is written, and the limit − 1 is refused;
      - a row whose fields are all zero-term;
      - covered values alone with no text;
      - a section whose length crosses 127/128 (the framing varint going from 1 byte to 2);
      - a raw record at the limit is accepted and at limit + 1 refused before allocation;
      - after each refusal, `test_pending_kinds` and the overflow-chain count are unchanged, and
        `test_page_accounting` shows nothing in flight.
    - `twin_bits_detects_difference` (I10): twins with `k1` 1.2 and 1.3 report a difference.
    - `option_defaults_without_reloptions`: with no `WITH`, `pending_analyzed()` equals the
      constant and `flush_bytes()` equals `FLUSH_BYTES_DEFAULT`; after `ALTER INDEX .. SET`, they
      read the set values.
    - `row_analyzer_bounded` (M4): one session inserts into 50 one-field indexes with different
      analyzers, then into one index across 50 descriptor generations (new jsonb paths, up to 60
      fields). After each, `test_row_analyzer_bytes()` ≤ 1 MiB + Σ over live `RowAnalyzer`s of
      (256 + 32 × fields) (R1), and a 20 MB document leaves it under that bound after the next
      row.
  - `t/055_block_access.pl` (C11; written here, run from Task 3, which adds its injection point):
    a reader captures a pending range and parks at `bitbm25-pending-after-read`; another session appends rows that extend the tail with new pages;
    the reader wakes and returns exactly its captured rows, with no `Link` error (a pending walk
    stops at its captured tail). Positive control: with the pending walk given the terminator
    rule (`test_strict_pending_walk`, test builds), the same schedule errors.
  - Preservation:
    - `raw_records_unchanged_when_off`: with the option false, each body is byte-equal to W0's
      `OwnedRow::encode` of the same row, a 300 kB overflow row included. Positive control: the
      option true gives a different body.
    - The existing `pending_tests` and `pending2_tests` pass, pinned raw.
  - `t/050_pending_records.pl` (R3):
    - (a) **Upgrade** (§7; skip without `BITBM25_PREV_INSTALL`):
      1. a node on W0 builds an index (with covered and typed jsonb columns) and appends raw
         records, one of them an overflow;
      2. a backup is restored on the new binary (`init_from_backup`), and the test bindings are
         created (R3);
      3. it sets `pending_analyzed = true` and inserts more;
      4. it answers exactly over the mixed list (`test_reference_check` from Task 3; until then
         the raw twin);
      5. then VACUUM and `verify`.

      Task 10 adds the catalog step.
    - (b) **Standby**: a streaming standby answers exactly over analyzed records, inline and
      overflow, before and after the primary flushes them.
    - (c) **Downgrade** (§4.1; skip without the variable):
      1. the new node writes an inline analyzed record in one index and an overflow analyzed record
         in another;
      2. then `ALTER INDEX .. RESET (pending_analyzed)` and `CHECKPOINT`;
      3. a backup is restored on W0's install. Each index's query fails with `index-corrupted`,
         whose DETAIL names 2147483648 + paths;
      4. `pg_postmaster_start_time()` is unchanged, the log has no "out of memory" and no
         "terminated by signal", and `SELECT 1` answers after each.
- [ ] **Step 2: Run** `cargo pgrx test pg18 analyzed_` (and the rest by name) → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.**
  - The new tests and the pending, pending2, row, partition_by, parallel and verify suites, on 18
    and 17.
  - `CHECK18` with `BITBM25_PREV_INSTALL` unset.
  - t/050 once with the variable set to `gate-wp/pgrx-prev` → pass. Ledger t/050 (c)'s errors
    verbatim.
  - `nm -gU <pkglibdir>/pg_bitbm25.dylib | grep _wrapper` → ledger the symbols R3 binds.
  - `pgrx-prev`:
    - `/bin/cp -cR $PGRX_HOME/18.7/pgrx-install /Volumes/ExternalData/gate-wp/pgrx-prev`;
    - `cd /Volumes/ExternalData/gate-wp/src/pg` at `3896a05`;
    - `cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config /Volumes/ExternalData/gate-wp/pgrx-prev/bin/pg_config`.
- [ ] **Step 5: Commit** `pg: pre-analyzed pending records, strict values for both kinds, checked chain links`.

### Task 3 (pg): The reference, ordered positions, the fast path, the captured descriptor, the measure feature

**Files:**
- Modify:
  - `pg/src/page/meta.rs`: `serial_cmp`;
  - `pg/src/view.rs`:
    - the cache records (incarnation, generation) at validation;
    - `cache_validity` with the fast path (R16), `accept_range`, `Capture.began_in_recovery`;
    - W0's endpoint reuse kept in both modes, under `Same` and `Moved`; `between` replaced;
    - the point `bitbm25-pending-before-decode` after the view's capture, and
      `bitbm25-pending-after-read` after a range's pages are read, before `accept_range`;
  - `pg/src/scan/count.rs`: `CORRECTIONS` (measure);
  - create `pg/src/measure.rs`; `pg/Cargo.toml`: `measure = []`, with `pg_test` and
    `injection_points` turning it on; `pg/docs/functions/internal.md` entries for
    `bitbm25.measure_count_passes`, `measure_count_corrections`, `measure_pending_counters`,
    `measure_heap_scope`;
  - `pg/src/testing.rs`:
    - `test_reference_check` and its leave-one-out switch;
    - `test_set_pending_ordinal`, `test_advance_generation`;
    - the GUCs `bitbm25.test_validity_blocks` and `bitbm25.test_skip_completion_check`;
  - `pg/src/write_path_tests.rs`, `pg/t/050_pending_records.pl` (d).

**Interfaces:** the contract's `Validity`, `cache_validity`, `accept_range`, `Capture` and
`measure.rs` blocks, plus (test builds):
```rust
#[cfg(feature = "measure")] pub(crate) static PENDING_EXPIRED: AtomicU64;
/// 'ok <id:bits,...>' with the captured view's own top-1000 answer, or the first difference;
/// one view, no retry.
fn test_reference_check(index: pg_sys::Oid, query: &str) -> String;
fn test_set_pending_ordinal(index: pg_sys::Oid, ordinal: i64);           // needs a used, empty list; one Generic WAL record
fn test_advance_generation(index: pg_sys::Oid, n: i64);                  // meta.generation += n
// GUC bitbm25.test_validity_blocks (string, SUSET, parsed as a checked u64; '' = off): B in cache_validity and accept_range
// GUC bitbm25.test_skip_completion_check (bool, SUSET): accept_range does nothing (negative control only)
```
How it behaves:
- **Off** (`enable_pending_reuse = off`): W0's reuse while both endpoints are unchanged
  (view.rs:80–85), under `Same` and under `Moved` (a generation advance inside the window with
  equal endpoints, e.g. an exclusion swap or a merge, reuses as W0 does; the §4.2 regression).
  A changed endpoint rebuilds the whole list, and `Expired` rebuilds.
- **On**: this task keeps W0's base-plus-delta under R16. Task 4 replaces it with parts.
- `Capture.began_in_recovery` is set at capture (R16).
- `measure_pending_counters` and `measure_heap_scope` land here. The counting allocator is a
  `#[global_allocator]` in `measure.rs`, compiled only with `measure`; its scoped high-water is
  per process. Both are named in `internal.md`.

- [ ] **Step 1: Write the failing tests.**
  - RED:
    - `serial_cmp_wraps`:
      - (u32::MAX, 5) < (0, 0) < (1, 0);
      - (7, 3) < (7, 4);
      - positions 2^31 − 1 pages apart order correctly both ways;
      - equal positions compare equal.
    - `cache_validity_rule` (pure; C4):
      - g′ = g → `Same` for B = 100, 2^21 and 2^31 (the fast path);
      - B = 2^21: age 1,022 → `Moved`, age 1,023 → `Expired`, also with equal positions;
      - B = 100: age 21,474,835 → `Moved`, age 21,474,836 → `Expired`;
      - B = 2^31, age 1 → `Expired`;
      - g′ < g → `Expired`; another incarnation → `Expired`.
    - `accept_range_rule` (pure; C4): same incarnation and generation → accept at B = 2^31 and
      B = 2^32 − 1; d = 1 at B = 2^30 − 1 → accept, at B = 2^30 → raise; d = 2^63 at B = 2^32 −
      1 → raise without overflow; generation below the capture's → raise; another incarnation →
      raise; `began_in_recovery` false → no check at all.
    - `static_list_reused_on_huge_index` (C3/C4): `SET bitbm25.test_validity_blocks =
      '2147483648'`, 300 inserts, 50 queries. Builds rise by exactly 1, with reuse off and on.
    - `off_mode_reuses_across_moved` (§4.2): reuse off; 300 inserts; one query builds; then
      `test_exclusion_swap` (generation +1, endpoints unchanged); a query: builds +0, reference
      `ok`. Then reuse on, a query (`ok`), reuse off, a query: builds +0 and `ok`; reuse on again,
      `ok`. Positive control: one insert, and the next off-mode query builds +1. At revision 4's
      rule (rebuild on `Moved`), the second query builds +1, so this fails there.
    - `idle_reader_rebuilds`:
      - one query builds the cache;
      - `test_advance_generation(n)` with n computed from `meta.blocks` to land at the first
        expiring age, then a query: `expired` +1, builds +1, reference `ok`;
      - at n − 1: builds +0 beyond the incremental read.
    - `endpoint_cache_across_wrap`:
      - insert one row and `flush_all`, so the list is used and empty, with a real tail page;
      - `test_set_pending_ordinal(idx, 4294967293)`;
      - batches crossing four pages, each followed by `test_reference_check` `ok` on 20 queries;
      - then `flush_all`, more batches, `ok`.
    - `reference_check_detects_difference`: with the leave-one-out switch, the reference reports a
      difference.
    - `trace_logs_swaps` (measure): with `bitbm25.trace_swaps` on, a flush logs one swap line with
      `added` equal to the flush's segments and `generation` one above the previous line's.
      Positive control: off logs none.
    - `t/050` (d), **the captured descriptor** (C12; I10). Session A, with reuse off and then on,
      runs `SELECT bitbm25.test_reference_check(idx, q)`, which parks in its first build at
      `bitbm25-pending-before-decode`. Before that, the test captures
      `bitbm25.test_search_bits(idx, q, 1000)` as the pre-change answer.
      1. Session B inserts a row with a new jsonb path, publishing descriptor D+1, and commits.
      2. A wakes. Its build decodes under D, and `test_reference_check` returns `ok` followed by
         the captured view's own answer.
      3. That answer, produced by the parked capture itself, equals the pre-change capture: B's
         row was not in the captured view.
      4. Run for raw and analyzed records, and for the full build. Task 4 adds incremental and
         straddling builds.
      5. At W0's rule (current descriptor), raw records reach the builder with more fields than
         its schema, and the engine refuses them. So this fails at W0.

      The parallel claimant variant is a preservation test: W0's claimant already uses the
      leader's descriptor. Its positive control is the serial variant above.
  - Preservation:
    - `static_list_built_once`: 300 inserts, then 50 queries: builds rise by exactly 1, with reuse
      off and on. Positive control: one more insert, and builds rise by 1 again.
    - `scale_tests::pending_delta_*` still pass (Task 4 turns them around).
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests, `scale_tests` and the pending suites on 18 and 17, then
  `CHECK18` (t/009, t/050, t/055) → pass.
- [ ] **Step 5: Commit** `pg: exactness reference, positions with a fast path and a blocks-bounded window, one descriptor per build, measure feature`.

### Task 4 (engine + pg): Per-backend parts, the parallel claim contract, standby range checks

**Files:**
- Modify:
  - `src/lib.rs`: `Merge::finish` (R2), W0's no-scratch branch extracted unchanged
    (`Merge::prepare` and `PreparedMerge` are Task 9's);
  - `src/seg.rs`: `Segment::write_to`;
  - `tests/write_path.rs`;
  - `pg/src/view.rs`: `PendingPart`, `plan_ranges`, the parts cache, `View.pending`, `View.capture`,
    `PendingSource::Parts`, `open_entries`;
  - `pg/src/scan/exec/parallel.rs`:
    - `publish`, `start`, `part`, `all_parts` and the frame;
    - `Shared.pending_capture`;
    - the DSM counters (39–72, 184–199, 468–494);
  - `pg/src/scan/exec.rs`: the `HostCounters` fields, and EXPLAIN ANALYZE's "Pending Prepared",
    "Pending Built", "Pending Claims", "Pending Bytes", "Pending Peak", "Pending Rewritten" and
    "Pending Accounting". The expected outputs that list host counters are updated, each ledgered;
  - `pg/src/measure.rs`: `measure_pending_peaks` (one row per participant, R25), and its
    `internal.md` entry;
  - `pg/src/scan/exec/parallel.rs`'s `part_search` (514–524): pending accounting for every
    i ≥ entries, not only `i == parts.len()`;
  - `pg/src/testing.rs`: `test_pending_parts`, `test_exclusion_swap`, `test_hold_worker_report`,
    and the GUCs `bitbm25.test_pause_worker` and `bitbm25.test_pending_target_block`;
  - `pg/src/view.rs` and `pending.rs`: the point `bitbm25-pending-before-page`, run before a
    pending page is read when that block equals `bitbm25.test_pending_target_block` and the
    process is the one `bitbm25.test_pause_worker` names (0 = any; n = parallel worker n);
  - `pg/src/write_path_tests.rs`, `pg/src/parallel_tests.rs`;
  - `pg/README.md`: the `bitbm25.enable_pending_reuse` row (line 464).
- Create `pg/t/053_pending_parts.pl`. Add to `pg/t/050_pending_records.pl` (e) and (f).
- Turn around: `scale_tests::pending_delta_equals_fresh`, `pending_delta_across_flush` and
  `pending_reuse_off` (base-plus-delta counters), replaced by the tests below.

**Interfaces:** the contract's `view.rs` and `HostCounters` blocks, plus:
```rust
fn test_pending_parts(index: pg_sys::Oid) -> TableIterator<'static, (name!(rows, i64), name!(cached_len, i64), name!(actual_len, i64))>;
fn test_exclusion_swap(index: pg_sys::Oid, chain_id: i64, ids: Vec<i64>); // ReplaceExclusions alone: no flush, endpoints unchanged
/// Workers wait on a condition variable in DSM before reporting their counters until released
/// (`test_hold_worker_report(false)`), so the leader's LIMIT finishes first: the deterministic
/// incomplete-accounting case (C2).
fn test_hold_worker_report(hold: bool);
// parallel.rs: pending_kind 0 none; 1 parts: u32 count, per part from (10 bytes), to (10), u64 rows, u64 len, bytes;
// 2 entries: one search claim at index = entries.len(), one logical segment built from the leader's [head, tail)
```
How the parts are kept (reuse on):
1. **Validity.** `cache_validity` (R16); `Expired` drops every part.
2. **Ranges.** `plan_ranges` names the parts to drop and keep and the ranges to read (R20). Each
   range is read under the view's captured descriptor, accepted (`accept_range` during recovery),
   and built into one part: analyzed records through `add_analyzed`, raw ones through `add_row`.
   Its rows and serialized length are recorded.
3. **Compaction** (R20). While `merge_plan` over the parts' row counts names a run, the run is
   merged by `Merge::in_schema(captured schema, ..).finish()`, with its rows and length recorded.
   `pending_rewritten` adds the run's rows, and `pending_peak` the live bytes during the merge.
4. **A generation bump alone** keeps every part, within R16.

Off: Task 3's endpoint cache.

The parallel contract (C2):
1. **Preparation.** The leader opens its full view first, building its parts as needed
   (`pending_prepared`).
2. **Shipping.** When parts are needed (`!matcher || rescores`), the leader frames its parts from
   their cached lengths, 4 + Σ (36 + len), and compares that with `parallel_pending_bytes` before
   any DSA allocation.
   - At or under the cap: kind 1, parts serialized oldest first, `nparts = entries + count`.
   - Over it: kind 2, `nparts = entries + 1`, with the leader's `Capture` in
     `Shared.pending_capture`.
3. **Claims.** `Parallel::part(i)`: i < entries → the entry's part; kind 1 → pending part
   i − entries; kind 2 → only i = entries. `pending_claims` counts claims with i ≥ entries.
4. **Kind 2's one logical segment.** Every participant that needs the pending rows (the claimant
   of i = entries, and every rescoring participant through `all_parts`, the leader included) builds
   the same single segment from the leader's [head, tail) under the leader's descriptor and
   capture, at most once (`pending_built`). It applies `accept_range` during recovery.
5. **Order.** Workers check that the frame's positions run contiguously from the leader's head to
   its tail, and raise an internal error otherwise.
6. **Accounting.**
   - Counts are summed through `Shared.counters`; `pending_peak` combines by `fetch_max`.
   - A rescan adds counts and keeps the max of peaks.
   - When a LIMIT stops the leader before every worker reports, W0's rule discards the workers'
     sums (parallel.rs:468–494). EXPLAIN then prints "Pending Accounting: incomplete", and tests
     and the gate treat that observation as invalid.

- [ ] **Step 1: Write the failing tests.**
  - Engine, RED:
    - `merge_finish_equals_write_to`: `Merge::finish` then `Segment::write_to` gives W0's
      `Merge::write_to` bytes.
    - `segment_write_to_equals_builder`.
  - pg, reuse on, RED:
    - `plan_ranges_cases` (pure). Each asserts keep, drop and read:
      - `Same` with new rows → keep all, read [newest end, tail);
      - `Same` with no new rows → read nothing;
      - `Moved` with the head inside the first of [a, b) and [b, c) → drop it, keep [b, c), read
        [h, b) and [c, tail);
      - `Moved` with every part before the head → exactly [head, tail);
      - `Expired` → exactly [head, tail);
      - all of this across the ordinal wrap.
    - `pending_parts_reference_exact`: eight batches of 50, each followed by
      `test_reference_check` `ok` on 20 queries.
      - `test_pending_parts` rows read [50], [100], [100, 50], [200], [200, 50], [200, 100],
        [200, 100, 50], [400].
      - Every cached length equals the actual length.
      - Rows added rise by exactly 50 per batch.
    - `parts_descending_batches`: batches of 180, 179, …, 1 (16,290 rows; 64 MB threshold). The
      part count never exceeds 15, and every 20th batch is reference-exact.
    - `parts_irregular_batches`: seeded random batch sizes 1–500. The bound holds and the answers
      are reference-exact.
    - `parts_survive_generation_bump` (I10): between batches, `bitbm25.test_republish` and
      `test_exclusion_swap` on a flushed segment (pending endpoints unchanged, asserted). Neither
      raises part builds nor rows added, and the answers are exact.
    - `parts_across_ordinal_wrap`, `parts_idle_reader_expire`, `parts_over_toggled_records`,
      `parts_with_new_jsonb_paths`: reference-exact, with the expiry counted once.
  - pg, preservation: `reuse_off_endpoint_cache`. Positive control: reuse on adds parts.
  - `parallel_tests.rs` (C2), RED. Every test:
    - sets `bitbm25.max_parallel_workers = 2`, `max_parallel_workers_per_gather = 2`,
      `bitbm25.parallel_min_matches = 0`, `parallel_setup_cost = 0`, `parallel_tuple_cost = 0`;
    - seeds at least three flushed segments, so `est.segments − 1 > 0`;
    - asserts from `EXPLAIN (ANALYZE, FORMAT JSON)` the case's expected topology: a Gather or a
      Gather Merge (ordered plans may use either) over the bitbm25 scan node, Workers Launched ≥ 1,
      "Pending Accounting: complete", and the expected "Pending Claims";
    - gives each batch its own vocabulary, so a part searched twice or missed changes the answer;
    - uses the text operator `==>` (sql.rs:13–26).

    The cases:
    - `parallel_parts_disjoint_terms`: ordered (top 10, k ≥ all matches) and unordered scans are
      reference-exact. Kind 1: "Pending Built" = 0 beside "Pending Prepared" ≥ 0, and "Pending
      Claims" = the number of shipped parts (every i ≥ entries counted once, through
      `part_search`).
    - `parallel_parts_duplicate_sensitive_count`:
      `SELECT count(*) FROM (SELECT id FROM t WHERE body ==> 'x' OFFSET 0) s`. The plan has no
      `bitbm25 count` node (asserted), and the count equals the reference.
    - `parallel_parts_rescoring`: exact to the bit, kind 1 and kind 2.
    - `parallel_matcher_without_rescoring`: exact; "Pending Claims" = 0 and "Pending Built" = 0,
      since this path searches heap batches and opens no pending part (parallel.rs:363–398). It
      asserts no shipping kind.
    - `parallel_empty_list`: no pending rows → kind 0, "Pending Claims" = 0, exact.
    - `parallel_parts_rescan`: a nested-loop rescan. Counts add across executions, "Pending Peak"
      equals the largest single execution's (measured apart), and the answer is exact.
    - `parallel_aggregate_rescan`: an aggregate reader's rescan, separately, with the same checks.
    - `parallel_rescoring_across_cap`, with `parallel_leader_participation` on and off:
      - at a cap of the framed size − 1 (kind 2), "Pending Built" ≤ participants, exact;
      - at the framed size (kind 1), "Pending Built" = 0, exact.
    - `parallel_limit_incomplete`: with `test_hold_worker_report(true)`, a LIMIT 1 finishes
      before any worker reports and prints "Pending Accounting: incomplete"; the hold is released
      after. Positive control: without the hold and without LIMIT, "complete".
    - `parallel_parts_across_wrap`.
    - Preservation: `parallel_pending_from_entries` (cap 0).
  - `t/053_pending_parts.pl` (I10), **the real straddle**:
    1. Batch 1a (100 rows) is written under D. A session then inserts a row with jsonb path P and
       commits, publishing D+1, before anything parks.
    2. Session A's flush parks at `bitbm25-flush-after-write`, holding the structure lock; its
       range ends after batch 1a and that row (captured).
    3. Session B appends batch 1b (100 rows, using P without extending). It needs no structure
       lock, which is asserted from `pg_locks`.
    4. Reader R, reuse on, queries: one part P1 spanning 1a and 1b.
    5. B appends batch 2 (50 rows). R queries: a second, separately cached part P2 = batch 2
       (`test_pending_parts` shows [201, 50]).
    6. A wakes, and the flush publishes; the new head lies inside P1.
    7. R queries again: P1 is straddled and dropped, its remainder (batch 1b) rebuilt, P2 kept.
       `test_pending_parts` shows [100, 50] with P2's cached length and rows unchanged; the
       measure counters show one part build of exactly 100 rows and no compaction (100 > 50).
    8. B appends batch 3 (300 rows). R queries: `compactions` +1 and `rows_rewritten` equals the
       merged run's rows.

    `test_reference_check` is `ok` after every query.

    Repeat with mixed record kinds, covered values (`twin_tables`), and a partitioned index
    (`partition_by = 'grp'`). Then Task 3's t/050 (d) schedule runs with R building incrementally
    and straddling.
  - `t/050` (e), **mixed versions** (C4; skip without `BITBM25_PREV_INSTALL`):
    1. a W0 primary, and a new-binary standby made by `pg_basebackup`;
    2. the primary inserts, flushes and inserts again many times;
    3. on the standby, a reuse-on session queries after each catch-up;
    4. with writes paused and replay caught up, the standby's `(id, float4send(score))` for 20
       queries equals the primary's.
  - `t/050` (f), **the in-progress standby check** (C4; parent ruling (b)). On a standby with
    `hot_standby_feedback = off`, over a list of at least three pending pages:
    1. Block X is the list's second page (from `test_page_accounting`). Reader R sets
       `bitbm25.test_pending_target_block = X` and parks at `bitbm25-pending-before-page`, after
       reading the first page and before reading X; its capture has `began_in_recovery`.
    2. On the primary: `flush_all`, two VACUUMs with `pg_current_xact_id()` between them (the
       list's pages retire and recycle; X is in the free list, asserted). Then
       `test_set_pending_ordinal(idx, o_X − 1)` on the empty list, where o_X is X's captured
       ordinal, and inserts until a new page is allocated. The insert whose append crosses a page
       boundary takes a free page; the test repeats single-page appends until
       `test_page_accounting` shows X as the pending tail with ordinal o_X and new records (the
       retained tail is filled first, so the first insert alone doesn't allocate).
    3. `test_advance_generation(idx, n)` with n = ⌈2^32 / B⌉, the flushes 2^32 appended pages
       would imply, so the state matches a real history.
    4. Replay catches up. R wakes, reads X (now the replacement), and gets 40001
       (`replica-page-reused`); its retry is exact.
    5. Negative control: the same with `SET bitbm25.test_skip_completion_check = on` in R. R's
       answer equals neither its original capture's answer (taken before step 2 by
       `test_reference_check` in a second standby session that didn't park) nor raises, and
       `measure_pending_counters` shows R's build added rows that only the replacement page
       holds (the new records' ids are in R's answer), which proves R copied the replacement
       bytes.
    6. **Promotion variant:** as above, but the standby is promoted while R is parked, before it
       wakes. R's read began in recovery, so the check still runs: 40001.
    7. **Kind-2 variant** (I6): `parallel_leader_participation = off`, one worker, cap 0, and
       `bitbm25.test_pause_worker = 1`, set after the leader's DSM publication (the test waits on
       the existing `bitbm25-parallel-after-dsm` point first, then arms
       `bitbm25-pending-before-page` for worker 1 and block X, then wakes the DSM point). The
       parked process is checked by pid in `pg_stat_activity` (`backend_type = 'parallel
       worker'`). Same outcome, and its control shows the worker read the replacement page.
    8. **Fresh large-index reader:** with `test_validity_blocks = '4294967295'` and no writes, a
       new standby session's query is exact with no retry (same generation accepted at any size).
    9. **Inside-window control:** no recycling, no ordinal rewrite, and `test_advance_generation`
       by an n with (n + 1) × B < 2^31. R wakes and its answer is exact, with no retry.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suite, the new tests, `scale_tests` and `parallel_tests` on 18 and
  17, then `CHECK18` (t/009, t/040, t/050, t/053) → pass.
- [ ] **Step 5: Commit** `pg: per-backend pending parts, the parallel claim contract with complete accounting, standby range checks`.

### Task 5 (open-search-bench + gate scripts + W0m): Measurements for both gates

**Files:**
- `piece-wp-w0m` (bitbm25, from `3896a05`): `pg/Cargo.toml` (`measure = []`), `pg/src/measure.rs`
  with W0's subset, `pg/src/lib.rs` (`mod measure`), and the producer call sites the subset
  needs: `count.rs` (PASSES is W0's; CORRECTIONS added at count.rs:588–608), `view.rs`'s
  `build_pending` (builds, build_us), and the structure-lock waits and flush durations at
  `pending.rs:151–165` and `descriptor.rs:892–899` (W0's blocking `LockPage`, timed).
- **The observer matrix** (I18), in `bench/tuples.py` as `OBSERVERS`, read by `writes.py`, which
  calls only what the side has:

  | Observer | head release | head measure | W0 release | W0m |
  |---|---|---|---|---|
  | `backend_flushes`, `backend_merges`, `segment_count` | yes | yes | flushes only | flushes only |
  | `measure_count_passes`, `measure_count_corrections` | — | yes | — | yes |
  | `measure_pending_counters` | — | yes | — | builds, build_us; others NULL |
  | `measure_heap_scope` | — | yes | — | yes |
  | `measure_pending_peaks` | — | yes | — | — (single peak from `measure_heap_scope`) |
  | `measure_page_accounting`, `measure_manifest_state` | — | yes | — | yes |
  | `measure_waits`, `measure_scratch_peak`, `measure_hold_structure_lock` | — | yes | — | yes (scratch 0) |
  | `trace_swaps` | — | yes | — | — |

  Task 5 Step 4's smoke calls every cell marked yes on its installation and checks that every
  "—" is absent there.
- open-search-bench `wp-bench`:
  - Modify `bench/writes.py`, `tests/test_writes.py`.
  - Create `bench/writepath.py`, `bench/writepath_rows.py`, `bench/analyzers.py`,
    `bench/footprint.py`, `bench/walattr.py`, `bench/tuples.py`, `tests/test_writepath.py`.
- Create `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}`, copied from
  `gate-esd/` with this plan's ports, paths, builds and the shipped analysis features.

**Interfaces:**
```python
# bench/tuples.py
@dataclass(frozen=True)
class Tuple: analyzed: bool; reuse: bool; merge: bool; threshold_mb: float
ALL: list[Tuple]                      # R17's 18
ORDER: list[Tuple]                    # R17's ordered set: deduplicated, each tuple once (asserted)
TAU: dict[str, float] = {"I": 0.005, "B": 0.01, "F": 0.02, "G": 0.03}     # R28, predeclared
SAMPLES: dict[str, tuple[int, int]] = {"I": (5, 10), "F": (5, 10), "G": (4, 8)}  # n1 -> n2; B and C follow their run
@dataclass(frozen=True)
class Row:
    name: str; cls: str; lower_is_better: bool; kind: str   # "limit" | "rate" | "zero" | "cost"
    limit: float | None                                     # the spec's L; None = n/c (L = 1)
    applies: Callable[[Tuple], bool]; exposure: str; statistic: str; baseline: str
    invalid: Callable[[dict], str | None]                   # the run's invalid-run reason, or None
ROWS: list[Row]                                             # R28's table, executable
OBSERVERS: dict[str, set[str]]                              # binary kind -> observers it has (Task 5 matrix)
def q(base: float, head: float, lower_is_better: bool) -> float: ...       # R28's orientation and zeros
def calibrate(cls: str, qs: list[float]) -> str: ...                       # "valid" | "invalid" (max |q-1| > TAU[cls])
def verdict(row: Row, pairs: list[tuple[float, float]]) -> str: ...       # "pass" | "fail" | "inconclusive" | "invalid"
def cost(row: Row, pairs: list[tuple[float, float]]) -> str: ...          # "no cost" | "cost" | "inconclusive" | "invalid"
def false_pass_bound(n1: int, n2: int) -> float: ...                       # 2**-n1 + (n2 + 1) * 2**-n2
@dataclass(frozen=True)
class Key: binary: str; tuple_: Tuple; role: str            # role: "preservation" | "control" | "candidate" | "neighbour"
@dataclass(frozen=True)
class Exception_: tuple_: Tuple; row: str; binary: str; verdict: str; decision: str   # R17's owner record
def eligible(results: dict[Key, dict[str, str]], key: Key) -> bool: ...
def cost_free(results: dict[Key, dict[str, str]], key: Key, exceptions: list[Exception_]) -> bool: ...
def choose(results: dict[Key, dict[str, str]], g2: dict[Tuple, bool], binary: str,
           exceptions: list[Exception_]) -> Choice: ...   # R17 steps 1-3 with R10; may return NeedJudging(tuples)
def confirmation_set(choice: Choice, results: dict[Key, dict[str, str]], binary: str) -> list[Key]: ...
    # the default and searches column (candidate), K0 and K0r (preservation), every higher-priority
    # alternative the choice depends on (candidate), the neighbours
# bench/walattr.py
def phase_bounds(conn) -> str: ...    # pg_current_wal_insert_lsn() (a record boundary)
def drain(conn, end: str, timeout_s: int = 60) -> None: ...   # waits until pg_current_wal_flush_lsn() >= end
def index_wal(dsn: str, start: str, end: str, relfilenode: int, db: int, spc: int) -> WalAttr:
    """One pg_get_wal_block_info(start, end, false) scan, aggregated in SQL: Σ record_length over DISTINCT
    start_lsn of rows naming the index with resource_manager XLOG or Generic; Generic-only beside it; all-rmgr
    Σ record_length from pg_get_wal_records_info(start, end); generated bytes end − start (framing and padding
    included), reported apart."""
# bench/writes.py
@dataclass
class Mix: top10: int = 8; counts: int = 0; aggs: int = 0; parallel_top10: int = 0
def run(dsn: str, *, work_rows: int = 960_000, max_seconds: int = 900, writers: int = 8, rate: int = 200,
        mix: Mix = Mix(), rows: int = 500_000, batch: int = 10, churn: float = 0.1, seed: int = 0,
        table: str = "writes_docs", index_options: str | None = ", tokenizer = 'whitespace'", tuple_: Tuple | None = None,
        partition_by: str | None = None, standby_dsn: str | None = None, standby_readers: int = 0,
        server_log: str | None = None, build: str = "release") -> dict: ...   # build: "release" | "measure"
def accounting(trace_lines: list[str], samples: list[Sample]) -> list[Operation]: ...   # R18: identity, op anchors, reconciliation
def autovacuum_runs(log_text: str, table: str) -> list[AutovacuumRun]
# bench/footprint.py
def footprint(pid: int) -> tuple[int, int]:   # (ri_phys_footprint, ri_lifetime_max_phys_footprint), proc_pid_rusage V4
def cpu_ns(pid: int) -> int
# bench/analyzers.py (I17)
@dataclass(frozen=True)
class Analyzer: name: str; inventory_form: str; sql_options: str; effective_form: str; corpus: str
SHIPPED: list[Analyzer]
# bench/writepath.py  (CLI: python -m bench.writepath insert|update|upsert|firstuse|sparse|copy|build|static|policy|vacuum|widevacuum|waits|outcomes|neighbours|concurrent|disk --dsn .. --out .. [--smoke])
```
**What `writes.py` records:**
- **Per transaction** (C6), read after its commit, outside the timed window:
  - scheduled start, actual start, commit;
  - service ms and lateness ms;
  - the deltas of `backend_flushes()` and, where it exists, every `backend_merges()` column (W0
    lacks it: `None`);
  - in measure runs, the deltas of `measure_waits()` on both sides (R29): a transaction with
    `waits > 0` is a waiting insert, with its wait time exact on either binary.
- **Equal work:** each writer stops after its share of `work_rows`, and readers stop with them. A
  run that reaches `max_seconds` first is incomplete.
- **Every second**, the sampler records, opening no segment (R18):
  - `segment_count()` (both sides) and, in head measure runs, `measure_manifest_state`;
  - `pg_relation_size`;
  - the cache and scratch directories' bytes, from the filesystem (a cross-check only; the disk
    row uses the instrumented high-water, `measure_scratch_peak`);
  - `vacuum_count + autovacuum_count`;
  - with a standby, `replay_lag` and replay LSN.
- **Rates** (R28): each count row's exposure is recorded with it (statements per class, rows,
  attempts, standby query seconds, autovacuum runs).
- **WAL** (I16):
  - `start = phase_bounds()` before the writers start;
  - `end = phase_bounds()` after they stop, then `drain(end)`;
  - after the run, one `index_wal(start, end)`;
  - the run is invalid if `pg_walfile_name(start)`'s file is gone (`pg_ls_waldir()`), with
    `wal_keep_size = 8GB`.
- **Debt**, captured before any manual cleanup:
  - segments above the after-build count (`segment_count()`), and pending bytes (`index_info`,
    read once after the run, outside the measured window);
  - autovacuum runs completed and cancelled, and total seconds, from the log;
  - in measure runs, retired and in-flight pages from `measure_page_accounting`.

  Then a manual `VACUUM`, and the size after it.
- **Readers:**
  - each reader's `cpu_ns` at connect, after warm-up, and at the end;
  - R25's release row: per pair, a fresh backend per reader class reads its lifetime footprint
    peak once at its end;
  - count readers follow R24's contract (measure runs);
  - in measure runs, every 20th query of every reader class runs through `measure_pending_peaks`
    (per participant), and each reader brackets each query with `measure_heap_scope` for the
    retained-memory check (R25);
  - a 1-in-20 sample of `EXPLAIN (ANALYZE, FORMAT JSON)`, on a separate connection, for the pending
    counters and accounting completeness.
- **Parallel top-10 readers** set Task 4's parallel controls. A sample showing neither Gather nor
  Gather Merge, no launched worker, or incomplete accounting is invalid, and more than 10% invalid
  makes the run invalid.
- **Planning:** `pg_stat_statements.track_planning = on`.
- **Swap trace** (measure runs, head): `bitbm25.trace_swaps = on` in `postgresql.conf`.
  `accounting()` checks R18's completeness and fails the run on a gap.

**`summarize`** computes every row of `ROWS` that applies to the run's tuple, each with its
exposure and invalid-run check; a row that applies and has no valid observation is reported
missing (R28).

**`writepath.py`** (I17, I19, I23):
- **`insert`, `update`, `upsert`** (no-flush isolation of the per-row cost; the threshold policy's
  effect is `policy`'s row, R28):
  - one psycopg connection per run, prepared statements, `t(id bigint PRIMARY KEY, body text)`
    recreated per run;
  - UPDATE and upsert seed 2,200 rows first, ids 1–2,200;
  - 200 warm-up statements on that connection: ids from 10,000,001 for INSERT, ids 2,001–2,200 for
    UPDATE and upsert;
  - `backend_flushes()` is read before warm-up, after warm-up, and after the timed statements.
    Both deltas must be 0, or the run is invalid;
  - 2,000 timed statements (ids 1–2,000 for UPDATE and upsert, each asserting one affected row
    from the status), each timed with `perf_counter_ns`;
  - p50 per run; runs in interleaved pairs per R28 (class F, n₁ = 5, n₂ = 10);
  - the FTS reference: a `tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED`
    column with a GIN index.
- **`firstuse`** (R27): 20 new connections. Each asserts a distinct `pg_backend_pid()` and that
  `backend_flushes()` is 0, times its first INSERT (any dictionary load included), and disconnects.
  It reports the median and the max.
- **`sparse`**: single-row INSERT and read p50 on a jsonb index whose descriptor holds 10, 100, 500
  and 1,000 paths. The reads run over pending records written at 10 paths and read at 1,000.
- **Analyzers** (I17): `SHIPPED` gives, per analyzer:
  - `inventory_form`, the bare form from `every_tokenizer()`, e.g. `whitespace`;
  - `sql_options`, e.g. `tokenizer = 'whitespace'`;
  - `effective_form`, what `index_info` reports for that SQL index, e.g. `whitespace case=fold
    accents=fold maxtoken=256` (options.rs:362–377).

  Rows come from `writepath_rows.py`: English, source code, and zh/ja/ko for the CJK analyzers.
- **`copy`:** COPY of 200k rows into a 500k-row index, then the segment count right after it, and
  the seconds autovacuum takes to bring the count back to its after-VACUUM level.
- **`build`:** CREATE INDEX and REINDEX wall clock, two rows.
- **`static`** (same logical list; I23):
  - both sides use `max_mutable_segment_size = 64MB` and `backend_flushes()` deltas of 0 (a flush
    makes the run invalid);
  - the same rows in the same order (one seeded generator, 3 MB of raw text) are inserted by one
    writer in the same transactions, so the captured row boundaries match; the run asserts equal
    `pending.rows` and equal (id, order) lists from `test_pending_bodies`' ids. `pending.bytes`
    differs between record kinds and is reported apart, never compared;
  - warm readers have read during the writes and keep their parts; fresh readers are new
    backends;
  - 8 readers × 1,000 queries each way: per-query p50, QPS, and the first query's time.
- **`policy`** (cost rows, R27): the tuple's own threshold T against W0's 4 MB. Rows are sized to
  at least T / 14,000 bytes, so the list reaches 0.9 × T before 16,384 rows (W0's row trigger,
  pending.rs:151); the run asserts the achieved `pending.bytes` ≥ 0.9 × T and `pending.rows` <
  16,384 on each side before reading, and then measures single-row INSERT, UPDATE and upsert p50
  and p99 with flushes allowed, and the static reads.
- **`vacuum`:** during a write phase, 20 manual `VACUUM`s, 10 `CREATE INDEX CONCURRENTLY` and 10
  `REINDEX INDEX CONCURRENTLY`.
  - Each runs in a session that reads its own `merge_lock_wait_ms` delta.
  - Each kind reports wall clock and wait p50 and p99. W0's waits are 0 by construction.
- **`widevacuum`** (I23): a jsonb index grown to 500 paths, 20 flushed segments, 30% deleted. It
  reports `VACUUM` time, segments and exclusions left, then the read p50 after.
- **`waits`** (R29; measure pair): a matched contention schedule. A holder session takes the
  structure lock (`bitbm25.measure_hold_structure_lock(index, ms)`, a read-only measure helper
  that only holds the lock) for durations from one seeded list (1–50 ms), at seeded times; 4
  writers past 4× the threshold, and inserts bringing new jsonb paths. Both sides see the same
  schedule. Reports waiting inserts' completion p99 and max from `measure_waits`, and their count
  (which must be within 10% between sides, or the run is invalid).
- **`outcomes`** (I23; m on): deliberately reaches each reachable outcome: `merged` (ordinary);
  `no_run` (one segment); `deferred_planning` (200 candidates each over the budget);
  `skipped_busy` (a second session holding the merge lock through a parked VACUUM);
  `output_over_cap` (a run whose output exceeds a small cap); `interrupted` (`statement_timeout`
  inside assembly). Each statement is timed client-side; `backend_merges()` is read after the
  statement, in a new transaction when it aborted (the counters are process-local atomics that
  survive the abort). An outcome the schedule must reach and didn't is missing data, not zero;
  `refused` and `errored` are rate rows expected at zero.
- **`neighbours`** (R17): the neighbour configurations, each on the neighbour rows, against W0
  under the same overrides.
- **`concurrent`:** 8 writers, each on its own table and index with the tuple's options. Each
  writer's footprint delta and peak, and their sum.
- **`disk`:** peak scratch and cache bytes during a write run with merges, from
  `measure_scratch_peak` (every file's growth counted where it is written) plus the cache files'
  sizes at install; the 1 s filesystem sample is kept as a cross-check. Cache bytes after the
  final VACUUM. Then 20 merges cancelled at random points (`statement_timeout`), after which no
  scratch file and no unpublished cache file may remain (zero row).

**Gate scripts:**
- `setup.sh`:
  - `install base|head <rev>`: release builds from `gate-wp/src/pg` on the release Postgres;
  - `install base-m <piece-wp-w0m rev>|head-m <rev>`: measure builds, the same plus `measure`;
  - `install prev`: Task 2's `pgrx-prev`;
  - `data` sets up A10 on 29707.
- `gate.sh`:
  - `judged` runs the A10 instruction gate;
  - `build create` and `build reindex` each run `backend_ab.py` with their own workload, two rows;
  - every `backend_ab.py` call sets `PGDATABASE=gate`, the database it uses (backend_ab.py:20).
- `writes.sh`:
  - a fresh initdb on 29708, with gate-esd's settings plus `log_autovacuum_min_duration = 0`,
    `shared_preload_libraries = 'pg_stat_statements'`, `pg_stat_statements.track_planning = on`,
    `wal_keep_size = 8GB`, and (measure) `bitbm25.trace_swaps = on`;
  - `fsync` as an argument; `--standby`; `--partitioned` (`partition_by` on a declared covered
    `grp int`, 8 ranges); `--optionless` (confirmation only); `--tuple a,r,m,t`;
    `--build release|measure`.
- `writepath.sh` uses port 29706.
- **Smoke:** every script and subcommand accepts `--smoke`, each defined:
  - `writes.sh`: 20,000 rows, `work_rows` 20,000, 2 writers, 2 readers, a 60 s cap;
  - `writepath.sh insert|update|upsert`: 1 run × 200 rows × 2 analyzers;
  - `firstuse`: 2 backends × 2 analyzers;
  - `sparse`: 10 and 100 paths;
  - `copy`: 20k into 20k; `build`: 20k rows;
  - `static` and `policy`: a 200 kB list, 2 readers × 20 queries;
  - `vacuum`, `widevacuum`, `waits`, `outcomes`, `neighbours`, `concurrent`, `disk`: 2 writers
    for 30 s, 2 operations;
  - `gate.sh judged --smoke` and `build --smoke`: one pair.

- [ ] **Step 1: Write the failing tests** (no server). All RED:
  - `test_writes.py`:
    - `test_writes_verdicts`: synthetic per-transaction records give, as computed by hand,
      achieved, backlog, incomplete, lateness, at-flush and at-merge p99, the per-outcome p99s,
      waiting inserts, `g1_ratio`, `g2_p99_ms` and `peak_size_abs`.
    - `test_equal_work_stop`.
    - `test_accounting_identity` (R18): trace lines for three maintenance operations (one with
      two bulk deletes, one with none, one ordinary) give the hand-computed terms, and samples at
      generations between anchors reconcile. Each of these fails the check
      (`trace_gaps_detected`):
      - a missing exclusion line (zero delta), found by the generation gap;
      - a missing addition together with a missing removal of the same size, found by the gap;
      - an operation's `start` removed; its `end` removed; all of one operation's lines removed;
      - a sample whose count disagrees with the replayed trace.
    - `test_autovacuum_runs`, `test_standby_validity`.
    - `test_waiting_inserts`: `measure_waits` deltas mark exactly the transactions that waited.
    - `test_observer_matrix`: `writes.py` in measure mode against a stub connection for each binary
      kind calls only `OBSERVERS[kind]`.
  - `test_writepath.py`:
    - `test_inventory_matches_engine`: `SHIPPED`'s `inventory_form`s equal
      `bitbm25/tests/analysis.rs::every_tokenizer()`, read from the file.
    - `test_sql_options_translate`: each `sql_options` parses under `pg/src/options.rs:83–116`'s
      option names, read from the file.
    - `test_rows_deterministic`; `test_smoke_args`.
    - `test_walattr_counts_records_once`: synthetic block-info rows (one record touching two index
      blocks, one heap record, one index FPI) give the hand-computed bytes.
    - `test_walattr_single_scan`: `index_wal` issues exactly one block-info scan from start to end.
      A synthetic record straddling a mid-phase position is counted, where two half-scans would
      lose it.
    - `test_verdict_rules` (R28):
      - **Codex's example:** `calibrate("F", [1.00, 1.01, 0.99, 1.02, 1.40])` → invalid, and no
        verdict is issued from it; a candidate at 1.20 × 5 pairs → `cost` "cost" and an n/c
        `verdict` "fail";
      - 0.99, 1.40, 1.40, 1.40, 1.40 against a 1.5 ceiling → pass, and cost;
      - throughput 0.96 → q = 1.0417;
      - zeros: both zero → 1; lower-is-better base 0, head 2 → ∞, base 2, head 0 → 0;
        higher-is-better base 0, head 2 → 0 (improvement), base 2, head 0 → ∞;
      - q = L exactly → pass; an autovacuum row at U = 1.03 passes at τ = 0.03 and at 1.031 is
        inconclusive;
      - median under the limit but U over it at n₁ → inconclusive → n₂, and still → ineligible
        and "cost";
      - `false_pass_bound(5, 10)` ≤ 0.042 and `false_pass_bound(4, 8)` ≤ 0.098;
      - a rate row with equal events and half the exposure → fail; zero against zero → pass;
      - a missing observation → `invalid`, never `pass`.
    - `test_tuples_choose` (R17): synthetic results give the expected outcome for each case:
      - `ORDER` has 18 distinct tuples, K0r once (in the (off, off, on) set at 4 MB);
      - K0 or K0r not cost-free as `preservation` → blocked; a K0 `preservation` result never
        counts as a `candidate` result;
      - the first eligible tuple carrying a cost → the searches column and the default differ;
      - **a confirmation that turns the default from cost-free into eligible-with-cost** → a
        fallback, re-chosen;
      - **a higher-priority threshold that was not cost-free on the earlier binary and is now**
        → `confirmation_set` includes it and the choice changes to it;
      - a fallback needing a tuple without a result on the final binary → `NeedJudging`;
      - thresholds 8 (cost-free, misses G2), 4 (cost-free, meets G2) → 4; none meets G2 → 4 when
        cost-free, else the largest cost-free;
      - a missing row → not eligible;
      - a screened-out merge-off control still demanded for its merge-on tuple's WAL row;
      - a merge-on tuple within 1.5× its control but over 1.10× W0 → eligible, never the default
        without an exception record (R26);
      - an exception record for (tuple, row) makes that tuple cost-free on that row only; a
        second costly row still blocks it;
      - only the default is run optionless in `confirmation_set`;
      - a neighbour with a cost → fallback.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_writes.py tests/test_writepath.py` → fails.
- [ ] **Step 3: Implement**, including the gate scripts and the `piece-wp-w0m` commit (`measure: W0's
  read-only observers for paired measurement`).
- [ ] **Step 4: Run** → pass. Then, on the parent's go only:
  - every script's `--smoke` against the release and measure installs of W0 and head, including
    the observer matrix (every "yes" called, every "—" absent) and a check that a sampler pass
    leaves `cache_bytes()` unchanged;
  - **A/A calibration** (R28): per row class, 5 W0-against-W0 pairs (4 for class G); every
    class's ε and its validity against τ written to the ledger. An invalid class stops judging
    until it is investigated and recalibrated;
  - **analyzer forms:** one index per `SHIPPED` analyzer; `index_info`'s field-0 analyzer form must
    equal `effective_form`;
  - **WAL boundary check** (I16): on the smoke server, a COPY that flushes segments (asserted:
    `segments.count` rose) and an overflow insert; `index_wal` reports non-zero XLOG and Generic
    bytes. Then pick an index XLOG FPI record R from `pg_get_wal_records_info` and a position B
    strictly inside it:
    - two scans [start, B] and [B, end] miss R;
    - `index_wal(start, end)` counts R;
    - it equals a direct continuous `pg_get_wal_block_info` sum.

  Ledger all four.
- [ ] **Step 5: Commit** (open-search-bench) `bench: write-path measurements (verdict rules, tuples, equal work, single-scan index WAL, reader memory, analyzers, waits, disk)`.

### Task 6 (engine): G4, cut `analyze_row`'s cost

**Files:** Modify `src/analyzed.rs`, `src/analyzer.rs` (only for borrowing token bytes),
`tests/write_path.rs`, and open-search-bench `bench/reports/write-path.md` (a G4 section).

- [ ] **Step 1: Ask the parent before measuring.**
- [ ] **Step 2: Baseline.** Install head release builds into `gate-wp/pg-head`.
  - **Instructions per single-row INSERT** through `bitbm25/bench/det/backend_ab.py` (I19):
    - two data directories from that install: `gate-wp/data-g4-off` (port 29710) and `data-g4-on`
      (29711), each with a database `gate`;
    - each side is selected by `ALTER DATABASE gate SET wp.analyzed = 'off'` or `'on'`, and runs
      with `PGDATABASE=gate`;
    - **the expected side comes from the driver, not the database** (I19): `gate.sh g4` generates
      two workload files per analyzer, `g4_<analyzer>_off.sql` and `_on.sql`, each with its side
      as a literal, and passes the off file with the off data directory and the on file with the
      on one. Each file raises an SQL error on any wrong state (`backend_ab.py` hides output under
      `\o /dev/null`, so only an error is seen):
      - `DROP TABLE IF EXISTS t; CREATE TABLE t (id bigint PRIMARY KEY, body text)`;
      - `CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (<sql_options>, max_mutable_segment_size
        = 67108864, pending_analyzed = <literal>)`;
      - a `DO` block raising unless `current_setting('wp.analyzed')` equals the literal and the
        index's effective `reloptions` contain `pending_analyzed=<literal>`;
      - 200 warm-up inserts with ids from 10,000,001, each `GET DIAGNOSTICS` one row;
      - 2,000 single-row INSERTs, ids 1–2,000;
      - a `DO` block raising unless `bitbm25.backend_flushes()` is 0, `count(*)` is 2,200, and
        `bitbm25.index_info('t_idx')->'pending'->>'rows'` (inspect.rs:263) is 2,200.
    - The table is recreated every repetition. The "open" files are the same without the 2,000
      inserts, and assert `count(*)` = 200 and pending rows = 200 instead.
    - It runs for every analyzer of `SHIPPED`.
  - **Wall-clock p50** from `writepath.sh insert`, off and on, and `firstuse`.
  - Ledger the on ÷ off ratios.
- [ ] **Step 3: Profile.** macOS `sample` on a backend running the INSERT workload, with a build of
  the shipped features plus `bitbm25/prof` in `gate-wp/pg-prof`. Profile `standard`, `whitespace`
  and the two worst analyzers of Step 2.
- [ ] **Step 4: Cut, one change at a time.** Each change must keep
  `analyzed_rows_build_identical_segments` passing with the shipped features. It stays only if it
  takes ≥ 2% off `standard`'s instructions per INSERT, or off the worst analyzer's. Candidates:
  1. De-duplicate terms with a hash map before sorting.
  2. No per-row allocation: `RowScratch` and `append`'s body buffer reused.
  3. Borrow token bytes from the text when the analyzer emitted a slice of it.
  4. Varints and front coding with no intermediate buffers.
  5. Any function outside the tokenizer and its filters at ≥ 2% of the on-minus-off cost.
  6. Measured options only, not required (round 3 designs 4 and 5; round 4 designs 2 and 4):
     serializing kind-1 parts straight into their frame from cached lengths; streaming pending
     decoding into the builder for serial reads and unpartitioned flushes; sizing the inserter
     merge's output claim from the assembled file's exact length (chain.rs:77, 220–229 preset
     pages, keeping `RESERVE`, with fragmentation measured); caching a segment's serialized length
     at build so `Segment::info` and DSM capacity checks need no CRC pass (seg.rs:1211–1218). Each
     is kept only if it passes the same rule and every exactness test.
- [ ] **Step 5: Stop rule.** Stop only when both hold:
  - every candidate 1–5 has been tried;
  - in the latest profile, every function outside `for_each_token` and its callees holds < 2% of
    the remaining on-minus-off cost, or ≥ 90% of that cost lies inside them.

  Ledger before and after per analyzer, steady state and first use, and the profile that ends it.
- [ ] **Step 6: Commit** (bitbm25 and open-search-bench) `engine: cheaper analyze_row (G4)`.

### Task 7: Design 1's gate: judge four tuples (nothing flips)

**Files:** open-search-bench `bench/reports/write-path.md` (Design 1), and the ledger. No default
changes here.

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Installs.** `gate-wp/setup.sh install base 3896a05`, `install head <piece-wp HEAD>`,
  `install base-m <piece-wp-w0m HEAD>`, `install head-m <piece-wp HEAD>`, then `setup.sh data
  base|head`.
- [ ] **Step 3: Tuples:** K0 and K0r (role `preservation`, and `candidate`), (on, off, off, 4) and
  (on, on, off, 4) (`candidate`), each set explicitly (`--tuple`). Rows apply with R26 and R28.
  Every result is stored under its `Key` (R17).
- [ ] **Step 4: Instruction rows** (release): A10 judged queries and planning, `build create`,
  `build reindex`; n₁ = 5 pairs, n₂ = 10 when inconclusive (R28).
- [ ] **Step 5: Single-row and bulk rows** (release), each tuple against W0, interleaved, n₁ = 5:
  - INSERT, UPDATE and upsert p50 (no-flush isolation) for every `SHIPPED` analyzer, with the FTS
    reference beside it;
  - `firstuse` (cost row); `sparse`; COPY and its segment debt; CREATE INDEX and REINDEX wall
    clock;
  - `widevacuum` (VACUUM unchanged: segments, exclusions and time must match W0).
- [ ] **Step 6: Write benchmark** (release, then the measure pair):
  - equal-work goal runs, and separately mixed-reader runs (8 writers; 4 top 10, 2 counts, 2
    aggregates, 2 parallel top 10), at `fsync` off and on;
  - n₁ = 4 pairs per tuple (class G), interleaved against W0 with reuse off and with reuse on
    (R11), to n₂ = 8 when inconclusive;
  - each tuple also runs at `fsync = off` with `positions = true` and `--partitioned`;
  - `waits` (measure pair), `disk` and `concurrent`;
  - every row of `ROWS` these runs produce.
- [ ] **Step 7: Standby runs** (R13), each tuple at `fsync = on` and `off`, n₁ = 4 pairs each.
- [ ] **Step 8: Static-list rows**, `static` (same logical list) and `policy` (cost rows), warm
  and fresh readers, against both W0 baselines.
- [ ] **Step 9: Record** each tuple's rows, verdicts and cost classes under their keys
  (`tuples.verdict`, `tuples.cost`):
  - G1–G3 from the goal runs, G3 with the accounting terms (R18);
  - part counts, compaction work per row added, and reader CPU with its build share.

  If K0 or K0r fails a row, or carries a cost, it is fixed before Design 2, the parent is told, and
  it is judged again in full.
- [ ] **Step 10:** Write the report's Design 1 section and commit (both repositories) `write path: Design 1 gate (four tuples judged)`.

---

# Design 2: bounded flushes and merges by inserters

### Task 8 (pg): No inserter queues on a lock of the AM's that a VACUUM holds

**Files:**
- Modify:
  - `pg/src/page/manifest.rs` (`structure_lock_polling`);
  - `pg/src/pending.rs` (the 4× wait; `STRUCTURE_WAITS`, `STRUCTURE_WAIT_US`);
  - `pg/src/descriptor.rs` (`extend`);
  - `pg/src/cache.rs` (`EVENT_IDS: [AtomicU32; 3]`, `structure_wait_event()`);
  - `pg/src/measure.rs`: `measure_waits`, `measure_hold_structure_lock`, and their `internal.md`
    entries;
  - `pg/specs/vacuum.spec`: its last permutation (82) moves to t/049 (f), since its insert now
    waits by polling (I15), and is deleted from the spec; `expected/vacuum.out` is updated;
  - `pg/README.md` ("How it stores and maintains the index", line 350): `lock_timeout` no longer
    applies, the wait event, the scope below.
- Create `pg/t/049_insert_waits.pl`.

**Interfaces:** the contract's `structure_lock_polling` and `structure_wait_event`.
- `structure_lock_polling` calls `structure_wait_event()` before its first `ConditionalLockPage`.
  Each poll: `WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH, d, event)`, then
  `ResetLatch`, then `CHECK_FOR_INTERRUPTS` (or `abandon`), with d = 1 ms doubling to 10 ms per
  wait (R29). Callers hold no buffer lock and are in no critical section there. Each wait adds to
  `STRUCTURE_WAITS` and `STRUCTURE_WAIT_US`, and its polls to the measure counter.
- `maybe_flush`'s `structure_lock(index, over(pending, 4))` becomes a conditional take below 4×, and
  `structure_lock_polling(index, None)` at or past it.
- `extend` (descriptor.rs:892) polls too. VACUUM's own takes stay blocking.
- **Scope:** the AM's own locks: the structure lock, the merge lock (inserters only try it), and
  the cache builder lock (D3). Heap truncation's `AccessExclusiveLock` can still queue an INSERT
  before the AM runs. The README says so, and every fixture here sets `vacuum_truncate = off`.

- [ ] **Step 1: Write the failing tests.**
  - `t/049_insert_waits.pl`, in t/048 (c)'s form. Set-up: `autovacuum_naptime = 1s`,
    `deadlock_timeout = 20ms`, injection points preloaded, `max_mutable_segment_size = 131072`, the
    table at `vacuum_truncate = off`.
    - (a) An autovacuum worker parks at `bitbm25-bulkdelete-after-flush`. A fresh session inserts
      `test_entropy_text` rows past 4 × 131072 bytes.
      - First, bounded so it fails at W0 within 2 s: no `canceling autovacuum task` in the log for
        2 s.
      - Then, polled up to 10 s, `pg_stat_activity` shows the INSERT on `Bitbm25StructureLock`.
      - After the wakeup: the worker's `autovacuum_count` rises, the INSERT returns, and
        `backend_flushes()` shows its flush.
    - (b) An INSERT with a new jsonb path waits in `extend` with no cancel. After the wakeup, the
      jsonb path count is one higher.
    - (c) While (a)'s INSERT polls:
      - `pg_cancel_backend` ends it with 57014 within 1 s;
      - `statement_timeout = '200ms'` ends it;
      - `lock_timeout = '10ms'` does not end it before the wakeup.
    - (d) Task 10 adds the inserter merge's publication wait.
    - (e) **The wake** (R29; a measure build, whose `measure_waits` gives `wait_us` and
      `flush_us`): the worker is woken t ∈ {5, 50, 500} ms after the INSERT is seen waiting, 20
      repetitions each. The overshoot is return − wakeup − the INSERT's `flush_us`. Asserted: its
      median ≤ min(10, t + 1) ms + 5 ms of scheduling slack. Its max is ledgered.
    - (f) **vacuum.spec's last permutation**, moved here with independent connections: s1 deletes
      and starts VACUUM (parked); s2's big insert polls; the test waits until `pg_stat_activity`
      shows s2 on `Bitbm25StructureLock`, then wakes VACUUM; s2 returns; the counts equal the old
      expected output's.
- [ ] **Step 2: Run** `CHECK18` (t/049, vacuum) → fails ((a) logs the cancel today).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `CHECK18` and `CHECK17` → pass. Run the pending and descriptor pg suites →
  pass.
- [ ] **Step 5: Commit** `pg: inserters poll for the structure lock (no autovacuum cancel)`.

### Task 9 (engine + pg): The prepared merge, verified inputs, the merge lock, lock order, input checks, candidates

**Files:**
- Engine:
  - `src/lib.rs`: `Merge::prepare` and `PreparedMerge` (live sets, `peak_heap`, `phases`,
    `live_rows`, `output_pages_max`, `scratch_limit`, `output_limit`, `write_to`), on the
    inserter's path only; `Merge::write_to` and `finish` unchanged (R14); the stop cadence inside
    long loops and the workers' `AtomicBool` (R7); `oracle::{TERM_WALKS, WORK}`;
  - `src/seg.rs`: scratch counted as files grow and output accounting in `to_file`, the stop
    inside position decoding, sorting (runs of 2^20), encoding and section copies;
    `Segment::checksum`;
  - `src/column.rs`: scratch accounting and the stop cadence;
  - create `tests/merge_memory.rs`, and commit Task 0's `tests/data/w0_merge.json`.
- Create `pg/src/merge.rs`: the merge lock, `candidates` (shared by VACUUM and the inserter,
  global newest-member order, `Singleton`, saturating target trimming), `Groups`, `am_heap`, and
  `merge_run` (VACUUM's path first).
- Modify:
  - `pg/src/vacuum.rs`:
    - `bulk_delete` takes the merge lock, waiting and timed, before the structure lock, holds it,
      verifies every part's mapping before building exclusions from it (R31; C15), and raises
      `exclusions-refused` on a refused `ReplaceExclusions`. The test GUC
      `bitbm25.test_unlock_before_exclusion_swap` releases the structure lock at the new point
      `bitbm25-bulkdelete-unlocked` and retakes it before the swap;
    - `merge_all` takes the merge lock, waiting, verifies mappings before grouping reads bounds,
      and its loop uses `candidates(.., Who::Vacuum)` with its own dynamic count, target trimming
      and skipped set kept;
    - `merge` uses `merge_run`, with W0's admission (`memory_needed()` against W0's `budget()`,
      unprepared) and verified inputs;
    - every maintenance callback allocates or receives the operation's stats with its op id (R18);
    - the comment at 131–134 is rewritten;
  - `pg/src/cache.rs`: `Verified`, `verify`, `replace_mismatched`, the verification result in the
    `SEGMENTS` slot (`pg/src/view.rs`), and the CRC computed while a file is built from the chain;
  - `pg/src/page/manifest.rs`: `MergeInput`, `ExclusionUpdate`, the atomic checks, a refused
    swap's claims published unused, `Swapped.refused`;
  - the `ReplaceSegments` callers in `pg/src/testing.rs:321` and `pg/src/page/tests.rs:130`;
  - `pg/src/lib.rs`: `mod merge;`;
  - `pg/src/testing.rs`: `test_manifest`, `test_retired`, `test_merge_run`, `test_widen_paths`,
    `test_replace_cache_file`, `test_mapping_state`;
  - `pg/Cargo.toml`: the features `diag_skip_input_crc` and `negative_control` (R30), outside
    every default and package set;
  - `pg/src/diag.rs` (`merge-scratch-limit`), `pg/src/write_path_tests.rs`;
  - `pg/docs/errors/exclusions-refused.md`, `merge-scratch-limit.md` and their README rows,
    `ERROR_PAGES`, `docs/llms.txt`.

**Interfaces:** the contract's engine `Merge`/`PreparedMerge`, `Segment::checksum`, `manifest.rs`,
`cache.rs` and `merge.rs` blocks.
```rust
fn test_manifest(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(exclusion_id, Option<i64>), name!(rows, i64),
    name!(excluded, i64), name!(bytes, i64), name!(pages, String))>;
fn test_retired(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(horizon, i64), name!(pages, String))>;
fn test_merge_run(index: pg_sys::Oid, inputs: Vec<i64>, stale_exclusions: bool, budget: i64, output_limit: i64)
    -> TableIterator<'static, (name!(outcome, String), name!(chain_ids_taken, i64), name!(claims, i64), name!(peak_heap, i64))>;
fn test_widen_paths(index: pg_sys::Oid, n: i32);                          // publishes n new number paths
/// Writes a copy of the cache file with one payload byte changed (header intact) beside it and
/// renames it over the original: an atomic replacement that never touches a live mapping (C13).
/// With `id_of_row` set, the change rewrites that row's stored id to `new_id` instead.
fn test_replace_cache_file(index: pg_sys::Oid, chain_id: i64, offset: i64, id_of_row: Option<i64>, new_id: Option<i64>);
/// This backend's SEGMENTS slot for the chain: 'absent' | 'unverified' | 'verified', and the mapping's identity (its mmap address).
fn test_mapping_state(index: pg_sys::Oid, chain_id: i64) -> TableIterator<'static, (name!(state, String), name!(mapping, i64))>;
```
Lock order everywhere: the merge lock, then the structure lock. `merge_lock` asserts `HELD == 0`.
Cleanup's flush, `Recycle` and `ReclaimInFlight` take only the structure lock.

- [ ] **Step 1: Write the failing tests.**
  - Engine (`tests/merge_memory.rs`, `--features oracle`, its own binary with a counting
    `#[global_allocator]` that records the high-water per live set through a test hook;
    `--test-threads=1`), RED:
    - `merge_live_set_peaks` (C10). For each case, every live set's measured peak ≤ its
      prediction, the whole ≤ `peak_heap()`, the sizing pass's own peak ≤ 64 KiB + 64 B ×
      (inputs × fields + columns), and the scratch high-water ≤ the limit. Cases:
      - narrow: two 10,000-row segments, one field;
      - wide: the same under `in_schema` with 1,000 extra fields and 3,000 extra columns;
      - widened: one input with a document of dl 70,000 (two-byte lengths become four);
      - TIDs above 2^32;
      - positions on in three fields (non-first fields' positions held);
      - 2,000 columns;
      - 2^20 distinct short terms (many small encoded batches);
      - one term with 2^22 positions in one row (skewed positions);
      - threads 1 and 4.
    - `unprepared_merge_is_w0` (I27), against `tests/data/w0_merge.json`: for each frozen case,
      `memory_needed()` equals W0's; `write_to` without `memory` and `finish` give W0's output
      SHA-256; `memory` without `scratch` gives W0's error id and kind; a budget one byte under
      `memory_needed()` gives `merge-memory-budget`; `oracle::TERM_WALKS` for the unprepared
      merge equals W0's frozen count (one walk, no sizing pass).
    - `prepared_walks_once`: `prepare` walks each term dictionary once and `write_to` after it
      walks once more, never twice (`TERM_WALKS` = 2 × inputs' terms).
    - `output_limit_stops`: the widened case with an output limit under its assembled size gives
      `merge-scratch-limit`. A counting writer as `out` received 0 bytes, and the scratch
      directory is empty after.
    - `scratch_limit_stops`: a scratch limit under the live peak, crossed while the second
      section file grows (two live files), gives the same, with 0 bytes written and the directory
      empty.
    - `prepare_cancels`: a stop returning true → `Interrupted` within 4,096 terms.
    - `stop_gap_bounded` (I29): `oracle::WORK` counts postings, positions, bytes and rows done; the
      test records the largest WORK between consecutive stop calls. Bounds: ≤ 2^20 positions for
      one posting with 2^22 positions; ≤ 2^20 postings for one term with 5,000,000 postings; ≤ 1 MiB
      for `Segment::checksum` of a 64 MiB file and for the final section copy; ≤ 65,536 rows for a
      2^20-row column; with threads 4, a stop raised mid-term returns `Cancelled` and every worker
      has exited (joined) before the call returns.
    - `checksum_matches_manifest_crc`: `Segment::checksum` of a written file equals the CRC32 and
      length `ChainWriter::finish` would record (via `Builder::write_to` bytes).
  - pg (`write_path_tests.rs`), RED:
    - `wide_schema_over_budget` (C10): two flushed segments of 10,000 rows, then
      `test_widen_paths(idx, 1000)`.
      - `test_merge_run` at budget 64 MB → `('no_run', 0, 0, peak)` with peak > 64 MB, and no chain
        id and no claim taken;
      - at 1 GB with output limit 256 MB → `merged`;
      - the reference answers are exact after.
    - `verified_survives_only_its_mapping` (C13), one backend throughout: map and verify S1
      (`test_mapping_state` = verified); an inserter attempt rejects S1's run `OverBudget`;
      `test_replace_cache_file` atomically replaces S1's file with a damaged payload; the slot
      still holds the old verified mapping, and a merge from it is correct (its bytes are the
      good ones). Then the slot is evicted (`crate::view::forget`, view.rs:154, as cache_tests.rs
      does), the next attempt maps the replacement (`mapping` differs), finds it `unverified`, checks it, and
      records `Damaged`; the file is removed and a LOG line names it. Positive control: at
      revision 4's path memo, the second attempt would accept the replacement.
    - `bulk_delete_damaged_tid` (C15): rows 1–1,000 flushed into S1; `test_replace_cache_file`
      rewrites live row 17's stored id to row 900's TID; row 900 is deleted. `VACUUM` (full bulk
      delete and cleanup, in a fresh backend): S1's mapping fails verification, is rebuilt from
      the chain, and the exclusions are built from the rebuilt mapping. Then a new row is inserted
      into the page slot row 900 freed (same TID, asserted from `ctid`). Checked against the heap:
      row 17 is found by its terms, row 900's terms find nothing, the new row is found once by its
      own terms, and `verify` is clean. At W0 (no check), row 17's position is excluded
      permanently, so this fails there. The VACUUM's time with and without the damage is
      ledgered (the rebuild's cost).
    - `vacuum_rebuilds_damaged_input` (C13): the same payload damage, then `test_helpers::cleanup`.
      The damaged file is rebuilt from the pages, every reference VACUUM holds (its view's part,
      its group, its merge input) names the rebuilt mapping (`test_mapping_state`), and the merge
      runs. The output's `verify` passes, and the answers equal the reference's from before the
      damage.
    - `grouping_uses_verified_bounds` (C15): under `partition_by`, a damaged file whose payload
      bounds are changed is verified before grouping reads them; VACUUM groups by the rebuilt
      bounds, the same groups as on an undamaged twin.
    - `replace_segments_refuses_changed_exclusion`:
      1. build three flushed segments;
      2. read the `MergeInput`s of two;
      3. exclude rows from one with `bulk_delete`;
      4. swap the stale `ReplaceSegments` with a real claim.

      Then: `Swapped.refused` is true; the segments are unchanged; `test_page_accounting` shows the
      claim's pages free and none in flight; `test_retired` lists no run twice; the excluded rows
      stay out of `test_search`.
    - `replace_segments_refuses_missing_input`.
    - `replace_exclusions_refuses_missing_segment` (through `bulk_delete`, `exclusions-refused`),
      `replace_exclusions_refuses_changed_exclusion`.
    - `merge_run_refused_cleans`: stale exclusions → `Refused`, one LOG line, the installed file
      gone, page accounting exact.
    - `candidates_structured` (I4, I12; pure, over manifest tables):
      - multi-range grouping, a custom cap;
      - sizes [6, 6, 4] with cap 10 → runs [6] (`Singleton`) and [6, 4];
      - an over-cap singleton → `OverCap`; barriers marked;
      - target trimming: 10 segments with a target of 8 → the newest 3 of a run; a target of 128
        over 64 → every run `UnderTarget` (saturating, no underflow);
      - two partition groups whose newest members interleave in the manifest → inserter runs
        ordered by newest member across groups, not group by group;
      - for `Who::Vacuum`, the same groups and runs as W0's `merge_all` static part.
    - `merge_all_dynamic_kept`: `target_segment_count`, an all-dead run and a skipped run give the
      same merges and final manifest as W0.
    - `merge_lock_after_structure_lock_refused`.
  - Preservation:
    - `vacuum_tests` and `partition_by_tests` pass. Positive control: `merge_all_still_merges`.
    - `vacuum_admission_unchanged`: on the wide case at 64 MB, VACUUM merges exactly what W0
      merges (W0's estimate, unprepared), while the inserter's admission refuses it. The test
      also prints the allocator's measured peak for owner item 5.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test` (engine), `cargo test --test merge_memory --features oracle --
  --test-threads=1`, the new tests, `vacuum_tests`, `scale_tests`, `page::tests` and
  `partition_by_tests` on 18 and 17. Then `CHECK18` (t/010, `vacuum.spec`, `count_stale`,
  `facet_stale`) → pass.
- [ ] **Step 5: Commit** `engine + pg: prepared inserter merges with overlapping live-set budgets; W0's merge path kept; maintenance on verified mappings only; a merge lock; swaps that re-check their inputs both ways`.

### Task 10 (pg): `merge_on_insert`: one capped merge per `IndexInfo`, owned claims, counted

**Files:**
- Modify:
  - `pg/src/options.rs`: the `merge_on_insert` reloption, its constant and NULL branch;
  - `pg/src/am.rs`: `aminsert` passes its `IndexInfo` and marks `ii_AmCache`; `aminsertcleanup` in
    the handler;
  - `pg/src/pending.rs`: `maybe_flush` returns whether it published; `FLUSHED_SEGMENTS`,
    `FLUSHED_BYTES`;
  - `pg/src/merge.rs`: `aminsertcleanup`, selection (R19), `Publication`, the held region, the
    `Attempt` guard, the counters;
  - `pg/src/page/alloc.rs`: `RELEASED_OWNER`, `release`;
  - `pg/src/page/manifest.rs`: the released pages added after every arm's assignment;
  - `pg/src/page/chain.rs`: `abandon`, the point `bitbm25-insert-merge-after-claim` inside
    `next_block` after the claim's WAL record (R7), and `bitbm25-chain-after-first-page-of` under
    `bitbm25.test_pause_chain`;
  - `pg/src/cache.rs`: `map_existing`;
  - `pg/src/am.rs` and `pg/src/vacuum.rs`: the maintenance operation's op id and trace lines
    (R18);
  - `pg/src/vacuum.rs`: the point `bitbm25-cleanup-before-merge` before `merge_all`; the trace's
    VACUUM lines;
  - `pg/src/sql.rs`: two functions;
  - `pg/Cargo.toml` (version) and `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (R22);
  - `pg/src/testing.rs`: `test_skip_merge_lock`, `test_in_flight`, `test_free_pages`,
    `test_swap_recycle`, `test_last_merge`, `test_claim_private`, `test_fill_in_flight`,
    `test_remove_cache_file`, and the GUCs `bitbm25.test_cancel_after_bytes` and
    `bitbm25.test_error_in_cleanup`;
  - `pg/t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl`, `t/049_insert_waits.pl` (d),
    `t/050_pending_records.pl` (the catalog step);
  - `pg/src/mutations.rs`: this task's GUCs and points;
  - `pg/README.md`: "Index options"; "How it stores and maintains the index" (inserter merges, the
    memory bound, the equality contract, the counters, `ALTER EXTENSION .. UPDATE`, the per-cleanup
    guarantee);
  - `docs/llms.txt`.
- Create:
  - `pg/specs/insert_merge.spec`, `pg/expected/insert_merge.out`;
  - `pg/t/051_insert_merge.pl`, `pg/t/052_segment_accounting.pl`, `pg/t/056_deferred_commit.pl`;
  - `pg/docs/functions/backend_merges.md`, `segment_count.md`.

**Interfaces:** the contract's `merge.rs`, `alloc.rs`, `chain.rs`, `manifest.rs`, `cache.rs`, `am.rs`
and `sql.rs` blocks.
```rust
fn test_skip_merge_lock(on: bool);
fn test_in_flight(index: pg_sys::Oid) -> TableIterator<'static, (name!(owner, i64), name!(pages, String))>;
fn test_free_pages(index: pg_sys::Oid) -> String;
fn test_swap_recycle(index: pg_sys::Oid);
fn test_last_merge() -> TableIterator<'static, (name!(outcome, String), name!(chain_ids_taken, i64), name!(claimed_pages, String), name!(budget, i64))>;
fn test_claim_private(index: pg_sys::Oid, pages: i32) -> String;         // a claim under the current (sub)transaction, never linked
fn test_fill_in_flight(index: pg_sys::Oid, leave_bytes: i32);            // fills the metapage's in-flight list to leave that many bytes
fn test_remove_cache_file(index: pg_sys::Oid, chain_id: i64);            // removes this server's cache file for that segment
// GUC bitbm25.test_cancel_after_bytes (i32): the AM writer reports a stop after that many bytes (pg tests can't park); 0 = off
// GUC bitbm25.test_error_in_cleanup (string: an index name, resolved with to_regclass): aminsertcleanup raises
//   ERROR for that index on entry, after any merge of an earlier index; '<name>:after-claim' raises instead right
//   after the attempt's first claim, inside the region; '' = off
// GUC bitbm25.test_cancel_after_bytes (i32) also takes -1: the stop is reported at publish's last check
```
`aminsertcleanup(index, info)`, step by step (§4.3; R5, R7, R14, R19, R31):
1. Read `info->ii_AmCache` and set it to NULL first. Return unless it was set and
   `merge_on_insert(index)`.
2. Arm an `Attempt` guard (R7: its `Drop` only removes the draft path and adds to atomics).
3. Try the merge lock. If it is busy, the outcome is `skipped_busy`.
4. `HOLD_INTERRUPTS`. Under the lock, read the metapage and manifest once; `am_heap(entries,
   output_pages_max(cap))` against the budget (`maintenance_work_mem` kB × 1024, `checked_sub`,
   else `left_over_budget` and `no_run`); group from verified mappings; `candidates(.., cap =
   min(4 × flush_bytes, max_merged_segment_size), .., target, Who::Inserter)`. Flag checks every
   64 entries.
5. Newest first, R19's checks within the planning budgets: input reasons, mapped, verified,
   `prepare` with `am_heap + peak_heap()` against the budget. Each rejection adds to its counter.
   The first passing candidate proceeds; if none, `no_run`; if a budget ran out, `deferred_planning`.
   `plan_us` sums steps 4–5.
6. `merge_run`, through R7's states:
   - The `Merge` carries `scratch`, `output_limit(cap)`, `scratch_limit(2 × cap)` and the stop
     closure (backend thread; workers on the `AtomicBool`). `prepared.write_to(writer)`.
   - The writer takes `new_chain_id` and starts `Publication::Writing` on its first byte, which
     arrives only after the assembled length passed the output limit. It checks the flags on every
     write and tees the cache draft.
   - A `merge-scratch-limit` is `output_over_cap`, with nothing taken.
   - `finish` → `Finished`; the draft finished; WAL flushed.
   - `lock(abandon)` → `Locked` by `structure_lock_polling(index, Some(&pending))` (R4), the wait
     in `publish_wait_us`.
   - `publish(&mut attempt, delta)` (R8's sequence): `Ok(Swapped)` is `merged` or `refused` (with
     the LOG line); `Err(state)` is a cancel after install.
7. On a cancel before the swap: `state.release()` explicitly (R7), then the outcome `interrupted`.
8. `attempt.end(outcome)`, `RESUME_INTERRUPTS`, then `CHECK_FOR_INTERRUPTS`.

Injection points: R7's eight for the inserter merge. VACUUM's keep theirs. With
`bitbm25.trace_swaps` on, `-assembly` is preceded by the "insert merge: selected" LOG line.

- [ ] **Step 1: Write the failing tests.**
  - pg tests (`write_path_tests.rs`; `max_mutable_segment_size = 131072`, `merge_on_insert = true`
    unless said). RED:
    - `insert_merge_once_per_statement`: one `INSERT .. SELECT` of 40,000 `entropy_text` rows.
      `backend_flushes()` rises ≥ 2, `attempts` and `merges` by exactly 1. Reference-exact.
    - `insert_merge_scores_bit_equal` (§4.3):
      - two indexes, merge on and off;
      - rows with a different term distribution are deleted and excluded in both;
      - flushing statements: the first index merges, the excluded segment survives with
        `left_excluded` ≥ 1;
      - `twin_bits` is equal after every statement, and after a `DO` block whose flushing INSERT
        merged and then raised.
    - `equality_contract_after_vacuum` (§4.3, C1):
      - two indexes, merge on and off, `dead_percent_threshold = 0.2`;
      - two 100-row segments merge on the first;
      - 30 rows of the first segment deleted and excluded in both: `twin_bits` equal;
      - `cleanup` on both. Now `twin_bits` reports a difference, and each index is reference-exact
        on its own.
    - `insert_merge_respects_cap`: a 2 MB segment in `merge_plan`'s tail group is never an input;
      `left_over_cap` ≥ 1.
    - `insert_merge_respects_target` (I4/I12): 10 flushed segments with a target of 8 → the merge
      takes only the newest 3 members of its run, and `segment_count` is 8 after.
    - `newest_over_budget_tries_older` (I4/I12), under one descriptor: the older run's two
      segments hold 200 short rows each; the newest run's two hold rows of the same total bytes
      with positions on and one term repeated 20,000 times per row, so its prepared need is larger.
      `test_merge_run` reports both runs' `peak_heap` first (the fixture checks that they differ by
      ≥ 2×), and `maintenance_work_mem` is set between them: the newest is `left_over_budget`, the
      older merges.
    - `insert_merge_off`: with the option off, `attempts` stays 0. Positive control: on gives 1.
    - `no_flush_no_merge`: a statement that doesn't flush leaves `attempts` unchanged. Positive
      control: a flushing statement gives +1.
    - `caught_error_no_merge` (R5).
    - `nested_statement_scope`, `two_indexes_one_statement` (`attempts` += 2), `routed_partitions`
      (`attempts` += 2), `copy_one_merge` (`attempts` = 1).
    - `later_failure_keeps_merge` (M5):
      - two bitbm25 indexes on a table, `SET bitbm25.test_error_in_cleanup = <second index>`;
      - a flushing statement errors in the second cleanup;
      - the first index's merge stays published (`segment_count`), `merges` = 1, `errored` = 1, and
        both indexes are reference-exact.
    - (`deferred_failure_keeps_merge` is TAP: `t/056_deferred_commit.pl`, below, I15.)
    - `budget_underflow` (C10): `SET maintenance_work_mem = '1MB'`, with inputs whose
      `test_merge_run` `peak_heap` exceeds 1 MB (asserted first) → `left_over_budget` 1, outcome
      `no_run`, `test_last_merge()` is `('no_run', 0, '', 1048576)`, no panic and no claim.
    - `kb_conversion`: at `64MB`, `test_last_merge().budget` = 67,108,864 (the AM's share is in the
      requirement, `am_heap + peak_heap`, not subtracted from the budget).
    - `deferred_planning_bounded` (I20), on a `partition_by` index of 8 ranges with 200 runs each
      rejected at the preparation step (`maintenance_work_mem` under every run's need), once cold
      (fresh backend) and once warm (every entry already mapped and verified): each attempt makes ≤
      64 new mappings, ≤ 4 preparations and examines ≤ 2 × cap bytes (`backend_merges` columns
      `maps`, `prepares`, `examined_bytes`), ends `deferred_planning` with nothing claimed, and
      the next attempt continues from where it stopped (its `maps` counts only unmapped entries).
      Completion latency of those statements is a Task 11 row.
    - `insert_merge_attempt_peak` (R14): under the counting allocator of a measure build
      (`measure_heap_scope`), one attempt over a 2,000-entry manifest peaks at ≤ `am_heap(2000,
      output_pages_max) + peak_heap()` of the run it executes.
    - `scratch_limit_left` (C10): an output whose assembly passes the cap (an input with a 70,000-
      term document widening lengths, with segments sized just under the cap) → `output_over_cap`,
      no chain id, no claim, scratch empty.
    - `wide_output_left` (C10): `max_mutable_segment_size = 64MB` (cap 256 MB, enough for the wide
      output), then `test_widen_paths(idx, 1000)` over two 10,000-row segments: at
      `maintenance_work_mem = 64MB` → `left_over_budget`, nothing taken; at `1GB` → merged.
    - `not_cached_tries_next`: the newest run's input cache file is removed. An older run is merged
      (`left_not_cached` ≥ 1), and the cache file count rose only by the output's.
    - `partition_barrier`: an unmapped segment above the cap between two small segments of one
      range: `left_barrier` ≥ 1, no run spans it. Positive control: after mapping it, the run
      merges.
    - `map_limit` (I20): 200 small segments in 8 ranges, cold backend. `maps` rises by ≤ 64 per
      attempt, and the cache stamp file and directory are untouched by the attempt (inode
      unchanged).
    - `released_pages_exact` (R7, I2):
      - `test_claim_private(idx, 2)` first (a private claim of the same transaction);
      - then `SET bitbm25.test_cancel_after_bytes = 65536` and a flushing statement → `interrupted`;
      - `test_in_flight`: `RELEASED_OWNER` holds exactly `test_last_merge().claimed_pages`, and the
        private claim is untouched;
      - after `test_swap_recycle`, `test_free_pages` contains exactly those pages.
    - `released_survive_every_arm` (I2): with released pages present, a flush swap, an exclusion
      swap (`test_exclusion_swap`), a schema swap (`test_widen_paths`), a recycle and a reclaim.
      Each frees them in its own swap, and the arm's own claims are published as before.
    - `released_survive_early_return`: with nothing to recycle, `test_swap_recycle` still publishes
      (the generation rises) and frees them. A second call publishes nothing.
    - `small_output_claims_in_finish` (I2): an output under one page (its only claim is made in
      `finish`), cancelled at `-finished` by the cancel GUC → `RELEASED_OWNER` holds exactly that
      claim.
    - `cancel_after_finish` (I2): the cancel GUC set to the output's full length → cancelled after
      `finish`. Released pages are exact.
    - `cancel_after_install` (I2): `test_cancel_after_bytes = -1` → `Err(Finished)` at publish's
      last check, the installed file is gone, the lock released, then `release` as above; outcome
      `interrupted`, manifest unchanged.
    - `error_in_region_leaves_claims` (I2): `bitbm25.test_error_in_cleanup = 't_idx:after-claim'`,
      inside a `DO` block with `EXCEPTION`. The ERROR propagates to the block; no `release`
      ran (`test_in_flight` still lists the claims under the aborted subtransaction); `errored` = 1;
      the draft path is gone; after the transaction ends, VACUUM's `ReclaimInFlight` frees exactly
      those pages.
    - `errored_counted`, `counters_invariant` (`attempts` = the sum of the eight outcomes).
    - `segment_count_reads_manifest`, `merge_option_default_without_reloptions`.
    - `copy_64_flushes_target_128` (R18, I4): a target of 128 and a COPY of 64 flushes end with 64
      segments and `left_under_target` ≥ 1. With the trace (measure) on, `segment_count` equals the
      identity.
  - `insert_merge.spec`, the four §7 lock cases (I3) and the race. The inserter's session uses
    `injection_points_set_local`, the table has `vacuum_truncate = off`, and the inputs are named
    by the trace line at `-assembly`.
    1. **`ambulkdelete` waits behind an inserter merge.**
       - Dead rows are committed before s1 starts.
       - s1 parks at `-assembly`, holding the merge lock.
       - s2 runs `VACUUM (INDEX_CLEANUP on)`.
       - `pg_locks` shows s2's pid waiting (`granted = false`) on `locktype = 'page'`, `page = -1`,
         `mode = 'ExclusiveLock'`, and `bitbm25-bulkdelete-after-flush` hasn't been reached.
       - s3 wakes s1; then s2 finishes; `verify` passes.
    2. **`merge_all` waits behind an inserter merge:** no dead rows. s2 reaches
       `bitbm25-cleanup-before-merge`, then waits on page −1.
    3. **Inserters skip while VACUUM holds the merge lock:** `skipped_busy = 1`.
    4. **A COPY that flushes many times does one merge.**
    5. **An inserter merge raced against an `ambulkdelete` whose rows it covers**: s2's bulk
       delete excludes from the merged output, and `test_search` returns none of the deleted TIDs.
  - `t/051_insert_merge.pl`:
    - (a) **Interrupts at each stage** (R7). For each of R7's eight points ×
      {`pg_cancel_backend`, `statement_timeout = '300ms'`}, in `BEGIN; SELECT pg_current_xact_id();
      <flushing INSERT>`:
      - at the park, capture `test_in_flight` for that xid and the scratch and cache files;
      - send the interrupt, wake, and check:
        - before `-in-publish`:
          - the error is 57014 or the timeout error;
          - `RELEASED_OWNER` holds exactly the captured pages (none at `-assembly`);
          - after `test_swap_recycle` they are free;
          - no scratch file and no output cache file remain;
          - `verify` passes;
        - at `-installed` (cancellation before publication): as above, and the installed cache
          file is gone;
        - at `-in-publish` and `-after-swap` (an interrupt during the swap): the merge is published
          (`segment_count`, `merges` = 1), then the statement errors with 57014, serviced after
          the non-abandonable interval.
      - **The deferred case** (I2): session U holds a live claim (`test_claim_private` in an open
        transaction). s1, inside `BEGIN; SAVEPOINT a; <flushing INSERT>`, parks at `-finished` (all
        claims made). Only then session F runs `test_fill_in_flight(idx, 16)` in its own open
        transaction, leaving less than `RESERVE`, so release can't fit. s1 is cancelled and woken:
        `release_deferred` = 1; `ROLLBACK TO a` aborts the subtransaction; `COMMIT`. F rolls back.
        VACUUM's `ReclaimInFlight` frees exactly s1's captured pages and F's filler, and U's claim
        is still listed and not free.
      - **The poll gap** (I29): with `bitbm25.trace_swaps` on in a measure build, the region logs
        the largest interval between two checks (`max_check_gap_us`) per attempt; over (a)'s runs
        with a 64 MB output it is ledgered. The bound itself is on work (`stop_gap_bounded`).
    - (b) **Top-level abort** (R5): a statement that flushes, then errors on a later row, makes no
      attempt.
    - (c) **A swap survives its transaction**: `BEGIN; <flushing INSERT>; ROLLBACK`. The merge
      stays, `verify` passes, and the reference and twins hold.
    - (d) **Counters are per backend.**
    - (e) **The forward mutation** (§7), with `test_skip_merge_lock(true)` in both sessions:
      1. the deletion of rows in S1 commits before s1 starts;
      2. s1 parks at `-assembly`, the trace naming S1;
      3. s2's VACUUM publishes an exclusion on S1, then parks at `bitbm25-cleanup-before-merge`;
      4. a replacement row takes a deleted row's TID;
      5. s1 wakes: its swap is refused (LOG line, `refused` = 1, manifest unchanged but for S1's
         exclusion, released pages exact, no output cache file);
      6. `test_search` returns none of the deleted TIDs, and `verify` passes.
    - (f) **The inverse mutation** (I5): with `bitbm25.test_unlock_before_exclusion_swap = on` in
      s2, s2's `ReplaceExclusions` is refused atomically, and VACUUM fails with
      `exclusions-refused`. A normal VACUUM then excludes the rows from the merged output.
    - (g) **A held old snapshot** (I7):
      1. Session A begins REPEATABLE READ and reads.
      2. An inserter merge swaps. Its inputs' ids and pages are captured from the trace and
         `test_manifest` at `-before-lock`, before publication.
      3. After the swap, `test_retired` lists exactly those pages; two VACUUMs leave them retired.
      4. A answers exactly, and commits.
      5. The horizon advances. VACUUM frees exactly those pages, and later inserts reuse some.
    - (h) **Three indexes merging at once**: three granted page −1 locks; all three swap.
  - `t/052_segment_accounting.pl` (R18; C7; I20; measure trace):
    - eight concurrent inserters, a `partition_by = 'grp'` index of 8 ranges, a 1 MB
      `max_merged_segment_size`;
    - maintenance operations of three shapes: a VACUUM with no dead rows (cleanup only, no bulk
      delete), one with `maintenance_work_mem` small enough for two bulk-delete calls, and an
      ordinary one. Each has one op id, one `start` and one `end` line, and zero, one or two
      bulk-delete pairs in between;
    - `measure_manifest_state` samples every 200 ms reconcile with the trace replayed from the
      nearest anchor at their generation; `cache_bytes()` before and after a sampler pass is
      unchanged;
    - the identity closes against `segment_count`;
    - over four times the flushes the count grows: B has no constant bound;
    - the claim count per merge is ≤ 2 + ⌈log₁.₂₅(output_pages_max / CLAIM)⌉ (R19);
    - **cold planning** (I20): with 200 and then 2,000 segments, a fresh backend's attempt keeps
      `maps` ≤ 64. Its `plan_ms` is recorded at both sizes (the manifest walk grows linearly; the
      file maps don't).
  - `t/056_deferred_commit.pl` (M5; I15): with independent connections, a `DEFERRABLE INITIALLY
    DEFERRED` constraint trigger that raises at commit. `BEGIN; <flushing INSERT>; COMMIT` fails;
    from a new connection the statement's merge is published (`segment_count` lower by the inputs
    minus one), `verify` passes and the reference is exact.
  - `t/049` (d): **the publication wait** (R4):
    1. s1 parks at `-before-lock`.
    2. An autovacuum worker's cleanup flush parks at `bitbm25-flush-after-write`.
    3. s1 wakes: `pg_stat_activity` shows `Bitbm25StructureLock`.
    4. No cancel is logged within 300 ms.
    5. The worker wakes, and s1 publishes with `publish_wait_ms` > 0.

    Then the same with `pg_cancel_backend` during the wait: abandoned, with released pages as in
    (a).
  - `t/010_crash.pl` (§7; I7):
    - Points `-after-claim`, `-in-publish` and `-after-swap`, each durable and at once, under
      `stop('immediate')` and separately with the backend killed (`kill 'KILL'`).
    - **Capture before publication**, always at a separate first barrier `-before-lock` (for the
      `-after-claim` point, at `-assembly`): the trace's selected inputs and their pages from
      `test_manifest`. Then the session is woken to the crash point.
    - **Actual WAL ends.** The trace's `claim_lsn=` (the end LSN `log_newpage`/Generic WAL returned
      for the claim's metapage update) and the swap line's `lsn=` (the metapage update's end).
      F = `pg_current_wal_flush_lsn()` read at the crash point, a guaranteed durable prefix only.
    - **Valid recovered states:**
      - a record ending ≤ F (flush swap, claim, merge swap) must be present after recovery;
      - one ending after F may be present or absent, but complete: the merge's swap shows either
        the inputs (and no output) or the output (and no inputs), never a mix; a claim is either
        absent or recorded in flight;
      - a recorded claim is freed by the first VACUUM after restart; a present swap leaves exactly
        the captured input pages in `test_retired` (not free) until that VACUUM.
    - **Disjointness**, before and after that VACUUM: the live chains' pages, `test_retired`,
      `test_free_pages` and `test_in_flight` are pairwise disjoint and cover every page past the
      metapage.
    - The loop's checks stay: W0's heap-based `test_check`, `test_reference_check`, `verify`,
      VACUUM, and every page accounted for.
  - `t/020_replica.pl` (§7 standby; I6). The handshake is kept: `pg_stat_replication.backend_xmin`
    per feedback setting (020:83–85). The index has `merge_on_insert = true`.
    - **Serial reader.** The standby query pauses at `bitbm25-chain-after-first-page-of` with
      `bitbm25.test_pause_chain` = S1's chain id (S1 has no standby cache file yet).
    - The primary's inserter merge replaces S1; the trace confirms it.
    - **Feedback on:** S1's pages stay retired through two VACUUMs; the query resumes exactly;
      VACUUM recycles them afterwards.
    - **Feedback off:** two VACUUMs recycle S1's pages; inserts reuse a page of S1 past its first
      (intersection with a new chain's pages is non-empty); replay catches up; resume → 40001, and
      the retry is exact.
    - **Parallel worker** (I6), a deterministic claimant:
      - `parallel_leader_participation = off`, one worker (`max_parallel_workers_per_gather = 1`),
        so the only claimant is that worker;
      - the leader parks first at the existing `bitbm25-parallel-after-dsm` (parallel.rs:356),
        after DSM publication; only then does the test remove the standby's S1 cache file
        (`test_remove_cache_file`) and attach `bitbm25-chain-after-first-page-of`, whose
        callback waits only when `test_pause_chain` = S1's chain id and the process is a parallel
        worker (`IsParallelWorker()`), so no other waiter can match;
      - the leader is woken; the test waits until the worker's pid shows the point's wait event;
      - the feedback-off schedule recycles S1's pages, and inserts reuse a page of S1 past its
        first (the worker's next page is in a new chain's page set); the worker resumes → 40001,
        and the retry is exact.
    - **Kind-2 overflow** (I6): an analyzed overflow record in the pending list, cap 0, leader
      participation off. The same worker filter pauses the worker's claimant read in the overflow
      chain (`test_pause_chain` = its chain id); the leader's preparation reads no overflow chain
      (asserted from the trace). Feedback on → exact.
    - Counts and aggregates on the standby overtaken by an inserter merge give the exact answer, or
      40001 and an exact retry.
  - `t/042_concurrently.pl`: its CIC and REINDEX CONCURRENTLY cases with `merge_on_insert = true`,
    `max_mutable_segment_size = 131072` and concurrent flushing inserters. `validate_index`'s own
    `IndexInfo` merges at most once; digests match, the reference is `ok`, `verify` passes.
  - `t/050` (a) gains the catalog step: `ALTER EXTENSION pg_bitbm25 UPDATE`, `extversion` 0.1.1,
    `\df` shows the contract's signatures, and both functions answer.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.** Check whether `cargo pgrx install` copies `sql/` upgrade scripts, and
  ledger it (R22).
- [ ] **Step 4: Run** every pg suite on 18 and 17, `CHECK18` and `CHECK17`, and
  `every_function_has_page` → pass.
- [ ] **Step 5: Commit** `pg: merge_on_insert: one capped merge per IndexInfo, target-aware selection, owned claims, counted`.

### Task 11: Design 2's gate: screen, judge, choose, flip, confirm, release boundary, README

**Files:**
- Modify `pg/src/options.rs` (the default constants) and `pg/src/scale.rs` (`ENABLE_PENDING_REUSE`'s
  default), with the tests that assert them, each named in the ledger.
- Modify the fixtures the audit converts (Global Constraints, "Test kinds").
- Create `pg/t/054_release_boundary.pl`.
- Modify `pg/README.md`:
  - "Index options";
  - "Feature cost and switches", with the table "Favour searches | Favour single-row inserts";
  - TIN's `tin.index_maintenance_mode` mapping;
  - the upgrade note;
  - `lock_timeout`, the polling scope and its backoff (R29);
  - the tolerances τ and sample counts (R28), and any owner exception (R17);
  - the memory bound (R14);
  - the equality contract;
  - G3's verdict.
- Modify `docs/llms.txt` and open-search-bench `bench/reports/write-path.md` (Design 2).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Install** head (Task 10) release and measure. W0's pair stays.
- [ ] **Step 3: Screen** (R17): all 18 tuples of `tuples.ORDER`, one equal-work goal run each at
  `fsync` off and on, set explicitly. A tuple whose upper bound fails a write-benchmark row is
  removed (K0 and K0r never), with the failed rows ledgered. Screening only removes; Task 7's
  results don't carry over.
- [ ] **Step 4: Judge in full** (R17 step 3): K0 and K0r first (`preservation`, then
  `candidate`), then survivors in `ORDER` until `tuples.choose` decides both columns.
  - Every judged tuple gets every applicable row of `ROWS` on this binary, n₁ then n₂ (R28),
    stored under its `Key`.
  - Every judged merge-on tuple's merge-off control is run as `control` (R26).
  - The outcome workload (`writepath outcomes`) per judged merge-on tuple, and the
    `deferred_planning` latency rows from Task 10's warm and cold fixtures.
  - A cost the owner accepts is recorded as an `Exception_` naming (tuple, row, the measured
    bound); every other limit stays enforced (R17).
- [ ] **Step 5: Goals and profiles.**
  - G1–G3 per judged tuple at both fsync settings. G3 by the accounting identity (R18) on
    adversarial workloads, reported unmet as a hard bound:
    - a COPY of many flushes;
    - 32 inserters;
    - partitioned;
    - a 1 MB cap;
    - `target_segment_count = 128`.
  - **Reader CPU** (for Task 12): for the searches column and the default, the CPU summed over the
    8 top-10 readers, and the share spent building parts (`measure_pending_counters` build µs ÷
    CPU), plus a `sample` profile of two readers.
- [ ] **Step 6: Choose** (`tuples.choose`). If K0 or K0r is not cost-free → stop: shipping is
  blocked, and the parent takes it to the owner. Record the default and the searches column; if
  they differ, both go to the owner and the default ships meanwhile.
- [ ] **Step 7: Flip** the default constants to the chosen tuple, and update the tests that assert
  them. Run the fixture audit. Build the final binary, release and measure.
- [ ] **Step 8: Confirm** (R17). On the final binary, the set `tuples.confirmation_set` returns:
  - every row again for the default, K0, K0r and the searches column; the optionless workload
    for the default only;
  - every higher-priority alternative that was disqualified by a row (those rows first; R17);
  - the neighbours (`writepath neighbours`) on the neighbour rows;
  - eligibility and cost classified again from these numbers, then `tuples.choose` again;
  - the full test suites on 18 and 17.

  If the outcome changed, the fallback runs (R17): remove, re-choose, judge any tuple it needs, and
  run Steps 7–8 again.
- [ ] **Step 9: Owner flip, if chosen later:** flip its constants, rebuild, and run Step 8 for it.
- [ ] **Step 10: Release boundary** (R30, `t/054_release_boundary.pl`), for PostgreSQL 17 and 18:
  - build the release package with `cargo pgrx package --features pg<N>` and the release feature
    set only; record the tarball's SHA-256;
  - unpack that exact tarball into a fresh copy of a Postgres built without test options; clean
    `initdb`; `LOAD 'pg_bitbm25'`; `CREATE EXTENSION`;
  - run R30's absence checks (packaged SQL, `pg_proc`, `pg_settings`, `strings` against every
    `mutations.rs` marker, `cargo tree -e features`) and the placeholder check for every test GUC
    in the inventory;
  - **negative controls:** the same t/054 against a package built with `negative_control`, and
    one with `diag_skip_input_crc`, each must fail, naming the marker it found.
- [ ] **Step 11:** Run t/050 with `BITBM25_PREV_INSTALL` on the final code (R3).
- [ ] **Step 12: README.**
  - **The table "Favour searches | Favour single-row inserts"**, with both columns' confirmed
    numbers:
    - absolute times and ratios;
    - reads during inserts ÷ reads alone;
    - insert p50 and p99 (service and schedule-charged);
    - single-row INSERT p50 for `standard` beside the FTS reference;
    - the worst analyzer, and first-use times;
    - G3's accounting;
    - index WAL per row.

    The actual default is stated beside it.
  - **The TIN mapping:** `background` and `foreground` → `merge_on_insert = on`, `manual` → off.
    VACUUM merges in every mode.
  - **The equality contract**, the per-cleanup guarantee (R5), the upgrade note, and any missed
    goal with its number.
- [ ] **Step 13: Whole-plan review.** A fresh reviewer checks the diff against §§4–7. Any code change
  here sends the work back to Step 8.
- [ ] **Step 14:** Ledger every ratio and decision, write the report's Design 2 section, and commit
  (both repositories) `write path: Design 2 gate, confirmed defaults, release boundary, README`.
  Merge only on the parent's go.

### Task 12: The follow-on designs' inputs (§8 step 8; nothing implemented)

**Files:** Create `.superpowers/sdd/2026-12-14-write-path/follow-on-inputs.md` on `piece-wp`.

- [ ] **Step 1:** For each §8 follow-on, record the trigger the spec names, the gate numbers that
  bear on it, the task that produced each number, and whether the trigger is met.
  - **Design 1 option c**, if parts leave reader overhead. Inputs:
    - G1's ratio at the default and in the searches column (T11 Step 5);
    - the readers' build share of CPU (T11 Step 5);
    - part counts from EXPLAIN samples (T5, T11);
    - compaction work per row added (T7, T11);
    - query p99 during writes ÷ reads alone.
  - **Design 2 option A**, if B's insert p99 sits above a few ms, and for G3 (R18). Inputs per
    fsync setting:
    - insert p99, service and schedule-charged;
    - at-flush, at-merge and per-outcome p99 and max;
    - the share of p99 transactions that flushed or merged;
    - G3's accounting with misses by reason.
  - **A shared pending tail through `GetNamedDSMSegment`**, if reader CPU at 8 readers still
    matters. Input: Task 11 Step 5's reader CPU and build share.
  - **A merged read view in the cache**, if G3's bound still costs reads. Inputs: peak segment
    counts, reads against segment count, and the reader profile's per-segment share.
  - **VACUUM's per-phase budget** (owner item 5): `vacuum_admission_unchanged`'s measured peak and
    the wide-schema rows.
- [ ] **Step 2:** Add each missed goal (R9) with the stage it points to, the owner's pending choices,
  and the order the numbers suggest, as the author's call for the owner to approve.
- [ ] **Step 3: Commit** `write path: inputs for the follow-on designs`.

---

## Spec coverage (self-review)

| Spec | Task |
|---|---|
| Direction: work is no reason to stop; no regression; Postgres mechanisms | Global Constraints; R9, R11, R17, R26–R29; T12 |
| §2 G1–G4 | T7, T11 (R9, R18); T6 |
| §4.1 records: analyzers; head and CRC; body fields; empty vs NULL; covered and impure; jsonb rule | T2 (`with_row_analyzer`, `PendingRow`, `decode_values`), T1 (layout, R21) |
| §4.1 a record's columns include path sub-columns | T2 (`ColumnTable`, `jsonb_typed_columns_exact`) |
| §4.1 one descriptor per pending build | T2, T3 (t/050 (d)), T4 (parts, straddle) |
| §4.1 format hook; encoded-record limit; nothing oversized published | T2 (R15, R23, `body_limit_exact`, `chain_link_refusals`) |
| §4.1 W0 fails loudly; inline and overflow tests; upgrade note | T2 (t/050 (c)), T10 (catalog step), T11 |
| §4.1 engine API and the property test; every analyzer's terms within the reader's limits | T1 (R1, R2, R21; `ngram_terms_round_trip`, `analyze_row_refuses_what_decode_refuses`, `row_span_total_two_fields`) |
| §4.1 standbys read the primary's terms; `p.bytes` | T2 (t/050 (b)) |
| §4.2 parts by position; new part per tail; compaction; after a flush; wrap-safe positions | T3 (R16), T4 (R20, t/053) |
| §4.2 exact statistics; the leader ships parts; larger lists built by claimants | T3 (reference), T4 (contract, accounting) |
| §4.2 the switch: off keeps endpoint reuse (`Same` and unchanged-endpoint `Moved`, view.rs:80–85); a static list built once per backend | T3 (`off_mode_reuses_across_moved`, `static_list_built_once`, `static_list_reused_on_huge_index`, `accept_range_rule`), T4, T7 |
| §4.3 flush unit; the threshold from {1, 2, 4, 8} MB | T11 (R10, R17) |
| §4.3 the 4× wait and `extend` poll with backoff (edited); wait event; cancel and timeout; no `lock_timeout` | T8 (t/049 (a)–(f)), R4, R29 |
| §4.3 one capped merge per `IndexInfo`; per-range plan; `max_merged_segment_size` and `target_segment_count`; the insert cap; newest run; try-lock | T10 (R5, R19), T9 (`candidates`) |
| §4.3 never an input with exclusions; VACUUM alone changes statistics; inputs checked | T9 (R31: `verified_survives_only_its_mapping`, `bulk_delete_damaged_tid`, `grouping_uses_verified_bounds`), T10 |
| §4.3 what equality means; README | T10 (`equality_contract_after_vacuum`), T11 |
| §4.3 merge memory from the output schema, every live buffer; refused before chain ID or claim | T9 (R14, `merge_live_set_peaks`, `unprepared_merge_is_w0`, `wide_schema_over_budget`), T10 (`budget_underflow`, `scratch_limit_left`, `wide_output_left`, `insert_merge_attempt_peak`) |
| §4.3 lock order; `ambulkdelete` and `merge_all` take the merge lock; input check | T9 (R6, R8) |
| §4.3 what VACUUM still does; retire-then-recycle | T9, T10 (t/051 (g), t/010) |
| §4.3 segment accounting from swaps; G3 unmet | R18 (maintenance operations with ids); T5 (`trace_gaps_detected`); T10 (`copy_64_flushes_target_128`, t/052), T11 |
| §4.3 interrupts: abandon, release the claim, then service; other errors raise; swap survives abort | T9 (`stop_gap_bounded`), T10 (R7; t/051 (a)–(c); `cancel_after_install`, `error_in_region_leaves_claims`, `later_failure_keeps_merge`, t/056) |
| §4.3 counters; segment count; the benchmark reads counters | T10, T5 |
| §5 every row, including index WAL in one scan (edited) and the reads row's two baselines | T5, T7, T11; R11, R26, R28 |
| §5 the added matched gates; equal committed work | T7, T11; R24, R25, R27–R29 |
| §5 goals as gates; the one trade | T7, T11 (R9) |
| §6 tuples judged whole; eligibility first; fallbacks re-judged; confirmation after any change; workloads keep needed options; one optionless | R17, R28; T5 (`tuples.py`), T7, T11 |
| §6 README table; TIN mapping | T11 |
| §7 exactness, crash, interrupts, locks and mutation, no autovacuum cancel, upgrade, standby | T1–T4; T10; T8; T2, T4, T10 |
| §8 order 1–7 | T1, T2, T3–T4, T7, T8–T10, T11, T6 (R12) |
| §8 step 4's instrumentation | T3 (measure, trace), T4 (EXPLAIN counters), T5 (W0m, producers) before T7 |
| §8 step 8, inputs only | T12 |
| §10 calls | "Calls left to the builder" |

## Spec edits (this revision)

| Spec place | Edit | Reason |
|---|---|---|
| §4.3, the 4× wait | a fixed 10 ms `WaitLatch` → a sleep from 1 ms doubling to 10 ms | R29: a fixed 10 ms makes a short hold cost a 10 ms wait; the waiting-insert row now has no allowance, and without shared memory (an anti-goal) the release can't set the waiter's latch, so backoff is how the wake stays prompt |
| §9 call 5 | names the remaining cost: a waiting insert learns of the release up to one sleep late; measured against W0 with matched instrumentation; any cost left goes to the owner | the parent's R29 ruling: remaining cost is an owner trade, and the spec's trade statement listed only `lock_timeout` |
| Header status line | adds the round-4 note | records the edits |

## Review findings (round 4), where each is fixed

| Finding | Disposition | What changed |
|---|---|---|
| C14 analyzer terms the reader rejects | fixed | R21: `max_term_bytes` follows each emission path (ngram and edge_ngram emit uncut grams; only `Chain::emit` cuts); `analyze_row` checks every decoder limit and refuses `analyzed-row-invalid` before anything is written; T1 `ngram_terms_round_trip`, `analyze_row_refuses_what_decode_refuses`, T2 `analyzer_options_round_trip` |
| C15 bulk delete on an unverified file | fixed (design 2) | R31: `bulk_delete` and `merge_all`'s grouping verify every mapping first; a mismatch is rebuilt from the chain and every reference replaced; T9 `bulk_delete_damaged_tid` (heap-checked, reused TID), `grouping_uses_verified_bounds` |
| C13 memo approves another mapping | fixed (design 2) | R31: the result lives in the `SEGMENTS` slot with the mapping, never a path memo; built files verified while copied; T9 `verified_survives_only_its_mapping` |
| C10 simultaneous live memory | fixed | R14: live sets (Inputs, Terms with file writers, clones, per-worker batches and sort workspace, Finalize) and the AM's share `am_heap`, admitted as their sum; sizing pass with a bounded own peak; T9 `merge_live_set_peaks` (small terms, skewed positions, threads 1 and 4), T10 `insert_merge_attempt_peak` |
| I2 publication ownership (Critical) | fixed (parent's transition) | R7: `Publication` states own claims from the first `next_block` (and `finish`); one lock; `Installed` local to `publish`; last check after install; claims transfer once; disarmed at the metapage commit; ordinary cancel releases explicitly; ERROR does only nonthrowing cleanup and leaves claims to `ReclaimInFlight`; T10 `small_output_claims_in_finish`, `cancel_after_install`, `error_in_region_leaves_claims`, t/051 deferred case filled after the last claim |
| C4 fresh large standby reads | fixed | R16: unchanged incarnation and generation accepted at any block count; d ≥ 1 rule in u128; `began_in_recovery`; T3 `accept_range_rule`, T4 t/050 (f) with its negative control |
| C3 fresh standby cache at the boundary | fixed | same rule: a fresh read at an unchanged generation needs no window; T4 t/050 (f)'s fresh large-index reader (`test_validity_blocks = '4294967295'`) |
| C11 unchecked block reads | fixed | `page/blocks.rs` `Walk` for every chain, list, retirement and free-list walk, including the pending head and the tail `link` writes; T2 `walk_refusals`, t/055 |
| C5 repeatable slowdown passes | fixed (parent's ruling) | R28: hard limits stay hard; one τ per class (I 0.005, B 0.01, F 0.02, G 0.03) in the README; ε > τ invalidates calibration; n₁ → n₂ predeclared with false-pass bounds including the rerun; zeros by direction; T5 `test_verdict_rules` with Codex's example |
| I27 preparation on existing paths | fixed (design 1) | R14: `Merge::write_to` and `finish` stay W0's; only the inserter prepares; T0 freezes W0's results; T9 `unprepared_merge_is_w0`, `prepared_walks_once` |
| I28 confirmation can't reproduce the decision | fixed (parent's ruling) | R17: results keyed by binary, tuple and role; preservation, controls and candidates separate; `ORDER` deduplicated (18); higher-priority alternatives rejudged; `Exception_` per named trade; T5 `test_tuples_choose` |
| I29 long loops between polls | fixed (parent's ruling) | R7 and Global Constraints: stop points inside decode, sort, encode, checksum and copy loops; PG flags read on the backend thread; workers on an `AtomicBool`; T9 `stop_gap_bounded`; t/051 cancel before publication vs during the swap |
| I20 per-attempt planning work | fixed | R19: ≤ 64 new mappings, ≤ 4 preparations, ≤ 2 × cap examined bytes per attempt, else `deferred_planning`; claims bounded by count; T10 `deferred_planning_bounded` (warm and cold, partitioned); latency gated in T11 |
| I4 / I12 candidates | fixed | R19: `candidates` shared, in T9, ordered by newest member globally, `Singleton`, saturating trim; T9 `candidates_structured`; T10 `newest_over_budget_tries_older` varies positions under one descriptor; barrier control from another partition |
| I9 value decoding | fixed | `ColKind { element, multi, impure_ok }`; strict texts decode (repeated fields, fields past the prefix, `many` shape refused); T2 `raw_texts_refusals`, `values_shapes_both_kinds` |
| I21 whole-row span limit | fixed | R21: the whole-row span total ≤ 2^32 − 1 in both paths; TIN's `field_tokens` callers listed; T1 `row_span_total_two_fields` |
| C2 parallel tests | fixed | T4: `==>`; Gather or Gather Merge; matcher-only claims zero pending parts; `part_search` audited for every shipped part; `parallel_aggregate_rescan`; incomplete reporting by `test_hold_worker_report` |
| I10 exactness fixtures | fixed | T2 jsonb counts 4/6/7/8 as preservation, `record_prefix_enforced` RED; T3 t/050 (d) compares the parked capture's own answer; T4 t/053 straddles a later separately cached part |
| I6 worker standby claimant | fixed | T10 t/020: leader participation off, one worker, park at `bitbm25-parallel-after-dsm`, the chain point filtered to parallel workers and S1, recycled page asserted; kind-2 likewise |
| I7 crash fixture | fixed | T10 t/010: capture at a separate earlier barrier; actual `claim_lsn` and swap end LSNs; present below F, either complete state above, never partial; disjoint page sets before and after VACUUM |
| C7 maintenance intervals | fixed | R18: operations with ids, `start` and `end` anchors, zero or more bulk deletes; samples reconciled from anchors; sampler leaves the cache untouched; T5 `trace_gaps_detected`; T10 t/052 three shapes |
| I15 test schedule | fixed | polling waits in TAP (t/049 (f) replaces the `vacuum.spec` permutation); flush duration from `measure_waits.flush_us`; `test_validity_blocks` a string; test GUCs i32, bool or string; deferred commit in t/056 |
| I18 measurement producers | fixed | T5 observer matrix and W0m producer call sites; `merge_memory` runs with `--features oracle`; `test_observer_matrix` |
| I22 reader memory | fixed | R25: fresh backend per reader class, lifetime peak read once; scoped heap per participant with a baseline; reference built in a fresh scope after dropping cached parts |
| I23 rows that can't detect regressions | fixed | T5: `static` on the same logical list with no flush; `policy` with achieved bytes asserted; `waits` on a matched contention schedule; `outcomes` provokes each outcome, client-side timed; `disk` from `measure_scratch_peak` |
| I24 limits and workloads | fixed (parent's ruling) | R26: merge-on eligibility ≤ 1.5× its control; WAL against W0 a cost row; a cost-free default meets W0's limits too; R28's table rewritten with classes and exposure |
| I19 G4 open workload | fixed | T6: open files assert 200 rows; each side's expected value is a literal from the driver, checked against the setting and effective reloptions |
| I25 production boundary | fixed (parent's ruling) | R30: the exact packaged artifact on a clean install, PG 17 and 18; marker strings from `mutations.rs` found with `strings`; placeholders for every test GUC; `negative_control` and `diag_skip_input_crc` must fail |
| M4 analyzer bound | fixed | R1: the bound counts only `RowAnalyzer`'s own bytes (≤ 256 B + 32 B per field, excluding the shared schema and analyzers), measured by T1 `row_analyzer_own_bytes` |
| §4.2 regression (off mode, `Moved` with unchanged endpoints) | fixed | T3: off mode reuses under `Same` and `Moved` as view.rs:80–85 does; `off_mode_reuses_across_moved` (on, off, on) |
| I16, I17, I26, M2, M5 | confirmed fixed in round 4 | kept; M5's deferred-commit test moved to TAP (t/056) |
| Review designs 1 and 3 | adopted | as I27 (W0's direct path) and C13/C15 (verification on the mapped object) |
| Review designs 2 and 4 | measured options under G4 | T6 Step 4 item 6 |
| Rulings R7, R14, R17, R26, R28, R29, R30, R31 | reworked as the parent ruled | as above |
| Rulings R1, R16, R18, R19, R21, R25, R27 | repaired | as above |
