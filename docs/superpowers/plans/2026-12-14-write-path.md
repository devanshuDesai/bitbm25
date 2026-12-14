# Write path (analyze at insert, read only what's new, merge in bounded steps) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** steady inserts stop costing searches. Inserters store each row already analyzed. Readers
build only the records that are new since they last looked, as parts that compact in memory.
Inserters do one bounded flush and, at the end of a statement, at most one capped merge. No
inserter queues on a lock a VACUUM holds. Every new behaviour is behind a switch whose default is
decided by its gate against the design's §5 limits, and the README shows both sides of the one
trade.

**Architecture:**
- *Engine (`src/`).* A new `analyzed.rs` holds `AnalyzedField`, `RowAnalyzer::analyze_row` (sharing
  `field_tokens` with `add_row`), the analyzed record section's encoding and `decode_analyzed`. It
  adds `Builder::add_analyzed`, `Merge::finish` (merges in memory) and a public `Segment::write_to`.
  A property test proves that segments built by `add_row` and by `add_analyzed` are equal byte for
  byte. Segment format, scoring and planner are untouched.
- *Extension (`pg/`).*
  - Records: `pending.rs` writes and scans records flagged in bit 30, `row.rs` splits
    `OwnedRow::encode`, and the `pending_analyzed` reloption chooses between the two kinds.
  - Parts: `view.rs` replaces the base-plus-delta cache with per-backend parts keyed by position,
    and `scan/exec/parallel.rs` ships the leader's parts.
  - Merging: a new `merge.rs` holds the merge lock, run planning shared with VACUUM, the inserter
    merge for `aminsertcleanup`, the counters, and the `merge_on_insert` reloption's reader.
  - Locks: `page/manifest.rs` gets a polling structure-lock take and the `ReplaceSegments` input
    check.
- *open-search-bench.* `bench/writes.py` gains settings, counters, size, WAL, autovacuum, reader-RSS
  and standby measurements, plus G1–G3 verdicts. A new `bench/writepath.py` measures single-row
  INSERT per analyzer (with the built-in FTS reference), COPY, and CREATE INDEX wall clock.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates. The engine tests use
their own xorshift generator, as `tests/query_shape.rs` does: no proptest. Python 3.12 runs through
`uv run`. TAP tests are Perl. Isolation specs run through `pg/check.sh`.

**Spec:** `docs/superpowers/specs/2026-12-12-write-path-design.md` (532084d, `specs-wave34`). It is
the authority, and "Your direction" governs every call. Read it whole before any task; § numbers
below are its sections. Evidence: open-search-bench `research/fts/write-path-techniques.md` and
`write-path-checks.md` (main worktree, untracked), and `.superpowers/sdd/2026-12-04-execution-scale/d3.md`
in bitbm25. Where the code and the spec differ in names, the code wins (see "Interfaces verified").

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
    which). Its `config.toml` sets `base_port = 29700` and `base_testing_port = 33700`: servers on
    29717/29718, tests on 33717/33718.
  - Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`, `/bin/df` (`ls`, `du` and `df` are aliased).
  - Everything stays on `/Volumes/ExternalData`. Download and install nothing.
- **Disk.** The drive held about 3 GB free when this plan was written.
  - Every step that builds starts with `/bin/df -h /Volumes/ExternalData`. Under 20 GB free, stop
    and ask the parent.
  - Builds with the analysis features (Tasks 1, 2, 5, 6, 10) need more room, because the lindera
    dictionaries are embedded. Ask the parent before the first one.
  - Each worktree has one `target/`. The gate's two release installs build in one detached worktree,
    `gate-wp/src`, as `gate-esd/setup.sh` does.
- **Machine.** 16 GB, and it falls over under swap.
  - At most three code-running sessions machine-wide, and one cargo build or `cargo pgrx test` at a
    time here.
  - Run `memory_pressure | tail -1` before heavy steps.
  - Test tables stay at or below 50k rows.
  - Gates and benchmarks run only on the parent's go (see "Gate protocol").
- **Where a test can run.** A `#[pg_test]` runs inside one transaction: no `VACUUM`, no committed
  concurrency, no top-level abort. Flushes go through `pending::flush_all` under `structure_lock`,
  and cleanup through `scale_tests::cleanup(index)`. `aminsertcleanup` does run at every SPI
  statement's end, so the per-statement merge rules can be tested as pg tests. Anything needing
  VACUUM proper, autovacuum, a crash, a standby, a top-level abort or two sessions goes to TAP
  (`t/049`–`t/051`, new) or an isolation spec.
- **Test commands.**
  - Engine: `cargo test --test write_path`, and once per engine task
    `cargo test --test write_path --features icu,jieba,chinese-convert,lindera-ja,lindera-ko` (the
    shipped set: every analysis feature except `lindera-zh`).
  - Extension: `cd pg && cargo pgrx test pg18 <name>`, then `pg17`.
  - TAP and isolation: `PGPORT=29718 ./check.sh 18`, then `PGPORT=29717 ./check.sh 17`.
  - Python: `uv run --quiet pytest tests/<file>`.
- **File ownership** (this piece is alone on the write path):
  - Engine: `src/analyzed.rs` (new), `src/seg.rs` (`add_analyzed`, a `commit` helper both paths
    share, `Segment::write_to`), `src/lib.rs` (exports, `Merge::finish`), `src/analyzer.rs` (only
    what `RowAnalyzer` needs), `tests/write_path.rs` (new).
  - Extension, in `pg/src/`: `pending.rs`, `row.rs`, `view.rs`, `am.rs`, `vacuum.rs`, `merge.rs`
    (new), `options.rs`, `descriptor.rs` (the polling `extend`, the per-descriptor `RowAnalyzer`),
    `page/manifest.rs`, `page/meta.rs` (`serial_cmp`), `scan/exec/parallel.rs` (pending shipping
    only), `cache.rs` (the wait event only), `scale.rs` (the reuse default only), `sql.rs` (two
    functions), `testing.rs` (the helpers named per task), `inspect.rs` (`ERROR_PAGES` rows),
    `lib.rs` (`mod merge;`, the transaction callback), and `write_path_tests.rs` (new).
  - Extension tests and docs: `pg/specs/insert_merge.spec` with `expected/insert_merge.out`,
    `pg/t/049_insert_waits.pl`, `050_pending_records.pl`, `051_insert_merge.pl` (all new), new rows
    in `t/010_crash.pl`, a second pass in `t/042_concurrently.pl`, `pg/README.md`, and new pages in
    `pg/docs/errors/` and `pg/docs/functions/`. Plus `docs/llms.txt`.
  - open-search-bench: `bench/writes.py`, `bench/writepath.py` (new), `bench/writepath_rows.py`
    (new), `tests/test_writes.py`, `tests/test_writepath.py` (new), `bench/reports/write-path.md`
    (new).
  - Gate scripts: `/Volumes/ExternalData/gate-wp/` (new, outside any repository).
  - Existing tests this plan turns around are named in the task that turns them.
- **Contract.** `pg/` calls only the engine's public API. A missing capability is added in `src/` by
  an engine step of the task that needs it.
- **Exactness** (spec anti-goal). Rows and scores of every plan equal the single-pending-segment
  plan bit for bit: raw or pre-analyzed records, n parts or one, before or after an inserter merge.
  Every pg test that compares does so against a freshly built index over a copy of the table, as
  `scale_tests::pd_equals_fresh` does.
- **No silent failures** (the user's rule):
  - A corrupt or malformed record raises `index-corrupted`.
  - A refused swap is counted and logged at `LOG`.
  - A skipped or left-over merge is counted.
  - A body of 2^30 bytes or more is refused at insert with an error, never truncated into the flag
    bit.
- **No regression.** §5's limits apply, plus R11's row for reads during inserts.
  - Every new switch is registered off until its gate decides.
  - A switch that fails any row ships off, with its numbers in the README.
  - The gate judges the new code with every switch off ("presence") and with each candidate on.
- **No new durable state** (spec anti-goal): the record flag lives in the existing entry head. No
  metapage field and no `layout_version` bump. The merge lock is a heavyweight lock, not stored.
- **Postgres mechanisms first.**
  - Settings: reloptions settable by `ALTER INDEX`, as GIN's `fastupdate` is.
  - Abort handling: `RegisterXactCallback`.
  - Waits: `WaitEventExtensionNew`, and `ConditionalLockPage` with `WaitLatch` polling (as
    `lazy_truncate_heap` polls for its lock).
  - Inserters only try the merge lock, as `ginInsertCleanup` tries its metapage lock
    (ginfast.c:827).
  - No background worker, no preload, no shared memory.
- **Bounded, interruptible loops; checked conversions.** Every loop over records, parts, manifest
  entries or tokens calls `check_for_interrupts` (or the engine's interrupt) at least every 4,096
  iterations or 1 MB. No `as u16`/`as u32` on a count that can overflow.
- **Diagnostics.** Every refusal goes through `diag::Diag` (pg) or `crate::refused` (engine). Each
  one gets:
  - a stable id;
  - a real SQLSTATE;
  - a HINT ending `See bitbm25 error <id>.`;
  - a page `pg/docs/errors/<id>.md`;
  - an `ERROR_PAGES` row;
  - an `llms.txt` line;
  - for a new engine id, its `ENGINE_IDS` row.

  New SQL functions get a page in `pg/docs/functions/` and an `llms.txt` line
  (`every_function_has_page`).
- **Gate protocol.**
  - Gates run only on the parent's go, with every other code-running session paused, under
    `/Volumes/ExternalData/bench.lock` (`mkdir` and `owner.txt`, as `gate-esd/gate.sh` does).
  - They use copies of the release Postgres `/Volumes/ExternalData/XDG/pg-bench/18.7` in
    `/Volumes/ExternalData/gate-wp/`, on ports 29706 (single-row and COPY), 29707 (A10 data),
    29708 (write-benchmark primary) and 29709 (its standby).
  - Instruction rows follow exec-scale R1's noise rule: a spread above 0.5% means rerun to ten
    pairs, and a result still unclear is "inconclusive".
  - Wall-clock rows alternate W0 and head runs (ABAB…) and compare medians. If the limit lies
    inside the range of the per-pair ratios, rerun to ten pairs (four for write-benchmark runs). A
    result still inside the range is "inconclusive": the switch stays off and the parent takes the
    numbers to the user.
  - Each design gate needs about 16 hours of exclusive machine time.
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Ledger.** `.superpowers/sdd/2026-12-14-write-path/progress.md` in the bitbm25 worktree (tracked,
  as the exec-scale ledger is). It records each task's commit, every ruling, every interface found
  different, and every gate number.

## Interfaces verified at 3896a05

Each location the spec cites was re-read at `3896a05`; drift from the spec's 36ec0e6 citations is
noted. Task 0 re-checks them at the worktree's base, and a mismatch goes into the ledger as
`Ruling (refresh): <assumed> is <actual>`.

- **Engine.**
  - `seg.rs`:
    - `pub struct Builder` (2873); `Builder::new` (2910); `finish` (2979); `write_to` (2984).
    - `add_row(id, texts: &[Option<TextValue>], values: &[Value])` (3030). With one field under
      Collapse it calls `for_each_token` directly; otherwise it calls `field_tokens`.
    - `fn commit` (3085):
      - interrupts every 1,024 rows;
      - sorts `by_text`;
      - `lens[f]` counts emitted terms (dl);
      - `exts[f] = max(p + 1)` (3121; the spec says 3119);
      - `field.ext.push` when the extent exceeds dl (3157–3158);
      - then lexicon key, row delta, tf, position gaps.
    - `pub struct Segment(pub(crate) Arc<Index>)` (1147) has no public writer; `Index::write_to`
      (1848) is crate-internal.
  - `analyzer.rs`: `ANALYSIS_VERSION = 2`; `pub fn field_tokens(a, gaps, value: TextValue, f)`.
  - `lib.rs`:
    - statistics sums over parts (1441–1456; the spec says 1443–1455);
    - `merge_plan` (2651);
    - `pub struct Merge` (2671): `new`, `in_schema`, `memory_needed`, `threads`, `memory`,
      `scratch`, `interrupt`, `write_to`. There is no in-memory result.
- **Extension.**
  - `pending.rs`:
    - head of 24 bytes, `OVERFLOW = 1 << 31`;
    - `append` (40), `link` (74);
    - ordinal `wrapping_add` (107, 343);
    - `FLUSHES` (149), `FLUSH_ROWS = 16_384` (152);
    - `maybe_flush` (157), `flush_all` (181), `range_of_row` (202), `scan` (285).
  - `view.rs`:
    - `thread_local!` (21–26);
    - `struct PendingCache` (31);
    - `fn between` (42–45): tuple order, not wrap-safe. The spec places it at pending.rs:107/343,
      which are the wrapping adds it fails to account for.
    - `pending_segments` (73).
  - `am.rs`: `aminsert` (184–217), `descriptor::extend` call (206); no `aminsertcleanup`.
  - `vacuum.rs`:
    - `bulk_delete` (26), structure lock at 36;
    - `cleanup` (83);
    - `budget()` (118);
    - the "only this VACUUM changes exclusions" comment (131–134; the spec says 130);
    - `merge_all` (146–218; the spec says 144–216);
    - `merge_groups` (224), `merge` (244).
  - `page/manifest.rs`:
    - `Delta::ReplaceSegments { inputs: Vec<u64>, output, claims }` (75);
    - `swap` (234), whose `ReplaceSegments` arm (262–276) silently ignores a missing input;
    - `structure_lock(rel, wait)` (362).
  - `page/meta.rs`: `PendingPos { block, ordinal: u32, offset: u16 }` (17).
  - `page/chain.rs`: `walk` (249) errors `Length` on a byte-count mismatch; `read_chain` (277).
  - `descriptor.rs`:
    - `engine_schema` (699), `builder()` (721);
    - `read_descriptor` (792) and its `ANALYSIS_VERSION` check (808);
    - `engine_schema_of` (821);
    - `extend` (890), blocking structure lock at 892.
  - The spec's "parallel.rs" is `pg/src/scan/exec/parallel.rs`: `publish` (363), whose pending
    kind is chosen at 375–386 and whose `view::pending_bytes` call (380) rebuilds the segment.
  - `row.rs`: `from_datums` (286), `add_to` (372), `encode` (383), `decode` (408).
  - `options.rs`: `flush_bytes` (398), `Raw` (`retired` at 417), `register` (432), the `amoptions`
    elts (693).
  - `scale.rs`: `ENABLE_PENDING_REUSE` (20), `PARALLEL_PENDING_BYTES` (46).
  - `cache.rs`: `register_events` (84–106), builder lock on a chain's first block (361–385),
    `Draft`, whose temporary file is removed on drop (395).
  - `diag.rs`: `engine_interrupt` (622).
  - `build.rs`: `split_by_cap` (659).
  - `page/alloc.rs`: a claim's owner is `GetCurrentTransactionId()`, and `ReclaimInFlight` frees
    the claims of owners no longer in progress.
- **Postgres** (17.12 and 18.7 sources under `/Volumes/ExternalData/XDG/pgrx-w2/`):
  - `index_insert_cleanup` calls `aminsertcleanup` unconditionally (indexam.c:241–248).
  - It is called from `ExecCloseIndices` (once per statement per index), from `validate_index`
    (CREATE INDEX CONCURRENTLY), and per applied change in a logical apply worker.
  - PG 18's lock manager has no page-lock special case: holding one page lock while taking another
    is allowed.

## Plan rulings

Each ruling is the smallest change that keeps the spec's intent where the spec cannot be built as
written, or where it is silent on something the build must decide.

- **R1. `analyze_row` lives on a schema-level `RowAnalyzer`, not on `Analyzer`.**
  - Why: an `Analyzer` knows one tokenizer chain. A row's analysis also needs each field's gaps
    mode and whether it stores positions, which are in `Schema.fields`.
  - What: `RowAnalyzer::new(Arc<Schema>)`, whose `analyze_row(texts, out)` appends the engine-owned
    analyzed section. `decode_analyzed` reads that section back into `AnalyzedField`s for
    `add_analyzed`. pg's record body is that section followed by `OwnedRow`'s values-and-impure
    half, which is byte-identical to today's.
  - Cost if wrong: names differ from the spec's sketch; nothing else.
- **R2. Three engine additions beyond the spec's list:**
  - `Merge::finish(self) -> io::Result<Segment>`: compaction merges in memory, and `Merge` today
    only writes bytes;
  - a public `Segment::write_to`: the parallel leader ships parts it already built, and today only
    the crate can write a segment;
  - `decode_analyzed`.

  Cost if wrong: three more public items to keep stable.
- **R3. "The previous release's binary" is W0 (`3896a05`), since 0.1.0 is unreleased.**
  - t/050's old-binary case runs when `BITBM25_PREV_INSTALL` names a Postgres 18.7 install with
    W0's extension. Task 6's `gate-wp/pg-base` is such an install.
  - Without the variable the case is a TAP `skip` with that reason in the output, not a pass.
  - Task 2 runs it with the variable set and ledgers the output, and Task 10 runs it again on the
    final code.
  - Cost if wrong: a CI run without the variable doesn't exercise the case.
- **R4. The inserter merge's install-and-swap takes the structure lock by polling** (the same loop
  as the 4× wait and `extend`).
  - Why: the spec says "take the structure lock only for install plus `ReplaceSegments`". Taken
    blocking, that would queue behind cleanup's flush or `Recycle` in an autovacuum worker and,
    past `deadlock_timeout`, cancel it. That breaks §4.3's rule that no inserter waits in the lock
    queue on a lock a VACUUM holds.
  - Cost if wrong: none to correctness. `lock_timeout` doesn't bound this wait either; the README
    says so.
- **R5. The spec's per-backend flag is a set of index OIDs.**
  - Why: one statement can flush several bitbm25 indexes (two indexes on a table, or a partitioned
    table's partitions), and each gets its own `aminsertcleanup`.
  - `maybe_flush` adds the index after a flush it made. `aminsertcleanup` removes it and merges.
  - A `RegisterXactCallback` empties the set at top-level abort (`XACT_EVENT_ABORT`,
    `XACT_EVENT_PARALLEL_ABORT`), so a statement that errored merges nothing, as §4.3 says.
  - A statement that errors inside a subtransaction leaves its entry, and the next statement on
    that index in the same transaction merges once.
  - Cost if wrong: that rare extra capped merge.
- **R6. Merge-lock tag:** `LockPage(index, InvalidBlockNumber, ExclusiveLock)`. Block 0xFFFFFFFF is
  never a page, so it collides with neither the structure lock (block 0) nor a cache builder lock (a
  chain's first block). Cost if wrong: none known (§10 leaves the tag to the builder).
- **R7. An interrupted inserter merge.**
  - It uses `diag::engine_interrupt`, as flushes and VACUUM's merges do. A cancel or
    `statement_timeout` raises Postgres's error inside the merge.
  - The unwind drops the chain writer and the cache draft (its temporary file is removed on drop).
    So the merge is abandoned and then the interrupt is serviced, in that order.
  - Its claims stay in flight under the aborting transaction until the next VACUUM's
    `ReclaimInFlight` frees them. Only a manifest swap or `ReclaimInFlight` can free a claim, and
    the backend is mid-error.
  - Cost if wrong: one capped merge's pages are unusable until the next VACUUM.
- **R8. The input check.**
  - `ReplaceSegments.inputs` becomes `Vec<MergeInput { chain_id, exclusion: Option<u64> }>`: each
    input's exclusion chain id as the merge read it.
  - `swap` refuses when any input is missing or its exclusion differs. On refusal it adds no
    output, frees every page of the claims (no manifest ever named them), and returns
    `Swapped { refused: true, .. }`.
  - The caller removes the cache file it installed (`cache::remove`), counts the refusal, and logs
    it at `LOG`. A refusal inside an autovacuum worker would otherwise be visible only in that
    worker's process-local counter.
  - Cost if wrong: one extra manifest write per refusal, which only a bug can cause.
- **R9. Goals vs switches.** G1–G3 are judged at Design 2's gate (Task 10) with every switch at its
  candidate default, and recorded at Design 1's gate.
  - A missed goal doesn't turn off a switch that passes every regression row: goals are targets,
    §5 is the regression bar.
  - A missed goal goes into the README with its number and into Task 11's inputs: G2 points to
    option A, G1 to option c and the shared tail, G3 to the merged view.
  - Cost if wrong: a default ships that meets §5 but misses a goal, visibly.
- **R10. Threshold fallback.** The spec picks the largest of {1, 2, 4, 8} MB that meets G2.
  - If none meets G2, the default is the size with the lowest insert p99 among sizes whose
    regression rows all pass. Ties go to the larger size.
  - If no size passes, it stays 4 MB.
  - Cost if wrong: a default that misses G2, recorded as such.
- **R11. Reads during inserts are a regression row.**
  - Why: §5 has no row for query throughput and query p99 during the write benchmark's write phase.
    Without one, a small threshold with `merge_on_insert` off could pass §5 while multiplying
    segments, which your direction rules out.
  - The row: query QPS during the write phase ≥ 1.0× W0's, and query p99 ≤ 1.0×, under the noise
    rule, at fsync on and off.
  - Cost if wrong: the gate rejects a configuration that §5's rows alone would allow.
- **R12. G4 runs before Design 1's gate** (Task 5). §8 allows "any time after step 2", and this way
  `pending_analyzed`'s default is judged on the final insert path. Cost if wrong: none.
- **R13. Standby rows are measured in dedicated runs at `fsync = off`.**
  - What: W0 against head, with one local streaming standby.
  - Why: on one laptop, a standby's replay competes with the primary for the same cores, and under
    `fsync = on` the shared disk would be measured twice. The goal runs carry no standby, so G1/G2
    measure the primary alone, as D3's runs did.
  - Cost if wrong: a standby regression that shows only under `fsync = on` goes unseen.
- **R14. The inserter merge's memory budget is `budget()` (`maintenance_work_mem`), as VACUUM's.**
  - Why: §4.3 is silent. A capped merge needs about 80 bytes per input row, which `work_mem`'s
    4 MB default would usually refuse.
  - Only the merge-lock holder merges, so at most one inserter per index uses it at a time. A run
    that needs more is left to VACUUM and counted in `left_to_vacuum`.
  - Cost if wrong: an INSERT's statement end can use up to `maintenance_work_mem`.

## Calls left to the builder (§10), made here

- **Record layout** (the engine owns it; G4 may change it, and the property test and `decode_analyzed`
  follow). The starting layout:
  1. a varint count of present fields;
  2. per field, ascending: varint field number, varint `dl`, varint `extent - dl` (0 = not recorded,
     as `commit` records it only when it exceeds dl), varint term count;
  3. per term: varint shared-prefix length, varint suffix length, the suffix bytes, varint tf;
  4. when the field stores positions, each term's tf positions as varint gaps.

  pg puts `OwnedRow`'s values and impure columns after it, encoded as today.
- **Compaction rule:** merge the newest two parts while the newer holds at least as many rows as
  the older (§4.2's rule). Task 6 records part counts. A different ratio is a ledgered change only
  if the gate's numbers favour it.
- **Merge-lock tag:** R6.
- **Counter function:** `bitbm25.backend_merges() RETURNS TABLE(merges bigint, skipped_busy bigint,
  left_to_vacuum bigint, refused bigint)`, process-local like `backend_flushes`. Alongside it,
  `bitbm25.segment_count(index regclass) RETURNS bigint` reads the manifest only.
- **Buffer reuse:** one `RowAnalyzer` per descriptor per backend, cached next to `engine_schema_of`'s
  schema. Its scratch is reused across rows.
- **Test files:** as listed under "Files".
- **`ambulkdelete` and missing cache files:** unchanged. It still builds them under the structure
  lock, and now under the merge lock too. This plan doesn't shorten that hold (spec call 5).

## Open for the user

1. **Spec call 6**, `pending_analyzed` defaulting on, which the spec asks to check in plan review.
   The plan makes it "on if every regression row passes" (Task 6).
2. **R11**, a regression row the spec doesn't list.

## Review Focus

1. **Pending ordinals wrapping past u32.** Parts are ordered by position. An ordinal crossing
   0xFFFFFFFF → 0 mid-list must keep the order, the straddle rule, and the parallel leader's
   shipped range. Tests: `serial_cmp_wraps` and `parts_across_ordinal_wrap`, the latter through a
   test helper that sets the tail ordinal to `u32::MAX - 2` before inserting (Task 3).
2. **Non-NULL values that analyze to no terms, against NULL.** The inputs: `''`, `' '`, stop words
   only under `stop=english`, `ARRAY[]::text[]`, `ARRAY['']`, `ARRAY[NULL]::text[]`, and a token
   longer than `maxtoken` under `long=discard`. Each counts toward N and the length sum exactly as
   `add_row` counts it. Tests: the property test's generator always includes them
   (`analyzed_rows_build_identical_segments`, Task 1); `zero_term_rows_exact` (Task 2).
3. **Pre-analyzed records that overflow**: both flag bits set, with positions, under CRC
   corruption, and in front of the old binary. Tests: `analyzed_overflow_round_trip`,
   `analyzed_overflow_crc_checked` (Task 2); t/050 (c) on an inline and an overflow record
   (Task 2).
4. **`pending_analyzed` toggled by `ALTER INDEX` between statements of different sessions,** while
   readers hold parts that mix raw and analyzed records and compact across the boundary. Tests:
   `mixed_lists_exact` (Task 2), `parts_over_toggled_records` (Task 3).
5. **CREATE INDEX CONCURRENTLY and REINDEX CONCURRENTLY under inserter merges.** `validate_index`
   calls `ambulkdelete`, which now takes the merge lock, and `aminsertcleanup`, which may merge.
   Tests: t/042's second pass with `merge_on_insert = true` and concurrent inserters (Task 9).

---

## Files

Engine (`src/`): `analyzed.rs` (new: T1, T5), `seg.rs` (T1, T3), `lib.rs` (T1, T3), `analyzer.rs`
(T1, T5); `tests/write_path.rs` (new: T1, T3, T5).

Extension (`pg/`):
- `src/pending.rs` (T2, T7, T9), `src/row.rs` (T2), `src/view.rs` (T2, T3), `src/am.rs` (T2, T9),
  `src/vacuum.rs` (T8), `src/merge.rs` (new: T8, T9);
- `src/options.rs` (T2, T6, T9, T10), `src/descriptor.rs` (T2, T7), `src/page/manifest.rs` (T7,
  T8), `src/page/meta.rs` (T3), `src/scan/exec/parallel.rs` (T2, T3), `src/cache.rs` (T7);
- `src/scale.rs` (T6), `src/sql.rs` (T9), `src/testing.rs` (T2, T3, T8, T9), `src/inspect.rs` (T2,
  T8), `src/lib.rs` (T2, T8, T9), `src/write_path_tests.rs` (new: T2, T3, T8, T9);
- `src/scale_tests.rs`, where T3 turns the `pending_delta_*` tests around, and
  `src/parallel_tests.rs` (T3);
- `specs/insert_merge.spec` and `expected/insert_merge.out` (new: T9), `t/049_insert_waits.pl`
  (new: T7), `t/050_pending_records.pl` (new: T2), `t/051_insert_merge.pl` (new: T9),
  `t/010_crash.pl` (T9), `t/042_concurrently.pl` (T9);
- `README.md` (T6, T7, T10), `docs/errors/*` (T1, T2, T8), `docs/functions/backend_merges.md` and
  `segment_count.md` (new: T9), `docs/llms.txt`.

open-search-bench (`wp-bench`): `bench/writes.py`, `bench/writepath.py` (new),
`bench/writepath_rows.py` (new, ported from bitbm25-wpcheck's `bench/wpcheck/gen_rows.py` and
`cjk_rows.py`), `tests/test_writes.py`, `tests/test_writepath.py` (new) (T4);
`bench/reports/write-path.md` (new: T5, T6, T10).

Gate scripts: `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}` (T4).

Ledger: `.superpowers/sdd/2026-12-14-write-path/progress.md` (T0 onward),
`follow-on-inputs.md` (T11).

---

### Task 0: Pre-flight

**Files:** Create the ledger.

- [ ] **Step 1:** Create both worktrees as in "Branches and worktrees". Check that `es-bench`'s tip
  is still `0d63f16`, and ledger it if not.
- [ ] **Step 2:** Clone the pgrx home (ask the parent which one is free), set its ports, and record
  `/bin/df -h /Volumes/ExternalData` (stop under 20 GB).
- [ ] **Step 3:** Re-check every location in "Interfaces verified" at the worktree's base, and
  ledger any difference.
- [ ] **Step 4:** Baseline at W0:
  - `cargo test --test analysis --test contract` (engine);
  - `cd pg && cargo pgrx test pg18`;
  - `PGPORT=29718 ./check.sh 18`.

  Ledger every failure that predates this plan, so later tasks don't own it.
- [ ] **Step 5: Commit** `write path: ledger and pre-flight`.

---

# Design 1: pre-analyzed records and per-backend parts

### Task 1 (engine): `analyze_row`, `add_analyzed`, the property test

**Files:** Create `src/analyzed.rs`, `tests/write_path.rs`. Modify `src/seg.rs` (`add_analyzed`; the
per-row posting push factored out of `commit` so both paths share it), `src/lib.rs` (`mod analyzed;`
and the exports), `pg/docs/errors/analyzed-row-invalid.md` with its `ENGINE_IDS` row, and
`docs/llms.txt`.

**Interfaces:**
```rust
// src/analyzed.rs, re-exported: pub use analyzed::{AnalyzedField, RowAnalyzer, decode_analyzed};
/// One text field of one row, analyzed: what `Builder::commit` derives from its tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnalyzedField {
    pub dl: u32,       // terms emitted (commit's lens[f])
    pub extent: u32,   // largest position + 1 (commit's exts[f]); equals dl when not recorded
    terms: Vec<u8>, ends: Vec<u32>, tfs: Vec<u32>, positions: Vec<u32>, // ascending distinct terms
}
impl AnalyzedField {
    pub fn len(&self) -> usize;
    pub fn term(&self, i: usize) -> (&[u8], u32 /* tf */, &[u32] /* positions; empty without */);
}
/// Analyzes rows of one schema exactly as `Builder::add_row` would, into the record section.
pub struct RowAnalyzer { /* Arc<Schema>, scratch reused across rows */ }
impl RowAnalyzer {
    pub fn new(schema: Arc<Schema>) -> RowAnalyzer;
    /// Called every 65,536 tokens; analysis fails with `Interrupted` once it returns true.
    pub fn interrupt(&mut self, f: impl Fn() -> bool + 'static);
    /// Appends the analyzed section of `texts` (one per schema field; None = NULL) to `out`.
    pub fn analyze_row(&mut self, texts: &[Option<TextValue>], out: &mut Vec<u8>) -> io::Result<()>;
}
/// Reads a section written under a schema with at most `schema.fields.len()` fields (a field
/// added since, a jsonb path, decodes as None) into `out`, reusing its buffers. Returns the bytes
/// read. Malformed input is `InvalidData`, refusal id `analyzed-row-invalid`.
pub fn decode_analyzed(schema: &Schema, bytes: &[u8], out: &mut Vec<Option<AnalyzedField>>) -> io::Result<usize>;
// src/seg.rs
impl Builder {
    /// `add_row` from analyzed fields: the same limits, interrupts, lexicon keys, lengths, extents
    /// and postings. Checks what `commit` guarantees: terms strictly ascending, tf >= 1,
    /// positions per term ascending and below the extent, present exactly when the field stores
    /// them (`InvalidData`, `analyzed-row-invalid`).
    pub fn add_analyzed(&mut self, id: u64, fields: &[Option<AnalyzedField>], values: &[Value]) -> io::Result<()>;
}
```
`analyze_row` tokenizes through `field_tokens` for every field, the single-field Collapse case
included. It computes `dl`, extent, tf and positions as `commit` does, then sorts and de-duplicates
per field. `add_row`'s own path stays as it is (REINDEX's row in §5 guards it).

- [ ] **Step 1: Write the failing tests** (`tests/write_path.rs`, the xorshift `Rng` of
  `tests/query_shape.rs`):
  - `analyzed_rows_build_identical_segments` (§4.1's property test). The cases:
    - analyzers: every analyzer `tests/analysis.rs::every_tokenizer()` lists for the build, each
      also with ` stop=english stem=english` and with ` case=preserve` where it parses (copy the
      list into the file);
    - positions on and off;
    - schemas: one field; three fields, one of them `Many` under each gaps mode; and one with
      covered values and an impure column.

    Each case is 300 random rows from a vocabulary that mixes ASCII, accents, CJK, Hangul and
    emoji. The rows always include Review Focus 2's inputs, repeated terms, NULL fields, and every
    field NULL. Segment A is built by `add_row`. Segment B is built by `analyze_row`, then
    `decode_analyzed`, then `add_analyzed`. `write_to` bytes must be equal. Seeds 0..8, and the
    whole run stays under 90 s at the test profile.
  - `analyzed_section_round_trips`: `decode_analyzed(analyze_row(x))` gives fields whose
    `term(i)`s, `dl` and `extent` equal those derived from `field_tokens` directly, for the same
    rows.
  - `analyzed_section_under_wider_schema`: a section written under 2 fields decodes under 4 with
    fields 2 and 3 None, and builds a segment byte-equal to `add_row` with those fields NULL.
  - `analyzed_section_refusals`: truncated bytes, terms out of order, tf 0, positions past the
    extent, and positions present for a field without them each give `InvalidData` with id
    `analyzed-row-invalid`; `decode_analyzed` under a schema with fewer fields than the section
    names does too.
  - `analyze_row_interrupts`: a 1M-token text with `interrupt(|| true)` gives `Interrupted`.
- [ ] **Step 2: Run** `cargo test --test write_path` → fails (no such items).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test write_path`, then with the shipped features (check disk
  first). Then run the existing engine suites (`cargo test`) → pass.
- [ ] **Step 5: Commit** `engine: RowAnalyzer::analyze_row and Builder::add_analyzed, proven equal to add_row`.

### Task 2 (pg): Records in `aminsert`, the flush and readers' full builds

**Files:**
- Modify:
  - `pg/src/pending.rs`: the `ANALYZED` flag, `PendingRow`, `scan`, `append`, `decode_rows`,
    `flush_all`;
  - `pg/src/row.rs`: split `encode` and `decode`;
  - `pg/src/am.rs`: analyze in `aminsert`;
  - `pg/src/view.rs`: full builds from `PendingRow`;
  - `pg/src/scan/exec/parallel.rs`: claimants build from `PendingRow`;
  - `pg/src/descriptor.rs`: `with_row_analyzer`;
  - `pg/src/options.rs`: the `pending_analyzed` reloption;
  - `pg/src/testing.rs`: `test_pending_kinds`, `test_pending_bodies`;
  - `pg/src/inspect.rs` and the error page `pending-record-too-large`;
  - `pg/src/lib.rs`: `mod write_path_tests;`;
  - `pg/README.md` ("How it stores and maintains the index": records, the upgrade note);
  - `docs/llms.txt`.
- Create: `pg/src/write_path_tests.rs`, `pg/t/050_pending_records.pl`.

**Interfaces:**
```rust
// pending.rs
const ANALYZED: u32 = 1 << 30;      // head's body length: bit 31 OVERFLOW, bit 30 ANALYZED
const LEN: u32 = ANALYZED - 1;      // the length bits; a body of 2^30 bytes or more is refused
pub(crate) enum PendingBody {
    Raw(OwnedRow),
    Analyzed { fields: Vec<Option<bitbm25::AnalyzedField>>, values: Vec<bitbm25::Value<'static>>, impure: Vec<u16> },
}
pub(crate) struct PendingRow { pub(crate) tid: u64, pub(crate) schema: bitbm25::SchemaId, pub(crate) body: PendingBody }
impl PendingRow {
    pub(crate) fn values(&self) -> &[bitbm25::Value<'static>];          // routing, index-only output
    pub(crate) fn add_to(&self, b: &mut bitbm25::Builder) -> std::io::Result<()>; // mark_impure, then add_row or add_analyzed
}
pub(crate) fn append(index: &PgRelation, tid: u64, row: &OwnedRow, desc: &Descriptor, analyzed: bool);
pub(crate) fn read_pending(index: &PgRelation, r: &PendingRef) -> Vec<PendingRow>;      // was Vec<(u64, SchemaId, OwnedRow)>
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Descriptor) -> Vec<PendingRow>;
// row.rs: encode = encode_texts ++ encode_values, byte for byte as today
impl OwnedRow {
    pub(crate) fn encode_texts(&self, out: &mut Vec<u8>);
    pub(crate) fn encode_values(&self, out: &mut Vec<u8>);  // values, then impure columns
}
pub(crate) fn decode_values(desc: &Descriptor, b: &[u8]) -> Result<(Vec<Value<'static>>, Vec<u16>), Corrupt>;
// descriptor.rs: one RowAnalyzer per descriptor per backend (beside engine_schema_of's cache)
pub(crate) fn with_row_analyzer<T>(desc: &Descriptor, f: impl FnOnce(&mut bitbm25::RowAnalyzer) -> T) -> T;
// options.rs: bool reloption, ShareUpdateExclusiveLock, outside the descriptor and fingerprint,
// registered default false until Task 6; read from Raw without decoding the rest
pub(crate) fn pending_analyzed(index: &PgRelation) -> bool;
// testing.rs: one entry per record between head and tail, 'raw' | 'analyzed', '+overflow' when long
fn test_pending_kinds(index: pg_sys::Oid) -> Vec<String>;
```
How the pieces behave:
- `aminsert` analyzes after the final descriptor is known, that is, after `extend` and the second
  conversion.
- The body is built before `link` takes any buffer lock, so a slow analyzer holds no lock.
- `scan` masks `LEN` everywhere it reads a length (inline length, `ChainRef.bytes`), and carries
  each entry's kind.
- `p.bytes` still counts body bytes.
- A decode failure of either kind raises `index-corrupted`, with the engine's message as detail.
- `bitbm25.verify` decodes every record of either kind.
- The flush routes by `PendingRow::values()` (pending.rs:202), unchanged.
- The pages a full build reads are `view::build_pending`, `pending_builder`, `pending_bytes`, and
  parallel's `pending_from_entries`.

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`; tables and comparisons follow
  `scale_tests::pd_table`/`pd_equals_fresh`; `max_mutable_segment_size = 67108864` unless stated):
  - `analyzed_records_exact`: with `pending_analyzed = true`, 300 inserts. `test_pending_kinds` is
    all `analyzed`, and 20 queries' (id, score bits) equal a fresh index. Then `flush_all`: the new
    segment's answers equal the fresh index. Run positions off and on, and under `standard`,
    `whitespace` and `standard stem=english stop=english`.
  - `raw_records_unchanged_when_off`: with the option off, each record body is byte-equal to
    `OwnedRow::encode` of the same row (`test_pending_bodies` returns the bodies).
  - `mixed_lists_exact` (Review Focus 4): batches of 50 with `ALTER INDEX .. SET (pending_analyzed
    = ..)` toggled between them. Kinds alternate per batch. Queries equal fresh before and after
    `flush_all`.
  - `zero_term_rows_exact` (Review Focus 2): a table with `body text` and `tags text[]`, holding
    Review Focus 2's values beside NULLs and normal rows. `index_info`'s row count and length sum
    for the pending rows, and every query's scores, equal the raw-record index and the fresh index.
  - `analyzed_overflow_round_trip` (Review Focus 3): a 200 kB body with positions gives
    `analyzed+overflow`. Queries equal fresh, and `flush_all` takes it.
  - `analyzed_overflow_crc_checked`: corrupt one byte of that record's chain (as
    `pending2_tests::overflow_crc_checked`) → `index-corrupted`.
  - `jsonb_paths_between_records`: following `pending2_tests::insert_discovers_path`, records
    written before a new jsonb path decode NULL for it. Queries on the new path, and on the old
    ones, equal fresh.
  - `partition_by_flush_from_records`: a `partition_by` index whose analyzed records span three
    ranges. `flush_all` writes one segment per range touched (as `partition_by_tests` asserts), and
    rows equal fresh.
  - `body_length_refused`: the head encoder refuses `1 << 30` with `pending-record-too-large`
    (54000, program_limit_exceeded). This is a unit test of the encoder function, since no test row
    can be 1 GiB.
  - `t/050_pending_records.pl`:
    - (a) Upgrade (§7). With `BITBM25_PREV_INSTALL`: a node on W0 builds an index and appends raw
      records. A backup restored on the new binary (`init_from_backup`) sets
      `pending_analyzed = true`, inserts more, and answers `test_check` exactly over the mixed
      list. Then VACUUM, and `verify`. Without the variable, the same runs on the new binary with
      the option toggled.
    - (b) Standby: a streaming standby answers `test_check` exactly over analyzed records, before
      and after the primary flushes them.
    - (c) The old binary (R3; skip without the variable). The new node writes one inline and one
      overflow analyzed record in two indexes. A backup restored on W0's install makes each
      index's query fail with an error, which must not be a crash: `SELECT 1` still answers after
      each.
- [ ] **Step 2: Run** `cargo pgrx test pg18 analyzed_` (and the rest by name) → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests and the pending, row, partition_by and parallel suites on 18
  and 17. Then `./check.sh 18` with `BITBM25_PREV_INSTALL` unset, and t/050 once with it set to
  `gate-wp/pg-base` → pass. Ledger t/050 (c)'s errors verbatim.
  - `pg-base` is W0's install. Make it by `gate-esd/setup.sh install`'s procedure (a copy of
    `pg-bench/18.7` and W0's `cargo pgrx install --release`), with the shipped features so Task 6
    reuses it. Task 4 turns that procedure into `gate-wp/setup.sh`.
  - If the old node refuses the restored data directory (a `pg_control` mismatch between the
    release build and pgrx's 18.7), clone `$PGRX_HOME/18.7/pgrx-install` instead, install W0 into
    the clone, and ledger the switch.
- [ ] **Step 5: Commit** `pg: pre-analyzed pending records behind pending_analyzed`.

### Task 3 (engine + pg): Per-backend parts, wrap-safe positions, the leader ships its parts

**Files:**
- Modify:
  - `src/lib.rs`: `Merge::finish`;
  - `src/seg.rs`: `Segment::write_to`;
  - `tests/write_path.rs`;
  - `pg/src/page/meta.rs`: `serial_cmp`;
  - `pg/src/view.rs`: `PendingParts` replaces `PendingCache`, and `between` goes;
  - `pg/src/scan/exec/parallel.rs`: `publish` and `open` take n shipped parts;
  - `pg/src/testing.rs`: `test_pending_parts`, `test_pending_counters`, `test_set_pending_ordinal`;
  - `pg/src/write_path_tests.rs`, `pg/src/parallel_tests.rs`;
  - `pg/README.md`: the `bitbm25.enable_pending_reuse` row at line 464.
- Turn around: `scale_tests::pending_delta_equals_fresh`, `pending_delta_across_flush` and
  `pending_reuse_off` (base-plus-delta counters), replaced by the tests below.

**Interfaces:**
```rust
// engine
impl Merge { /// The merged segment in memory: no scratch, no budget (`memory` set → InvalidInput).
             pub fn finish(self) -> io::Result<Segment>; }
impl Segment { /// The segment's bytes, as `Builder::write_to` would have written them.
               pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64>; }
// page/meta.rs: serial-number order, wrap-safe while two positions are within 2^31 pages
impl PendingPos { pub(crate) fn serial_cmp(&self, other: &PendingPos) -> std::cmp::Ordering; }
// view.rs: key unchanged (spc, db, relnumber, incarnation, chain id); no generation in it
struct PendingPart { from: PendingPos, to: PendingPos, rows: u64, segment: Segment }
struct PendingParts { parts: Vec<PendingPart> }   // oldest first, contiguous, from = the head
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PENDING_PART_BUILDS: AtomicU64;   // parts built from records
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PENDING_ROWS_ADDED: AtomicU64;    // records added to parts
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PENDING_COMPACTIONS: AtomicU64;
// parallel.rs: pending_kind 1 = the leader's parts: u32 count, per part u64 length then bytes,
// total ≤ bitbm25.parallel_pending_bytes; nparts = entries + that count
#[cfg(any(test, feature = "pg_test"))] pub(crate) static PARALLEL_PARTS_SHIPPED: AtomicU64;
```
How the parts are kept (`bitbm25.enable_pending_reuse = on`):
- After a flush moves the head to h, parts ending at or before h are dropped. A part straddling h
  is dropped and [h, its end) rebuilt.
- When the tail is past the newest part's end, the new records become one new part. Analyzed
  records go through `add_analyzed`, raw ones through `add_row`.
- Then, while the newest part holds at least as many rows as the one before it, the two are merged
  by `Merge::in_schema(current schema, ..).finish()`.
- A generation bump alone (merge, exclusion swap, `Recycle`, descriptor extension) keeps every
  part.
- The part bookkeeping is a pure function over (parts, head, tail) → actions, so the straddle case
  can be tested directly: `flush_all` always moves the head to a tail at or past any part a backend
  has built.
- Off: one pending segment per query, built from records (Task 2).
- The parallel leader serializes its parts (`Segment::write_to`) instead of rebuilding
  (parallel.rs:380). Over the cap, claimants build from entries, as today.

- [ ] **Step 1: Write the failing tests:**
  - Engine:
    - `merge_finish_equals_write_to`: `Merge::finish` then `write_to` gives the same bytes as
      `Merge::write_to`.
    - `segment_write_to_equals_builder`: a built segment's `write_to` bytes equal
      `Builder::write_to`'s.
  - pg, with reuse on:
    - `serial_cmp_wraps`: these orders hold:
      - (u32::MAX, 5) < (0, 0) < (1, 0);
      - (7, 3) < (7, 4);
      - equal positions compare equal.
    - `pending_parts_equal_fresh`: eight batches of 50 inserts. After each, 20 queries equal the
      fresh index. `test_pending_parts` reads [50], [100], [100, 50], [200], [200, 50],
      [200, 100], [200, 100, 50], [400]. `PENDING_PART_BUILDS` rises by 1 and `PENDING_ROWS_ADDED`
      by exactly 50 per batch (no record is added twice).
    - `parts_survive_generation_bump`: between batches, `bitbm25.test_republish` (a descriptor
      swap, so a new generation) and a bulk delete's exclusion swap on a segment. Neither raises
      `PENDING_PART_BUILDS` nor `PENDING_ROWS_ADDED`, and rows equal fresh.
    - `parts_after_flush`: `flush_all` then a batch. The old parts are gone and a single new part
      holds the batch. The pure function's straddle case, on parts [a, b) and [b, c) with the head
      inside the first, rebuilds [h, b) and keeps [b, c).
    - `parts_across_ordinal_wrap` (Review Focus 1): `test_set_pending_ordinal(idx, 4294967293)` on
      an empty list, then batches crossing four pages. Parts are ordered and equal fresh, and a
      flush followed by more batches still drops the right parts.
    - `parts_over_toggled_records` (Review Focus 4): batches alternating `pending_analyzed`, so
      parts mix both kinds and compact across the boundary; rows equal fresh.
    - `parts_with_new_jsonb_paths` (§7): a part built before a jsonb path appears, then records
      using it. Queries on the path and N equal fresh.
    - `pending_reuse_off_from_records`: off → `PENDING_ROWS_ADDED` rises by the whole list per
      query, and rows equal fresh.
  - `parallel_tests.rs`:
    - `parallel_ships_parts`: as `parallel_equals_serial` with reuse on and more than one part
      under the cap. The test counter `PARALLEL_PARTS_SHIPPED` (parallel.rs) reads > 1, and rows
      equal serial.
    - `parallel_pending_from_entries` stays as it is (cap 0).
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suite, the new tests, `scale_tests` and `parallel_tests` on 18 and
  17, then `./check.sh 18` (t/009 and t/040) → pass.
- [ ] **Step 5: Commit** `pg: per-backend pending parts keyed by position (enable_pending_reuse)`.

### Task 4 (open-search-bench + gate scripts): Measurements for both gates

**Files:**
- open-search-bench `wp-bench`:
  - Modify `bench/writes.py`, `tests/test_writes.py`.
  - Create `bench/writepath.py`, `bench/writepath_rows.py`, `tests/test_writepath.py`.
- Create `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}`, copied from
  `gate-esd/` with this plan's ports, paths and the shipped analysis features.

**Interfaces:**
```python
# bench/writes.py
def run(dsn: str, minutes: int = 30, writers: int = 8, rate: int = 200, readers: int = 8, *,
        rows: int = 500_000, batch: int = 10, churn: float = 0.1, seed: int = 0, table: str = "writes_docs",
        index_options: str = "", settings: dict[str, str] | None = None,       # SET per session, ours too
        standby_dsn: str | None = None, standby_readers: int = 0,
        server_log: str | None = None) -> dict: ...
def g3_bound(segments_after_vacuum: int, flushed_bytes_since: int, unit: int, cap: int) -> int:
    """§4.3: after-VACUUM count + ceil(log2(cap/unit)) + 1 + ceil(2 × flushed_bytes_since / cap)."""
def autovacuum_runs(log_text: str, table: str) -> list[float]:   # elapsed seconds per automatic vacuum
# bench/writepath.py  (CLI: python -m bench.writepath insert|copy|build --dsn .. --out ..)
def insert_p50(dsn: str, analyzer: str | None, rows_file: str, runs: int = 5, n: int = 2000,
               fts: bool = False, index_options: str = "") -> dict: ...   # per-run p50, median, WAL/row
def copy_rate(dsn: str, base_rows: int = 500_000, copy_rows: int = 200_000, runs: int = 5, index_options: str = "") -> dict: ...
def build_time(dsn: str, rows: int = 500_000, runs: int = 5) -> dict: ...  # CREATE INDEX and REINDEX wall clock
```
What `writes.py` adds:
- Every writer reads `bitbm25.backend_merges()` before it disconnects, when the function exists (W0
  lacks it: recorded as `None`).
- The sampler also records, every second:
  - `pg_relation_size` of the index and `bitbm25.segment_count` (falling back to `index_info`);
  - `vacuum_count + autovacuum_count`;
  - with a standby, `replay_lag` from `pg_stat_replication`;
  - each reader backend's RSS (`ps -o rss= -p`, pids from `pg_backend_pid()` at connect).
- WAL per inserted row: `pg_stat_wal.wal_bytes`, and Generic bytes from pg_walinspect's
  `pg_get_wal_stats` (what `pg_waldump --stats` reports) between the write phase's two
  `pg_current_wal_insert_lsn()` readings.
- At the end: a manual `VACUUM` and the size after it, plus the autovacuum runs parsed from
  `server_log` (`log_autovacuum_min_duration = 0`).
- `summarize` adds:
  - `g1_ratio` (reference QPS ÷ QPS during writes), `g2_p99_ms`, `g3_violations` (samples above
    `g3_bound`);
  - `wal_generic_per_row`, `size_after_vacuum`, `peak_size_ratio`;
  - `autovacuum_s` (per-run list, median), `reader_rss_delta_peak_kb`;
  - `standby_query_p99_ms`, `replay_lag_p99_ms`;
  - `merges` (summed counters);
  - and the 10-row transaction p50 it already has.

`writepath.py`:
- `insert` follows `bitbm25-wpcheck/bench/wpcheck/pg_run.sh`:
  - `t(id bigint PRIMARY KEY, body text)`, a CHECKPOINT, 200 warm-up inserts;
  - `pgbench -n -M prepared -c 1 -t 2000 -l` per run;
  - p50 per run, then the median of 5.
  - The FTS reference is a `tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED`
    column with a GIN index.
  - Rows come from `writepath_rows.py`: English for the Latin analyzers, and zh/ja/ko for the CJK
    ones, as the checks used.
- The analyzers are the checks' twelve: `whitespace`, `standard`, `standard stem=english
  stop=english`, `icu` (en, zh, ja), `jieba`, `chinese_compatible convert=t2s`, `jieba
  convert=t2s`, `lindera_ja`, `lindera_ko`, and `standard` on zh.

Gate scripts:
- `setup.sh install base|head <rev>` builds with
  `--features "pg18 icu jieba chinese-convert lindera-ja lindera-ko"`.
- `setup.sh data` sets up A10, as gate-esd's does, on port 29707.
- `writes.sh` uses a fresh initdb on 29708, gate-esd's settings, `log_autovacuum_min_duration = 0`,
  and `fsync` as an argument. With `--standby` it adds `pg_basebackup -R` to 29709 and starts it.
- `writepath.sh` uses port 29706.

- [ ] **Step 1: Write the failing tests** (no server):
  - `test_writes.py::test_writes_verdicts`: synthetic samples and inserts give `g1_ratio`,
    `g2_p99_ms`, `g3_violations` (one sample placed above the bound), `peak_size_ratio`,
    `reader_rss_delta_peak_kb` and `replay_lag_p99_ms` as computed by hand.
  - `test_writes.py::test_g3_bound`:
    - `g3_bound(4, 0, 1 << 20, 4 << 20) == 7`;
    - `g3_bound(4, 64 << 20, 1 << 20, 4 << 20) == 39`.
  - `test_writes.py::test_autovacuum_runs`: a fixture log with two automatic vacuums of the table
    and one of another gives two elapsed values.
  - `test_writepath.py::test_pgbench_log_p50`, `test_wal_stats_generic`,
    `test_rows_deterministic`: per-run p50 and median from synthetic pgbench logs; Generic bytes
    from a synthetic `pg_get_wal_stats` result; the generators are seed-stable.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_writes.py tests/test_writepath.py` → fails.
- [ ] **Step 3: Implement**, including the gate scripts.
- [ ] **Step 4: Run** → pass. Then, on the parent's go only, run a smoke of each script at
  `--minutes 1` against `gate-wp/pg-base`.
- [ ] **Step 5: Commit** (open-search-bench) `bench: write-path measurements (counters, WAL, sizes, standby, single-row INSERT, COPY)`.

### Task 5 (engine): G4, cut `analyze_row`'s cost

**Files:** Modify `src/analyzed.rs`, `src/analyzer.rs` (only for borrowing token bytes),
`tests/write_path.rs`, and open-search-bench `bench/reports/write-path.md` (a G4 section).

- [ ] **Step 1: Ask the parent before measuring.**
- [ ] **Step 2: Baseline.** Install head release builds into `gate-wp/pg-head`.
  - Instructions per single-row INSERT, from `bitbm25/bench/det/backend_ab.py` with a
    2,000-INSERT workload file and a connect-only open file, for `pending_analyzed` off against on,
    for each of the twelve analyzers.
  - Wall-clock p50 from `writepath.sh insert`, each analyzer off and on.
  - Ledger the on ÷ off ratios. These are what G4 cuts.
- [ ] **Step 3: Profile.** Use macOS `sample` on a backend running the INSERT workload. The build is
  `cargo pgrx install --release --features "pg18 bitbm25/prof"` (the engine's `prof` feature keeps
  hot functions out of line). Profile `standard`, `whitespace` and the two worst analyzers of
  Step 2.
- [ ] **Step 4: Cut, one change at a time.** Each change must keep
  `analyzed_rows_build_identical_segments` passing with the shipped features, and stays only if it
  takes ≥ 2% off `standard`'s instructions per INSERT, or off the worst analyzer's.
  Candidates, in the checks' order of expected gain:
  1. De-duplicate terms with a hash map before sorting, so only distinct terms are sorted (the
     checks found the sort to be most of the insert-side cost for simple analyzers).
  2. No per-row allocation: the `RowAnalyzer` scratch is reused, and `pending::append`'s body
     buffer too.
  3. Borrow token bytes from the text when the analyzer emitted a slice of it.
  4. Write varints and front coding with no intermediate buffers.
- [ ] **Step 5: Stop rule.** Stop when either holds:
  - two consecutive candidates each take < 2% off both measures;
  - the profile puts ≥ 90% of the remaining on-minus-off cost inside the tokenizer and its
    filters (`for_each_token` and callees), which a reader pays today on every build.

  Ledger before and after per analyzer and the stop reason, and write the report's G4 section.
- [ ] **Step 6: Commit** (bitbm25 and open-search-bench) `engine: cheaper analyze_row (G4)`.

### Task 6: Design 1's gate, the `pending_analyzed` and `enable_pending_reuse` defaults

**Files:**
- Modify `pg/src/options.rs` (the registered default of `pending_analyzed`), `pg/src/scale.rs`
  (`ENABLE_PENDING_REUSE`'s default).
- Modify the tests that assert either default (`options_tests`, `scale_tests`), each named in the
  ledger.
- Modify `pg/README.md` ("Index options": `pending_analyzed`; "Feature cost and switches": both
  rows with numbers), `docs/llms.txt`, and open-search-bench `bench/reports/write-path.md` (Design
  1).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Installs.** `gate-wp/setup.sh install base 3896a05` (or Task 2's `pg-base`, if it
  is there) and `install head <piece-wp HEAD>`, both with the shipped features; then
  `setup.sh data base|head`.
- [ ] **Step 3: A10 instruction gate** (`gate-wp/gate.sh judged`, as gate-esd's):
  - judged top 10 and count × OR and AND × clean and churned, two-field and sparse → ≤ 1.005;
  - their planning → ≤ 1.005;
  - build → ≤ 1.03.

  Judge with every switch off, and again with `pending_analyzed` and `enable_pending_reuse` on
  (these workloads have no pending rows; both must pass).
- [ ] **Step 4: Single-row and bulk rows** (`writepath.sh`), W0 against head with the option off and
  with it on, alternating, 5 runs each:
  - INSERT p50 per analyzer: `standard` ≤ 1.5×, every analyzer ≤ 3.0×, the FTS reference beside
    them;
  - COPY of 200k rows into a 500k-row index ≥ 0.95×;
  - CREATE INDEX and REINDEX wall clock ≤ 1.03×.
- [ ] **Step 5: Write benchmark** (`writes.sh`): 8 × 8, 1,600 rows/s, 500k rows, 10-minute phases,
  `fsync` off and on, two runs per configuration in ABAB order.
  - Configurations:
    - W0;
    - head with all switches off;
    - head with `pending_analyzed` on;
    - head with `enable_pending_reuse` on;
    - head with both;
    - plus, at `fsync = off`, W0 and head with both on under `index_options = ", positions = true"`.
  - Rows judged against W0:
    - 10-row transaction p50 ≤ 1.15×;
    - Generic WAL per row ≤ 1.10× (positions: ≤ 1.25×);
    - size after VACUUM ≤ 1.02×;
    - peak size ≤ 1.5× the run's after-VACUUM size;
    - autovacuum seconds per run ≤ 1.0×;
    - reader RSS delta ≤ 1.5×;
    - R11's reads during inserts (QPS ≥ 1.0×, p99 ≤ 1.0×).
  - G1, G2 and G3 are recorded for each configuration.
- [ ] **Step 6: Standby runs** (R13): `writes.sh --standby` at `fsync = off`, W0 against head with
  both switches on, two runs each. Replay lag p99 and standby query p99 → ≤ 1.1×.
- [ ] **Step 7: Decide** (noise rule as in "Gate protocol"):
  - `enable_pending_reuse` is on iff every row passes with it on alone.
  - `pending_analyzed` is on iff every row passes with it on alone.
  - If both pass alone but "both" fails a row, the switch whose alone-ratio on that row is worse
    stays off, and the ledger says why.
  - The all-off configuration must pass every row (presence). A failure there is fixed before the
    gate closes.
  - Flip the registered defaults as decided, and update the tests that assert them.
- [ ] **Step 8: README.** The `pending_analyzed` options row, and the switches table with each
  side's measured numbers. If `pending_analyzed` ships off, its row says so with the failing row's
  number.
- [ ] **Step 9:** Ledger every ratio and decision, then write the report's Design 1 section.
- [ ] **Step 10: Commit** (both repositories) `write path: Design 1 gate and defaults`.

---

# Design 2: bounded flushes and merges by inserters

### Task 7 (pg): No inserter queues on a lock a VACUUM holds

**Files:**
- Modify `pg/src/page/manifest.rs` (`structure_lock_polling`), `pg/src/pending.rs` (the 4× wait),
  `pg/src/descriptor.rs` (`extend`), `pg/src/cache.rs` (`register_events` adds the wait event).
- Modify `pg/README.md` ("How it stores and maintains the index", line 350: `lock_timeout` no
  longer applies; the wait event).
- Create `pg/t/049_insert_waits.pl`.

**Interfaces:**
```rust
// page/manifest.rs: ConditionalLockPage; if busy, WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT |
// WL_EXIT_ON_PM_DEATH, 10 ms, the Bitbm25StructureLock wait event), ResetLatch,
// CHECK_FOR_INTERRUPTS, and again
pub(crate) fn structure_lock_polling(rel: &PgRelation) -> StructureGuard<'_>;
// cache.rs: WaitEventExtensionNew("Bitbm25StructureLock"), beside the two cache events
```
`maybe_flush`'s `structure_lock(index, over(pending, 4))` becomes a conditional take below 4× and
`structure_lock_polling` at or past it. `extend` (descriptor.rs:892) polls too. VACUUM's own takes
stay blocking.

- [ ] **Step 1: Write the failing test** `t/049_insert_waits.pl`, in t/048 (c)'s form:
  `autovacuum_naptime = 1s`, `deadlock_timeout = 20ms`, injection points preloaded, and a
  `max_mutable_segment_size = 131072` index.
  - (a) An autovacuum worker parks at `bitbm25-bulkdelete-after-flush`
    (`wait_for_event('autovacuum worker', ..)`). A session inserts past 4 × 131072 bytes. Its
    INSERT doesn't return, and `pg_stat_activity` shows it on wait event `Bitbm25StructureLock`.
    After 300 ms:
    - no `canceling autovacuum task` in the log;
    - after the wakeup, the worker's `autovacuum_count` rises;
    - the INSERT returns, and `backend_flushes()` in that session shows its flush.
  - (b) The same, with an INSERT whose row brings a new jsonb path (`extend`).
  - (c) While (a)'s INSERT polls:
    - `pg_cancel_backend` ends it with 57014 within 1 s;
    - `SET statement_timeout = '200ms'` ends it with the statement-timeout error;
    - `SET lock_timeout = '10ms'` does not end it before the wakeup.
- [ ] **Step 2: Run** `./check.sh 18` (t/049) → fails ((a) logs the cancel today).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `./check.sh 18` and `17` → pass. Run the pending and descriptor pg suites →
  pass.
- [ ] **Step 5: Commit** `pg: inserters poll for the structure lock (no autovacuum cancel)`.

### Task 8 (pg): The merge lock, lock order, and the `ReplaceSegments` input check

**Files:**
- Create `pg/src/merge.rs`: the merge lock, run planning moved out of `merge_all`, the shared
  merge-and-swap body, and the refusal counter.
- Modify:
  - `pg/src/vacuum.rs`: `bulk_delete` takes the merge lock, waiting, before the structure lock and
    holds it for the call; `merge_all` takes it, waiting, and calls `merge.rs`; the comment at
    131–134 is rewritten;
  - `pg/src/page/manifest.rs`: `MergeInput`, the check, `Swapped.refused`;
  - the `ReplaceSegments` callers in `pg/src/testing.rs:321` and `pg/src/page/tests.rs:130`;
  - `pg/src/lib.rs`: `mod merge;`;
  - `pg/src/write_path_tests.rs`;
  - `pg/src/testing.rs`: `test_merge_refusals`.

**Interfaces:**
```rust
// page/manifest.rs
pub(crate) struct MergeInput { pub(crate) chain_id: u64, pub(crate) exclusion: Option<u64> /* its chain id, as read */ }
pub(crate) enum Delta { /* .. */ ReplaceSegments { inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<Claim> }, /* .. */ }
pub(crate) struct Swapped { pub(crate) recycled: Vec<Retired>, pub(crate) refused: bool }
// merge.rs
pub(crate) struct MergeGuard<'a>;   // LockPage(index, InvalidBlockNumber, ExclusiveLock) (R6), released on drop
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>>;
/// merge_all's planning: per merge group, merge_plan, then each multi-member group split by
/// split_by_cap(bytes, cap) into runs of two or more, and target_segment_count applied as today.
pub(crate) fn plan_runs(view: &crate::view::View, cap: Option<u64>, target: usize, threshold: f64) -> Vec<Vec<usize>>;
pub(crate) enum Waiter { Vacuum /* structure lock blocking */, Inserter /* polling (R4) */ }
pub(crate) enum Merged { Swapped, Refused, OverBudget }
/// One run merged and swapped, as merge_all's body does today: merge outside the structure lock,
/// draft finished and WAL flushed, then under the structure lock install and swap. On a refusal
/// it removes the installed cache file, counts it, and logs at LOG (R8).
pub(crate) fn merge_run(index: &PgRelation, view: &crate::view::View, run: &[usize], budget: usize, waiter: Waiter, _held: &MergeGuard) -> Merged;
pub(crate) static REFUSED: AtomicU64;   // process-local, read by backend_merges (Task 9)
```
Lock order everywhere is merge lock, then structure lock. Nothing that holds the structure lock
takes the merge lock. Cleanup's flush and its `Recycle`/`ReclaimInFlight` steps take only the
structure lock.

- [ ] **Step 1: Write the failing tests** (`write_path_tests.rs`, with `vacuum_tests::bulk_delete`'s
  helper):
  - `replace_segments_refuses_changed_exclusion`:
    1. Build three flushed segments.
    2. Plan a run of two and read their `MergeInput`s.
    3. Exclude rows from one input with `bulk_delete`.
    4. Swap the stale `ReplaceSegments`.

    Then:
    - `refused` is true and the manifest's segments are unchanged;
    - `test_page_accounting` shows the claim's pages free and none in flight;
    - `test_merge_refusals()` is 1;
    - the excluded rows stay out of every query.
  - `replace_segments_refuses_missing_input`: an input replaced by an earlier swap → refused, and
    nothing is retired twice.
  - `merge_all_still_merges`: `scale_tests::cleanup` merges as before (segment counts as the
    existing vacuum tests expect), with no refusal.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the new tests, `vacuum_tests`, `scale_tests`, `page::tests` and
  `partition_by_tests` on 18 and 17. Then `./check.sh 18` (t/010, `vacuum.spec`, `count_stale`,
  `facet_stale`) → pass.
- [ ] **Step 5: Commit** `pg: a merge lock before the structure lock, and swaps that re-check their inputs`.

### Task 9 (pg): `merge_on_insert`, one capped merge per statement, counters

**Files:**
- Modify:
  - `pg/src/options.rs`: the `merge_on_insert` reloption and its reader;
  - `pg/src/am.rs`: `aminsertcleanup` in the handler;
  - `pg/src/pending.rs`: `maybe_flush` calls `merge::note_flush`;
  - `pg/src/merge.rs`: the inserter merge, the flushed set, the transaction callback, the counters;
  - `pg/src/lib.rs`: `RegisterXactCallback` in `_PG_init`;
  - `pg/src/vacuum.rs`: injection point `bitbm25-cleanup-before-merge` before `merge_all`;
  - `pg/src/sql.rs`: two functions;
  - `pg/src/testing.rs`: `test_skip_merge_lock`;
  - `pg/t/010_crash.pl` (rows), `pg/t/042_concurrently.pl` (a second pass);
  - `pg/README.md` ("Index options" row; "How it stores and maintains the index": inserter merges,
    the counters);
  - `docs/llms.txt`.
- Create `pg/specs/insert_merge.spec` and `pg/expected/insert_merge.out`, `pg/t/051_insert_merge.pl`,
  `pg/docs/functions/backend_merges.md` and `segment_count.md`.

**Interfaces:**
```rust
// options.rs: bool reloption, ShareUpdateExclusiveLock, outside the fingerprint, registered
// default false until Task 10
pub(crate) fn merge_on_insert(index: &PgRelation) -> bool;
// merge.rs
pub(crate) fn note_flush(index: &PgRelation);    // R5: the index's OID into this backend's set
/// aminsertcleanup: returns at once unless this statement flushed `index` and merge_on_insert is on
pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo);
pub(crate) enum InsertMerge { Nothing, SkippedBusy, LeftToVacuum, Merged, Refused }
pub(crate) fn insert_merge(index: &PgRelation) -> InsertMerge;
pub(crate) struct Counters { pub(crate) merges: u64, pub(crate) skipped_busy: u64, pub(crate) left_to_vacuum: u64, pub(crate) refused: u64 }
// sql.rs
#[pg_extern(volatile, parallel_restricted)]
fn backend_merges() -> TableIterator<'static, (name!(merges, i64), name!(skipped_busy, i64), name!(left_to_vacuum, i64), name!(refused, i64))>;
#[pg_extern(stable, parallel_safe)]
fn segment_count(index: PgRelation) -> i64;   // the manifest's count; index_info's privilege check
// testing.rs (injection_points builds): this backend neither takes nor tries the merge lock
fn test_skip_merge_lock(on: bool);
```
`insert_merge` runs these steps (§4.3):
1. Open the vacuum view.
2. Plan runs with `plan_runs(view, Some(min(4 × flush_bytes, max_merged_segment_size)), target,
   threshold)`. Groups of one (rewrites) are VACUUM's.
3. If any planned group holds a member above the insert cap, `left_to_vacuum += 1`.
4. Take the newest run.
5. Try the merge lock. If it's busy, `skipped_busy += 1`.
6. Call `merge_run(.., budget(), Waiter::Inserter, ..)` (R4, R14). `OverBudget` means
   `left_to_vacuum += 1`, and `Refused` means `refused += 1`.

The merge's interrupt is `diag::engine_interrupt` (R7), wrapped so that the inserter's first call
reaches a new injection point, `bitbm25-insert-merge-stop`, inside the engine's merge. The other
injection points are VACUUM's own (`bitbm25-merge-after-write`, `-before-swap`, `-locked`,
`-installed`, `-after-swap`). An inserter's runs differ only in which backend reaches them.

- [ ] **Step 1: Write the failing tests:**
  - pg tests (`write_path_tests.rs`, `max_mutable_segment_size = 131072`, `merge_on_insert = true`):
    - `insert_merge_once_per_statement`: one `INSERT .. SELECT` of 40,000 rows raises
      `backend_flushes()` by ≥ 2 and `backend_merges().merges` by exactly 1. Rows equal fresh.
    - `insert_merge_respects_cap`: a built 2 MB segment plus small flushes. The big segment is
      never an input (its chain id survives), and `left_to_vacuum` ≥ 1.
    - `insert_merge_off`: the option off → `merges` stays 0 across flushes.
    - `no_flush_no_merge`: a statement that doesn't flush → `merges` unchanged.
    - `subtransaction_error_leaves_entry` (R5): in a `DO` block, a flushing INSERT that then raises
      inside `BEGIN .. EXCEPTION`. `merges` is unchanged, and the next INSERT (not flushing) merges
      once.
    - `segment_count_reads_manifest`: equals `index_info`'s `segments.count` through flushes and
      merges.
    - `two_indexes_one_statement` (R5): a table with two bitbm25 indexes. One flushing statement
      merges each index once (`merges` += 2).
  - `insert_merge.spec`, the §7 lock cases (the inserter's session uses `injection_points_set_local`):
    1. `ambulkdelete` and `merge_all` wait behind an inserter merge. s1's flushing INSERT parks at
       `bitbm25-merge-after-write`, holding the merge lock. s2's `VACUUM` is blocked. s3 wakes s1.
       s1's swap lands, then s2 finishes. Verify passes.
    2. Inserters skip while VACUUM holds the merge lock. s2's `VACUUM` parks at
       `bitbm25-merge-before-swap` inside `merge_all`. s1's flushing INSERT returns at once with
       `skipped_busy = 1`.
    3. A COPY that flushes many times does one merge. `COPY .. FROM PROGRAM 'seq 1 40000'` into a
       one-text-column table: `backend_flushes` ≥ 2, `merges = 1`.
    4. An inserter merge raced against an `ambulkdelete` whose rows it covers. s1 parks at
       `bitbm25-merge-after-write`; s2 deletes rows of an input and VACUUMs, blocking on the merge
       lock; s1 wakes and swaps; s2's bulk delete excludes from the merged output. The deleted rows
       never return.
    5. Case 4 as a mutation: sessions s1m and s2m call `test_skip_merge_lock(true)`. s2m's VACUUM
       parks at `bitbm25-cleanup-before-merge` after its bulk delete swapped. s1m wakes, and its
       swap is refused: `refused = 1` and the LOG line. The deleted rows never return, and verify
       passes.
  - `t/010_crash.pl` rows (§7 crash):
    - Points `bitbm25-merge-after-write`, `bitbm25-merge-before-swap` and
      `bitbm25-merge-after-swap`.
    - Before: `ALTER INDEX t_idx SET (merge_on_insert = true)` and two flushing inserts.
    - Operation: the long-row INSERT, which flushes and merges at statement end.
    - The loop's checks stay: exact, `verify`, VACUUM, every page accounted for.
    - Added: after the restart and before VACUUM, `test_recycle_state` shows a swapped merge's
      inputs retired, not free (no page reused early).
  - `t/051_insert_merge.pl`:
    - (a) Interrupts (§7). A one-shot injection point `bitbm25-insert-merge-stop` on the
      inserter's first interrupt check parks the merge mid-way. `pg_cancel_backend` gives 57014,
      and in a second run `statement_timeout = '300ms'` gives the timeout error. Each time:
      - `verify` passes;
      - the segments are the statement's flush plus the unmerged inputs;
      - `test_page_accounting` shows in-flight pages of the aborted transaction.

      Then the next flushing statement's merge does the run, and a VACUUM leaves nothing in flight.
    - (b) Top-level abort (R5). A statement that flushes, then errors on a later row, merges
      nothing. The next transaction's non-flushing INSERT merges nothing either.
    - (c) A swap survives its transaction (§4.3). `BEGIN; <flushing INSERT>; ROLLBACK`: the merge
      stays in `segment_count`, `verify` passes, and rows are exact.
    - (d) Counters are per backend. A session that merged reports `merges` ≥ 1 before it
      disconnects; a new session reports zeros in every column.
    - (e) Standby (§7). With `hot_standby_feedback = on` and a streaming standby, `test_check` on
      the standby equals the primary's through flushes, inserter merges and a VACUUM.
  - `t/042_concurrently.pl` (Review Focus 5): its CIC and REINDEX CONCURRENTLY cases run a second
    time with `merge_on_insert = true`, `max_mutable_segment_size = 131072` and concurrent flushing
    inserters. Rows are exact and `verify` passes.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** every pg suite on 18 and 17, `./check.sh 18` and `17`, and
  `every_function_has_page` → pass.
- [ ] **Step 5: Commit** `pg: merge_on_insert: one capped merge per statement, and its counters`.

### Task 10: Design 2's gate, the threshold, the `merge_on_insert` default, the README

**Files:**
- Modify `pg/src/options.rs` (registered defaults of `merge_on_insert` and
  `max_mutable_segment_size`, the `flush_bytes` fallback at 398) and the tests that assert either
  default.
- Modify `pg/README.md`:
  - "Index options": both rows and the new threshold;
  - "Feature cost and switches": the two-column table;
  - TIN's `tin.index_maintenance_mode` mapping;
  - the upgrade note, and `lock_timeout`, from Task 7.
- Modify `docs/llms.txt` and open-search-bench `bench/reports/write-path.md` (Design 2).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Install** head (Task 9) with the shipped features. W0's install from Task 6 stays.
- [ ] **Step 3: Threshold sweep.** The write benchmark with Design 1's defaults and
  `merge_on_insert = true`, at `max_mutable_segment_size` 1, 2, 4 and 8 MB, `fsync` off and on, one
  run each. Then the leading size and the next larger one get two more runs each, ABAB with W0.
- [ ] **Step 4: Every row at the leading size,** against W0:
  - the Task 6 rows (Generic WAL ≤ 1.5× with `merge_on_insert`; ≤ 1.10× and ≤ 1.25× with it off);
  - R11;
  - COPY ≥ 0.95×;
  - single-row INSERT p50 for `standard` and the worst analyzer;
  - the standby runs (R13);
  - G1–G3 at fsync on and off, with G3 checked against `g3_bound`.
- [ ] **Step 5: Decide.**
  - The threshold is the largest size that meets G2 with every row passing, else R10's fallback.
  - `merge_on_insert` is on iff every row passes at that size with it on. If it ships off, the
    threshold is chosen again with it off, by the same rule.
  - Goals don't flip switches (R9).
- [ ] **Step 6: Confirm run** at the final defaults, W0 against head, `fsync` off and on, two runs
  each, plus `gate.sh judged` (A10) at those defaults. Every row must pass. On a failure, back off in
  reverse order of decision (the threshold to the next larger size, then `merge_on_insert` off) and
  confirm again.
- [ ] **Step 7: Flip** the registered defaults and update the tests that assert them. Run t/050 (c)
  again with `BITBM25_PREV_INSTALL` (R3).
- [ ] **Step 8: README.**
  - The table "Favour searches (defaults) | Favour single-row inserts" with the confirm run's
    numbers: reads during inserts ÷ reads alone, insert p50 and p99, single-row INSERT p50
    (`standard`, with the FTS reference), segment count bound, WAL per row. The "(defaults)" label
    sits on whichever column the gate made the defaults.
  - The TIN mapping: `background` and `foreground` → `merge_on_insert = on`, `manual` → off; VACUUM
    merges in every mode.
  - The upgrade note: upgrade standbys before the primary.
  - Any missed goal, with its number.
- [ ] **Step 9: Whole-plan review.** A fresh reviewer checks the diff against §§4–7. Fix blocking
  findings; every suite stays green on 18 and 17.
- [ ] **Step 10:** Ledger every ratio and decision, write the report's Design 2 section, and commit
  (both repositories) `write path: Design 2 gate, defaults, README`. Merge only on the parent's go.

### Task 11: The follow-on designs' inputs (§8 step 8; nothing implemented)

**Files:** Create `.superpowers/sdd/2026-12-14-write-path/follow-on-inputs.md` on `piece-wp`.

- [ ] **Step 1:** For each §8 follow-on, record the trigger the spec names, the gate numbers that
  bear on it, and whether the trigger is met:
  - Design 1 option c, if parts leave reader overhead above noise. Inputs:
    - G1's ratio at the defaults;
    - the reader profile's share in part building and merging;
    - part counts (average and peak);
    - query p99 during writes ÷ reads alone.
  - Design 2 option A, if B's insert p99 sits above a few ms. Inputs: insert p99, p99 at flush,
    the flush p50, the share of p99 inserts that flushed or merged, per fsync setting.
  - A shared pending tail through `GetNamedDSMSegment`, if reader CPU at 8 readers still matters.
    Inputs: reader CPU spent building parts, summed over the 8 readers, against the checks'
    0.5–1.35-core estimate.
  - A merged read view in the cache, if G3's bound still costs reads. Inputs:
    - peak segment counts against `g3_bound`;
    - reads during inserts against the segment count;
    - the reader profile's per-segment share.
- [ ] **Step 2:** Add each missed goal (R9) with the stage it points to. Add the order the numbers
  suggest, as the author's call for the user to approve; each stage needs its own spec.
- [ ] **Step 3: Commit** `write path: inputs for the follow-on designs`.

---

## Spec coverage (self-review)

| Spec | Task |
|---|---|
| Direction: work is no reason to stop; no regression; Postgres mechanisms | Global Constraints; R11; T11 |
| §4.1 records: build-time analyzers from `engine_schema_of`; head and CRC; body fields; empty vs NULL; covered and impure as today; jsonb rule | T2 (`with_row_analyzer`, `PendingRow`), T1 (layout), Review Focus 2 |
| §4.1 bit 30; mixed lists; no REINDEX; no `layout_version` bump | T2 |
| §4.1 old binary fails loudly; upgrade note | T2 (t/050 (c), R3), T10 (README) |
| §4.1 engine API and the property test | T1 (R1, R2) |
| §4.1 standbys read the primary's terms; `p.bytes` | T2 (t/050 (b)) |
| §4.2 parts keyed by position; new part per tail; compaction with `Merge`; after a flush; wrap-safe positions | T3 (R2) |
| §4.2 exact statistics; parallel leader ships parts; reuse switch off until its gate | T3, T6 |
| §4.3 flush unit; the threshold from {1, 2, 4, 8} MB | T10 (R10) |
| §4.3 the 4× wait and `extend` poll; wait event; cancel and `statement_timeout`; no `lock_timeout`; README | T7, R4 |
| §4.3 one capped merge per statement in `aminsertcleanup`; the flag; plan per range; the insert cap; newest run; try-lock | T9 (R5, R14) |
| §4.3 lock order; `ambulkdelete` and `merge_all` take the merge lock; input check | T8 (R6, R8) |
| §4.3 VACUUM still does the rest; bound | T8, T4 (`g3_bound`), T10 |
| §4.3 interrupts; other errors raise; swap survives abort | T9 (t/051, R7) |
| §4.3 counters; segment count function; the benchmark reads counters | T9, T4 |
| §5 every row; goals as gates; one trade | T6, T10 (R9, R11, R13) |
| §6 switches, defaults, README table, TIN mapping | T2, T6, T9, T10 |
| §7 exactness | T1, T2, T3 |
| §7 crash | T9 (t/010 rows) |
| §7 interrupts | T9 (t/051 (a)) |
| §7 locks: four cases and the mutation | T9 (`insert_merge.spec`) |
| §7 no autovacuum cancel | T7 (t/049) |
| §7 upgrade | T2 (t/050 (a), (c)) |
| §7 standby | T2 (t/050 (b)), T9 (t/051 (e)) |
| §8 order 1–7 | T1, T2, T3, T6, T7–T9, T10, T5 (R12) |
| §8 step 8, inputs only | T11 |
| §10 calls | "Calls left to the builder" |
