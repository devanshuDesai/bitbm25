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

**Revision 13.** This revision closes the second Codex re-check of Task 10
(`/Volumes/ExternalData/esd-logs/t10-rev12-recheck.md`, plan bd908ca: 0 Critical, 17 Important,
3 Minor; NOT ALIGNED), checked against `piece-wp` 764e0f6 with the bulk-delete fix (dd363fc,
699f71c), W0m at 69b3852, and open-search-bench and the gate scripts in `exp/osb-wp` (8ca543d)
and `exp/gate-wp`. Its findings are I1–I17 and M1–M3 in the re-check's own numbering, which
restarts, so they are not earlier rounds' I-numbers. Each was checked against the code, and none
was rejected. Tasks 0–9 are unchanged; Task 11 changes in Steps 2 and 4 only. No spec edit.
- **Contracts the builder must not guess** (I1, I3, I5).
  - Cleanup captures the metapage and descriptor once, under the holdoff, with one stop after.
    The `Attempt` owns the `WhoGuard` and the attempt's only `AttemptScope`, opened after that
    capture; its Drop adds every counter exactly once; the guards drop in a fixed order.
  - The merge alone takes a chain ID, in its first admitted hold (`TakeId`), through a
    `take_chain_id` helper that keeps the unlogged-reset rule, and every claim exit, `Unclaimed`
    included, reports whether it took one.
  - Cleanup never wipes the cache root or writes STAMP: the stamp test injects a mismatch into
    the read-only check, and the merge's draft never repairs (`Draft::stream_unrepaired`). R31
    names the two openers as built.
- **Every test can establish its claim** (I2, I4, I6–I13).
  - The planning cancel parks inside the manifest walk, judged in pages; cleanup's lock honours
    the test bypass; the races assert lock state, pending state, inputs, generations and
    identities, each apart.
  - Interrupts come after known counts (`test_stop_after`). Exact byte boundaries go through the
    byte-budget adapter, GUC tests keep 2× margins, and the record now carries what admission
    used.
  - Limit fixtures assert from the record that they reached their limit, and fail otherwise.
    Per-site floors show the AM cases reach their sites. The scratch meter's missed state lives
    in the shared segment.
  - Claims, page sets and a paused reader's next block each get an observation
    (`test_claim_holds`, `test_page_map`, the pause log line); the twin control relabels at the
    engine's id construction, and both oracles must name the row.
- **Performance** (I14–I16, the re-check's section 7). The lock-cost tests count each phase at
  several sizes. The reader cases count each site's exposure apart and attribute append growth.
  A tail quantile needs 10 / (1 − p) samples. `reader_release` is registered end to end and
  needs observed merges. Step 4 is rewritten: R28's decision over 23 release-build paths, each
  with evidence it ran, HEAD against Task 9 (side `t9`) for merge-off paths and against W0 for
  merge-on paths, through `release_paths`, `pertask.py` and `pertask.sh`.
- **Gate evidence** (I17): a run identity carries its workload variant through the evidence
  store; all four merge-off reader rows are controls; Task 11 names the four observer
  comparisons.
- **Minor** (M1–M3): a registration-order observation; the refused VACUUM output's id in its
  LOG line and the inputs' slots dropped; the instrument inventory and source anchors.

Deleted rather than added, where a check duplicated another or couldn't work:
- t/052's halved-charge controls and `test_halve_am_term`: a correct site may use far under half
  its bound. Floors and peak ≤ charge replace them.
- `missing_files_progress`' exact probe counts (256/44, 256/256/88): they depend on the runs each
  miss leaves. Invariants replace them.
- The changed-exclusion step "prepares only that run": an excluded run never reaches
  preparation, and t/051 (k) already shows eligibility coming back.
- The 1 kB GUC boundaries in `streaming_admits_without_bridge`: a kB below a rounded budget
  shows no byte boundary. The byte adapter does.
- Step 4's BASE-vs-BASE spread rule and its release `waits` and `publish_wait_ms` comparison: the
  rule had no estimator or direction, `waits` refuses a release binary, and Task 9 has no
  inserter publication.
- The near-full in-flight list in `claim_runs_max`, which could refuse the runs the case claims.
- `measure_claims` in per-claim assertions: it is cumulative for the process.
- Revision 12's structural-only ruling for in-flight pressure: in-flight records also outlive
  cancelled and failed claims until VACUUM reclaims them (manifest.rs:366–378), so Step 4 times
  that case on release builds.

The owner's decisions stand: option A for merge memory (item 11), VACUUM's enforced budget after
Task 10, and 0.1.1 as the provisional version. Two revision 12 calls change (in-flight release
timing restored; R28 in place of the spread rule), and Step 4's machine time is new owner item
12. The table "Codex re-check of Task 10 (revision 13)" at the end maps every finding to what
changed.

**Revision 12.** This revision makes Task 10 buildable on the Task 9 code as built (`piece-wp`
764e0f6, ledgered complete at 86bc1c7; W0m at 69b3852; open-search-bench and the gate scripts in
`/Volumes/ExternalData/exp/osb-wp` and `exp/gate-wp`). It closes a Codex re-check of Task 10
against that code (`/Volumes/ExternalData/esd-logs/t10-plan-recheck.md`: 3 Critical,
21 Important, 3 Minor; verdict NOT ALIGNED). Its findings are tagged RC-C1 to RC-M3 here, apart
from earlier rounds' C1 and I1. Each was checked against the code before it was taken, and none
was rejected. Tasks 0–9 and 11 are unchanged. The contract text Task 10 imports, and the parts
of R7, R14 and R19 that name Task 10's code, are corrected in place; Review Focus gains item 11.
- **The contract is the built one** (RC-C1–C3, RC-I3, RC-I12).
  - The merge.rs, cache.rs and view.rs blocks now name Task 9's types and signatures: `plan`,
    `Planned`, `Prepared`, `Admission`, `Examiner`, `Rejections` with `recent`, `candidates`
    with its poll, `map_raw`, and `view::open_verified`.
  - The interrupt guard is `HeldInterrupts`. `Held` is the planner's verified mapping, and
    K_PLAN's size is taken from it (merge.rs:324, 337, 631).
  - The production `merge_run` takes the owned `Prepared` and `Admission` and an `&mut Attempt`.
    A test adapter keeps `(Outcome, Taken)`.
  - New pg tests take names that no existing test has.
- **No chain ID before admission** (RC-I1). The merge takes its chain ID in the first claim hold
  that passes `admit` and the room check, in that hold's metapage update. `write_exact` is no
  longer on the merge's path.
- **The bridge goes with its charge** (RC-I2). `BRIDGE_OUTPUT`, `Admission::bridge` and the
  term they add are deleted in the step that streams the copy. The Task 9 tests that summed the
  cap are corrected.
- **Above-cap entries are barriers before examination** (RC-I4), unless their slot is already
  verified.
- **Publication ends in one of three ways** (RC-I5):
  - success commits the outcome and disarms;
  - a stale refusal commits `refused`, removes the installed file and publishes the claims unused
    in its own swap, which advances the generation;
  - a cancel before publication releases the claims and makes no swap.
- **Scratch accounting** (RC-I6, RC-I7).
  - The prepared output shares its directory's `Held` count. Step 3 fixes the leak at
    src/prepared.rs:1249, with engine tests.
  - The server-wide meter gets an overlap test with known live bytes.
- **Every counter has a producer** (RC-I8). A `PlanStats` accumulator survives every planning
  exit. `Attempt` marks outstanding claims. `scratch_peak_bytes` is dropped: no row reads it.
- **Memory evidence** (RC-I9–I11).
  - A1–A6 are validated per site against their charges, with negative controls. AM classes have
    no "half the estimate" witness.
  - `phase=selected` is formatted from the attempt's own `Prepared` and `Admission`.
  - The fixtures are Task 9's wide fixture, with both cap controls set.
  - The attempt scope gets an explicit pruning callback.
- **Every test reaches its boundary** (RC-I13–I17).
  - The budget tests split at the planning floor.
  - Each continuation fixture reaches one named limit, and the test records which.
  - Typed stops run in the manifest walk and before the first hold, with test counters naming
    the stopping site.
  - Finish gets a cancellation point after the writer, the draft and WAL.
  - Transaction-end, server-log and cross-session checks are TAP.
  - The merge's claim points are named for the merge.
- **t/057 and the trace** (RC-I18, RC-I19).
- **Performance** (RC-I20, RC-I21).
  - `free_now` subtracts the in-flight claims once, and the swap's metapage update sweeps them
    once.
  - The merge swap binary-searches its sorted inputs.
  - Readers are measured against claim holds, the swap's metapage hold and extension, and each
    such row has a release-build twin.
  - Observer reads are matched on both sides, and the pressure server is verified at 16 MB.
  - Step 4 adds the owner's per-task release timing check.
  - The bulk-delete cost Task 9 measured is not Task 10's (Open for the owner, item 6).
- **Minor** (RC-M1–M3):
  - the README's merge-lock sentence, with a fresh-backend registration test;
  - the file inventory, source anchors and workspace locations;
  - the upgrade script as a new file, with `Cargo.lock`;
  - t/050's skip count;
  - unused t/049 labels for the new cases.

One ruling refines a finding rather than rejecting it. RC-I20 asks for a timed case that
combines fragmentation with in-flight pressure. A release build can't build that case:
in-flight records outlive a claim only while a claimant is parked between claim and swap, and
only injection points can park one. So Task 10 makes the hold's cost independent of the number
of claim owners, by one subtraction per hold and one sweep per swap, and asserts that structure
in a test build (`free_now_one_sweep`). The fragmented reader case then times what is left on
release builds. No spec edit. The table "Codex re-check of Task 10 (revision 12)" at the end
maps every finding to what changed. (Revision 13 withdraws this ruling: in-flight records also
outlive cancelled and failed claims until VACUUM reclaims them, so Step 4 times
`fragmented_in_flight` on release builds.)

**Revision 11.** This revision answers the Task 10 and Task 11 findings of round 5 of the Tasks 9
and 10 review (`/Volumes/ExternalData/esd-logs/write-path-t9t10-codex-review-5.md`, plan
cbe6a7b), checked against the code at c493073, W0m at 69b3852, open-search-bench at 5ba592c and
PostgreSQL 17.12 and 18.7. By the controller's ruling the Task 9 plan review stops here: Task 9 is
built from revision 10, and its round-5 findings (C19–C22, I37–I41) are closed in its code, each
with a test that fails first. Tasks 0–9 are unchanged.
- **The ceiling aggregates declared runs** (C23). Each run carries its identity (workload, seed,
  fsync, build, repetition). Selection sums each required identity once, and a missing or
  conflicting one makes the row missing.
- **Extension** (I42, I45):
  - a pre-extension holds no lock of its own: each step is one `ExtendBufferedRelBy` call, which
    selects and zeroes its victim buffers before it takes the extension lock, as PostgreSQL does;
  - each step counts from a watermark its first hold saved, so it never reads the metapage;
  - the tests assert the most one hold extends, not the sum over holds;
  - a pending append whose record fits the tail does nothing W0's didn't. Only one that needs a
    page checks the file, and a short file is repaired outside the hold, before its own point
    `bitbm25-append-repaired`.
- **The gate** (I43–I45):
  - `measure_manifest_state` keeps its five columns and appends `free_runs`, on head and W0m;
  - `cold_race` is registered beside `extending_readers`;
  - a reader query counts only if it overlaps an extension window of the intended claim kind,
    from a new measure observer, so the reader rows run on measure builds;
  - new merge-off reader rows against W0, with a buffer-pressure case.
- The owner answered owner item 11 on 2026-12-16 with option A, R14's admission-time budget.

It adds R38 (M21–M23) and makes no spec edit. Task 10 lists the Task 9 interfaces it consumes
that Task 9's build may change. The table "T9/T10 review round 5 (Codex)" at the end maps every
finding to what changed.

*History* (M23, R38). The notes for revisions 10 and earlier, and the review tables at the end
before round 5's, record what each revision changed at the time. Where they describe what a later
revision replaced (revision 9's meter, its budget checks and their tests; revision 10's extension
lock held across a pre-extension call and its sampled extension intervals), the rulings and the
Tasks govern.

**Revision 10.** This revision answers round 4 of the Tasks 9 and 10 review
(`/Volumes/ExternalData/esd-logs/write-path-t9t10-codex-review-4.md`, plan 7a634ce), checked
against the code at c493073, W0m at 69b3852, open-search-bench at 5ba592c, pgrx 0.20.1 and
PostgreSQL 17.12 and 18.7. Tasks 0–8, and Task 9 Step 0, which is being built, are unchanged.
- **Merge memory is an admission-time estimate** (R14). This is the controller's ruling. It
  replaces revision 9's metering and supersedes owner item 11.
  - §4.3 budgets the merge from its output schema and refuses one over budget before its chain
    ID or claim. PostgreSQL treats `work_mem` and `maintenance_work_mem` the same way.
  - The estimate counts every class whose size grows with the data or the schema. Each class is
    one table row, with its site and the case that maximizes it.
  - Sizes the sizing pass knows are reserved exactly. Workers get fixed shares. Fixed
    allocations are one constant. Mapped segment files aren't counted.
  - The counting allocator returns to measure and test builds, where it validates the estimate.
  - Two locked checks remain (C15–C17, I31–I33): the manifest's size before `free_now`, and the
    swap's working storage before the last cancellation point.
  - Deleted: `meter.rs`, `Budget`, `memory_stops`, `test_meter_bump`, G, and their tests;
- **extending before the metapage hold stands** (R14), with three fixes:
  - a pre-extension counts the blocks already past `meta.blocks` first (I28);
  - the repair runs in 64-block steps, and every pin is released before a stop or point. The
    new point `bitbm25-claim-repaired` sees the repair before the first hold (I29);
  - claims return their statistics on every exit, and the extension tests can now fail (I30);
- **the gate** (C18, I36):
  - outcome reachability is judged apart from latency, and `publish_busy` is timed from the
    gate's release on measure builds;
  - the storage row applies to every tuple, and reads the session with the most bytes;
  - the publication ceiling sums raw counter deltas over every required run;
  - the reader rows get their driver, `writepath extending_readers`, and must overlap measured
    extensions;
- **smaller fixes:** each stop's outcome is typed where it stops (I32); the analyzed OOM fixture
  fails a reservation by site and ordinal (I34); the validation-abort case raises right after
  the AM logs `end` (I35).

It adds R37 (M17–M20) and makes no spec edit. The table "T9/T10 review round 4 (Codex)" at the
end maps every finding to what changed.

**Revision 9.** This revision answers round 3 of the Tasks 9 and 10 review
(`/Volumes/ExternalData/esd-logs/write-path-t9t10-codex-review-3.md`, plan fdc6fc8), checked
against the code at c493073, W0m at 69b3852, open-search-bench at e6cdeb8, pgrx 0.20.1 and
PostgreSQL 17.12 and 18.7. Tasks 0–8 are built and their text is unchanged. Two premises that had
each failed three rounds were replaced, not patched again:
- **memory is metered, not listed** (R14). Enforcing the budget by charging every allocation
  before it is made failed as C2, C8 and C12, each round finding live allocations the list
  missed. The extension's allocator now counts live bytes in every build. Admission is the
  engine's intrinsic estimate against the headroom; a merge whose live bytes cross the budget
  stops at the next check as `deferred_planning`, its claim released, and the INSERT completes.
  The overshoot is bounded by what the threads allocate between two checks. The AM share's phases
  and factors, the growth charges, `Segment::metadata_bytes` and `measure_last_merge_phases` are
  deleted. Whether §4.3 accepts the overshoot is owner item 11;
- **the file is extended before the metapage hold** (R14). Bounding the hold by stepping claims
  under it failed as C3, I10 and C13/I27. A claim over 64 pages now takes its free pages in one
  hold, extends the rest under the relation extension lock alone, and records them in a second
  hold, and every claim repairs a short file before its hold. Revision 8 rejected this as unsafe;
  the unsafety is one window, not a blocker: `extend` reads the file's size (alloc.rs:251) before
  it takes the extension lock (alloc.rs:255), so a block extended in between would be jumped by
  `meta.blocks` and leak. Reading the size under the extension lock closes it, and then `extend`
  takes every block past `meta.blocks` before it extends (alloc.rs:252). The 64-page steps, the
  catch-up bound and the cached free runs are deleted, and the manifest claim gets the same
  bound;
- R34 holds interrupts only for a shared buffer (C11), and Task 9 Step 0 adds the
  temporary-index and `catching()` controls;
- the gate registers the reader rows' W0 and merge-off comparisons as the WAL rows do, and the
  ceiling kind through extraction, pairing and selection (C14); W0m gets path-split wait counters
  and mapping identity (I21, I23); the outcome workload reaches `publish_busy` deterministically,
  outside the natural rate (I22);
- the analyzed decoder polls and allocates fallibly in all three passes (I20); validation entries
  leave the `MaintOp` map at `end` (I24); t/010 judges the manifest claim against F (I25); the
  twin control relabels a row instead of dropping it (I26).

It adds R36 (M13–M16) and owner item 11, and makes no spec edit. The table "T9/T10 review round 3
(Codex)" at the end maps every finding to what changed.

**Revision 8.** This revision answers round 2 of the Tasks 9 and 10 review
(`/Volumes/ExternalData/esd-logs/write-path-t9t10-codex-review-2.md`, plan ab388a7), checked
against the code at c493073, open-search-bench at e98663c, pgrx 0.20.1 and PostgreSQL 17.12 and
18.7. Tasks 0–8 are built and their text is unchanged. It changes:
- a pre-existing defect, in W0 and Tasks 0–8 alike: a PostgreSQL ERROR raised while a `Buf` is
  held unwinds into `Buf::drop` with the interrupt count already zeroed, and the release
  underflows it (R34). Task 9 Step 0 fixes it on its own, first;
- R14: the claim step is a fixed 64 pages, any number of them, each hold extending at most 64
  blocks, file catch-up included (replacing revision 7's threshold-sized steps); the AM share
  names every allocation class it charges, mapping metadata and worker key buffers included, and
  is checked per phase by a phase observer; the analyzed expansion is fallible and polled in both
  passes, and the pending callers raise 53200 for it, not corruption;
- R18: the census reconciles exactly, per table, and an interval with a late abort is ambiguous and
  rerun (replacing revision 7's inequality); the `MaintOp` entries are drained by the callback
  and print one op format;
- R19: an over-budget run keeps only its engine estimate, and admission is recomputed each attempt;
- R7 and R8: the outcome is counted in the swap's commit callback, and VACUUM handles a refused swap;
- R31: a valid competing cache file is used, not duplicated;
- R28 and R29: the `publish_busy` rate is judged against an absolute ceiling of 1%, and head's
  publication waits are measured through a gate that lets the merge reach publication;
- Task 10 gives the harness its registry, observers and a publication schedule that reaches
  publication, and corrects the twin, crash and parallel-VACUUM checks.

It adds R34 (C7) and R35 (M7–M12). It makes no spec edit and asks no new owner question. The table
"T9/T10 review round 2 (Codex)" at the end maps every finding to what changed.

**Revision 7.** This revision answers the review of Tasks 9 and 10
(`/Volumes/ExternalData/esd-logs/write-path-t9t10-codex-review.md`, plan a15f315), checked against
the code at 2d42ecb and 8f366b2 and PostgreSQL 17.12 and 18.7. Tasks 0–8 are built and unchanged.
It changes:
- R14: the batch bound counts names and per-field containers over assembly's own keys and cuts;
  the AM share is charged per phase, with the manifest size checked under the metapage lock;
  the output is claimed in bounded steps; the analyzed expansion is fallible and interruptible;
- R7 and R4: publication gives up after `INSERT_PUBLISH_POLLS` polls (`publish_busy`), and
  interrupt holding is balanced on every exit;
- R18: the accounting is anchored, its census reads PostgreSQL's completion boundary, and
  `MaintOp` is a map keyed by index and transaction;
- R19: a continuation over stable chain ids; R31: a competing cache file is verified or replaced;
- Task 10's exactness checks use independent twins with a negative control; its crash test logs
  each claim apart.

It adds R32 (I9) and R33 (the minor findings). It makes no spec edit and asks no new owner
question. The table "T9/T10 review (Codex)" at the end maps every finding to what changed.

**Revision 6.** This revision answers round 5, the last adversarial review
(`/Volumes/ExternalData/esd-logs/write-path-plan-codex-review-5.md`), under the parent's rulings,
and adopts that review's three designs: the verified temporary mapping is the one maintenance
uses (R31), the assembled output is claimed once at its exact length (R14), and the encoded-batch
queue has a byte quota (R14, R7). It is checked against the spec at cada3db plus this revision's
spec edits (§4.1's raw-row preflight, §4.3's and §9's polling guarantee, §7's upgrade note; see
"Spec edits"). Fixes credited in round 5 (C14, C3, I10, M4, the §4.2 off-mode check, I16, I17,
I26, M2, M5, and I27 with its qualification) and earlier rounds are kept. The table at the end maps
every round-5 finding to what changed.

**Architecture:**
- *Engine (`src/`).*
  - A new `analyzed.rs` holds:
    - `RowAnalyzer::analyze_row`, which shares `field_tokens` with `add_row` and writes into a
      bounded buffer;
    - the analyzed section's encoding;
    - `decode_analyzed`, one streaming decoder that validates a section completely and feeds a
      sink: the builder, or a check-only sink for `verify` (R21).
  - Callers that ask for neither preparation nor limits keep W0's merge path unchanged, W0's
    `memory` admission included: builds, VACUUM and in-memory compaction. Only the inserter's
    merge calls `Merge::prepare()`, W0's sizing walk. Its estimate admits the merge before the
    chain ID or claim (R14).
  - A prepared merge assembles the whole segment under scratch with an output and a scratch limit,
    so its exact length is known before any page is claimed. The encoded-batch queue has a byte
    quota (R14).
  - `Segment::checksum` lets the AM verify a mapping against the manifest's CRC (R31).
  - Long loops, checksums and copies poll the stop at bounded intervals. Worker threads see an
    atomic flag the backend sets from its 10 ms queue poll, never PostgreSQL's (R7).
  - Positions and term counts are checked before they are narrowed, and a raw row the builder
    would refuse is refused at INSERT (R21).
  - Segment format, scoring and planner are untouched.
- *Extension (`pg/`).*
  - **Records.**
    - `pending.rs` flags a pre-analyzed record in bit 31 of the entry head's `paths` field (§4.1).
    - Each descriptor gets a column table, built once: the column count of every path prefix, and
      every column's kind. Raw and analyzed records validate their values against their own
      prefix through it.
    - The encoded-record limit is enforced while encoding, exactly, at the inclusive boundary
      (R23).
    - The chain walker validates each page and uses it under one lock; `link` checks its tail and
      allocation state checks its runs (C11).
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
      - publication states that own the claim and draft until the swap commits;
      - the merge-and-swap body.
    - The inserter merge runs in `aminsertcleanup`, scoped by `IndexInfo.ii_AmCache` (R5).
    - Maintenance uses only the mapping it verified, a cache build's temporary mapping included,
      and builds exclusions and parts from it (R31).
    - Its memory is budgeted at admission: one estimate, checked against
      `maintenance_work_mem`, over every class of the engine's and the AM's buffers that grows
      with the data or the schema. Its output is assembled and measured against the cap, then
      claimed at its exact length with the file extended before the metapage hold, so no hold
      extends more than 64 blocks (R14).
    - A cancel releases exactly its claims; an ERROR leaves them recorded for `ReclaimInFlight`
      (R7). A publication that can't take the structure lock within `INSERT_PUBLISH_POLLS` polls
      gives up the same way (`publish_busy`).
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
  - Where they are now (RC-M2; Task 10 onward): `piece-wp` in
    `/Volumes/ExternalData/exp/bitbm25-wp`, `piece-wp-w0m` in `exp/bitbm25-w0m`, `wp-bench` in
    `exp/osb-wp` and the gate scripts in `exp/gate-wp`. The paths above are where Task 0 cut
    them.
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
    - `CHECK17` = the same with `PGPORT=29717 ./check.sh 17`, run with `BITBM25_PREV_INSTALL`
      unset: its value names the 18.7 install, so t/050's old-binary cases skip as R3 says
      (ledger, Task 8; R33).

    Both run the whole suite (`check.sh`: `cargo pgrx test`, install, every TAP file and
    isolation spec); a step that names files after them names what the step must see pass.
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
      `bitbm25.trace_swaps`, and the counting allocator with its peaks (measure and test builds
      only, as at c493073; R14's validation).
    - It has no injection point and no mutation.
    - Measure builds decide the rows that count things: retries (R24), heap high-water (R25),
      page accounting and the swap trace (R18). They also decide the waiting-insert row, because
      both sides carry the same wait observer (R29). No other timing is decided on them.
    - One exception, for attribution only (Task 10; RC-I21). The reader rows over extension, claim
      holds and the swap's metapage hold (`extending_reader_*`) are judged on measure builds,
      because only those builds carry the windows that attribute a slow query to a site. Each
      such row has a release-build twin (`reader_release_*`) over the same workload, with no
      overlap filter. A tuple is eligible only if both pass, so a reader regression is always
      confirmed or refuted on release builds.
    - Which observer exists on which binary, and which gate first needs it, is fixed by the
      observer matrix (Task 5, by gate and binary); each producer lands before its first decisive
      run. `writes.py` calls only the observers its side has.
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
    - a pg test can't read the server log (`test_helpers` has no reader; ledger, Task 9) or see
      what happens after its top-level transaction ends, such as a later VACUUM's
      `ReclaimInFlight`. Those checks are TAP. A single-session check of what an attempt
      selected, reached or stopped at reads `test_last_merge()`, a test-build record, not the
      trace (RC-I17).
  - **TAP** (`t/*.pl`) and **isolation specs** (`pg/specs`). The extension is installed with
    `injection_points`, so they call the SQL test functions in `testing.rs` (compiled under
    `cfg(any(feature = "pg_test", feature = "injection_points"))`, lib.rs:82). They never call Rust
    helpers. Anything needing VACUUM proper, autovacuum, a crash, a standby, a top-level abort or
    two sessions goes here. From Task 10 on, a TAP test confirms each park before acting on it:
    `pg_stat_activity.wait_event` for the parked pid equals the point's name (RC-I17).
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
- **File ownership.** This piece is alone on the write path. It owns every file listed under
  "Files" (with the tasks that touch it) and in each task's **Files**, and the gate scripts in
  `/Volumes/ExternalData/gate-wp/` (outside any repository). Existing tests it turns around are
  named in the task that turns them.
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
    rows and exclusions (I5, revision 7). `test_reference_check` reuses the view's durable
    segments on both sides, so it can't see a bad merge, and is never the oracle after one.
    - `test_twin_rows(a, b, queries, scores)` (new in Task 10, beside `test_twin_bits`, whose callers
      stay) compares every matching row, with no 10,000 cap, for queries on any field, phrases
      included.
    - With `scores` true it first compares the two indexes' statistics for the query's terms
      (rows, total lengths, each term's document frequency) and reports `stats-differ` as a
      failure; bits are compared only under equal statistics. Twins with different histories (the
      concurrent builds of t/042) compare rows with `scores` false (I17, round 2).
    - `twin_tables` checks, before comparing, that `EXPLAIN (FORMAT JSON)` of each statement that
      scans the table names that table's bitbm25 index and scan node; a statement with no scan of
      the table (`SELECT bitbm25.index_info(..)`, write_path_tests.rs:453–458) is compared as
      metadata, with no plan assertion (the built helper, test_helpers.rs:120–135, checks neither).
    - A real transaction rollback can't run inside a `#[pg_test]`, whose test is one SPI
      transaction, so every twin case with a rollback is TAP.
    - Negative control `merge_twins_detect_relabelled_row` (I26, round 3): the test GUC
      `bitbm25.test_merge_relabel_tid` (`<from>=<to>`, two packed ids) makes the inserter merge
      write live row `<from>` under `<to>`, a TID no row holds, between `<from>`'s neighbours (an
      unused line pointer on its page), so ids stay sorted and unique and the statistics
      (lengths, document frequencies) are unchanged. `test_twin_rows` therefore reaches its
      uncapped row comparison; revision 7's dropped row changed the statistics and stopped at
      `stats-differ`. Both oracles must report the difference and name `<from>`. The test first
      asserts `<from>` lies in a segment the merge selected (the `phase=selected` inputs) and
      matches a query that matches more than 10,000 rows, ranked past the 10,000th.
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
    grouping reads it, and the mapping verified is the one used. It is evicted and logged; VACUUM
    rebuilds it from the pages and uses the build's own verified mapping (R31).
  - A raw row the builder would refuse is refused at INSERT, before anything is published; a raw
    record an earlier binary published past the limits raises `row-positions-over-limit` naming
    REINDEX, never wraps (R21).
  - A merge whose estimate exceeds its budget is refused before it takes a chain ID or a claim,
    and an encoded batch past its bound is refused (R14).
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
  - No background worker, no preload, no shared memory. The one exception is a measure-build
    observer, never packaged: the server-wide scratch meter (R30).
- **Bounded, interruptible loops; checked conversions.**
  - Every loop over records, parts, manifest entries, terms, postings or tokens checks for
    interrupts at least every 4,096 iterations or 1 MiB of data, with one of:
    - `check_for_interrupts`;
    - the engine's stop callback;
    - inside the inserter merge's held region, the pending-flag check.
  - The engine merge calls its stop every 4,096 terms, every 2^20 postings or positions decoded,
    sorted, encoded, merged from sort runs or copied, every 1 MiB checksummed or copied between
    files, and every 65,536 column rows. A single sort over more than 2^20 elements is split into
    sorted runs merged with a stop between runs (R7; I29).
  - The stop closure runs on the backend thread only. While workers run, the backend waits on the
    batch queue with a 10 ms timeout and calls the stop on each timeout and each batch; a stop sets
    the workers' `AtomicBool`, wakes the quota's condition variable and joins them. PostgreSQL's
    flags are never read off the backend thread.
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
    - engine: `analyzed-row-invalid`, `row-too-large`, `merge-scratch-limit`, `merge-batch-bound`;
    - pg: `pending-record-too-large`, `exclusions-refused`, `row-positions-over-limit`.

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
  - **Which build decides which row:** see "Four kinds of build". A row whose producer is missing
    on either side is "missing", which makes the tuple ineligible. It is never estimated.
  - **Verdicts and rows** follow R28 (its table lists every row); each result goes into the release
    candidate's evidence set (R17).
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
  - every gate number, as its evidence-set member (R17).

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
    - `merge_needs` (2780–2825) walks every input term with no interrupt, reading postings' tf
      for position fields; `MERGE_BATCH = 16 MiB` (2828);
    - `seg.rs`'s `Meta` (100–111): `pos` is the first position word's offset, not a count;
    - the parallel encoder (3036–3096): a window of `2 × threads` batches; workers block while
      `batch ≥ appended + window`; the backend blocks in `recv()` and calls the stop only when it
      appends;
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
    - `has_room` (180) is encoded ≤ CAPACITY / 2, a different rule from `claim_within`'s;
      `update_meta` (195–206) discards `GenericXLogFinish`'s LSN; `new_chain_id` (213–226).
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
    - `claim_within` (167–192) calls `free_now` under the metapage lock and raises `metapage-full`
      when the encoded metapage plus the reserve passes `CAPACITY`; `free_now` decodes the
      manifest on each call (191–196);
    - `record` (215–222) keeps one record per owner.
  - `page/chain.rs`:
    - `ChainRef { first, chain_id, bytes, pages }` (17–22);
    - `ChainWriter` (58–73); `with_pages` (77–83) writes onto preset pages and never claims;
      `write_exact` (220–229) claims exactly ⌈len / CAPACITY⌉ pages; `next_block` (113–127) claims
      `max(CLAIM, pages / 4)`, so a small chain's first claim can happen inside `finish`; `put` logs pages with `log_newpage_buffer` (150); `finish`
      (164–180) consumes the writer and returns `(ChainRef, crc, Vec<Claim>)`;
    - `walk` (249–273) reads `found.next` unchecked into `Buf::read` (page/mod.rs:25–33).
      `InvalidBlockNumber` is `P_NEW` (bufmgr.h:191), so a bad link can extend the relation;
    - `read_chain` (277–289) allocates `r.bytes` before walking;
    - `stamp_mismatch_error` (322–338): 40001 if recovery is in progress now, else
      `index-corrupted`;
    - `stamp::get` clamps `pd_special` to `BLCKSZ − SIZE`; `put` writes at the raw `pd_special`
      (stamp.rs:43–57).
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
    - `ensure` (311–350) opens with the header check only and rebuilds a file that fails to open,
      then reopens the path; `build` (660–687) copies with a CRC, verifies the temporary mapping
      (point `bitbm25-cache-build-after-copy`), and `publish` (689–711) keeps a file already at
      the path if its header opens;
    - `Draft`'s 1 MiB `BufWriter` (404);
    - `install<'g>(held: &'g StructureGuard, wal: &WalFlushed, drafts) -> Installed<'g>` (494):
      `Installed` borrows the structure guard; `published() -> DirSync` (516–545).
  - `options.rs`: `TOKENIZERS` (83–85), `ANALYSIS` (94–116); the SQL analyzer's text form fills
    TIN's defaults, case, accents and `maxtoken` 256, for every tokenizer (362–377);
    `flush_bytes` (397–401); `register` (436–455).
  - `inspect.rs`: `index_info` reports `retired` as the index's Boolean status (251), `generation`
    (260), and cache files and bytes (266); it calls `cache::ensure` for listed segments (232–235).
  - `scan/exec.rs`: `may_see_stats_through` (412–432) hides counters under row-level security.
  - `lib.rs` (pg, 90–102) reserves the `bitbm25` GUC prefix at load, so after `LOAD` an unknown
    `bitbm25.*` setting fails.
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
  - Parallel VACUUM copies exactly `sizeof(IndexBulkDeleteResult)` into shared memory
    (vacuumparallel.c); `validate_index` calls `ambulkdelete` with NULL stats.
  - Gather's shutdown waits for workers before the statement returns (nodeGather.c:400–420); the
    leader serializes GUCs before the extension's DSM initialization (parallel.c:388, 623–625).
- **Tooling.**
  - `check.sh` installs with `--features "pg$v injection_points"`.
  - `bench/det/backend_ab.py` defaults `PGDATABASE` to `gate` (20), and runs each workload under
    `\o /dev/null` (41–49), so the workload's own output is never seen; it takes one work and
    open file pair for both sides (69–81).
  - The packaged archive is made by `packaging/build.sh` (as `.github/workflows/package.yml` runs
    it), not by `cargo pgrx package` alone.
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
    /// C16: an upper bound on the row's largest position and span total, from text bytes alone
    /// (bytes × positions_per_byte, plus element gaps); None if an analyzer gives no bound.
    pub fn position_bound(&self, texts: &[Option<TextValue>]) -> Option<u64>;
    /// C16: the full checked analysis into a counting sink; refusal `row-positions-over-limit`.
    pub fn check_row(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], stop: &dyn Fn() -> bool) -> io::Result<()>;
}
/// I21: analyzer.rs's `place`, checked; the builder and TIN propagate it (R21).
pub struct PositionOverflow;
fn try_place(a: &Analyzer, gaps: PositionGaps, elements: &[&str], f: impl FnMut(&str, u32)) -> Result<(), PositionOverflow>;
/// field_tokens (analyzer.rs:193) with try_place: an overflow is `row-positions-over-limit`
/// (io::ErrorKind::InvalidData).
pub fn try_field_tokens(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str, u32)) -> io::Result<()>;
/// For callers that use no positions (rescoring): the terms alone; never fails.
pub fn field_terms(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str));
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
/// Task 9 (I11; I20, round 3): both buffers grow fallibly (OutOfMemory), and `stop` runs every
/// 4,096 terms, every 1 MiB of expanded term bytes and every 2^18 positions inside one term
/// (analyzed.rs:543–553), whatever the sink: `CheckOnly`'s validation in `read_pending_under`
/// (pending.rs:574–585), which runs before either builder pass, as much as the builder's passes.
/// Its callers (the builder, the pending reader, `verify`) each pass their stop.
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], sink: &mut impl AnalyzedSink, stop: &dyn Fn() -> bool) -> io::Result<()>;
impl Builder {
    /// seg.rs:3030's sibling: the builder is the sink.
    /// As built (Task 1): two passes, `RowCheck` then `RowPost`. Task 9 (R14's engine detail, item 3; C4, I11):
    /// pass 1 also sums the row's new-key bytes exactly; before pass 2 the term map and postings
    /// are reserved fallibly for the new terms. Every buffer the expansion grows is fallible: the
    /// decoder's term buffer and position list (analyzed.rs:533, 550), each new key
    /// (`try_reserve_exact`) and its map slot (`HashMap::try_reserve`), and each posting list
    /// before it is appended to (seg.rs:3115–3127), and `lexicon_key`'s key buffer
    /// (seg.rs:3161–3165, 3192–3194, 3208–3211; I20). The builder passes its `interrupt` as the decoder's stop, so
    /// both passes poll at the decoder's intervals, inside one term's positions too. An allocation
    /// failure is `io::ErrorKind::OutOfMemory`; an error in pass 2 poisons the builder (each later
    /// call returns it). pg's `add_pending` routes by kind: OutOfMemory is 53200, an interrupt is
    /// PostgreSQL's own, and only invalid data is `index-corrupted` (pending.rs:221–225).
    pub fn add_analyzed(&mut self, id: u64, record_fields: usize, section: &[u8], values: &[Value]) -> io::Result<()>;
}
impl Merge {                                                                // the builder at lib.rs:2671–2777
    pub fn memory_needed(&self) -> usize;                                   // unchanged: W0's merge_needs
    /// Unchanged W0 path (I27): without `prepare`, `write_to` and `finish` run exactly W0's code,
    /// W0's `memory` admission (its own term walk) included.
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>;
    pub fn finish(self) -> io::Result<Segment>;                             // W0's no-scratch path (lib.rs:2764–2766), extracted
    /// The sizing pass (R14): one walk over assembly's own output keys (`[pre[s], c]`, compared by
    /// `key_cmp`, lib.rs:2980–3030), cutting where assembly will cut; assembly takes this cut
    /// table and never recomputes it (C1). It records the longest output key, which sizes each
    /// worker's share (C8; class E10). It polls the Merge's `interrupt` at the stop intervals and
    /// checks no budget: admission is the caller's (R14).
    pub fn prepare(self) -> io::Result<PreparedMerge>;
    /// R14 class E13: the sizing pass's own state, from the inputs' metadata (their lexicons'
    /// longest keys and term counts) and the threads, before it runs; None on overflow.
    pub fn prepare_bound(&self) -> Option<u64>;
}
/// R14 class A7: the engine's small structs and allocator overhead in a prepared merge, the engine
/// tests' constant. pg's FIXED_BYTES includes it.
pub const MERGE_FIXED: u64 = 1 << 20;
pub struct PreparedMerge { /* parts, output schema, live rows, widths, per-cut counts, limits, stop */ }
impl PreparedMerge {
    pub fn estimate(&self) -> Option<u64>;                                  // R14's engine classes E1–E12, each at its maximum, summed; None on overflow
    pub fn queue_bytes(self, bytes: u64) -> PreparedMerge;                  // R14's engine detail, item 2; default max(16 MiB, largest batch bound)
    pub fn batch_bounds(&self) -> &[u64];                                  // that item's bound(b) per cut, names included (C1)
    pub fn scratch_limit(self, bytes: u64) -> PreparedMerge;                // counted as files grow; past it: `merge-scratch-limit`
    pub fn output_limit(self, bytes: u64) -> PreparedMerge;                 // the assembled length; past it: `merge-scratch-limit`
    /// The whole segment under scratch; the engine's buffers are freed when it returns.
    pub fn assemble(self) -> io::Result<Assembled>;
}
pub struct Assembled { /* scratch directory, path, length, info */ }      // Drop removes the files (no PostgreSQL)
impl Assembled {
    pub fn len(&self) -> u64; pub fn info(&self) -> &SegmentInfo;
    pub fn copy_to(&self, out: &mut impl Write, stop: &dyn Fn() -> bool) -> io::Result<()>;  // 1 MiB at a time
}
impl Segment {
    /// I12: a column's `Bounds` (column.rs:1045–1057) with `stop` every 4,096 block summaries;
    /// `column_bounds` stays for queries.
    pub fn column_bounds_with(&self, column: u16, stop: &dyn Fn() -> bool) -> io::Result<ColumnBounds>;
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64>;        // Index::write_to (seg.rs:1848)
    /// The length and CRC32 of the bytes this mapping holds; stop every 1 MiB.
    pub fn checksum(&self, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)>;   // R31
    /// R14 class A3: exactly what opening these bytes allocates (the section table twice, fields
    /// with their analyzer texts, columns; seg.rs:1938–2033), read from the header before anything
    /// is built. Err where opening would refuse the header.
    pub fn metadata_bytes(bytes: &[u8]) -> io::Result<u64>;
}
#[cfg(feature = "oracle")] pub mod oracle {                                  // tests only
    pub static TERM_WALKS: AtomicU64; pub static WORK: AtomicU64; pub static QUEUED_PEAK: AtomicU64;
    pub fn set_position_limit(n: u64); pub fn set_span_limit(n: u64);       // thread-local; 0 = 2^32 (C16, I21)
    pub fn hold_batch(batch: usize, until: &'static std::sync::Barrier);    // the slow-batch and busy-worker fixtures
    /// This thread's last assembly: per batch, its first output key, encoded bytes and bound (C1).
    pub fn take_batches() -> Vec<(Vec<u8>, u64, u64)>;
    /// R14's witnesses: `estimate()` by class (E1–E12), summing to it.
    pub fn estimate_terms(p: &PreparedMerge) -> Vec<(&'static str, u64)>;
}
/// Measure builds (doc-hidden): `f(delta)` on every scratch byte a `ScratchFile` writes or removes,
/// prepared and W0 merges alike; pg's server-wide meter (R30, I8). W0m's engine gets the same hook.
#[cfg(feature = "measure")] pub fn set_scratch_observer(f: fn(i64));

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
    /// `desc.field_count_for(record_paths)`; per field's own multiplicity (`desc.text_multi(f)`,
    /// from the key's type or the path): single → `many` 0 with exactly one item, multiple → `many`
    /// 1 with any count (row.rs:296–300, 336). The values half through decode_values.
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
    /// Checks `block` against the bound, locks it shared, checks the stamp (kind, chain, ordinal,
    /// `pd_special` exactly BLCKSZ − stamp size) and runs `f` on the page under that one lock (C11):
    /// validation and use never separate. Past `pages` steps it refuses. For a terminated walk the
    /// last page's `next` must be the terminator and no earlier page's may be; a pending walk ends
    /// at its captured endpoint.
    pub(crate) fn read<T>(&mut self, rel: &PgRelation, block: BlockNumber, f: impl FnOnce(&[u8; BLCKSZ], Stamp) -> T) -> Result<T, ReadError>;
    /// The same checks on a page the caller already holds locked.
    pub(crate) fn check_locked(&mut self, page: &[u8; BLCKSZ], block: BlockNumber) -> Result<Stamp, ReadError>;
}
/// `link`'s writable tail (C11), under its exclusive lock, before the record starts: a pending page
/// of ordinal `tail.ordinal` with `next` = terminator, exact special space, `pd_lower` = DATA_START
/// + `tail.offset`, `tail.offset` ≤ CAPACITY; and the empty-list invariant (tail.block = 0 iff
/// head.block = 0 iff rows = 0). A violation raises `index-corrupted`.
pub(crate) fn check_tail(page: &[u8; BLCKSZ], meta: &Meta) -> Result<(), ReadError>;
/// The callers, all through Walk (ledgered in Task 2): read_chain, copy_chain, manifest::chain_pages
/// (retirement), read_manifest (pages 0 with bytes refused), pending::scan's r.head and each link
/// (ending at the captured tail); pending::link's old tail is checked by check_tail under its
/// exclusive lock.
pub(crate) fn read_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32) -> Result<AlignedBytes, ReadError>; // allocates as it walks: at most min(bytes, 1 MiB) up front
pub(crate) fn copy_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, w: &mut impl Write) -> Result<io::Result<()>, ReadError>;
/// When the manifest is decoded or its allocation state changes (C11): every run's start + len
/// checked, within [1, meta.blocks); free, retired and in-flight runs sorted and pairwise disjoint;
/// none containing the metapage, a pending endpoint, a page of the manifest's own chain (known
/// from its walk) or a live segment, exclusion or schema chain's first page. The full ownership
/// check (free against every live, schema, retired and pending page) is `verify`'s.
pub(crate) fn check_runs(meta: &Meta, manifest: &Manifest, manifest_pages: &Runs) -> Result<(), ReadError>;

// ---- pg/src/page/alloc.rs (129–222; R7)
pub(crate) const RELEASED_OWNER: pg_sys::TransactionId = pg_sys::BootstrapTransactionId;
pub(crate) enum Released { Released, Deferred /* no room: left in the owner's record */ }
/// One metapage update: moves exactly these claims' pages from their owner's record to
/// RELEASED_OWNER's, if the encoded metapage plus RESERVE still fits CAPACITY (claim_within's rule,
/// not has_room's); otherwise changes nothing and returns Deferred (a claim may span two holds).
pub(crate) fn release(rel: &PgRelation, claims: &[Claim]) -> Released;
/// R14: every claim takes this path, `claim` and `claim_for_swap` included.
/// - Repair (I29, I45): before the exclusive hold, `ensure_blocks` repairs a file shorter than
///   `meta.blocks` (read under a share lock) in steps, each one `ExtendBufferedRelBy` call of at
///   most 64 blocks with no lock of the claim's own held, polling the stop between steps; then
///   the point `bitbm25-claim-repaired`. So no hold repairs.
/// - n ≤ 64: W0's one hold.
/// - n > 64: a first hold takes free pages (free_now, the room rule), records them, and saves the
///   `meta.blocks` it left as the watermark w (I42). The rest is extended outside any hold, one
///   `ExtendBufferedRelBy` call at a time, with no lock of the claim's own: the call selects and
///   zeroes its victim buffers, then takes the extension lock itself (I45). Each asks for
///   min(64, the rest − (size − w)) blocks, the rest being what the first hold didn't record and
///   size the file's length read without a lock, so blocks already past w count first (I28). The
///   calls stop when that is 0 or less, and never read the metapage. After each, every pin it
///   returned is released, and only then do the point `bitbm25-claim-pre-extending` and the stop
///   run (I29).
/// - A second hold records them through `extend`, which takes blocks past `meta.blocks` first and
///   here extends at most 64, decoding nothing. If others took more than 64 of them meanwhile, it
///   records what it has, and the rest repeats from the extension, its watermark the
///   `meta.blocks` that hold left. So each hold extends at most 64, and a claim whose rounds
///   repeat can extend more in total (I42).
/// - `extend` reads the file's size under the extension lock, not before it (alloc.rs:251, 255).
/// - `admit` (C16) is asked with `meta.manifest.bytes` in the first hold, before `free_now`.
///   False records nothing and is `Grown`.
/// - `claim` and `claim_for_swap` keep their signatures: no stop and no `admit` (their repair
///   polls `CHECK_FOR_INTERRUPTS`, which is inert inside `HeldInterrupts`), and Full raises
///   `metapage-full`, as W0's do.
/// - RC-I20, I14 (revision 13): `free_now` (alloc.rs:201–205) builds the effective free set once
///   per claim and subtracts nothing more. It reads the manifest through
///   `manifest::read_manifest_free(rel, meta) -> (Manifest, Runs)`, beside the private decoder in
///   manifest.rs (M3), whose `Runs` is `blocks::effective_free(meta, m)`: the free runs minus the
///   union of the in-flight records, factored out of `check_runs` (blocks.rs:166–167), which
///   calls it too. The first hold takes `.first(n)` of that set. A later hold of the same claim
///   only extends (`extend`) and decodes no manifest. Today `free_now` folds one `minus` per
///   owner over the free list, and each `minus` builds and sorts a boundary array inside the
///   exclusive hold. A4's K_CLAIM stays an upper bound.
/// - RC-I1, I5 (revision 13): chain IDs are taken only on request. `take_id` says whether the
///   claim takes one: `TakeId::InFirstAdmittedHold` (the inserter merge, through `try_claim`)
///   or `TakeId::No` (`claim`, `claim_for_swap`, `test_write_claimed` and every other writer,
///   which keep taking theirs by `new_chain_id` as today). With `InFirstAdmittedHold`, the first
///   hold whose `admit` and room check pass sets `chain_id = meta::take_chain_id(&mut m,
///   reset_unlogged)` in the same metapage update, even when that hold records no pages (a claim
///   over 64 pages from an empty free list). `take_chain_id` is `new_chain_id`'s body (meta.rs:241–
///   258, the unlogged-reset rule) moved into meta.rs as the one helper both call. A hold that is
///   refused (`Grown`, `Full`), or a stop before the first hold, takes no ID. Every exit reports
///   the ID it took: `Claimed.chain_id` and `Unclaimed.chain_id` are `Some` exactly when a hold
///   took one, and the caller records it at once (`Attempt::took`), so a stop or `Full` at a
///   later hold reports an ID that stays unused, as an interrupted flush leaves its own. The
///   spec's rule holds: a merge over budget is refused before it takes a chain ID or a claim
///   (§4.3).
/// - RC-I15: the stop is asked once more after the repair and its point, just before the first
///   hold. A cancel parked before a small claim is then seen before any page is recorded.
/// - RC-I17: `points` names the claim's injection points. `Points::Merge` (the inserter merge)
///   runs `bitbm25-merge-claim-repaired` and `bitbm25-merge-claim-pre-extending`.
///   `Points::Generic` (`claim`, `claim_for_swap`, `test_write_claimed`) runs
///   `bitbm25-claim-repaired` and `bitbm25-claim-pre-extending`. A flushing statement's own
///   claims never stop at the merge's points.
/// - RC-I8: `recorded` runs right after each hold that records pages, before the point and the
///   stop. Through it the attempt marks that it has outstanding claims.
fn claim_within(rel: &PgRelation, n: u32, reserve: usize, stop: &dyn Fn() -> bool, admit: &dyn Fn(u64) -> bool, points: Points, recorded: &dyn Fn(), take_id: TakeId) -> Result<Claimed, Unclaimed>;
pub(crate) enum Points { Merge, Generic }
pub(crate) enum TakeId { No, InFirstAdmittedHold }                         // I5
/// I11 (test builds): each hold of every claim appends one row to a backend-local static array
/// (1,024 entries, never the heap; overflow raises) that `test_claim_holds()` drains: the claim's
/// per-backend number, its kind (flush, manifest, merge, write_claimed, private, append), the
/// hold's number, the runs it recorded, its free scans, the blocks it extended, and the blocks
/// extended outside any hold before it, each extension call's size listed.
/// I30: returned on every exit, success or not. `hold_extended` sums the holds;
/// `max_hold_extended` is the most one hold extended, the bound the tests assert (I42).
pub(crate) struct ClaimStats { pub(crate) holds: u32, pub(crate) free_scans: u32, pub(crate) pre_extended: u32, pub(crate) hold_extended: u32, pub(crate) max_hold_extended: u32 }
pub(crate) struct Claimed { pub(crate) claim: Claim, pub(crate) chain_id: Option<u64> /* I5: Some iff take_id asked and a hold took it */, pub(crate) lsn: pg_sys::XLogRecPtr /* the last hold's record */, pub(crate) stats: ClaimStats }
/// Full: no room for a hold's runs. Grown: `admit` refused the manifest's current encoded size
/// (C16). Stopped: the stop said so during the repair, just before the first hold (RC-I15) or
/// between extension calls. Each records
/// nothing in that hold; the Claim is what earlier holds recorded, for the caller to release.
pub(crate) enum NoClaim { Full, Grown { manifest_bytes: u64 }, Stopped }
/// I5: a claim that ended early. `chain_id` is the ID an earlier admitted hold took, if any,
/// so the caller knows it was consumed even when that hold recorded no pages.
pub(crate) struct Unclaimed { pub(crate) claim: Claim, pub(crate) why: NoClaim, pub(crate) stats: ClaimStats, pub(crate) chain_id: Option<u64> }
/// The inserter merge's claim (`TakeId::InFirstAdmittedHold`) and `test_write_claimed`'s
/// (`TakeId::No`): claim_within(n, RESERVE, stop, admit, points, recorded, take_id). Over the
/// exact page count of the assembled output.
pub(crate) fn try_claim(rel: &PgRelation, n: u32, stop: &dyn Fn() -> bool, admit: &dyn Fn(u64) -> bool, points: Points, recorded: &dyn Fn(), take_id: TakeId) -> Result<Claimed, Unclaimed>;
/// C7 (Task 9 Step 0, pre-existing): the point `bitbm25-extend-locked` at the start of `extend`,
/// whose two callers hold the exclusive metapage (claim_within; the pending append, pending.rs:470).
/// I45: the pending append (`pending::link`, pending.rs:440; its `extend`, :470; M3) keeps W0's
/// path while its record fits the tail: no size read and no repair. One that needs a new page
/// compares the file's length with `meta.blocks` in its hold, as W0's `ensure_blocks` did there
/// (alloc.rs:233). If the file is short it releases the hold, repairs as a claim does, runs the
/// point `bitbm25-append-repaired` (I42) and starts again from the metapage. In measure builds
/// its in-hold `extend` and its repair steps report extension windows of kind `append` (sites
/// `hold` and `extend`), so the reader cases attribute every block the file grows (I15).
// ---- pg/src/page/meta.rs (195–206): update_meta also returns GenericXLogFinish's end LSN (I7)
pub(crate) fn update_meta_lsn<T>(rel: &PgRelation, f: impl FnOnce(&mut Meta) -> T) -> (T, pg_sys::XLogRecPtr);
/// I5: `new_chain_id`'s body (meta.rs:241–258), the unlogged-reset rule included, as the one
/// helper `new_chain_id` and `claim_within`'s first admitted hold both call inside their update.
pub(crate) fn take_chain_id(m: &mut Meta, reset_unlogged: bool) -> u64;

// ---- pg/src/page/manifest.rs (227–354; R7, R8)
pub(crate) struct MergeInput { pub(crate) chain_id: u64, pub(crate) exclusion: Option<u64> }
pub(crate) struct ExclusionUpdate { pub(crate) segment: u64, pub(crate) replaces: Option<u64>, pub(crate) chain: ChainRef, pub(crate) excluded: u64, pub(crate) crc: u32 }
// Delta::ReplaceSegments { inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<Claim> }
// Delta::ReplaceExclusions { exclusions: Vec<ExclusionUpdate>, claims: Vec<Claim> }
pub(crate) struct Swapped { pub(crate) recycled: Vec<Retired>, pub(crate) refused: bool, pub(crate) lsn: pg_sys::XLogRecPtr, pub(crate) manifest_claim_lsn: pg_sys::XLogRecPtr }
/// W0's swap, plus `on_commit(&Swapped)` run right after the metapage write, for success and refusal
/// alike; it must not raise or allocate (R7).
pub(crate) fn swap_then(rel: &PgRelation, delta: Delta, on_commit: impl FnOnce(&Swapped)) -> Swapped;
// swap: RELEASED_OWNER's pages are added to the swap's unused set after every arm's own assignment of
// `published` (316–349), and before the Recycle and ReclaimInFlight early returns (284, 306); their
// presence alone makes the swap publish; ReclaimInFlight's loop skips them.
// swap: claim_for_swap takes claim_within's path (R14), so a manifest of more than 64 pages is
// extended outside the metapage hold (C13, round 3). With trace_swaps, the manifest-claim line is
// logged right after claim_for_swap, before the chain write, with the claim's ClaimStats, which
// claim_for_swap hands the trace through a measure-build static (I30).
// swap, RC-I5 (as built, manifest.rs:295–330, 381–432): a stale ReplaceSegments (an input gone, or
// its exclusion changed) changes no segment and no exclusion, publishes every claim unused,
// writes a new manifest and advances the generation, as every publishing swap does.
// Swapped.refused says so. A cancel before publication makes no swap at all. I4 (revision 13): a
// refused ReplaceExclusions does the same (manifest.rs:310–315, 380–432): it publishes its
// claims unused and advances the generation by one before `bulk_delete` raises
// `exclusions-refused`, and every segment and exclusion identity is unchanged.
// swap, RC-I20: the ReplaceSegments arm sorts the delta's own input chain ids in place and
// binary-searches them. The stale test is then one walk over the segments, counting the members
// whose exclusion agrees, and so is the replacement: O(segments × log inputs) where today
// `MergeInput::current` and three `inputs.contains` calls scan linearly per segment
// (manifest.rs:297, 332–341). Nothing is allocated beyond the delta's Vec, so A6 is unchanged.
// The metapage update's in-flight subtraction (manifest.rs:405–410, inside the exclusive hold)
// becomes one sort and one sweep (I14, revision 13: the records are kept by owner, so their runs
// are not in address order). The update collects every in-flight run with its record's index
// into one Vec reserved at the total run count (at most a metapage's worth, CAPACITY / 8 runs,
// itemized in FIXED_BYTES), sorts it once by start, and sweeps it against `done` (sorted):
// O(R log R + R + D) for R in-flight runs and D done runs, not one `minus`, with its own sort,
// per record. Each record's remainder is rebuilt from the swept runs in their original order.
// swap, RC-I19: Traced::of(&d, segments) names the kind from the delta; the line is written from
// the Swapped and the manifest actually written. A refusal logs added=0 removed=0 refused=1.
// Every publishing swap logs a line: kinds flush, add, merge, exclusions, recycle, reclaim and
// schema. A Recycle or ReclaimInFlight that publishes only released pages logs added=0
// removed=0.
/// As built (Task 8, ca14b2d): `Waiter { Threshold, Extend }`, counted through measure.rs's
/// exhaustive `path_waits` match over `PathWaits` statics (measure.rs:31–65). Task 10 adds
/// `Publication`, a `PUBLICATION_WAITS` static and its arm, which the match then requires (M8).
pub(crate) enum Waiter { Threshold, Extend, Publication }
/// `abandon` is asked after each sleep (manifest.rs:482–515). `Wait.polls` exists in measure builds
/// only, so publication's closure keeps its own `Cell<u32>` count for `INSERT_PUBLISH_POLLS`.
pub(crate) fn structure_lock_polling<'a>(rel: &'a PgRelation, path: Waiter, abandon: Option<&dyn Fn() -> bool>) -> Option<StructureGuard<'a>>;

// ---- pg/src/cache.rs and pg/src/view.rs, as built at 764e0f6 (Task 9; R19, R31). RC-I3: the
//      inserter's planning reaches them only through merge::plan's Examiner (merge.rs:646–839),
//      which never builds a cache file, never waits on a builder and never reads an exclusion.
//      Revision 11's `map_existing`, `build(rel, e, path)` and `cache::open_verified` don't exist.
//      The bulk-delete fix that lands before Task 10 adds a `cache::Scope` argument to
//      `checksum_matches`, `open_verified` and `verified_part`. Task 10 takes those signatures as
//      they land, with `Scope::File` for everything a merge reads (it reads every byte).
/// One probe (`Examiner::examine`): opens and maps the entry's cache file. No stamp check, no
/// build, no wait. None if it is absent or won't open. The FileId is the opened file's (device,
/// inode). Each call, a miss included, is one of INSERT_PROBE_LIMIT's probes.
pub(crate) fn map_raw(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Option<(Arc<dyn AsRef<[u8]> + Send + Sync>, Option<FileId>)>; // cache.rs:427
/// RC-I3 (Task 10): R19's stamp rule, read-only. Reads `bitbm25_cache/STAMP` and compares it with
/// `current_stamp()` (cache.rs:229); it never writes and never wipes. `plan` asks once, before its
/// first probe, and a mismatch ends the attempt `deferred_planning` with nothing probed. The next
/// query's `check_stamp_file` wipes and re-stamps. Test builds: `bitbm25.test_stamp_mismatch =
/// 'plan'` makes it return false without touching the file (I3).
pub(crate) fn stamp_matches() -> bool;
/// I3 (revision 13): the inserter merge never repairs the stamp. Its draft is
/// `Draft::stream_unrepaired(rel)`, whose `Temp::create` (cache.rs:763–769) calls
/// `stamp_matches()` in place of `check_stamp_file` (cache.rs:247–263, which wipes the root and
/// re-stamps on a mismatch). On a mismatch the draft starts Failed: the merge still copies and
/// publishes, `install` logs the failed draft and places no file (cache.rs:671–695), and the
/// first query that needs the file wipes, re-stamps and builds it. So aminsertcleanup never wipes
/// the cache root and never writes STAMP, whatever changed after planning. `Draft::stream` keeps
/// its repair for every other caller. Test builds: `bitbm25.test_stamp_mismatch = 'draft'` makes
/// only that check fail.
pub(crate) fn stream_unrepaired(rel: &PgRelation) -> Draft;              // impl Draft
/// A mapping proved to hold the manifest entry's bytes (R31); `token` is its SEGMENTS slot's
/// per-backend counter. Built with every field Task 10 needs (Task 9's later ruling).
pub(crate) struct Verified { pub(crate) seg: Segment, pub(crate) chain_id: u64, pub(crate) header_crc: u32, pub(crate) token: u64 } // cache.rs:308; of, segment, token
pub(crate) enum Opened { Verified(Verified), Damaged, Missing, Stopped }   // cache.rs:335
/// None: the stop cut it short, never taken for verified. With the bulk-delete fix (dd363fc) it
/// takes a `Scope`: `File` checksums the whole file (merges, the Examiner), `Exclude` only the
/// header and ids a bulk delete reads, leaving the slot unverified.
pub(crate) fn checksum_matches(seg: &Segment, e: &SegmentEntry, scope: Scope, stop: &dyn Fn() -> bool) -> Option<bool>; // cache.rs:348
pub(crate) enum Scope { File, Exclude }                                   // dd363fc
/// C18: view::prune_slots_at for this incarnation, then REJECTIONS.keep. Called by plan.
pub(crate) fn prune_slots(rel: &PgRelation, live: &[SegmentEntry]);       // cache.rs:437
/// Task 9's draft and install, unchanged: `Draft::stream(rel)`, `Draft::finish(self, rel) -> Draft`,
/// `Teed<'a, W>(pub W, pub &'a mut Draft)`, `flush_wal(rel) -> WalFlushed` (cache.rs:207),
/// `install<'g, 'e>(held: &'g StructureGuard, _wal: &WalFlushed, drafts) -> Installed<'g>`
/// (cache.rs:671) and `Installed::published(self) -> DirSync`.
/// I2 (Task 10): `Installed::sync_list(&self) -> DirSync` allocates the directory list before the
/// swap; `Installed::disarm(self)` only clears its flag, so `on_commit` allocates nothing.
/// `published()` stays for the flush path.
/// Registers the three wait events first (cache.rs:93–129). Registration is skipped while
/// `can_catch()` is false, InterruptHoldoffCount > 0 included (diag.rs:616–619), and the wait then
/// reads `Extension`; so `HeldInterrupts::enter` asks for it before HOLD_INTERRUPTS (Minor 9).
pub(crate) fn structure_wait_event() -> u32;
// view.rs, for maintenance and queries. The inserter's planning calls slot_segment and put_verified
// (through Examiner), never open_verified or verified_part: open_verified builds or waits on a miss
// (ensure_built, cache.rs:488), and verified_part reads the exclusion.
pub(crate) fn open_verified(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, how: Build, scope: cache::Scope, stop: &dyn Fn() -> bool) -> cache::Opened; // view.rs:432 after dd363fc
pub(crate) fn verified_part(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, how: Build, scope: cache::Scope, stop: &dyn Fn() -> bool) -> Result<(cache::Verified, Part), cache::Opened>;
pub(crate) fn vacuum_part(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, scope: cache::Scope) -> Part; // view.rs:491 after dd363fc
pub(crate) fn drop_slot(rel: &PgRelation, incarnation: u64, chain_id: u64); // view.rs:520 (:524 after dd363fc); M2: a published merge's inputs
pub(crate) fn slot_segment(rel: &PgRelation, incarnation: u64, chain_id: u64) -> Option<(Segment, bool /* verified */, u64 /* token */)>; // view.rs:510
pub(crate) fn put_verified(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, seg: Segment, file: Option<cache::FileId>) -> u64; // view.rs:526, a planner slot
pub(crate) fn drop_planner_slots(oid: pg_sys::Oid);                       // view.rs:534, the evicted index's planner slots
pub(crate) fn forget(index: &PgRelation);                                 // view.rs:624; Task 10's test_forget_slots wraps it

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

// ---- pg/src/merge.rs as built at 764e0f6 (Task 9), with Task 10's additions marked T10. Names,
//      fields and signatures are the built ones (RC-C2, RC-I3); "merge.rs:N" cites 764e0f6.
pub(crate) struct MergeGuard<'a> { rel: &'a PgRelation, held: bool }       // LockPage(index, InvalidBlockNumber, ExclusiveLock) (R6); MergeGuard::bypassed(rel) in test builds
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>>; // asserts HELD == 0; times a blocking take
// I4 (revision 13): merge_lock consults no test GUC (merge.rs:29–61). Its callers do: in test builds
// with bitbm25.test_skip_merge_lock on, aminsertcleanup's step 3 takes MergeGuard::bypassed(index), as
// test_merge_guard (testing.rs:308–314) and VACUUM's take_merge_lock (vacuum.rs:150–155) already do.
pub(crate) enum Who { Vacuum, Inserter }
/// Singleton: a run of one segment, after any cap split or target trimming (I12).
pub(crate) enum Reason { OverCap, Excluded, Barrier, UnderTarget, Singleton, NotCached, Damaged, OverBudget }
pub(crate) struct Run { pub(crate) group: usize, pub(crate) members: Vec<usize>, pub(crate) newest: usize, pub(crate) bytes: u64, pub(crate) live: u64, pub(crate) rejected: Option<Reason> }
pub(crate) struct Groups { pub(crate) members: Vec<Vec<usize>>, pub(crate) barriers: Vec<usize> } // R19; a barrier's run has group NO_GROUP = usize::MAX
/// Shared by VACUUM and the inserter: vacuum.rs's static part, merge_plan per group, the cap split,
/// VACUUM's target trimming (`trim`). For Who::Inserter every rejected run is kept with its Reason,
/// and runs are ordered globally by `newest`, newest first (I4). `poll` returns true to stop
/// (I2, revision 13: revision 12 had the convention reversed). It is asked once per member and
/// per barrier as the walk adds them (merge.rs:186–205); `plan` passes `|| ex.tick()`, which asks
/// the stop on every 64th call (merge.rs:673–676). True ends the walk with None, which `plan`
/// reports as Interrupted.
pub(crate) fn candidates(entries: &[SegmentEntry], groups: &Groups, cap: Option<u64>, threshold: f64, target: usize, who: Who, poll: impl FnMut() -> bool) -> Option<Vec<Run>>; // merge.rs:170
pub(crate) const FIXED_BYTES: u64 = 4 << 20;                                // R14 class A7, itemized in Task 10 Step 3
pub(crate) const INSERT_PROBE_LIMIT: usize = 256;                           // map_raw calls per attempt, misses included (I20)
pub(crate) const INSERT_MAP_LIMIT: usize = 64;                              // new mappings per attempt
pub(crate) const INSERT_PREPARE_LIMIT: usize = 4;                           // Merge::prepare calls per attempt; a run refused at prepare_bound uses none (RC-I14)
pub(crate) const INSERT_MANIFEST_BYTES: u64 = 4 << 20;                      // a larger encoded manifest at planning or at either locked check: deferred_planning (R14)
/// I3 (T10): publication's structure-lock polls before it gives up: `abandon` is true once
/// `polls >= INSERT_PUBLISH_POLLS`, asked after each sleep, so 16 sleeps (1, 2, 4, 8, then 10 ms:
/// 135 ms requested) and no 17th (M7). The 4× wait and `extend` keep polling until cancelled.
pub(crate) const INSERT_PUBLISH_POLLS: u32 = 16;
pub(crate) fn examine_budget(cap: u64) -> u64;                              // 2 × cap: checksums plus sizing reads per attempt
/// Bytes per encoded manifest byte (merge.rs:290–341):
/// - K_READ = 8 (A1);
/// - K_PLAN = 5 (A2, sized from `size_of::<Held>()` and the planner's collections);
/// - K_CLAIM = K_READ + 3 = 11 (A4);
/// - K_SWAP = 2 × K_READ + 8 = 24 (A6).
/// That is 48 in all. Task 10's changes to `free_now` and the swap allocate less, never more, so
/// the constants stay upper bounds.
pub(crate) const K_READ: u64; pub(crate) const K_PLAN: u64; pub(crate) const K_CLAIM: u64; pub(crate) const K_SWAP: u64;
pub(crate) fn budget() -> u64;                                              // maintenance_work_mem kB × 1024 (checked)
/// R14: the one admission test, estimate + FIXED_BYTES ≤ budget. Nothing it reads is measured (I31).
pub(crate) fn admits(estimate: u64, budget: u64) -> bool;
/// R14's AM classes A1–A6 for a run, in checked u64, None on overflow. T10 adds `am_terms`, the
/// same six terms by class, whose checked sum `am_bytes` is. It feeds the trace and the per-site
/// validation (RC-I9):
/// - A1 = K_READ × E;
/// - A2 = K_PLAN × E;
/// - A3 = inputs_metadata + new_mappings;
/// - A4 = K_CLAIM × E;
/// - A5 = 12 × ⌈cap / CAPACITY⌉;
/// - A6 = K_SWAP × E + 12 × ⌈E / CAPACITY⌉.
pub(crate) fn am_bytes(inputs_metadata: u64, new_mappings: u64, manifest_bytes: u64, cap: u64) -> Option<u64>;
pub(crate) fn am_terms(inputs_metadata: u64, new_mappings: u64, manifest_bytes: u64, cap: u64) -> [(&'static str, u64); 6]; // T10
/// I39: planning's own cost, admitted before any candidate: a manifest over the bound, planning's
/// cost over the budget, or a header refused before anything is built from its bytes (A3).
pub(crate) enum PlanningRefused { ManifestTooLarge { manifest_bytes: u64 }, OverBudget { need: Option<u64>, budget: u64 }, Header { chain_id: u64, need: Option<u64>, budget: u64 } }
pub(crate) fn planning(manifest_bytes: u64, budget: u64) -> Result<(), PlanningRefused>; // (K_READ + K_PLAN) × E + FIXED_BYTES: 4 MiB alone at E = 0
pub(crate) enum Refused { ManifestTooLarge { manifest_bytes: u64 }, OverBudget { need: Option<u64> } }
/// I37: an admitted run's admission, owned and immutable from planning to the swap. Both locked
/// checks call `check` on this same object, with the manifest's encoded size at that moment: the
/// claim's first hold (`admit`) and publication under the structure lock (RC-C2).
/// RC-I2 (T10, in the step that streams the copy): `BRIDGE_OUTPUT`, `bridge()` and its addition in
/// `check` (merge.rs:422–441, 458) are deleted together. `check` is then the engine estimate plus
/// `am_bytes`, the sum `test_prepare_run` already reports.
pub(crate) struct Admission { budget: u64, cap: u64, estimate: u64, inputs_metadata: u64, new_mappings: u64, inputs: Vec<MergeInput> }
impl Admission {
    pub(crate) fn new(budget: u64, cap: u64, estimate: u64, inputs_metadata: u64, new_mappings: u64, inputs: Vec<MergeInput>) -> Admission;
    pub(crate) fn inputs(&self) -> &[MergeInput];
    pub(crate) fn cap(&self) -> u64;
    pub(crate) fn check(&self, manifest_bytes: u64) -> Result<u64, Refused>;    // Ok: the run's whole estimate, FIXED_BYTES excluded
    pub(crate) fn budget(&self) -> u64;                                          // T10: for the trace and test_last_merge
    pub(crate) fn terms(&self, manifest_bytes: u64) -> [(&'static str, u64); 6]; // T10: am_terms over its own fields
}
/// I20: a run's rejection key. Its inputs (chain id, exclusion chain id) fix its members.
pub(crate) struct RejectionKey { index: pg_sys::Oid, incarnation: u64, inputs: Vec<(u64, u64)>, schema: SchemaId } // of(), inputs_of()
/// The continuation (I4, I12, I31), backend-local in the thread-local REJECTIONS, for the
/// REMEMBERED_INDEXES = 8 indexes this backend planned most recently (`recent`). Only the costly
/// results are kept:
/// - `misses` (NotCached, Damaged), by chain id, across generations;
/// - `over`, by RejectionKey: a run's estimate or the lower bound it was refused at, with its
///   inputs' metadata.
///
/// Static reasons are recomputed each attempt. A run with a remembered miss is skipped without a
/// probe; a remembered `over` is asked `admits` again with the current AM terms; an attempt that
/// reaches the end of its candidates clears the index's misses (the wrap). Methods as built:
/// planned, miss, missed, clear_misses, keep, keep_runs, over, remembered, forget, over_count
/// (merge.rs:495–569).
pub(crate) struct Rejections { misses: HashMap<(pg_sys::Oid, u64), HashSet<u64>>, over: HashMap<RejectionKey, (u64, u64)>, recent: Vec<pg_sys::Oid> }
pub(crate) fn insert_cap(flush_bytes: u64, max_merged_kb: Option<u64>) -> u64; // min(4 × flush_bytes, max_merged_segment_size × 1024), checked (M22)
pub(crate) fn scratch_limit(cap: u64) -> u64;                                  // 2 × cap
pub(crate) enum Limit { Probes, Maps, Prepares, Examined }
/// What planning decided. T10 removes Runs' `prepares` and `examined`, which PlanStats now carries
/// on every exit (RC-I8). Task 9's tests that read them read PlanStats.
pub(crate) enum Planned { Deferred(PlanningRefused), Interrupted, Runs { runs: Vec<Run>, admitted: Option<(usize, Admission)>, limit: Option<Limit> } }
/// The engine's prepared merge of the admitted run, and the scratch directory it assembles under
/// (removed when dropped). merge_run keeps `scratch` until the copy has finished (RC-C2).
pub(crate) struct Prepared { pub(crate) merge: bitbm25::PreparedMerge, pub(crate) scratch: crate::build::TempDir }
/// T10, RC-I8: planning's counts, updated at each operation, failed ones included, and kept on every
/// exit (Deferred, Interrupted, Runs); the limit reached stays `Planned::Runs.limit`. Test builds
/// also record, in order, the chain ids probed, the ones checksummed and the runs prepared
/// (RC-I14).
pub(crate) struct PlanStats {
    pub(crate) probes: u64, pub(crate) maps: u64, pub(crate) prepares: u64, pub(crate) examined: u64,
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))] pub(crate) probed: Vec<u64>,
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))] pub(crate) checksummed: Vec<u64>,
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))] pub(crate) prepared: Vec<Vec<u64>>,
}
/// merge.rs:859, with T10's two parameters:
/// - `stats` (RC-I8);
/// - `pruned` (RC-I11): called once, after `drop_planner_slots` and `cache::prune_slots`, with
///   the bytes of what was live before the attempt that they freed. Measure builds read LIVE
///   before and after both; release builds pass 0. The attempt passes `|f| scope.pruned(f)`.
///
/// `stop` stays `fn() -> bool`: the engine needs a `Send + 'static` stop, so it is
/// `HeldInterrupts::pending`, a free function over the three flags, never a closure borrowing the
/// guard. Order (R19): `cache::stamp_matches` (T10), `planning()`, `read_manifest_with` (T10, the
/// typed stop), then `plan_entries`. `desc` and `meta` are aminsertcleanup's one capture (step 5;
/// I1); `plan` reads `meta.manifest.bytes` from it and nothing rereads the size for the trace.
/// I2 (revision 13), the stops T10 adds inside `plan_entries`: one right after pruning
/// (`drop_planner_slots`, `prune_slots`, `pruned`), and one in `Examiner::examine` before each
/// `map_raw` (merge.rs:725–743 has none). Test builds: `bitbm25.test_stop_after =
/// '<probe|checksum|prepare>:<n>'` makes `HeldInterrupts::pending()` return true once the n-th
/// such operation has completed, so an interrupted attempt carries known nonzero counts (I6).
pub(crate) fn plan(index: &PgRelation, desc: &Arc<Descriptor>, meta: &Meta, budget: u64, stop: fn() -> bool, stats: &mut PlanStats, pruned: &mut dyn FnMut(usize)) -> (Planned, Option<Prepared>);
/// RC-I4 (T10): in `Examiner::groups`' partitioned walk (merge.rs:771–839), an entry with
/// `chain.bytes > cap` is a barrier with no probe and no checksum. The exception is an entry whose
/// slot `view::slot_segment` finds already verified: its bounds are read from that slot. It is never
/// recorded as a miss, so a verified mapping made later (a query's checksummed slot, VACUUM's)
/// makes it usable. The unpartitioned path never examines it: `candidates` rejects it as OverCap.
/// Built: Merged, NoRun, DeferredPlanning, OutputOverCap, Refused. T10 adds SkippedBusy,
/// Interrupted, PublishBusy and Errored, each with its `name()`.
pub(crate) enum Outcome { Merged, NoRun, DeferredPlanning, SkippedBusy, OutputOverCap, Interrupted, PublishBusy, Refused, Errored }
/// How an assembly's failure ends (merge.rs:1034–1045). T10 adds Interrupted: the engine's
/// interrupted refusal, raised through the stop (diag.rs:680–690). `merge-scratch-limit` stays
/// OverCap. Everything else is Raise, `merge-batch-bound` (XX000, diag.rs:327–331) included (RC-I16).
pub(crate) enum AssembleFailure { OverCap, Interrupted, Raise }
/// T10, RC-I16: how a copy's failure ends. The engine's Interrupted (`Assembled::copy_to` asks the
/// stop before each read, src/prepared.rs:775–791) and the AM writer's
/// `io::Error::other(Cancelled)` are Interrupted. Any other error is raised by its kind.
pub(crate) enum CopyFailure { Interrupted, Raise }
/// R7, I3. RC-C1 names it: `Held` is the planner's verified mapping (merge.rs:631), and K_PLAN
/// reads its size. `enter` calls `structure_wait_event()` first, since registration is skipped
/// under holdoff (M1), then HOLD_INTERRUPTS, recording InterruptHoldoffCount. Drop on a normal exit
/// asserts the count is the recorded one and resumes. While unwinding it does nothing: after a
/// PostgreSQL ERROR errfinish has zeroed the count (elog.c:534), and after a Rust raise the outer
/// guard's errfinish zeroes it. Nothing in the region catches a PostgreSQL error. A `Buf` released
/// while unwinding follows R34's rule (C7).
pub(crate) struct HeldInterrupts { entry: u32 }
impl HeldInterrupts {
    pub(crate) fn enter() -> HeldInterrupts;
    /// QueryCancelPending || ProcDiePending || TransactionTimeoutPending. An associated function, so
    /// `HeldInterrupts::pending` is plan's and the engine's `fn() -> bool` stop.
    pub(crate) fn pending() -> bool;
}
/// R7's states. Transitions consume one state and return the next; resources pass into the swap once.
pub(crate) struct OutputEntry { rows: u64, format_version: u32 }            // from Assembled::info (I2)
pub(crate) struct Writing<'a> { rel: &'a PgRelation, writer: ChainWriter<'a> /* with_pages(rel, Segment, chain_id, the claim's pages) */, draft: Draft, claims: Vec<Claim>, assembled: bitbm25::Assembled, entry: OutputEntry, chain_id: u64 }
pub(crate) struct Finished<'a> { rel: &'a PgRelation, chain: ChainRef, crc: u32, claims: Vec<Claim>, draft: Draft, entry: OutputEntry, wal: WalFlushed }
/// `outcome` is Interrupted, DeferredPlanning or PublishBusy: what the attempt ends as once released.
/// I32: it is decided where the attempt stops, and carried to the end:
/// - a pending interrupt is Interrupted, whichever check sees it (the workers' atomic and
///   publication's `abandon` included);
/// - publication's poll bound is PublishBusy;
/// - a full metapage, or a locked check (the claim's or the swap's, R14), is DeferredPlanning.
/// `structure_lock_polling` returns None for both of `abandon`'s reasons, so `abandon` records
/// which one in a `Cell<Option<Outcome>>` the caller reads. It asks about the interrupt first.
pub(crate) struct Cancelling { claims: Vec<Claim>, draft_path: Option<std::path::PathBuf>, outcome: Outcome }
/// try_claim over the exact page count of `assembled`, with stop `HeldInterrupts::pending`,
/// `admit` = `|bytes| admission.check(bytes).is_ok()`, `Points::Merge`, `recorded` = the
/// attempt's mark and `TakeId::InFirstAdmittedHold`; then its `phase=claim` line and
/// `-after-claim` (I15). Whatever it returns, the chain ID it reports (`Claimed.chain_id` or
/// `Unclaimed.chain_id`) goes to `attempt.took` first (I5), and its `ClaimStats` to the attempt's
/// `extended_blocks` (I6). An Err becomes Cancelling with what earlier holds recorded: Stopped is
/// Interrupted, Full and Grown are DeferredPlanning, and the Grown refusal's kind (over the
/// budget, or over `INSERT_MANIFEST_BYTES`) is recorded for `test_last_merge().refusal` (I7).
pub(crate) fn begin_writing<'a>(rel: &'a PgRelation, assembled: bitbm25::Assembled, admission: &Admission, attempt: &mut Attempt) -> Result<Writing<'a>, Cancelling>;
impl<'a> Writing<'a> {
    pub(crate) fn copy(self) -> Result<Writing<'a>, Cancelling>;           // Assembled::copy_to through Teed, 1 MiB at a time; CopyFailure decides
    /// ChainWriter::finish, Draft::finish(rel), then cache::flush_wal(rel), all before the structure
    /// lock (RC-C2); then the explicit check after `bitbm25-insert-merge-finished` (RC-I16).
    pub(crate) fn finish(self) -> Result<Finished<'a>, Cancelling>;
    pub(crate) fn cancel(self, outcome: Outcome) -> Cancelling;
}
impl<'a> Finished<'a> {
    /// Installs: `cache::install(guard, &self.wal, ..)` with the entry built from chain, crc,
    /// entry and the claims' pages, into a local `Option<Installed>` that borrows `guard` and lives
    /// only here. Then it takes `sync_list`, checks for cancel one last time, and calls
    /// `swap_then` with an `on_commit` that captures `&mut attempt` and `&mut installed`. RC-I5
    /// and I1 (revision 13), every ending and when each guard goes:
    /// - **Success.** `on_commit` calls `attempt.commit(Merged)` and `installed.take().disarm()`.
    ///   Ok carries the directory sync, run after the caller drops the structure guard (R8).
    /// - **Stale refusal.** `on_commit` calls `attempt.commit(Refused)` and leaves `installed`
    ///   armed. `publish` drops it right after `swap_then` returns, still under the structure lock,
    ///   which removes the file. Ok carries an empty sync. The swap has published the claims
    ///   unused and advanced the generation.
    /// - **Cancel at the last check.** `installed` is dropped there, before any swap (the file is
    ///   removed), and `publish` returns Err(Cancelling { outcome: Interrupted }).
    /// - **ERROR before `on_commit`** (the points `-installed`, `before-meta`): `installed` drops
    ///   while unwinding and removes the file. **ERROR after `on_commit`** (`after-meta`,
    ///   `refusal`): success already disarmed it, a refusal's drop removes it.
    /// `on_commit` allocates nothing and can't raise (I13). The claims pass to `delta` exactly once.
    pub(crate) fn publish(self, guard: &StructureGuard<'_>, attempt: &mut Attempt, delta: impl FnOnce(SegmentEntry, Vec<Claim>) -> Delta) -> Result<(Swapped, DirSync), Cancelling>;
    pub(crate) fn cancel(self, outcome: Outcome) -> Cancelling;
}
impl Cancelling { pub(crate) fn release(self, rel: &PgRelation, attempt: &Attempt) -> (Released, Outcome); }  // normal control flow only, never Drop; clears `outstanding` on Released
/// One attempt, from `arm` to its Drop (I1, I6; revision 13). It owns the attempt's `WhoGuard`
/// (`measure::Who::Inserter` for the trace, RC-I19) and, once `open_scope` runs, its one
/// `AttemptScope` (measure builds; a zero-sized stand-in in release builds). Nothing else opens a
/// scope for the attempt: `merge_run_taken` never calls `open_scope`, so a test's own scope
/// (`run_inputs`, merge.rs:1208; the merge_tests.rs scopes) stays the only one and its peak is
/// never reset halfway (measure.rs:145–168).
/// - Every counter has one producer on every exit. `commit(o)` runs in `on_commit` and adds only
///   `o` (Merged or Refused) and `attempts`, then marks the attempt committed (I13). Everything
///   else is added once, by Drop, from what the attempt accumulated in place: the outcome `end`
///   set, or `errored` if neither `end` nor `commit` ran; `stats` (PlanStats, which `plan`
///   updates in place); `plan_us`, `publish_wait_us` and `merge_lock_wait_us`, accumulated as each
///   phase ends; `extended_blocks`, from each `ClaimStats`; `release_deferred` if `outstanding`.
///   So an ERROR after `commit` still adds the planning counts and timings, once.
/// - `outstanding` (RC-I8) is set by try_claim's `recorded` right after each hold that records
///   pages. `commit` clears it, and so does a release that returns Released. Deferred leaves it
///   set.
/// - `took(id)` records the chain ID a claim reported, on every exit of `try_claim` (I5).
/// - Drop also removes the draft path and closes the scope. It only touches files and atomics,
///   so nothing in it can raise (R7).
/// - `end(o)` only sets the outcome; Drop counts it.
pub(crate) struct Attempt { draft: Option<std::path::PathBuf>, outcome: Option<Outcome>, committed: bool, outstanding: Cell<bool>, stats: PlanStats, chain_id: Option<u64>, timings: Timings, extended_blocks: u64, scope: AttemptScope, who: WhoGuard }
impl Attempt {
    pub(crate) fn arm(index: &PgRelation) -> Attempt;   // enters Who::Inserter; measure builds: scratch_server_attach() (I10)
    pub(crate) fn open_scope(&mut self);               // aminsertcleanup step 6 only: AttemptScope::open()
    pub(crate) fn commit(&mut self, o: Outcome); pub(crate) fn recorded(&self); pub(crate) fn took(&mut self, id: Option<u64>); pub(crate) fn end(self, o: Outcome);
}
/// RC-C2: the inserter's merge of the admitted run, compiled in every build (Task 9's was test-only).
/// It owns `prepared`, whose scratch directory lives until `Writing::finish` returns. The same
/// `admission` serves both locked checks, and `attempt` is committed in `on_commit`. Before
/// assembly it logs `phase=selected` from `prepared` and `admission` (RC-I9). Like VACUUM's
/// `merge`, which keeps W0's unprepared entry, admission and verified inputs (P6).
pub(crate) fn merge_run(index: &PgRelation, prepared: Prepared, admission: &Admission, held: &HeldInterrupts, guard: &MergeGuard<'_>, attempt: &mut Attempt) -> Outcome;
/// Test builds: Task 9's callers keep `(Outcome, Taken)`. The adapter arms an Attempt and a
/// HeldInterrupts, calls `merge_run`, and reads `Taken` from the attempt's test-build record; it
/// never opens a scope (I1). BEFORE_SWAP runs after `finish`, before the structure lock. Release
/// builds keep no claimed page list for diagnostics (RC-C2). I1 (revision 13): Task 9's direct
/// callers of the test-only `merge_run(index, desc, Prepared, &Admission, guard) -> (Outcome,
/// Taken)` (merge.rs:1066; `run_inputs` at :1254, merge_tests.rs:562, 583, 609, 640, 850) move to
/// this adapter, and that signature, with its unused `desc`, is replaced by the production one.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn merge_run_taken(index: &PgRelation, prepared: Prepared, admission: &Admission, guard: &MergeGuard<'_>) -> (Outcome, Taken);
pub(crate) struct Taken { pub(crate) chain_ids: u64, pub(crate) pages: Runs }   // merge.rs:1025; Rust reads Taken.chain_ids, SQL's column is chain_ids_taken (M3)
#[repr(C)] struct InsertState { flushed: bool }                             // ii_AmCache, palloc'd in ii_Context (R5)
#[pg_guard] pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo);
/// RC-I8: revision 11's `scratch_peak_bytes` is dropped. No row reads it; the per-merge bound is
/// `scratch_limit(cap)`, enforced and counted as `output_over_cap`; and the server-wide high-water
/// is `measure_scratch_server`'s. A high-water isn't additive, so as a counter it couldn't be
/// differenced like the others.
pub(crate) struct Counters {                                                // process-local
    pub(crate) attempts: u64,  // = merges + no_run + deferred_planning + skipped_busy + output_over_cap + interrupted + publish_busy + refused + errored
    pub(crate) merges: u64, pub(crate) no_run: u64, pub(crate) deferred_planning: u64, pub(crate) skipped_busy: u64, pub(crate) output_over_cap: u64,
    pub(crate) interrupted: u64, pub(crate) publish_busy: u64, pub(crate) refused: u64, pub(crate) errored: u64,
    pub(crate) left_over_cap: u64, pub(crate) left_excluded: u64, pub(crate) left_barrier: u64, pub(crate) left_under_target: u64,
    pub(crate) left_singleton: u64, pub(crate) left_not_cached: u64, pub(crate) left_damaged: u64, pub(crate) left_over_budget: u64,  // rejected runs, summed
    pub(crate) release_deferred: u64, pub(crate) probes: u64, pub(crate) maps: u64, pub(crate) prepares: u64, pub(crate) examined_bytes: u64, // PlanStats, summed
    pub(crate) extended_blocks: u64 /* blocks the claims extended */,
    pub(crate) publish_wait_us: u64, pub(crate) plan_us: u64, pub(crate) merge_lock_wait_us: u64,
}

// ---- pg/src/am.rs: aminsert (183–217) passes its IndexInfo and marks ii_AmCache when maybe_flush returns true;
//      amroutine gains aminsertcleanup

// ---- pg/src/sql.rs (public, release builds; reached by ALTER EXTENSION UPDATE, R22)
#[pg_extern(volatile, parallel_restricted)]
fn backend_merges() -> TableIterator<'static, (name!(attempts, i64), name!(merges, i64), name!(no_run, i64), name!(deferred_planning, i64), name!(skipped_busy, i64),
    name!(output_over_cap, i64), name!(interrupted, i64), name!(publish_busy, i64), name!(refused, i64), name!(errored, i64),
    name!(left_over_cap, i64), name!(left_excluded, i64), name!(left_barrier, i64), name!(left_under_target, i64),
    name!(left_singleton, i64), name!(left_not_cached, i64), name!(left_damaged, i64), name!(left_over_budget, i64), name!(release_deferred, i64),
    name!(probes, i64), name!(maps, i64), name!(prepares, i64), name!(examined_bytes, i64), name!(extended_blocks, i64), name!(publish_wait_ms, f64), name!(plan_ms, f64), name!(merge_lock_wait_ms, f64),
    name!(flushed_segments, i64), name!(flushed_bytes, i64), name!(structure_waits, i64), name!(structure_wait_ms, f64))>;
#[pg_extern(stable, parallel_safe)]
fn segment_count(index: PgRelation) -> i64;                                 // the manifest's count; index_info's privilege check

// ---- pg/src/measure.rs (new; cfg(feature = "measure"); read-only; R30). Each is named in internal.md.
// bitbm25.measure_count_passes() -> int8                 swaps count.rs:26's PASSES to 0 (as testing.rs:138–142)
// bitbm25.measure_count_corrections() -> int8            swaps the new CORRECTIONS (newly_excluded's corrected counts, count.rs:588–608)
// bitbm25.measure_pending_counters() -> TABLE(builds, part_builds, rows_added, compactions, rows_rewritten, expired, build_us, preflight_checked)
// bitbm25.measure_heap_scope(open bool) -> TABLE(live int8, peak int8)
//                                                        open: starts this process's scope (peak := live) and returns both; else returns
//                                                        live and the scope's peak, the scope staying open across statements (R25)
// bitbm25.measure_pending_peaks(index regclass, query text) -> TABLE(participant int4, pid int4, peak int8, live int8, len int8, complete bool)
//                                                        per participant, inside the open scope; head and W0m (the single-segment build)
// bitbm25.measure_single_reference(index regclass, generation int8, head int8, tail int8) -> TABLE(peak int8, retained int8, complete bool)
//                                                        the single-segment build over that capture, run in a fresh backend (R25)
// bitbm25.measure_mappings(index regclass) -> TABLE(slots int8, mapped_bytes int8, unlinked int8, unlinked_bytes int8, metadata_bytes int8)
//                                                        this backend's SEGMENTS and EXCLUSIONS slots for the index (C18); unlinked: mapped
//                                                        files whose (device, inode), taken from the opened file when it was mapped, is no
//                                                        longer the path's, and their bytes (I18; I23, round 3: a path test, W0m's
//                                                        view.rs:362–369, can't tell a losing mapping from the file now there);
//                                                        metadata_bytes: the heap the segment slots retain for their headers. Head has all
//                                                        five already (measure.rs:350–359, view.rs:575–604; RC-I12). Task 10 ports
//                                                        unlinked_bytes, metadata_bytes and the identity test to W0m, which has the first
//                                                        three (69b3852:pg/src/measure.rs:232), so both return the same five
// bitbm25.measure_pending_ids(index regclass) -> TABLE(ordinal int8, tid tid)   the list's row order, read-only (I18)
// bitbm25.measure_page_accounting(index regclass)        test_page_accounting's columns, read-only
// bitbm25.measure_manifest_state(index regclass) -> TABLE(generation int8, segments int8, incarnation int8, head int8, tail int8, free_runs int8)
//                                                        metapage and manifest only; opens no segment (R18). Head and W0m keep their
//                                                        five columns (measure.rs:416; W0m's :256–261), whose capture writes.py
//                                                        reads (writes.py:1086–1094), and Task 10 appends free_runs, the manifest's
//                                                        free runs, to both, for the fragmented reader case (I36, I43)
// measure.rs (Task 9, as built; R14's validation, C15, C17, I38): the counting allocator counts a realloc as the new block
//   allocated before the old is freed, and `AttemptScope { base, earlier }` (measure.rs:138–168) keeps its own peak
//   (ATTEMPT_PEAK), apart from measure_heap_scope's. `open()` starts it at what is live. `pruned(freed)` lowers the base by
//   the pre-attempt bytes pruning freed and starts the next phase's peak, keeping the earlier phases' peak (RC-I11:
//   revision 11 said "reset"). `peak()` is the largest. `open()` stores what is live into the one process-wide
//   ATTEMPT_PEAK, so a second open inside an attempt would erase the first phase's peak (I1): it is opened once per
//   inserter attempt, by `Attempt::open_scope` in aminsertcleanup's step 6, after the metadata capture, and by a test's
//   own code around `merge_run_taken`, which never opens one. plan's `pruned` callback calls `scope.pruned(freed)` once,
//   after both the eviction (`drop_planner_slots`) and `prune_slots`. The Attempt's Drop closes it; test_merge_run and
//   test_last_merge report it. Test builds: `bitbm25.test_skip_pruned_credit = on` passes a `pruned` that does nothing,
//   the control for t/052's pruning case (I9)
// bitbm25.measure_waits() -> TABLE(waits int8, wait_us int8, flushes int8, flush_us int8, polls int8, threshold_waits int8, threshold_us int8,
//   extend_waits int8, extend_us int8, publication_waits int8, publication_us int8)
//                                                        one row (Task 8's ruling); both sides (W0m too): blocking or polling structure-lock
//                                                        waits and flush durations (R29); Task 10 appends the publication columns from
//                                                        its new `PathWaits` arm (M8). W0m returns the same columns: Task 10 splits its one
//                                                        blocking path by caller (threshold, pending.rs:163; extend, descriptor.rs:892 at
//                                                        69b3852) and reports polls and publication as 0 (I21)
// bitbm25.measure_scratch_peak() -> int8                 the largest bytes under this backend's scratch directories since the last call (I23)
// bitbm25.measure_scratch_server(reset bool) -> TABLE(live int8, peak int8)
//                                                        Task 10 (I8; carried from Task 5): server-wide scratch bytes, from the engine's
//                                                        scratch observer, in two atomics of a GetNamedDSMSegment segment (PostgreSQL 17+,
//                                                        no preload); peak by fetch_max; reset sets peak := live. Head and W0m (R30).
//                                                        RC-I7: `bitbm25::set_scratch_observer(grew: fn(u64), released: fn(u64))` (engine,
//                                                        measure feature) is called from seg.rs's meter beside its own LIVE and PEAK, on
//                                                        whatever thread grows a file, workers included, so the observer only adds to the
//                                                        segment's atomics and never calls PostgreSQL. Each process attaches the segment on
//                                                        its backend thread (`measure::scratch_server_attach()`) before anything that can
//                                                        write scratch: at the start of aminsertcleanup's attempt, ambulkdelete,
//                                                        amvacuumcleanup and ambuild, in a leader or a parallel worker alike.
//                                                        I10 (revision 13), how a missed attachment is seen server-wide:
//                                                        - the observer is installed when the library loads (measure builds), in an
//                                                          unattached state, so no write escapes it: a grow while unattached adds
//                                                          its bytes to a process-local `missed`;
//                                                        - the segment holds a third atomic, `missed`. A process adds its local
//                                                          count to it when it next attaches, and from a `before_shmem_exit`
//                                                          callback registered at load, so a process that never attaches still
//                                                          reports at exit;
//                                                        - measure_scratch_server raises `scratch-meter-incomplete` while the
//                                                          segment's `missed` is nonzero, never a short count; only a reset with
//                                                          no session writing scratch clears it;
//                                                        - reset is safe against concurrent growth: it stores live into peak and
//                                                          then fetch_max's peak with live read again, so peak ≥ live holds after it.
//                                                        Test builds: `bitbm25.test_skip_scratch_attach = on` skips the next entry
//                                                        point's attach (the control)
// bitbm25.measure_anchor(index regclass, label text) -> TABLE(incarnation int8, generation int8, segments int8)
//                                                        Task 10 (C5): reads measure_manifest_state's values and logs them as one anchor line
// bitbm25.measure_hold_structure_lock(index regclass, signal_key int8, reacquire int4) -> float8
//                                                        takes the structure lock, waits on pg_advisory_lock(signal_key), releases, then
//                                                        reacquires reacquire times with 1 ms holds; returns the release time; both sides (R29)
// GUC bitbm25.measure_publication_gate (i32, SUSET, measure builds, head only; 0 = off): I16. Just before the inserter
//   merge's publication takes the structure lock, it polls pg_try_advisory_lock_shared(gate) every 1 ms under the
//   `Extension` wait event, with HeldInterrupts::pending as its stop, and unlocks it once taken: the waits schedule parks a merge
//   after its flush, assembly, claims and copy, then starts the competing hold (R29)
// bitbm25.measure_claims() -> TABLE(pre_extended int8, hold_extended int8, max_hold_extended int8, hold_repaired int8, max_repair_step int8,
//   append_size_reads int8)
//                                                        R14 (round 3): this process's claims, cumulative: blocks extended outside any
//                                                        metapage hold, inside holds, the most one hold extended, blocks a hold's
//                                                        ensure_blocks added (0 once the repair runs before the hold), the most one
//                                                        repair step added (one call, ≤ 64; I29), and the pending appends that read
//                                                        the file's length, only those needing a new page (I45)
// bitbm25.measure_extension_windows() -> TABLE(kind text, site text, blocks int8, pages int8, start_us int8, end_us int8)
//                                                        I15 (revision 13) adds `pages`: the pages a `hold` window recorded for its
//                                                        claim (0 at the other sites), so the merge-off rows show their claims'
//                                                        actual sizes. The append's in-hold extend and repair steps report kind
//                                                        `append` (alloc.rs contract), so every block the file grows has a window.
//                                                        Task 10 (I44; RC-I20 adds `site`): this backend's windows since the last call,
//                                                        which empties the list. kind is the claimant's (append, flush, merge, manifest,
//                                                        vacuum, repair, other), which its caller sets through a measure-build scope.
//                                                        site is one of:
//                                                        - extend: an ExtendBufferedRelBy step outside a hold (pre-extension, repair);
//                                                          start before the call, end after its pins are released;
//                                                        - hold: an exclusive metapage hold of a claim (every claim_within hold, its
//                                                          free_now and any in-hold extend), blocks = what that hold extended;
//                                                        - swap: the swap's metapage update (update_meta in swap), blocks 0;
//                                                        - publish: the structure lock held for a publication, from its take to its
//                                                          release (the inserter merge's, a flush's, VACUUM's), blocks 0.
//                                                        Times are Unix µs (GetCurrentTimestamp plus the 2000 epoch's offset). A static
//                                                        array of 8,192 entries, never the heap, so no attempt scope counts it; a call
//                                                        that finds it overflowed raises `extension-windows-overflowed`. Head and W0m
//                                                        return the same six columns (W0m has no merge kind)
// GUC bitbm25.trace_swaps (bool, SUSET): LOG lines (Task 10 gives each claim and the manifest claim its own line, I7)
//   "bitbm25 swap: index=<oid> incarnation=<i> generation=<g> lsn=<swap record end lsn> kind=<flush|add|merge|exclusions|recycle|reclaim|schema> who=<inserter|vacuum|other> op=<MaintOp's op or 0> before=<n> added=<a> removed=<r> manifest_claim_lsn=<lsn> refused=<0|1>"
//                                                        RC-I19: one line per publishing swap, every kind (Task 3 logged flush and
//                                                        exclusions only; ledger: Task 10 extends the format, never changes it, so
//                                                        refused= is appended). added and removed are read from the manifest
//                                                        written, so a refused merge or exclusion swap shows added=0 removed=0
//                                                        refused=1 and advances the generation. who=inserter covers the whole
//                                                        cleanup attempt (Attempt enters the scope), not only maybe_flush (pending.rs:601)
//   "bitbm25 manifest claim: index=<oid> incarnation=<i> generation=<g being written> pages=<runs> holds=<k> free_scans=<n> pre_extended=<blocks> hold_extended=<blocks> max_hold_extended=<blocks> lsn=<claim record end lsn>"
//                                                        every swap kind, right after claim_for_swap, before the manifest chain is written
//   "bitbm25 maintenance: index=<oid> table=<oid> op=<id> kind=<vacuum|validate> phase=<start|bulkdelete-start|bulkdelete-end|cleanup-start|cleanup-end|end|incomplete|abort> generation=<g> segments=<n>"
//                                                        op is one decimal u64 everywhere (I14): (procNumber << 32) | lxid; the swap
//                                                        line's op= is the same number; terminal phases print the entry's last observed
//                                                        generation and segments
//                                                        bulkdelete-end and cleanup-end add the IndexBulkDeleteResult the AM returns:
//                                                        num_pages=<n> num_index_tuples=<x> estimated_count=<true|false> tuples_removed=<y>
//                                                        pages_free=<z> (M5, M14)
//   "bitbm25 insert merge: index=<oid> phase=selected inputs=<chain ids> generation=<planned> manifest=<bytes> budget=<bytes> estimate=<bytes> bound=<bytes> terms=<class:bytes,...>"
//                                                        before assembly; no pages, which assembly hasn't fixed yet (I7). RC-I9: written
//                                                        by merge_run from the attempt's own Prepared and Admission, never a second
//                                                        prepare: the engine's classes from `prepared.merge.estimate_terms()` (E1–E12 by
//                                                        name; it returns no E13, src/prepared.rs:701–705), then A1–A6 from
//                                                        `admission.terms(manifest)`. I7 (revision 13): `manifest` and `generation` are
//                                                        planning's, recorded in the attempt at its metadata capture, never reread; E13 is
//                                                        `bound=`, the run's `prepare_bound`, apart from the terms. The terms sum to
//                                                        estimate, and the new mappings are inside A3
//   "bitbm25 insert merge: index=<oid> phase=claim pages=<runs> holds=<k> free_scans=<n> pre_extended=<blocks> hold_extended=<blocks> max_hold_extended=<blocks> claim_lsn=<last hold's record end lsn>"
//                                                        after try_claim returns, before `-after-claim` (I15); a claim that ends the
//                                                        attempt logs `full`, `grown=<manifest bytes>` or `stopped` in place of
//                                                        pages, with its stats all the same (I30)
//   "bitbm25 insert merge: index=<oid> phase=grown at=swap manifest=<bytes> estimate=<bytes> budget=<bytes>"
//                                                        where the swap's admission ends the attempt (R14, C16)
//   "bitbm25 claim: index=<oid> hold=<k> pages=<runs> lsn=<record end lsn>"
//                                                        each hold of a claim over 64 pages, after its record, before
//                                                        `bitbm25-claim-pre-extending` (t/010's durability judgement)
//   "bitbm25 claim: index=<oid> owner=<xid> pages=<runs> lsn=<claim record end lsn>"
//                                                        from test_claim_private, before it returns (I15)
//   "bitbm25 anchor: label=<l> index=<oid> incarnation=<i> generation=<g> segments=<n>"   from measure_anchor
// MaintOp (pg/src/vacuum.rs, measure builds; C6, I1, revision 7; I14, round 2): a backend-local map keyed by (index, lxid) of
//   MaintOp { op: u64 /* (MyProcNumber << 32) | lxid, printed as that decimal; lxid wraps (sinvaladt.c:701–709), so the harness
//   rejects a key repeated within an evidence interval, M16 */, table: Oid,
//   kind: Vacuum | Validate, cleanup_ended: bool, generation: u64, segments: u64 /* the last observed, updated at each callback */ }.
//   An entry begins at its (index, lxid)'s first callback: ambulkdelete, or amvacuumcleanup with none
//   (cleanup only). A validate op logs `end` when its ambulkdelete returns (validate_index never calls amvacuumcleanup) and
//   its entry leaves the map then, so the callback can't log it `incomplete` too (I24). A VACUUM
//   op logs cleanup-end when amvacuumcleanup returns. One XactCallback, registered once, drains every entry the map holds
//   (the map only ever holds this transaction's; PG18 has cleared MyProc->vxid.lxid before commit callbacks run,
//   xact.c:2405–2424, procarray.c:703, so it never looks the current VXID up): at commit `end` if cleanup-end was logged,
//   else `incomplete`; at abort `abort`; each with the entry's stored op, generation and segments; then clears them. Two bitbm25 indexes in
//   interleaved bulk-delete rounds keep separate entries. IndexBulkDeleteResult is never extended (R18).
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
- `field_tokens`'s callers move in Task 1, not here: to `try_field_tokens` or `field_terms`, each
  traced to its error boundary (R21's checked placement).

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
  - `Merge::prepare`, `Merge::prepare_bound` and `PreparedMerge` with `scratch_limit` and
    `output_limit`, for the inserter's budgeted merge only (R14);
  - `Segment::write_to`, exposing `Index::write_to` (seg.rs:1848);
  - `Segment::metadata_bytes`, from `Index::from_bytes`'s own counts (R14's class A3);
  - `decode_analyzed` with its sink;
  - `Segment::checksum`;
  - `BoundedBuf`.

  Round 3: stands. Round 4: stands, with `prepare_bound` and `metadata_bytes` added (R14). Cost
  if wrong: more public items to keep stable.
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
  - **Bounded** (I3, revision 7). The merge is optional, so its publication gives up after
    `INSERT_PUBLISH_POLLS` = 16 unsuccessful polls (135 ms of requested sleep): the output is
    discarded, the claims released (R7), the merge lock released, and the outcome is
    `publish_busy`. A competing holder that keeps winning the lock can no longer keep the merge
    lock held, so VACUUM and validation wait at most one assembly, one copy and that bound. The
    mandatory waits, the 4× threshold wait and `extend`, keep W0's polling until cancelled.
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
- **R7. Cancellation: explicit states own every resource until the swap commits** (I2, I29).
  Round 5: did not stand as written; reworked with Codex's states and design 2 (one exact claim).
  T9/T10 review: every state owns its claims and passes them on by value (I2), and the held region
  is a guard with a bounded publication (I3). Round 3: one exact claim, the file extended before
  the metapage hold (R14), replacing revision 7's bounded steps (C3, I10). Round 4: each stop's
  outcome is typed where it stops (I32), and no check is a memory check (R14).
  - **States** (`Publication`, contract). Each transition consumes its state and returns the next;
    resources pass into the swap exactly once.
    - `PreOutput`: planning and assembly. The attempt owns nothing in the index; the engine's
      scratch files belong to `Assembled`, whose `Drop` removes them (plain file calls).
    - `Writing { writer, draft, claims, assembled, entry }`: after `try_claim` recorded the exact
      claim (R14). The `ChainWriter` writes onto exactly their pages (`with_pages`, chain.rs:77–83)
      and never claims; the `Draft` is owned here, beside the writer, and `Teed` borrows both per
      copy. `copy` consumes the state and returns it, so a stop moves the claims into `Cancelling`
      (I2).
    - `Finished { chain, crc, claims, draft, entry, wal }`, from `finish`, which flushes WAL and keeps
      its `WalFlushed` token; `entry` (rows, format version) comes from `Assembled::info`, so
      `cache::install` gets a complete `SegmentEntry` (I2).
    - `Cancelling { claims, draft_path, outcome }`: only what still exists, and what the attempt
      ends as (`interrupted`, `deferred_planning` or `publish_busy`), decided where it stopped
      (I32, contract).
  - **Publication.** The structure lock is taken once by polling (R4) into a local guard, outside
    the state. `Finished::publish(self, &guard, &mut attempt, delta)` (contract; I1, revision 13:
    revision 12 still showed an older four-argument form here) installs (`cache::install` consumes
    the draft; the `Installed<'_>` borrows the local guard and lives only inside `publish`),
    checks for cancel one last time (a cancel drops `Installed`, which removes the file, and
    returns `Cancelling { claims, draft_path: None, outcome: Interrupted }`), then calls
    `manifest::swap_then(rel, delta, on_commit)`. `swap_then` is W0's `swap` with one addition:
    right after `update_meta` writes the metapage (manifest.rs:332–350), for success and for
    refusal alike, it runs `on_commit(&Swapped)`, a nonthrowing closure that counts the outcome
    through `Attempt::commit` (`merges` or `refused`) and, on success only, disarms `Installed`.
    On refusal `Installed` stays armed and `publish` drops it right after `swap_then` returns,
    under the structure lock, which removes the file. The outcome is counted in `on_commit`, not
    after `publish` returns, so an ERROR between the metapage write and the caller's `end` (the
    directory sync, `release`) can't leave `attempts` greater than the sum of the outcomes (I13).
    It allocates nothing: the directory list was taken by `Installed::sync_list` before the swap,
    and `publish` returns it with the `Swapped` (I2). Nothing that can raise runs between the
    metapage write and `on_commit`. The caller drops the `StructureGuard` as soon as `publish`
    returns, Ok or Err, and only then runs `DirSync::sync()` or `Cancelling::release`; the
    `MergeGuard` and `HeldInterrupts` go last, after `attempt.end` (aminsertcleanup's step 10).
  - **Checks.** From planning to the swap the attempt runs inside `HeldInterrupts` (contract; RC-C1): `HOLD_INTERRUPTS`
    after `structure_wait_event()` has registered the events, restored exactly on a normal exit
    and left to PostgreSQL on an ERROR, which zeroes the count (elog.c:534); nothing in the region
    catches a PostgreSQL error. Under it the ordinary `CHECK_FOR_INTERRUPTS` is inert, so every
    loop of the region either takes `HeldInterrupts::pending` (only the backend thread reads
    `QueryCancelPending || ProcDiePending || TransactionTimeoutPending`) or has a stated bound (I3):
    - planning: every 64 units of the walk (`Examiner::tick`), right after pruning, before each
      `map_raw` (T10, I2), and inside each verification and preparation (R19);
    - the engine's stop (Global Constraints intervals: 4,096 terms; 2^20 postings or positions
      decoded, sorted, encoded, merged from sort runs or copied; 1 MiB checksummed or copied;
      65,536 column rows), and while workers run, at least every 10 ms (below);
    - the manifest chain walk, every 128 pages (1 MiB), and its decoding, every 1 MiB: both take
      the stop (`read_manifest_with(rel, meta, stop)`), since `Walk` and `read_chain` call the
      ordinary check;
    - bounded, no stop: `check_runs`' sort (`apart`) over a manifest of at most
      `INSERT_MANIFEST_BYTES`; the claim's metapage holds, each extending at most 64 blocks and
      repairing none (R14); the swap itself, under the same manifest bound;
    - between the repair's steps and the claim's extension calls (64 blocks each, no lock or pin
      held; R14, I29); just before the claim's first hold (RC-I15); the copy into the chain,
      every 1 MiB; after `Writing::finish` (RC-I16); every structure-lock poll; after install.
    - Every check is a cancellation check only. Memory is admitted, and checked again only at
      R14's two locked checks, never at a poll.
    - **The region's work, loop by loop** (RC-I15; Task 10 Step 3 ledgers each row against the
      code). E ≤ `INSERT_MANIFEST_BYTES` encoded bytes gives at most
      N = ⌊E / `SEGMENT_BYTES`⌋ = ⌊4 MiB / 81⌋ = 51,781 segment entries (manifest.rs:197–202).

      | Loop | Work at most | Stop |
      |---|---|---|
      | the metadata capture (`read_meta`, `read_descriptor`, step 5) | the metapage; on a descriptor-cache miss, the schema chain read and decoded (descriptor.rs:902–928), bounded by the schema's encoded size, which W0's per-row path reads the same way | none inside (`read_chain`'s ordinary check is inert); the stop once after it (`descriptor`) |
      | `cache::stamp_matches` | one read of a file of under 100 bytes | none: bounded |
      | the manifest walk and decode (`read_manifest_with`) | E bytes, ⌈E / CAPACITY⌉ pages | every 128 pages and every 1 MiB decoded, typed to the walk (T10) |
      | `check_runs`' sorts | the runs of E bytes | none: bounded by E |
      | pruning: `drop_planner_slots` (view.rs:534–564), `prune_slots` (`prune_slots_at`, then `Rejections::keep`; cache.rs:437–441) | one hash visit per `SEGMENTS`, `EXCLUSIONS` and planner slot this backend holds, any index, and per remembered miss and `over` key of the 8 remembered indexes: at most 8 × N planner entries plus the query slots, which each query's view open prunes to its index's live entries (R19's retained mappings) | none inside: a retain stopped halfway would leave the tables half pruned; the stop once right after (T10, I2) |
      | grouping, candidates and keys (`Examiner::tick`, merge.rs:673–676) | N entries | every 64 units (built) |
      | `merge_plan` per group (src/lib.rs:2696–2711) | O(members of the group) ≤ N | none: linear, bounded by N |
      | the runs' sort, newest first | R log R, R ≤ N | none: bounded |
      | `keep_runs` and `inputs_of` over a run's members | Σ members ≤ N | every 64 members (T10; built: once per run) |
      | `RejectionKey::of` per run, then `keys.sort_unstable` | R keys of Σ members ≤ N, R log R | the tick per run (built) |
      | `map_raw` | one open and mmap | before each (T10, I2: Task 9's `examine` has none, merge.rs:725–743) |
      | `prepare_bound` (`longest_key_bound`: O(lexicon groups) per input) | groups of inputs whose bytes were charged to `examine_budget` just before (`ex.charge(run.bytes)`), so at most 2 × cap of headers per attempt | none: the engine's `prepare_bound` takes no stop (src/prepared.rs:625–629); bounded by the charge |
      | checksums, `column_bounds_with`, `prepare`, `assemble` | the engine's intervals | the engine's stop |
      | each claim hold | ≤ 64 blocks extended, one `free_now` | none: bounded; the stop before the first hold and between calls |
      | the swap | E, one sweep of the in-flight records (RC-I20) | none: bounded by E |

      Test builds name the check that saw the flag in `test_last_merge().stopped_at`
      (`descriptor`, `walk`, `decode`, `pruned`, `tick`, `probe`, `checksum`, `prepare`,
      `assemble`, `claim-before-hold`, `claim-extend`, `copy`, `finished`, `publish-poll`,
      `publish-last`), and report the work done (`walked_pages`, `probes`, `checksummed`,
      `prepares`). So a test sees where an attempt stopped and how much it did after the flag was
      set. Acceptance is in units of work, never time: the trace's `max_check_gap_us` (I29) restarts
      its clock whenever an injection point returns, so a deliberate park never counts as a gap.
  - **Workers** (I29; review design 3). Workers never read PostgreSQL's flags. The backend's receive
    is `recv_timeout(10 ms)`: on every timeout and every received batch it calls the stop. When it
    stops, it stores into the workers' `AtomicBool`, notifies the queue's condition variable (so a
    worker waiting on the byte quota wakes), and joins every worker before returning `Cancelled`.
    Workers poll the atomic at the work intervals above.
  - **Error kind.** The AM's writer stops with `io::Error::other(Cancelled)`, never `Interrupted`.
  - **Ordinary cancel** (a check found a flag set, before the swap): the current state becomes
    `Cancelling` and `Cancelling::release` runs in normal control flow: it removes the draft path and
    calls `alloc::release(&claims)`. `release` uses `claim_within`'s exact room rule (the encoded
    metapage plus `RESERVE` ≤ `CAPACITY`, alloc.rs:139, 167–190), not `has_room`'s half page: it moves
    every claim's pages to `RELEASED_OWNER` in one update if that fits, otherwise changes nothing and
    returns `Deferred` (`release_deferred`); the pages stay in the aborting (sub)transaction's record
    for `ReclaimInFlight`. In `PreOutput` there is nothing to release. A publication that gives up
    (R4), a claim that finds no room, and a manifest grown past the budget at either locked check
    (R14) end the same way, as `publish_busy` and `deferred_planning`.
  - **An ERROR** inside the region runs only nonthrowing cleanup. The audit (Task 10 ledgers it
    against the code):

    | Alive across the region | Its Drop | Can raise | PostgreSQL's abort also releases it |
    |---|---|---|---|
    | `Attempt` (new) | removes the draft path, closes the scope, adds every accumulated counter once (the outcome or `errored`, PlanStats, timings, `extended_blocks`, `release_deferred`; I6) | no (file call, atomics) | — |
    | `HeldInterrupts` (new) | nothing while unwinding (errfinish zeroed the count, or will) | no | yes (`InterruptHoldoffCount = 0`) |
    | `Assembled`, `Temp`, `Draft`, `Installed` | remove files | no | — |
    | `StructureGuard`, `MergeGuard` | `UnlockPage` | not for a held lock | yes (`LockReleaseAll`) |
    | `Buf` | unlock and release the buffer, re-holding interrupts first if the buffer is shared and the count is 0 (R34) | not for a pinned buffer | yes (resource owner) |
    | `ChainWriter` | `FreeAccessStrategy` | no | yes (memory context) |
    | Generic WAL state | none: `update_meta`'s closure never raises | — | — |

    pgrx runs these destructors while unwinding to the `#[pg_guard]` boundary, before
    `AbortTransaction`, and doesn't restore `InterruptHoldoffCount` when it catches a PostgreSQL
    ERROR (pgrx-pg-sys 0.20.1 ffi.rs:160–212), so a destructor that resumes interrupts sees 0 (R34).
    None calls `release` or any metapage update. Claims stay recorded under the aborted owner for
    `ReclaimInFlight`.
  - **Freeing.** The next swap of any kind adds released pages to its unused set after its arm's own
    `published` assignment, including the Recycle and ReclaimInFlight early returns.
  - **What is promised** (parent ruling (a)): a cancel is serviced at the next check after the current
    I/O or system call; between checks, work is bounded by the intervals above. No wall-clock bound.
  - **Injection points:** `bitbm25-insert-merge-assembly` (before the first stop), `-after-claim`
    (after `try_claim` has returned and its `phase=claim` trace line is logged: outside the
    metapage lock, so an ERROR there unwinds with no buffer held, I15), `-before-claim-lock`
    (after assembly, before `try_claim`; C16), `-copy` (after 64 kB copied),
    `-finished` (after `Writing::finish` has finished the writer and the draft and flushed WAL,
    just before its explicit check; RC-I16), `-before-lock`, `-installed` (inside `publish`,
    before the last check), `-in-publish` (manifest chain written, metapage not), `-after-swap`;
    `-planning` (before the manifest read); `bitbm25-chain-after-first-page-of` under
    `bitbm25.test_pause_chain`, in the chain walk that `read_chain` and `read_manifest_with`
    share, so a test can park inside the manifest walk (I2); and, in alloc.rs, after the repair
    and before the first hold of every claim, and inside any claim over 64 pages after each
    extension call with no lock or pin held (R14, I29): `bitbm25-merge-claim-repaired` and
    `bitbm25-merge-claim-pre-extending` for the inserter merge's claim, and
    `bitbm25-claim-repaired` and `bitbm25-claim-pre-extending` for every other claim (RC-I17:
    a flushing statement's own claims never park at the merge's); in pending.rs,
    `bitbm25-append-repaired` (an append that found the file short, after its repair and before
    it locks the metapage again; I42).
    Test builds can raise an ERROR at each through `bitbm25.test_error_at` (string: a point's
    suffix).
  - Cost if wrong: released pages wait for the next swap, or for VACUUM when deferred or on ERROR.
- **R8. Swaps re-check their inputs, atomically, in both race directions.** Round 3: stands with
  qualification.
  - **`ReplaceSegments`** refuses unless every `MergeInput` is present with the exclusion chain id
    the merge read.
    - A refusal changes no segment, publishes every claimed page unused in that swap, and sets
      `Swapped.refused`. Like every publishing swap, it writes a new manifest and advances the
      generation (manifest.rs:325–330, 381–432; RC-I5). Tests judge a refusal by segment
      identities and page ownership, and its generation by a delta between named observation
      points, never as "manifest unchanged".
    - `merge_run` counts it (in `on_commit`) and logs it at `LOG`. VACUUM's `merge_all` handles
      it as Task 9 built it (vacuum.rs:242–251): it drops `Installed` (the file removed), keeps
      its count, skips the inputs for this pass and logs at `LOG`. M2 (revision 13): that LOG line
      gains `output=<chain id>`, the refused output's, which t/057 (f) reads.
  - **`ReplaceExclusions`** names the exclusion chain each update replaces. A missing segment or a
    different exclusion refuses the whole delta, and `bulk_delete` raises `exclusions-refused`
    (XX000).
  - **Publication sequence**, the same for success and refusal (vacuum.rs:200–210's order):
    1. the structure lock, by polling, into a local guard, within `INSERT_PUBLISH_POLLS` polls
       (R4; else `publish_busy`, nothing installed);
    2. `Finished::publish`: install, then the last cancellation check (R7);
    3. `swap_then`: the metapage write, then `on_commit` counts the outcome; on success it disarms
       `Installed`, on refusal it leaves it armed and `publish` drops it after `swap_then` returns,
       under the structure lock (I1, revision 13); `publish` returns `(Swapped, DirSync)`, the list
       taken before the metapage write (I2, I13);
    4. release the lock (the caller drops its `StructureGuard`);
    5. on success, `DirSync::sync()`, then the inputs' slots are dropped (`view::drop_slot`,
       R19's retained mappings; M2).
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
- **R14. Merge memory is budgeted at admission from a counted estimate; the inserter claims its
  exact output with the file extended before the metapage hold** (§4.3).
  - History:
    - Round 5: did not stand (C10, C17); reworked as the parent ruled, with review designs 2
      and 3.
    - T9/T10 review: did not stand (C1–C4). Round 2: did not stand (C8, I10, I11). Round 3: did
      not stand (C12, C13, I19, I20, I27).
    - Round 4: did not stand (C15, C16, C17, I28–I32). Its memory half is now the controller's
      ruling below, which replaces revision 9's metering; the owner chose it, answering owner
      item 11. Its claim half, the file extended before the hold, stands, with I28–I30 fixed.
    - The enforced guarantee applies to the inserter. VACUUM keeps W0's admission (owner
      item 5).
  - **W0's path stays** (I27, Codex's qualification). An unprepared `Merge` runs W0's code, W0's
    `memory` admission included, which walks every term once more in `merge_needs` (lib.rs:2756–2759,
    2779–2826). Builds (build.rs:681–694), VACUUM's merges (vacuum.rs:249) and parts compaction take
    it. Task 0 freezes W0's `TERM_WALKS` with and without `memory`, and head must equal both.
  - **Controller ruling: the budget is an admission-time estimate** (round 4). The owner chose
    it on 2026-12-16 (option A), answering owner item 11.
    - §4.3 budgets the merge "from its output schema… Every buffer live at once is counted, the
      AM's included. A merge over budget is refused before it takes a chain ID or a claim." That
      is an estimate made at admission.
    - It is how PostgreSQL treats `work_mem` and `maintenance_work_mem`. Tuplesort, GIN's build
      and hash join each size their memory by their own accounting against the setting. A
      parallel build gives each participant a fixed share of `maintenance_work_mem`. None of
      them meters the process heap.

    So:
    1. **The estimate counts every buffer class whose size grows with the data or the schema.**
       Each class is one row of the table below. The estimate is computed from the output schema
       and the inputs, before the chain ID and the claim. A merge whose estimate exceeds the
       budget is refused (`OverBudget`): §4.3 read literally.
    2. **Sizes the sizing pass knows are allocated exactly** (`Vec::with_capacity`,
       `try_reserve_exact`), so geometric growth and a realloc's overlap can't escape the
       estimate. A structure that can't be sized ahead is chunked, or bounded by a counted class.
    3. **Workers get fixed shares up front** (class E10), as PostgreSQL splits
       `maintenance_work_mem` across a parallel build's participants. The queue quota is one
       fixed term, reserved under the queue's mutex (E11). No shared headroom is read, so workers
       can't race for it.
    4. **Fixed-size allocations are one stated constant**, `FIXED_BYTES` (A7): GenericXLog's
       page images (palloc'd, generic_xlog.c:47, 64–69), small structs, and allocator overhead.
    5. **Memory-mapped segment files are not counted**, as shared buffers and the page cache
       aren't counted against `work_mem`. The README says so (Task 11's README bullet).
    6. **The counting allocator is in measure and test builds only**, as at c493073
       (measure.rs:80–122), so a release build pays nothing for it (I33). It validates the
       estimate. In cases built to maximize each class, the attempt's own peak stays ≤ the
       estimate + `FIXED_BYTES` (Tests). It is read in an attempt scope whose base excludes what
       `prune_slots` frees (C17).
    7. **Two cheap locked checks remain** (C16). Each recomputes the estimate at the manifest's
       current encoded size (`meta.manifest.bytes`, read without decoding):
       - in the claim's first hold, before `free_now`;
       - in publication, once the structure lock is held, before install and the last
         cancellation point.

       Over the budget, the attempt ends `deferred_planning` with its claims released.
    - **Why this is not round 2 again.** Rounds 2 and 3 failed because classes were missed, and
      because the plan claimed a proof that an estimate can't give. Here every class has a row, a
      site and a case that maximizes it, and what the plan asserts is a measured validation, not
      a proof.
    - **Deleted with revision 9's metering:**
      - `pg/src/meter.rs` and the always-on allocator;
      - `Budget`, with its `check` at polls, `check_for` and `headroom`;
      - `memory_stops` and `test_meter_bump`;
      - the overshoot bound G, and `POLL_BYTES` as a memory bound;
      - the `phase=stopped` trace line;
      - the tests `overshoot_bounded`, `sizing_pass_metered` and `memory_stops_each_phase`.

      Kept: the stop polls themselves (R7's intervals), now for cancellation only.
  - **Admission.**
    - The budget is `maintenance_work_mem` kB × 1024 (checked u64).
    - A run's estimate is `PreparedMerge::estimate()` (the engine's classes, E1–E12) plus
      `merge::am_bytes` (the AM's, A1–A6, at the manifest's encoded size). It is admitted iff
      estimate + `FIXED_BYTES` ≤ the budget.
    - Each class is counted at its own maximum and summed, though some are live in different
      phases, so no phase analysis can be wrong. The sum is the admitted estimate: it limits what
      the counting allocator sees requested, not the process heap (M21, R38).
    - One function decides everywhere (selection, the continuation, the test helpers):
      `merge::admits`. Nothing it reads is measured, so a remembered and a fresh decision on the
      same run agree (I31).
    - **Before the sizing pass runs**, its own state is admitted from the inputs' metadata
      (`Merge::prepare_bound`, E13). A run refused there, or whose estimate overflows, is
      `OverBudget` and remembered at that lower bound (R19).
    - **Planning admits what it builds before it builds it:** the manifest decode (A1, A2), and
      each new mapping (A3, from its header). Each is admitted only if the classes planning has
      admitted so far, plus it, plus `FIXED_BYTES`, fit the budget. Past it, the attempt ends
      `deferred_planning`.
  - **The class table.** Every class whose size grows with the data or the schema, with its site
    at c493073. Task 9 Step 3 and Task 10 Step 3 ledger each row against the code and derive its
    constants. A class added to the code is a row added here, with its case.
    - "Exact" means reserved at its final size.
    - A case marked "witness" also asserts that its class's term is at least half the estimate
      and above `FIXED_BYTES` (`oracle::estimate_terms`; the trace's `terms=`), so the case
      really stresses its class. A class the estimate misses has no term and fails its witness;
      one it undercounts shows in its case's peak.
    - **The AM classes A1–A6 have no such witness** (RC-I9; Task 9's ruling C22, ledger). With
      K_READ 8, K_PLAN 5, K_CLAIM 11 and K_SWAP 24, A1, A2 and A4 can never reach half an
      estimate, and A6 alone is half the manifest coefficient before any other term. Each AM class
      is validated per site instead. In its maximizing case, the heap its site holds above the
      site's entry level stays within its charge (`am_terms`), and the whole attempt stays within
      estimate + `FIXED_BYTES`. I9 (revision 13): a charge is an upper bound, so no check may
      require a site to use any share of it; revision 12's halved-charge control is deleted.
      Instead each case proves it reached its site by a floor its fixture guarantees: the site's
      peak is above zero and at least A1: E (the chain's words); A2: the candidates' member
      indexes, entries × `size_of::<usize>()`; A3: the inputs' summed `metadata_bytes`
      (`test_segment_metadata`); A4: E; A5: 8 B × the claim's runs (`test_claim_holds`); A6: 2 × E
      (the two encodings). Each case also asserts its shape first (the manifest's composition, the
      run admitted, the claim's runs). Its "Case" column below keeps the case; its "witness" mark
      means this for A1–A6.

    | # | Class | Size | Allocated at (c493073) | Term | Case that maximizes it |
    |---|---|---|---|---|---|
    | E1 | row map `rows` | 12 B × live rows | lib.rs:2922–2925 (grows by `extend` today: reserved exact) | as size | `rows_max`: 2^22 one-term rows, threads 4 (witness) |
    | E2 | row maps `new_of` | 4 B × every input row, deleted ones included, + 24 B × inputs | lib.rs:2933 (exact) | as size | `rowmap_max`: eight inputs of 2^19 rows, half excluded (witness) |
    | E3 | ids, and their packed copy at finalization | 8 B × live, then ≤ 8 B × live | lib.rs:2935; seg.rs:2915 | 16 B × live | `rows_max` |
    | E4 | per-field arrays: NULL flags, extents, lengths | per output field: 1 B × live if any input has NULLs; 8 B × extended live rows; 4 B × live | lib.rs:2943; 2944 (`filter_map` today: reserved at the sizing pass's count); 2945 | Σ over fields | `fields_max`: 1,000 extra fields over 2^16 rows, NULLs in all, extents in half (one witness for E4–E6 together) |
    | E5 | the assembler's copies | 2 × 4 B × live per field (`wid`, `dl`) | seg.rs:2760, 2762 | Σ over fields | `fields_max` |
    | E6 | finalization arrays, every field's at once | per field: packed lengths ≤ 4 B × live, block classes ⌈live / 64⌉ B, NULL bitmap 8 B × ⌈live / 64⌉, unzipped extents 8 B × extended rows, its text forms | seg.rs:2842–2860, collected at 2914; 2951 | Σ over fields | `fields_max` |
    | E7 | columns, one at a time | the largest `merge_column_needs` (four 256 KiB buffers, block statistics, dictionary, widest row), plus each finished column's `Out` | column.rs:2003–2023, 2030; lib.rs:2958–2975 | max + columns × size_of::<Out>() | `columns_max`: 2,000 columns, keyword dictionaries, a 4,096-element array row (witness) |
    | E8 | the cut table | batches × the longest output key, batches = max(8 × threads, input bytes / 16 MiB) | lib.rs:2984–2990 | as size | `long_key_max`: a 1 MiB uncut term (`maxtoken=none`), threads 4 (witness) |
    | E9 | term iterators, per worker | threads × inputs × (iterator state + the longest key) | lib.rs:2996–3005; seg.rs:2411 | as size | `long_key_max` over eight inputs with distinct 1 MiB names (witness) |
    | E10 | worker term scratch, a fixed share each | threads × (64 B × postings + 32 B × positions of the largest merged term + the longest key): `name`, `pairs`, `at`, `buf`, `term_rows`, `tfs`, `sorted` and the stable sort's buffer, each reserved once at its share | lib.rs:3008–3009, 3025–3028, 3038, 3044–3048 | as size | `term_max`: one term with 5,000,000 postings, and one posting with 2^22 positions (a witness each) |
    | E11 | encoded batches | `queue_bytes` + the largest bound (item 2's quota), and `ready`'s slots, batches × size_of::<Option<Encoded>>() | lib.rs:3092–3096, 3103 | as size | `queue_max`: batch 0 held (`hold_batch`) while three workers fill the quota (witness) |
    | E12 | the assembler's in-memory sections | the lexicon's bytes and group heads, held to the end; positions of fields after the first (`Words::Mem`); the header's placeholder (`header_layout`); a 1 MiB `BufWriter` for each of at most two open section files | seg.rs:1051, 2834, 2942–2943; 2765, 2823–2825; 2781, 1417–1419; 2780, 2785–2788 (lexicon and positions reserved exact at the sizing pass's totals) | from the sizing pass's names, terms, inline positions and per-field position words | `positions_max`: positions in three non-first fields (witness); `long_key_max` |
    | E13 | the sizing pass's own state | inputs × (iterator + the longest key) + the cut table, at threads 1 | `prepare`'s walk | `prepare_bound`, admitted before the walk | `long_key_max` |
    | A1 | planning's decoded manifest | the chain's words (8 × ⌈E / 8⌉ for E encoded bytes), its page list, the decode, and `check_runs`' sorted copies | chain.rs:318–330 (its `resize` grows geometrically today: reserved exact at E); manifest.rs:171–189; blocks.rs:234–247 | K_READ × E | `manifest_runs_max` (one-page free runs only) and `manifest_entries_max` (segment entries only), each near 2 MiB encoded (t/052), and `manifest_at_cap` at one page under `INSERT_MANIFEST_BYTES` (witness) |
    | A2 | planning's collections | candidates, groups, rejection keys and the trace's input list, each at most entries = ⌊E / SEGMENT_BYTES⌋ of its element | merge.rs (new; reserved at entries); manifest.rs:168 | K_PLAN × E | `manifest_entries_max` |
    | A3 | mapping metadata | per mapping the attempt holds (the run's inputs, and every mapping it creates): `Segment::metadata_bytes` from the header (the section table twice, fields with their analyzer texts, columns); and the `SEGMENTS` slots, reserved for the attempt's new mappings before planning maps any | seg.rs:1938–1948, 1958–2006 (texts at 1967–1977), 2007–2017, 2033; view.rs:620 | Σ | `metadata_max`: Task 9's wide fixture built in TAP through SQL (a 190-word `stopword_list`, `test_widen_paths(idx, 1000)`), headers over 64 KiB each (`test_segment_metadata`), and an open refused after its section table (witness) |
    | A4 | the claim's manifest decode | A1 at the size the first hold reads, plus `minus`' boundary cuts (2 × 8 B × the free and in-flight runs) and its output | alloc.rs:196–199, 75–90; manifest.rs:204–218 | K_CLAIM × E | `claim_runs_max`: 500 one-page free runs, the in-flight list left as the statement leaves it (a near-full metapage could refuse the claim it exists to measure) (witness) |
    | A5 | retained claims and the output page list | 8 B × the claim's runs, 4 B × output pages | alloc.rs:170, 188; chain.rs:77–83 | 12 B × ⌈cap / CAPACITY⌉ | `claim_exact`'s cap-sized output from one-page free runs (the most runs and pages a claim takes), within its peak bound; not a witness, since at most 0.2% of the cap can't reach half an estimate |
    | A6 | the swap's working storage | the swap's decode, the replaced entries, `combine`'s cuts per published claim, two encodings and the padded bytes, `claim_for_swap`'s own decode through `free_now` and its page list, `check_runs` | manifest.rs:254–255, 284, 333–335, 343–352, 376; alloc.rs:196–199 | K_SWAP × E + 12 B × the manifest's pages | `swap_max`: a manifest near 2 MiB encoded, mostly retired one-page runs (t/052) (witness) |
    | A7 | fixed | GenericXLog's state (4 × (BLCKSZ + MAX_DELTA_SIZE), palloc'd), `Draft`'s 1 MiB writer and two pages, the copy's 1 MiB buffer, `ExtendBufferedRelBy`'s 64 buffer slots, `HeldInterrupts`, `Attempt`, the stop closures, the metapage's copies, allocator overhead, and the engine's small structs (`bitbm25::MERGE_FIXED`) | generic_xlog.c:47, 64–69; R7's states | `FIXED_BYTES` = 4 MiB | itemized in Task 10 Step 3 (`fixed_bytes_itemized`) |

    K_READ, K_PLAN, K_CLAIM and K_SWAP are bytes per encoded manifest byte. Each is derived from
    `size_of` over the encoding's least sizes (manifest.rs:166–169) and the operations its row
    lists.
  - **The engine's estimate in detail** (Task 9 Step 3 ledgers each class against its W0 site):
    1. **The sizing pass** (`Merge::prepare`) is one walk like W0's `merge_needs`, the smallest
       decoding that yields the counts: `Meta.pos` is a word offset, not a count, so position counts
       come from the postings' tf without decoding positions. It walks **assembly's own keys and
       cuts** (C1): W0's walk compares the inputs' original keys and cuts on them (lib.rs:2806–2850),
       while assembly merges by output keys, `[pre[s], c]` under the prefix-aware `key_cmp`
       (lib.rs:2980–3030), so for mixed-schema inputs the two orders and cuts differ. `prepare`
       builds the output keys as `merged` does, cuts where assembly cuts, and hands assembly its cut
       table; assembly never recomputes cuts. Its own state is E13. Per batch it records the
       output names' bytes, terms, postings, positions stored inline (terms in at most 2 rows) and
       per field, and the highest field; overall, the largest merged term's postings and
       positions, per-field position totals, extended rows, live rows and per-field widths:
       everything the table's exact reservations need.
    2. **The encoded-batch queue** (design 3; lib.rs:3036–3096). A batch's bound counts everything
       `Encoded` owns (seg.rs:2553–2560; C1):

       bound(b) = names(b) + terms(b) × size_of::<(Meta, usize, usize)>() + 8 × post_words(b)
       + 4 × inline(b) + 8 × pos_words(b) + (max_field(b) + 1) × size_of::<Vec<u64>>()

       `post_words` and `pos_words` are `write_term`'s and `write_positions`' worst-case word counts
       for the batch's postings and positions; Task 9 Step 3 derives each from the encoder and
       `batch_bound_counts_names` checks them against encoded output. Every `Encoded` vector is
       reserved exactly at its share of the bound, so growth adds nothing. W0's 64 B per term with
       no name could not hold one 1 MiB term. A worker starts batch b only if b is the next to
       append or `queued + bound(b) ≤ queue_bytes`, tested and reserved in one step under the
       queue's mutex (C15: no shared check races); `queued` counts a batch's bound from its start
       until it is appended. An encoded batch larger than its bound, or a term larger than its
       worker's share (E10), is refusal `merge-batch-bound`, never a silent overrun.
       `queue_bytes` = max(16 MiB, the largest bound).
    3. **The analyzed expansion** (C4; carried from the ledger, Task 1; I11, round 2; I20, round
       3). This is the
       pending builds' path, not the merge's, so no budget applies: `add_analyzed` can insert up
       to the row's term-bytes limit (2^32 − 1) of new dictionary keys from a section of about
       1 MiB, with no interrupt check and with allocations that abort the server when they fail.
       Task 9 changes `add_analyzed` and `decode_analyzed` (contract) so that:
       - pass 1 sums the row's new-key bytes exactly;
       - every buffer the expansion grows is fallible: the decoder's term buffer and position list
         (analyzed.rs:533, 550), the term map and each new key, each posting list before an
         append (seg.rs:3115–3127), and the builder's lexicon key buffer (`lexicon_key`,
         seg.rs:3161–3165, 3192–3194, 3208–3211; I20). An allocation failure is
         `io::ErrorKind::OutOfMemory`;
       - the decoder takes a stop and calls it every 4,096 terms, every 1 MiB of expanded term
         bytes, and every 2^18 positions inside one term (analyzed.rs:543–553, seg.rs:3119–3125:
         one term can carry millions of positions; I20), for every sink. So all three passes poll:
         `CheckOnly`'s validation in `read_pending_under` (pending.rs:574–585), which runs before
         either builder pass, then pass 1's hashing and pass 2's insertion;
       - an error in pass 2 poisons the builder, and both callers raise on it;
       - `add_pending` (pending.rs:221–225) routes by kind: OutOfMemory is 53200, an interrupt is
         serviced as PostgreSQL's own (`CHECK_FOR_INTERRUPTS` raises it), and only invalid data
         is `index-corrupted`. The pending readers do the same. Today every analyzed error there
         is reported as corruption.

       No new limit is added. Neither W0 nor the spec bounds a pending build's memory, and any
       figure below what the allocator gives would refuse rows W0's raw path accepts: a
       `maxtoken=none` row's keys grow with its text. A cap would be a new refusal, so it would be the
       owner's to grant.
  - **Assemble, then claim exactly** (design 2). `PreparedMerge::assemble` writes the whole
    segment under scratch and returns `Assembled` with its exact length, freeing the engine's
    buffers. Past `output_limit(cap)` or `scratch_limit(2 × cap)` it is refusal
    `merge-scratch-limit`, every file removed (`output_over_cap`). Scratch is counted as files
    grow. The AM then claims max(1, ⌈len / CAPACITY⌉) pages with one `try_claim`, writes them
    through `ChainWriter::with_pages`, and `Assembled::copy_to` copies 1 MiB at a time with the
    stop. The total is exact, so nothing is left unused. No room (`NoClaim::Full`), or a
    manifest grown past the budget (`NoClaim::Grown`), is `deferred_planning`.
  - **The file is extended before the metapage hold** (round 3; replaces revision 8's 64-page
    steps; round 4: I28–I30; round 5: I42, I45). Every claim goes through `claim_within`
    (contract), W0's callers' too:
    1. **Repair first, in steps** (I29). `ensure_blocks` (alloc.rs:228–240) catches a recovered
       file up to `meta.blocks`. It runs before the exclusive hold, with `meta.blocks` read under
       a share lock. Today it holds the relation extension lock across the whole repair
       (alloc.rs:234–239). It now extends at most 64 blocks per step, each step one
       `ExtendBufferedRelBy` call with no lock of the claim's own held (I45, below), and polls
       the stop between steps. The point `bitbm25-claim-repaired` follows the repair, before the
       first hold, so a test sees the file's length there. `meta.blocks` grows only over blocks
       that exist (alloc.rs:263; the build, am.rs:168), so the calls inside holds (alloc.rs:197,
       249) then find nothing to add.
    2. **Up to 64 pages:** W0's one hold, unchanged: free pages, then `extend`, at most 64 blocks,
       the unit W0's chain writers already claim under this lock (chain.rs's `CLAIM`).
    3. **More than 64:**
       - A first hold takes free pages (`free_now`, the room rule) and records them. It saves the
         `meta.blocks` it left as the claim's watermark w (I42).
       - The rest is extended outside any hold, one `ExtendBufferedRelBy` call at a time. Each
         asks for min(64, the rest − (size − w)) blocks, the rest being what the first hold
         didn't record and size the file's length read without a lock. So blocks already past w
         are counted first, this claim's own included (I28). The calls stop when that is 0 or
         less. A call may get fewer (`LimitAdditionalPins`, bufmgr.c:2641), and the loop counts
         what it returns.
       - Neither input reads the metapage, and both can only be stale-low. The file only grows,
         since nothing truncates a bitbm25 index (c493073 has no truncation call). w lags
         `meta.blocks` when other holds record blocks, which makes the calls extend less, and the
         second hold's repeat covers that. A step whose size read another extension overtakes
         can extend up to 64 blocks beyond the need: spare blocks past `meta.blocks`, which the
         next hold's `extend` takes first.
       - After each call, every pin it returned is released (bufmgr.c:866–875 PG17, 872–881
         PG18: the buffers come back pinned), and only then do the point
         `bitbm25-claim-pre-extending` and the stop run (I29).
       - A second hold records that many blocks from `meta.blocks` on through `extend`, which
         takes blocks past `meta.blocks` before it extends (alloc.rs:252, its size read under the
         extension lock, below) and here extends at most 64. It decodes nothing. If other claims
         took more than 64 of them meanwhile, it records what it has, and the rest repeats from
         the extension, with the `meta.blocks` this hold left as its watermark.
    4. **The pending append keeps W0's fast path** (I45). A record that fits the tail
       (pending.rs:337–340) takes the metapage and the tail as W0's does, with no size read and
       no repair. Only an append that needs a new page compares the file's length with
       `meta.blocks` in its hold, the check W0's `ensure_blocks` made there (alloc.rs:233). A
       short file, possible only after recovery or promotion, makes it release the hold, repair
       in the steps above, run the point `bitbm25-append-repaired` and start again from the
       metapage (I42). `measure_claims`' `append_size_reads` counts the appends that read the
       length.
    - **No lock of the claim's own across a call** (I45). PostgreSQL selects and zeroes victim
      buffers before it takes the extension lock, since writing out a dirty victim, with its WAL
      flush, is the dearest part of an extension (bufmgr.c:2224–2243, the lock at 2256, PG17;
      2643–2662, the lock at 2675, PG18). Revision 10 held the lock across the size read and the
      call, so victim selection ran under it and blocked every other extender of the index. Now
      only PostgreSQL's own lock is taken, around its size read and the file's extension
      (bufmgr.c:2265 PG17, 2684 PG18).
      - `ExtendBufferedRelTo`, which trims to a target under that lock (bufmgr.c:2273–2301 PG17,
        2692–2720 PG18), was rejected: it doesn't report how many blocks it extended, and
        `pre_extended` and `extended_blocks` must be exact.
      - `extend`, inside a hold, keeps W0's explicit lock. It must know exactly which blocks it
        records, it extends at most 64, and its victim selection runs under the metapage lock
        either way, as W0's does.
    - **Why this is safe, with one change to `extend`.** Revision 8 rejected it, saying a
      concurrent claimant's `m.blocks = last + 1` would orphan blocks extended ahead.
      - Today that can't happen only because every extension runs under the metapage lock
        (alloc.rs:243–247). `extend` reads the file's size (alloc.rs:251) before it takes the
        extension lock (:255). A block another backend extended in that window would be neither
        taken (:252) nor skipped by `meta.blocks = max(meta.blocks, last + 1)` (:263): a leaked
        block, never a doubly owned one.
      - Task 10 moves `extend`'s size read under the extension lock. Then `extend` takes every
        block past `meta.blocks` before extending, and `meta.blocks` never jumps an existing
        block. A pre-extension call records nothing, so its lockless size read can't jump one.
      - Extended blocks belong to no one until a hold records them, and any hold's `extend` may
        take them first, so ownership comes only from the second hold. A crash or cancel between
        extension and recording leaves blocks past `meta.blocks` that the next claim takes
        (alloc.rs:244–245's rule, unchanged). Test: t/051 (l).
      - What counts those blocks, and what doesn't: test page accounting counts them free
        (`spare`, blocks.rs:221–228). VACUUM's `pages_free` reports only manifest-free pages
        (vacuum.rs:116), and `verify` checks chains, not who owns the file's tail
        (verify.rs:32–73). So neither proves their ownership. What keeps them single-owned is the
        rule above: every hold's `extend` takes them before it extends, with the size read under
        the extension lock.
    - **Bounds.**
      - No metapage hold extends more than 64 blocks or repairs any, the manifest claim included:
        `claim_for_swap` takes the same path, so a 4 MiB manifest's ⌈4 MiB / (CAPACITY − 8)⌉ =
        516 pages (manifest.rs:343) are extended outside the hold (C13; M19).
      - Free runs are decoded once per claim, in the first hold (I27).
      - The extension lock is held only around PostgreSQL's size read and file extension, for at
        most 64 blocks, so other claims interleave. A round repeats only because other claims
        took more than 64 of its blocks, blocks they would otherwise have extended under their
        own holds. Each hold still extends at most 64, so the tests assert the per-hold maximum
        (`max_hold_extended`), not a claim's sum over its holds (I42).
      - Spare blocks stay bounded: each pre-extension counts what is already past its watermark,
        so repeated cancellations leave at most one claim's extension spare, not one per
        cancellation (I28; t/051 (p)), and an overtaken step adds at most 64 that the next hold
        takes.
    - A claim over 64 pages costs a second metapage update; Task 11 records WAL and fragmentation
      beside the reader rows. No new lock or state: the extension lock and `meta.blocks` are W0's.
    - Cancelling releases the claim in one update (`release(&claims)`). `extended_blocks`
      (`backend_merges`) counts the blocks the merge's claims extended. Every exit returns the
      claim's `ClaimStats` (I30).
  - **VACUUM's admission is unchanged** (owner item 5). **Bound** (M21, R38): min(inserting
    backends, merge-on indexes) attempts at once, each admitted only if its estimate +
    `FIXED_BYTES` ≤ the budget. That limits admitted estimates, not the process heap; the tests
    check the bytes the counting allocator sees requested against it. Mapped segment files are
    apart, and scratch is the same count × 2 × the cap.
  - **Tests** (validation; ruling (d): the measured gates decide fit).
    - **Engine**, `tests/merge_memory.rs`. Its counting allocator counts a realloc as the new
      block allocated before the old is freed. Each engine case of the table runs at threads 1
      and 4, and asserts:
      - the peak above base ≤ `estimate()` + `MERGE_FIXED`;
      - the queue ≤ `queue_bytes` + the largest bound;
      - every batch's encoded bytes ≤ its bound;
      - no growing realloc over 64 KiB during `assemble` (`no_large_growth`);
      - its witness, where the table marks one.
    - **PostgreSQL:**
      - t/052's attempt memory runs the AM's cases, with every attempt's own peak ≤ the estimate
        it was admitted on + `FIXED_BYTES`. Consecutive merged, cancelled and errored statements
        in one backend leave nothing of an attempt behind (C17);
      - t/051 (n) and (o) cross the budget by concurrent manifest growth, at each locked check
        (C16).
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
      meanwhile, and W0's early stamp-mismatch paths (pending.rs:291–305, chain.rs:316–329), which
      test the current recovery state, test the captured flag too, so they raise 40001 (C4). A read that began on a primary needs no check: its snapshot holds the horizon,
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
  - **Evidence** (I28). Each release candidate has one immutable evidence set, appended per run and
    never edited. Every observation carries: the artifact digests (SHA-256 of the installed release,
    measure, W0 and W0m packages), the effective settings read back (`pg_settings`, the index's
    effective reloptions), the workload and its seed, the comparison baseline, fsync, the role
    (`preservation`, `control`, `candidate`, `neighbour`), the pairs, and the numerical verdict (L,
    τ, n, m, U, Lo, class). A tuple's decision is computed only from members whose key matches what
    each row needs: a release row from the release digest, a measure row from the measure digest,
    the row's baseline and fsync. G2 is read the same way per fsync setting, so a result from before
    the flip or another build is never reused.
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
       both tuples' numbers side by side, and the default ships until the owner decides.
       - **An approved cost** is bound to (tuple, row, baseline, statistic, the measured maximum U).
         It turns that row's "cost" into "approved cost" while each new measurement's U ≤ the
         approved maximum; a larger U needs fresh approval. It never makes a failed limit pass.
       - **Amending a hard limit** (say, autovacuum ≤ 1.0× for the mandatory polling row) is a
         separate owner decision recorded with the new number; the row is then judged against it.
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
- **R18. G3 under option B: exact accounting from a trace reconciled with an independent census**
  (§4.3). Round 5: did not stand as implemented (C7); reworked as the parent ruled. T9/T10 review:
  did not stand (C5, C6, I1); the operations, anchors, identity and census reworked below. Round 2:
  revision 7's census inequality did not stand (C9) and the operation lifecycle and format had
  defects (I14); the census is now exact per table, and the callback drains its entries.
  - G3 is reported unmet.
  - **PostgreSQL's stats ABI is unchanged.** The AM allocates and returns only
    `IndexBulkDeleteResult` (parallel VACUUM copies exactly that size into shared memory,
    vacuumparallel.c). Measurement state lives apart, in the backend-local `MaintOp` map
    (contract): keyed by (index, lxid), so two bitbm25 indexes whose bulk-delete rounds interleave
    keep separate entries, and none outlives its transaction (C6). The op id is
    `(MyProcNumber << 32) | lxid`, unique across sessions until restart, printed as one decimal
    u64 on maintenance and swap lines alike (I14, round 2). The harness keys an index's operation
    by (index, op) and a table's by (table, op): one VACUUM of a table with two bitbm25 indexes is
    two index operations sharing one op id, and one table operation.
  - **Kinds.** A callback with `PROC_IN_VACUUM` set in `MyProc->statusFlags` is a VACUUM; otherwise
    it is the validation pass of `CREATE INDEX CONCURRENTLY` (index.c's `validate_index`), traced
    as `kind=validate` (its flush swap counts; it never excludes). `amparallelvacuumoptions` is 0,
    so a parallel VACUUM runs the AM's callbacks in its leader (vacuumparallel.c:570–582).
    - A VACUUM operation starts at its first `ambulkdelete` or, with none, at `amvacuumcleanup`
      (cleanup only). It logs `cleanup-end` when `amvacuumcleanup` returns, then `end` at commit or
      `abort` at abort, from the XactCallback. The callback drains every entry the map holds and
      prints each entry's stored op, generation and segments; it never reads the current VXID,
      which PostgreSQL 18 has already cleared when commit callbacks run (`ProcArrayEndTransaction`
      before `CallXactCallbacks`, xact.c:2405–2424; procarray.c:703) (I14).
    - A validate operation logs `end` when its `ambulkdelete` returns: `validate_index` calls
      `index_bulk_delete` then `index_insert_cleanup` and never `amvacuumcleanup` (index.c:3437,
      PG17; 3491, PG18).
    - An operation open at commit without `cleanup-end` logs `incomplete`, which makes the trace
      incomplete. `analyze_only` calls are no operation and log nothing.
  - **The identity is global** (C5). Between two anchors, with every traced swap in between:

    C(end anchor) = C(start anchor) + Σ over all swaps (added − removed)

    Flushes add; merges remove inputs and add outputs; exclusion, recycle, reclaim and schema swaps
    change no count. Each operation's own contribution (its swaps' added and removed) is reported
    beside it. There is no closed identity per operation, because other writers swap while it
    runs: round 5's identity reported zero additions for a VACUUM during which an INSERT added a
    segment.
  - **Anchors** (C5, I1). The harness takes one at the run's start and one at its end, each while
    quiescent: writers paused, no VACUUM of the table in progress (`pg_stat_progress_vacuum` has
    no row for it), and no `MaintOp` open in the trace. An anchor is `measure_anchor(index, label)`,
    which reads (incarnation, generation, segments) and logs them as one line, then reads the
    census (`vacuum_count + autovacuum_count` from `pg_stat_all_tables` after
    `pg_stat_clear_snapshot()`) and `track_counts`, which must read back `on`, since
    `pgstat_report_vacuum` counts nothing without it (pgstat_relation.c). Log collection starts
    before the first anchor line and ends after the last; only lines between the two count.
  - **The trace is complete** only if all of these hold, else the run is invalid (R28's "missing"):
    - both anchors are present with census and `track_counts`, and the incarnation is the same at
      both;
    - every generation in (start, end] appears exactly once, a zero-delta line included. An empty
      trace with the generation moved is incomplete;
    - every operation has one `start` and one `end`, `incomplete` or `abort`, and every swap with
      `who=vacuum` names an operation open at its generation;
    - **every sample matches:** each `measure_manifest_state` sample lies between the anchors, and
      its segments equal the trace replayed to its generation. A sample outside them, or one whose
      generation has no replayed count, is a failure, never skipped;
    - **the census reconciles exactly, per table** (I1; C9, round 2). Core counts a VACUUM in
      `pgstat_report_vacuum`, after index cleanup and heap truncation (vacuumlazy.c:929–935, PG18;
      pgstat_relation.c:221–263), per table. With `index_cleanup` on and the failsafe asserted not
      to have run, every VACUUM of the table calls `amvacuumcleanup` once per index. So for each
      table, over its `kind=vacuum` table operations (grouped by (table, op)):
      - every tracked bitbm25 index of the table has an index operation in each table operation,
        else the trace is incomplete;
      - an operation that aborted before `cleanup-end` can't have reached the report and isn't
        counted;
      - an operation that aborted after `cleanup-end` may or may not have reached it: the run is
        **ambiguous**, so it is invalid (R28's "missing") and rerun;
      - otherwise Δcensus must equal C, the table operations that committed, exactly.
      Revision 7's inequality, C ≤ Δcensus ≤ C + A, lost information: one committed zero-swap
      VACUUM missing from the trace plus one traced abort before its report gave C = 0, A = 1,
      Δ = 1, a pass. Every aborted operation is reported with its phase, and none is in the
      per-operation table. A deleted zero-swap operation leaves no generation gap but fails the
      census.
  - The sampler opens no segment (`index_info` builds cache files, inspect.rs:232–235); its effect is
    measured apart (Task 5).
  - **Where it's fixed** (C5): open-search-bench `bench/writes.py`'s `accounting()` (Task 10's osb
    files). As built at e98663c it iterates only incarnations seen in the trace, skips samples whose
    generation has no replayed count, skips the census with fewer than two readings, and keys
    operations by `op` alone; the review ran three fixtures through it and all three passed. They
    become controls in `tests/test_writes.py`:
    1. negative, must fail: an empty trace with the generation 10 → 11 and segments 2 → 3;
    2. negative, must fail: an empty trace with no census;
    3. **positive, must pass**: a VACUUM from 2 segments to 3 while a concurrent INSERT adds one
       (the global identity holds; the operation reports its own zero, and no per-operation
       identity is asserted) (I14, round 2).

    Further negative controls, each required to fail: an unmatched sample; a missing anchor line;
    one op id on two tables; an op printed in any other form (`3/17`, hex, negative, or a swap
    line's op differing from its maintenance lines'); C9's history (a committed zero-swap VACUUM
    removed from the trace, one traced abort before `cleanup-end`, Δcensus = 1); a table with two
    tracked indexes whose VACUUM traced only one. Ambiguity control, required to come out
    ambiguous (invalid, not failed): one traced abort after `cleanup-end`. Positive controls,
    required to pass: one VACUUM of a table with two bitbm25 indexes (two index operations, one op
    id, Δcensus = 1); the concurrent-writer fixture above.
  - **Tests:** `trace_gaps_detected` (Task 5) removes an operation's `start`, its `end`, a whole
    operation with swaps, a whole zero-swap operation (caught by the census), and one interior
    generation; each is incomplete. t/052 (Task 10) runs the operation shapes, including two
    bitbm25 indexes through two bulk-delete rounds, concurrent validations, a parallel VACUUM, and
    a VACUUM cancelled during heap truncation, which the harness must classify as ambiguous.
  - Cost if wrong: none to correctness.
- **R19. Inserter selection: target, rejections and bounded planning, all before execution** (§4.3).
  Round 3: did not stand as written; reworked. T9/T10 review: the continuation did not stand (I4);
  reworked below. Round 2: an over-budget run's remembered refusal could outlive the conditions
  that caused it, and grouping probed before consulting misses (I12); both reworked below. Round
  4: a remembered and a fresh decision could differ, and a run refused before `prepare` returned
  wasn't remembered (I31); reworked below.
  - **Order.** Under the merge lock: skip a manifest above `INSERT_MANIFEST_BYTES`; admit its
    decode (R14's A1, A2) before reading it once; prune slots (below); group
    (below); then `candidates(.., target, Who::Inserter)`, sorted globally by each run's newest
    manifest member, newest first (I4). `candidates` is shared with VACUUM and lands in Task 9.
  - **Target.** As VACUUM (vacuum.rs:177–185): without `partition_by`, a run whose merge would
    leave fewer than `target_segment_count` segments keeps only its newest
    `(count + 1).saturating_sub(target)` members. `UnderTarget` applies when fewer than two
    remain. Under `partition_by` the target stops no merge. So 64 segments under a target of 128
    merge nothing.
  - **Grouping under `partition_by`.**
    - Bounds come only from verified mappings (R31): segments this backend already has mapped and
      verified, and, for entries at or under the cap, `Examiner::examine`'s probe (`cache::map_raw`,
      the header admitted from its bytes, `Segment::from_bytes`, the checksum, `view::put_verified`;
      merge.rs:700–759; RC-I3). They are
      read through `Segment::column_bounds_with`, which takes the held region's stop every 4,096
      block summaries (`column_bounds` walks every summary with none, column.rs:1045–1057) (I12).
    - An entry not verified within the attempt's budgets, or above the cap with no verified
      mapping, has unknown bounds and is a barrier. An above-cap entry is decided before any probe:
      a barrier, with no map and no checksum, unless its slot is already verified (RC-I4; Task 9's
      `groups` examined it and could map and checksum an entry between one and two caps).
    - Grouping consults the remembered misses before it probes: an entry with one is a barrier
      without a probe, as an unverified entry is (I12, round 2). So a partitioned index's
      missing files cost one probe per pass over the manifest, as an unpartitioned one's do.
    - The probe never builds and never wipes. `map_raw` checks no stamp, so `plan` asks the
      read-only `cache::stamp_matches()` once before its first probe; a mismatch ends the attempt
      `deferred_planning`, nothing probed (RC-I3). The merge's draft doesn't repair the stamp
      either (`Draft::stream_unrepaired`, I3): a mismatch seen there leaves the output without a
      cache file, and the next query wipes and re-stamps. So no part of aminsertcleanup wipes the
      cache root or writes STAMP.
  - **Rejections are kept**, each with its reason: `OverCap`, `Excluded`, `Barrier`,
    `UnderTarget`, and `Singleton` for a run of one segment left by a cap split or trimming (sizes
    [6, 6, 4] with cap 10 leave [6] and [6, 4]: the first is `Singleton`). So each counter sees what
    it counts.
  - **Checks before execution**, per candidate in order, until one passes:
    1. input reasons (above);
    2. every member mapped, else `NotCached`;
    3. every mapping verified, else `Damaged` (R31);
    4. `merge::admits` of `prepare_bound()` plus the AM's terms, else `OverBudget` at that bound;
       then `prepare()`, and `merge::admits` of `estimate()` plus `merge::am_bytes`, else
       `OverBudget` at the estimate (R14).

    The first candidate that passes is executed. If none passes, the outcome is `no_run`.
  - **Bounded planning with progress** (I20). Per attempt: at most `INSERT_PROBE_LIMIT` = 256 file
    probes (every `cache::map_raw` call, a miss included), of which at most `INSERT_MAP_LIMIT` = 64
    new mappings; at most `INSERT_PREPARE_LIMIT` = 4 preparations; at most `examine_budget(cap)` =
    2 × cap bytes examined (checksums plus sizing reads); every new mapping admitted from its
    header before it is opened, and the decode before it runs (R14). An encoded manifest above
    `INSERT_MANIFEST_BYTES` = 4 MiB is not decoded at all.
    When a limit runs out before a candidate passes, or a mapping or decode isn't admitted, the
    attempt ends `deferred_planning`, nothing claimed.
  - **Continuation** (I4). Every real attempt follows a flush, and every flush moves the generation
    (pending.rs:469–488), so round 5's misses, remembered "until the generation changes", were
    always forgotten: a cold partitioned index could spend every attempt's 256 probes on the same
    missing files. The backend-local `Rejections` (contract) keeps only the costly reasons:
    - **Misses** (`NotCached`, `Damaged`) by (index, incarnation, chain id), across generations: a
      chain id names one immutable segment. A run with a remembered miss is skipped without a
      probe, so successive attempts move on through the manifest in candidate order.
    - **The wrap.** An attempt that reaches the end of its candidates (each passed, rejected or
      skipped) clears the index's misses, so each missing file is probed again once per pass over
      the manifest, and a file built since is found then. An entry gone from the manifest drops its
      miss, pruned with the slots.
    - **`OverBudget`**, by `RejectionKey` (inputs with exclusion ids, output schema): the run's
      engine estimate, or the lower bound it was refused at (`prepare_bound`, or u64::MAX when
      the estimate overflows), with its inputs' metadata bytes (I31).
      - Both depend only on the key, so they stay true while it matches. A key that no longer
        matches is dropped.
      - What is not kept is the verdict (I12, round 2). The AM's other terms move with the
        manifest (a `Recycle` can shrink it sharply, manifest.rs:297–307) and with the attempt's
        new mappings, and the budget moves with `maintenance_work_mem`.
      - Each attempt asks `admits` of the remembered values plus the current AM terms, the same
        formula a fresh decision uses, with no I/O and nothing measured. Still over, the run is
        rejected without a probe or a preparation. Under, it is checked and prepared again in
        order.
      - So every `OverBudget` is remembered, the ones refused before `prepare` included. An
        attempt reaches the fifth candidate, and a run that has become affordable is not
        suppressed.
    - **Static reasons** (`OverCap`, `Excluded`, `Barrier`, `UnderTarget`, `Singleton`) cost no I/O
      and are recomputed by `candidates` every attempt, from the current cap and target. Cap and
      target are not in the key, and needn't be: the cached checks (mapped, verified, prepared)
      don't read them, and a change that alters a run changes its inputs and so its key.

    Progress: with M missing entries and nothing else costly ahead of an eligible run, that run is
    reached within ⌈M / 256⌉ + 1 attempts.
  - **Retained mappings** (C18). After reading the manifest, planning drops this index's
    `SEGMENTS` and `EXCLUSIONS` slots whose chain is not in it (view.rs:289–306's pruning, which
    the inserter path otherwise skips), and after a published merge it drops the inputs' slots.
    A reader's `Part` holds its own clone (view.rs:272–286), so an active reader keeps its mapping
    until it drops the part. Slots created by planning are kept for at most the 8 indexes this
    backend planned most recently; the rest are dropped.
  - **Claims** (R14): the exact assembled length in one `try_claim`, the file extended before the
    metapage hold.
  - **After execution starts**, only the measured output or a locked check can end the attempt,
    besides a cancel or an error: `output_over_cap`, or the manifest grown past the budget at the
    claim or the swap (R14). That costs at most one assembly per attempt, so no older candidate
    is tried then.
  - **Cost** per attempt: one manifest read, planning over its entries (O(entries), admitted), and
    the limits above. `plan_ms`, `probes`, `maps` and the outcome counters record it, and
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
  - **Every published record can be built** (C16; the owner's no-silent-failure rule). The builder's
    limits are a position below 2^32 and a whole-row span total below 2^32. A raw INSERT checks
    them before anything is published:
    - first `RowAnalyzer::position_bound(texts) -> Option<u64>`, a cheap conservative bound from
      text lengths alone: Σ over fields of bytes × `positions_per_byte()` plus 100 per array element
      under Preserve. `Analyzer::positions_per_byte() -> Option<u64>` follows the emission path as
      `max_term_bytes` does: 1 where every increment consumes at least one input byte
      (`Chain::emit`, and `push_gram`'s and `push_stacked`'s groups, analysis/mod.rs:245–268), None
      where that can't be shown. The bound covers both limits (a field's `dl` ≤ its last position +
      1). Below 2^32 means safe, with no analysis;
    - otherwise (None, or at or above 2^32) `RowAnalyzer::check_row(scratch, texts, stop)`, the
      full checked analysis into a counting sink, before `append` claims or links anything.

    A refused row raises `row-positions-over-limit` (54000). Its cost is in the raw-path
    preservation rows (R28).
  - **Records an earlier binary published past the limits.** W0 narrows positions silently. A
    reader, flush or VACUUM meeting such a raw record raises `row-positions-over-limit` naming the
    index and the TID, with the hint that REINDEX is the remedy (and that REINDEX refuses the row
    by the same error while it is still in the table). The upgrade note says so (Task 11).
  - **Checked placement** (I21). The position step becomes `try_place(..) -> Result<u32,
    PositionOverflow>`, and `field_tokens` becomes `try_field_tokens(..) -> io::Result<()>`. A
    caller that ignores positions calls the new `field_terms(a, gaps, value, f(&str))`, which
    computes none and can't fail. Each caller, traced to an existing error boundary:
    - `add_row`'s Collapse fast path and its general path (seg.rs:3046–3060): `add_row`'s
      `io::Result`, `builder-limit`;
    - recheck, `Matcher::matches_value` and `matches` (query.rs:631–641): now `io::Result<bool>`;
      pg's callers (scan/shape.rs:226, 287) raise through `Diag`;
    - highlighting, `highlight.rs`'s own `place` and `place_each` (495–550): `highlights`'
      `io::Result` (244), and `placed_tokens` (526) returns `io::Result<(bool, usize)>`, raised by
      pg/src/functions.rs:350;
    - rescoring (rescore.rs:159, 292–297) uses positions nowhere: `field_terms`;
    - TIN analysis (tin.rs:1479 inside an `io::Result` function; `placed`, 1498–1500, becomes
      `io::Result<Vec<..>>` within the same parse);
    - test callers (seg.rs:3903, 4048; oracle.rs:273; analyzer.rs:421; highlight.rs:855) unwrap.

    A W0-era row met at query time raises `row-positions-over-limit`. Task 1 tests each boundary
    at a reduced limit (`oracle::set_position_limit`).
  - **Text multiplicity** (I9). Text fields get their own multiplicity from the indexed key's type
    and the path descriptor (a scalar or jsonb text field is single; a text array is multiple),
    checked apart from `ColKind.multi`: a single field needs `many` 0 with exactly one item; a
    multiple field needs `many` 1 with any count, zero included.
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
- **R25. Reader memory: a matched footprint delta and a whole-sequence heap scope, both decisive**
  (spec §5's row). Round 5: did not stand (I22); reworked as Codex wrote.
  - **The spec's row** (release builds): peak footprint **delta** per reader. Every reader class
    (top-10, count, aggregate, ordered, rescoring, during inserts) runs in a fresh backend. The
    driver reads its footprint (`proc_pid_rusage`) after connecting and running `EXPLAIN` of the
    class's query (catalogs and relcache loaded, no pending allocation), and its lifetime peak at
    the end; the delta is peak − that baseline, on both sides alike. Head's delta ≤ 1.5× W0's for
    the same class and workload.
  - **Heap** (measure builds): `measure_heap_scope(true)` opens a scope at the same point, before
    the first pending allocation, and it stays open across the whole sequence: appends, compactions,
    flushes, rescans and cache reuse. `measure_heap_scope(false)` returns `(live, peak)` separately:
    the peak is everything live at once (old parts, new parts and a compaction's output together),
    and live is what the backend still holds.
  - **The reference** is built in a separate fresh backend, an ownership baseline of its own, at a
    quiesced point (the driver pauses writers; both backends report the same capture: incarnation,
    generation, head and tail), by `measure_pending_peaks`' single-segment build over that capture.
  - **Per participant** (leader 0, workers by number): parts peak ≤ 1.5× the reference's peak, and
    live after each query ≤ 1.5× the reference's retained size, on every sampled query of every
    class; the row reports the worst ratio.
  - **Positive control** (Task 4): a fixture where a compaction's output is allocated while its
    inputs and a newer part are live; the scope's peak ≥ the sum of the three parts' sizes.
  - A sample with incomplete accounting is invalid; over 10% invalid makes the run invalid.
    Serialized lengths are reported beside these, never as memory.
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
    trade (an `Approval`, R17).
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
    - **Direct W0 costs** (I24), beside the safety ceilings that use another denominator: writers'
      footprint peak, each and summed, and the wide-schema write footprint against unadjusted W0
      (the ceilings add `maintenance_work_mem`); peak size against W0's peak size (the ceiling uses
      the tuple's own after-VACUUM size); autovacuum, manual VACUUM and CIC completion against W0
      (the merge-lock wait ceiling uses head's own at-merge p99).
  - The lifetime footprint peak is no longer a cost row. It is R25's decisive row.
- **R28. Row verdicts** (C5, I24). Round 4: did not stand; reworked as the parent ruled. T9/T10
  review round 4 (C18, I36): outcome latency is judged apart from reachability, the storage row
  reads every session of every tuple, the publication ceiling sums raw counters over every run,
  and the reader rows have a driver whose readers must overlap measured extensions.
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
  - **Bounds.** With n pairs sorted, m is the median, U = q_(n) at n₁ and q_(n−1) at n₂, and Lo =
    q_(1) at n₁ and q_(2) at n₂.
    - P(q_(n) < median) = 2^−n and P(q_(n−1) < median) = (n + 1) · 2^−n, for independent pairs with
      a common median (ties make these upper bounds).
    - The rerun makes n depend on the data; the union over both stages bounds a false pass at
      43/1024 for 5 → 10 (95.80%) and 25/256 for 4 → 8 (90.23%). These hold **per decision**, not
      across the rows, alternatives and confirmations of a whole selection.
    - Screening uses one pair, so it only removes, and never removes K0 or K0r.
  - **τ marks a difference as unresolved; it never makes a reproducible slowdown free** (C5; the
    parent's ruling). The decision record keeps the spec's number L beside τ, n, m, U and Lo.
    - **Limit rows**, judged against L′ = L when L > 1 (A10's 1.005, builds' 1.03, ceilings) and
      1 + τ when L = 1 (autovacuum, reads, every "n/c" row): pass iff U ≤ L′; fail iff m > L′;
      otherwise run to n₂, and still unresolved is ineligible.
    - **Reproducibly adverse:** Lo > 1 at n₁ (every pair worse) sends the row to n₂ even when it
      passed; Lo > 1 at n₂ is a reproducible adverse result. Under a true median of 1 that happens
      at most 11/1024 of the time.
    - **Cost classification**, every ratio row of an eligible tuple: "cost" iff m > L′ (the median
      exceeds the judged limit) or the result is reproducibly adverse at n₂, even within τ; "no
      cost" iff U ≤ 1 + τ and it is not reproducibly adverse; otherwise run to n₂, and still
      unresolved is "cost". A rate row is a cost iff its head rate exceeds its base rate. Reading
      L′ as 1 + τ on L = 1 rows is owner item 9.
    - Examples (`test_verdict_rules`): 0.99, 1.40, 1.40, 1.40, 1.40 against a 1.5× ceiling passes,
      and is unresolved at n₁ (U > 1 + τ), so "cost" unless n₂ shows U ≤ 1 + τ; five 1.51s against
      1.5 fail and are a cost (m > L); a constant 1.029 on a class G autovacuum row (τ = 0.03)
      passes the limit (U ≤ 1.03) and is a cost (Lo > 1 at n₁, then at n₂), so it needs
      investigation or a named owner decision (R17).
  - **Count and rate rows.** Each names its event and exposure (statements, transactions, attempts,
    standby query seconds, autovacuum runs). Pass iff Σ head events / Σ head exposure ≤ Σ base
    events / Σ base exposure; both zero passes. A row expected to be zero under correct execution
    (orphan files, incomplete runs, errors) passes only at zero events. A row with no baseline and
    an absolute ceiling (the `publish_busy` rate, C10, round 2) passes iff Σ head events / Σ head
    exposure over all the tuple's runs that row reads ≤ the ceiling; it is a count, so no τ, and
    zero exposure is missing, not a pass (C14, round 3). It
    judges a plan constant (`INSERT_PUBLISH_POLLS`), so a failure is fixed in the constant, a code
    change that repeats confirmation (R17), never by moving the ceiling.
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
  - **Verdict tests** (Task 5, `test_verdict_rules`): the examples above; calibration 1.00, 1.01,
    0.99, 1.02, 1.40 invalid at τ = 0.02; a constant 1.20 is a cost and fails an n/c row; the zero
    cases in both directions; the union bounds as computed.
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
    | Statements with an attempt, per outcome (merged, no_run, deferred_planning, skipped_busy, output_over_cap, interrupted): p99 and max, release builds, from the outcome workload (Task 11) | F | ms, lower, client-side | W0's flushing statements | m on | n/c |
    | `publish_busy` statements: completion − the start of the wait against the holder, p99 and max, measure builds (R29's `publish_busy` schedule; the gate's delay excluded; C18, round 4) | F | ms, lower | W0m, the same flushing statement under the same holder schedule | m on | n/c |
    | Outcome reachability: each of the seven outcomes reached in the outcome workload, measure builds (`publish_busy` needs `measure_publication_gate`; `outcomes_deterministic`) | C | outcomes missing per run | 0 | m on | zero |
    | Attempts ending refused or errored | C | per attempt | 0 | m on | zero |
    | Publications given up (`publish_busy` ÷ (merges + refused + publish_busy), the attempts that reached publication), over every run of the tuple that reads `backend_merges` (the goal runs at both fsync settings, the autovacuum and mixed-reader runs), the waits schedule and the outcome workload excluded since their holders are injected (C10, round 2; I22, round 3: a forced give-up would make the rate depend on fixture repetitions). Each run exports its raw counter deltas (`merge_counters`: merges, refused, publish_busy) and its run identity (workload, seed, fsync, build, repetition). Selection (`tuples.ceiling_decision`, called from `_state`) sums each identity the row declares once, over the release build's digests; a missing identity makes the row missing, two records of one identity that disagree are rejected, and an amended limit is applied to the sums (C18, round 4; C23, round 5) | C | per publication | none (absolute) | m on | ≤ 0.01 |
    | Waiting statements, per path (threshold wait, `extend`, publication): completion − release, p50, p99 and max, matched contention (R29) | F | ms, lower | W0, same schedule and helper; for publication, W0's same flushing statement, whose recorded wait is its flush's (I8) | all (publication: m on) | n/c |
    | Reader latency during extending merge claims, against W0, on measure builds, since the extension windows come from a measure observer (R30; I44): top-10 p99.9 and max over the reader queries that overlap an extension window of the intended kind (head `merge`, W0m `flush`), while flushing statements' merges claim cap-sized outputs, in three cases: an empty free list, a fragmented one (500 free runs, 8 concurrent flushers; I27), and buffer pressure (I45) (C3, I8, I10; R14). Driven by `writepath extending_readers` (Task 10; I36) with `measure_extension_windows`: a case is valid only if at least 100 reader queries overlap the intended kind's windows and the windows' blocks sum to the file's growth, else the run is invalid; growth of another kind alone never makes it valid | G | ms, lower | W0m (the same statements; its flush claims) | m on | n/c |
    | The same, against the merge-off control, its intended kind `flush`: its own rows, baseline `control`, as the WAL rows are (not `CONTROL_ROWS`, which a merge-on row can't reach; C14, round 3) | G | ms, lower | the merge-off control | m on | n/c |
    | Reader latency during extending flush claims with merge off, against W0, on measure builds: the same three cases and statistics, the intended kind `flush` on both sides, so a slowdown every tuple shares (the claim path, the append's check) is judged (I45, round 5). Registered `_m_off` and in `CONTROL_ROWS`, so a merge-on candidate's control must pass it too | G | ms, lower | W0m (the same statements) | m off; each control | n/c |
    | Index WAL per row | B | bytes, lower | W0 or control | all | R26 |
    | Size after VACUUM; peak size | B | bytes, lower | W0; own after-VACUUM | all | ≤ 1.02; ≤ 1.5 |
    | Bytes outside the relation: peak scratch (server-wide, `measure_scratch_server`, both binaries; I8) plus cache (instrumented file high-water); cache after the last VACUUM | B | bytes, lower | W0 | all | ≤ 1.5; ≤ 1.02 |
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
    | Concurrent writers' footprint peak, each and summed | B | bytes, lower | W0 (+ maintenance_work_mem each when m on) | all | n/c (safety ceiling) |
    | Wide-schema write run: at-merge p99, footprint | G; B | ms; bytes | W0 at-flush; W0 + budget | m on | n/c (safety ceiling) |
    | Direct W0 costs (R27): writers' and wide-schema footprint, peak size, maintenance completion | B; G | bytes; s | unadjusted W0 | all | cost only |
    | Mapped cache storage per backend, unlinked bytes included (`measure_mappings`' `unlinked_bytes`), sampled in writer, reader and manual-VACUUM sessions, after VACUUM; the statistic is the largest session's sample, not the writer's last (C18, I18; I23, round 3: every tuple, the merge-off ones included; C18, round 4: predicate `_always`) | B | bytes, lower | W0 | all | n/c |
    | Cold cache race: cold queries and a manual VACUUM building one file at once (Task 11): query p99 and max (I18; I23, round 3) | F | ms, lower | W0, same schedule | all | n/c |
    | Unlinked mapped bytes after the cold race, every session (`unlinked_bytes`, by mapping identity) | C | bytes | 0 | all | zero |
    | Cost rows (R27) | as listed | as listed | W0 | all | cost only |

    Exposure: per-row units are per row inserted for WAL and sizes, per statement for latency
    and errors, per attempt for outcomes. Applicability predicates: "all"; "m on"; "a on" where a
    row says so. A row that applies and has no valid observation is missing (above).
- **R29. Polling waits: an accurate guarantee and a matched contention comparison** (§4.3; I23).
  Round 5: partly stood; reworked as Codex wrote.
  - **The loop.** `ConditionalLockPage`; if busy, `WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT |
    WL_EXIT_ON_PM_DEATH, d)` under the wait event, `ResetLatch`, `CHECK_FOR_INTERRUPTS`; d starts at
    1 ms and doubles to 10 ms, restarting at 1 ms on each new wait. Without shared memory (an
    anti-goal) a release can't set a waiter's latch.
  - **What it guarantees, and what it doesn't.** Each requested sleep is at most 10 ms; scheduling can
    extend it. A waiter has no queue position, so it can lose the lock to a competing holder at each
    release, any number of times. `lock_timeout` doesn't apply; cancel, `statement_timeout` and
    `transaction_timeout` do. §4.3 and §9 call 5 now say this (spec edits).
  - **No allowance.** The waiting-insert rows are ordinary n/c rows (R28), one per path: the 4×
    threshold wait, `descriptor::extend`, and the inserter merge's publication wait. The last is
    bounded by `INSERT_PUBLISH_POLLS` (R4); the first two are mandatory and unbounded.
  - **The publication path's W0 side** (I8). W0 has no inserter publication. Its matched workload
    is W0's same flushing statement under the same holder schedule; its statement waits in its
    flush, and the record names the operation that actually waited (from W0m's `measure_waits`,
    which Task 10 gives head's columns, its one blocking path split by caller into threshold and
    `extend`; I21, round 3).
    Head's per-path count comes from `measure_waits`' publication columns (M1). The harness's
    `waits` command runs this case on both binaries (carried from Task 5; Task 10's osb files).
  - **Head's publication schedule reaches publication** (I16, round 2). The helper below takes
    the structure lock before the waiting statement starts (writepath.py:690–730), so on head
    that statement's flush skips or waits at 4× (pending.rs:475–489) and its merge never reaches
    publication. Head's publication case therefore runs in a different order:
    1. the driver holds advisory key G and sets `bitbm25.measure_publication_gate = G` in the
       waiting session (measure builds, head only; R30);
    2. the waiting statement flushes, plans, assembles, claims and copies, then parks at the gate
       just before its publication's structure-lock poll; the driver confirms the park by its
       wait event (`Extension`, with `pg_stat_activity.query` naming the statement);
    3. the helper `measure_hold_structure_lock(index, signal_key, reacquire)` takes the structure
       lock; the driver releases G, so the merge starts polling against the holder; the driver
       confirms the publication wait (the waiting pid's `wait_event = 'Bitbm25StructureLock'`,
       raising after 10 s) before it releases `signal_key` (I21, round 3), and the schedule
       runs.
    The measurement counts only if the waiting session's deltas show exactly one publication
    wait and no threshold or `extend` wait (`measure_waits`), and `backend_merges` shows the
    attempt ended `merged` or `publish_busy`; otherwise it measured another path and is rejected
    (invalid, R28). W0's side keeps the order above, and its record must show exactly one
    threshold wait in W0m's `measure_waits` and nothing else; a W0 run that waited elsewhere is
    rejected the same way.
  - **The `publish_busy` schedule** (C18, T9/T10 round 4). The outcome workload's forced give-up
    runs only where `measure_publication_gate` exists, so its latency is a measure-build row,
    matched against W0m. Head runs the publication order above, with the holder kept past the
    16th poll. Its time is completion − the gate's release, when its polls against the holder
    begin, so the driver's park is excluded. W0m runs W0's order, its flush finding the same
    holder at statement start, so its time is completion − statement start. The release rows
    judge the other six outcomes, and a count row judges that all seven are reached
    (`outcomes_deterministic`, R28).
  - **Matched contention, established before release.** `measure_hold_structure_lock(index,
    signal_key, reacquire)` (measure builds, W0m too) takes the structure lock, then blocks on
    `pg_advisory_lock(signal_key)`, which the driver holds. The driver starts the waiting statement,
    confirms it is waiting (W0: `pg_locks` shows it ungranted on page 0; head: its wait event), then
    releases the advisory lock. The helper releases the structure lock, records the release time,
    and reacquires and releases it `reacquire` times with 1 ms holds (competing holders). The same
    seeded schedule of holds (1–50 ms, short holds of 1 ms included) runs on both binaries.
  - **What is recorded:** client-side statement start and completion; the release time (from the
    helper); the acquisition time per path (`measure_waits`). The row is statement completion − release,
    head against W0 directly; distribution and maximum are reported.
  - **Remaining cost** goes to the owner as a named trade (spec §9 trade 5); polling has no switch,
    so it applies to every tuple, K0 included. Cost if wrong: waits happen only past 4× the
    threshold, on a new jsonb path, or at an inserter merge's publication.
- **R30. The production boundary is a checked release condition** (I25; parent ruling (c)). New.
  - **Compile-time.** Every mutation helper, every `bitbm25.test_*` GUC, and every branch that reads
    one compiles only under `cfg(any(test, feature = "pg_test", feature = "injection_points"))`, at
    registration, at each call site, and at each branch. Each mutation SQL function also refuses
    non-superusers.
  - **Measure.** `measure` builds carry read-only observers only, plus
    `measure_hold_structure_lock`, which holds a lock and changes no data, and the
    `measure_publication_gate` GUC (I16; an `i32` advisory key, M13), which delays a
    publication on an advisory lock and changes no data. The server-wide scratch
    meter (Task 10, I8) keeps two atomics in a `GetNamedDSMSegment` segment: shared memory, but
    only in measure builds, which are never packaged. A mutation needed for
    a diagnosis lives in a separately named build (`diag_skip_input_crc`, Global Constraints),
    never in `measure`.
  - **The inventory.** `pg/src/mutations.rs` lists every mutation: each test GUC, each test SQL
    function, each injection point, and each `cfg`-gated branch, by a marker string
    (`bitbm25-mutation:<name>`) compiled into that branch under its gate. t/054 reads the list.
  - **Release condition** (Task 11 Step 10, t/054), run apart from the injection-enabled suites, on
    PostgreSQL 17 and 18:
    - the artifact is built by the repository's packaging workflow (`packaging/build.sh`, as
      `.github/workflows/package.yml` runs it) with each major's own `pg_config`; t/054 hashes that
      exact archive and installs it into a clean data directory of a server built without test
      options;
    - **before `LOAD`**: `SET bitbm25.test_skip_merge_lock = on` creates a placeholder; `LOAD
      'pg_bitbm25'` then reserves the prefix and the placeholder is removed (PostgreSQL warns);
    - **after `LOAD`**: setting any mutation GUC of the inventory fails as an unknown parameter, and
      ordinary merge behaviour is tested on its own (a flushing `merge_on_insert` statement ends
      `merged` while a concurrent session sees the merge lock taken);
    - absent: every `test_` and `measure_` function, from the packaged SQL and from `pg_proc`; every
      `bitbm25.test_`, `measure_` and `trace_` setting; every inventory marker, from the packaged
      library's bytes; every mutation feature, from `cargo tree -e features`.
  - **Markers** are kept reliably in every artifact that has the branch: each gated branch passes its
    marker string through `std::hint::black_box` inside the branch, so the optimizer can't drop the
    string while keeping the branch.
  - **Negative controls**, both majors: t/054 against a package with `negative_control` (keeps the
    `skip_merge_lock` branch, exports nothing) and one with `diag_skip_input_crc` must each fail, and
    the failure must name that marker.
- **R31. Maintenance uses only verified mappings, and the verified object is the one it uses**
  (C13, C15). Round 5: partly stood; reworked with review design 1.
  - **Verification belongs to one mapping.** `cache::checksum_matches(seg, e, scope, stop)`
    (cache.rs:362 after dd363fc) checksums one mapped `Segment` against `(e.chain.bytes,
    e.header_crc)`, and the opener hands its caller a `Verified` owning that `Segment`. Only a
    `Scope::File` check marks that mapping's `SEGMENTS` slot verified, with a slot token (a
    per-backend counter assigned when the slot is filled, never an address; `view::put_verified`
    for the inserter). A new mapping starts unverified, and a `Scope::Exclude` check leaves its
    slot so (view.rs:432–467 after dd363fc; revision 13, I3).
  - **A build returns the mapping it verified** (design 1). `cache::build` already copies the chain
    computing its CRC, opens the temporary file and verifies it (cache.rs:660–687). It now returns
    that mapping as `Verified` when its file was linked into place, and otherwise the mapping of
    the competitor it checksummed (below, I6 and I18): the caller gets a mapping it checked,
    never an unchecked reopen of the path. A successful copy never grants verification to a later
    open.
  - **A competing destination is verified or replaced** (I6, revision 7). `publish` keeps a
    header-valid file it finds at the path (cache.rs:718–735), and queries open cache files by
    header only, so a damaged competitor would keep serving fresh queries after maintenance
    decided correctly from its own mapping. Now `build`, finding a competitor, checksums it against
    the entry with its stop: equal, it is kept; else the verified temporary file is renamed over it
    and `cache-file-mismatch` is logged. Either way the path holds verified bytes when `build`
    returns. The cost is one CRC pass over the competitor, only on that race.
  - **The returned mapping is the file at the path** (I18, round 2). Revision 7 returned the
    temporary mapping even when the competitor was kept. Its name is gone by then, so that
    mapping held a second, unlinked copy of the segment in `SEGMENTS`: the duplicate storage
    cache.rs:713–729 keeps a good competitor to avoid. Now, when the competitor's checksum
    matches, `build` returns a `Verified` of the competitor's mapping it just checksummed and
    drops the temporary mapping. It returns the temporary mapping only when that file was placed
    or replaced a damaged competitor, and then it is the file at the path. "The verified object
    is the one it uses" still holds: what was checksummed is what is returned.
  - **Two openers, as built** (I3, revision 13; Task 9 at 764e0f6 plus the bulk-delete fix,
    dd363fc). Maintenance and the inserter verify by different paths, and the old names
    (`cache::verify`, `cache::open_verified`) are gone.
    - **Maintenance** (VACUUM's bulk delete, grouping and merges) opens through
      `view::open_verified(rel, inc, e, how, scope, stop) -> Opened` (view.rs:432), which returns
      the slot's `Verified` if its token is current and otherwise maps the path and checksums
      that exact mapping; `view::verified_part` (the same arguments) reads the exclusion and
      attaches it to the `Verified` segment to build the `Part`; `view::vacuum_part` builds a
      part for VACUUM's own reads. On a mismatch the slot and the file are removed and
      `cache-file-mismatch` is logged; VACUUM (`how = Build::Alone`) then builds and gets the
      build's own `Verified`, and a second mismatch raises `index-corrupted`. A bulk delete
      passes `Scope::Exclude`: it checksums only the header and ids its exclusion reads and leaves
      the slot unverified, so a later merge still checksums the whole file. Grouping and merges
      pass `Scope::File`.
    - **The inserter** never calls those. `merge::plan`'s `Examiner::examine` (merge.rs:700–759)
      takes a verified slot from `view::slot_segment`, or checksums an existing mapped slot with
      `cache::checksum_matches(seg, e, Scope::File, stop)`, or maps the existing file with
      `cache::map_raw`, admits its header (A3), builds the `Segment` and checksums it, then
      stores it with `view::put_verified`. It never builds a file, waits on a builder, or reads an
      exclusion: a missing file is `NotCached`, a mismatch `Damaged`, both remembered misses.
    - Either way the slot then holds the verified mapping, so no older reference survives in the
      backend's cache, and `open_view_for_vacuum`'s unverified parts decide nothing.
  - **Cost:** one CRC pass per existing file per process that uses it for maintenance; a file it
    builds costs nothing extra. The autovacuum rows measure it; `diag_skip_input_crc` (never
    packaged) attributes it; a K0 failure caused only by it goes to the owner (item 6). The cold
    race (cold queries and a manual VACUUM building the same file at once) costs the winner's
    CRC pass over the competitor; Task 11 measures that race's query latency with merge off,
    against W0, and the storage row counts unlinked mapped bytes (I18).
  - Queries keep W0's header-only open; `verify` checks cache files as today.
- **R32. The standby test pins the extension's check, not core's** (I9; T9/T10 review, a ruling).
  New.
  - **The leader reads before it ships.** `publish` (parallel.rs:534) opens the leader's full view
    before it chooses kind 0, 1 or 2, so a cold leader reads the overflow chain itself, cap 0 or
    not. t/020's kind-2 case therefore prewarms the leader: the same query runs once in the
    leader's session before the pause is armed. Round 5's "the leader's preparation reads no
    overflow chain" was an assumption, not a fact.
  - **Attribution** (M11, round 2). EXPLAIN's counters are the leader's plus every worker's
    (scan/exec.rs:483–487), so they can't say which participant built. The feedback-on run
    asserts: EXPLAIN ANALYZE reports every worker (no "not collected"), its "Pending Prepared"
    is 0 and its "Pending Built" > 0; the leader session's own `test_pending_builds()` delta
    across the statement is 0 (process-local, testing.rs:197), so the builds were the workers';
    and the paused worker's pid, recorded at the pause, has `leader_pid` equal to the leader's.
  - **The worker's exact next block** is recorded and asserted in the new chain's page set, as in
    the serial and parallel cases.
  - **The 40001 must be the extension's.** Each case asserts SQLSTATE 40001 and the HINT naming
    `replica-page-reused`. Core's recovery conflict is also 40001, so the code alone could pass
    without the extension's check running.
  - **Feedback off recycles with `test_swap_recycle`**, not heap VACUUM, following Task 4's t/050 (f).
    No heap is pruned, so core has no snapshot conflict to raise.
  - **A separate core-conflict case** keeps core's path: feedback off, a heap VACUUM that prunes rows
    the paused standby query's snapshot needs, `max_standby_streaming_delay = 0`; the query fails
    with core's conflict message (not `replica-page-reused`), and the retry is exact.
- **R33. The minor findings, settled** (M1–M6; T9/T10 review). New.
  - **M1. `Waiter::Publication`.** Task 8 built `Waiter { Threshold, Extend }`. Revision 7 read
    measure.rs at 8f366b2, where `WAITS`/`WAIT_US` were `[AtomicU64; 2]` arrays; the built code
    at c493073 (ca14b2d) already counts through an exhaustive `path_waits` match over
    `PathWaits` statics (measure.rs:31–65), so there is no array to size and no `WAITERS`
    (corrected in round 2, M8). Task 10 adds `Publication`, a `PUBLICATION_WAITS` static and its
    match arm, which the compiler then requires, and appends `publication_waits` and
    `publication_us` to `measure_waits`' one row (Task 8's ruling).
  - **M2. Callers and existing items.** Task 9 migrates `test_exclusion_swap`'s
    `Delta::ReplaceExclusions` (testing.rs:820) to `ExclusionUpdate`, and the `ReplaceSegments`
    caller is testing.rs:301 (not 321). `MERGE_ON_INSERT_DEFAULT` (options.rs:403) and
    `maybe_flush -> bool` (pending.rs:475) already exist: Task 10 registers the reloption and its
    reader only and leaves `maybe_flush` as built.
  - **M3. Classification and the executor's rulings.** `unprepared_merge_is_w0` passes at W0, so it
    is a preservation test, with a positive control: the same case through `prepare` reports an
    `estimate()` other than `memory_needed()`. Task 0 committed `tests/data/w0_merge.json`, so Task 9
    reads it and commits nothing. The ledger's P6 and P9 are in the plan's text now: VACUUM's
    `merge` keeps W0's unprepared entry (contract, `merge_run`), and the Task 9 tests that need
    Task 10's attempt are in Task 10.
  - **M4. The claim tests.** Filling the metapage before the statement makes its own flush fail
    first, so `claim_defers` is a TAP case that fills after the flush, at `-assembly` (Task 10).
    A valid segment can't be one byte, so the writer's boundary arithmetic is tested through
    `test_write_claimed(index, len)`: arbitrary bytes through `try_claim`, `ChainWriter::with_pages`
    and a read-back, then released.
  - **M5. Parallel VACUUM's stats.** `pg_stat_all_indexes` exposes no `IndexBulkDeleteResult` field
    (system_views.sql:803–818, PG18). t/052 compares what the AM returned: the trace's
    `bulkdelete-end` and `cleanup-end` fields and VACUUM VERBOSE's index lines (vacuumlazy.c:1078–1096).
    It asserts that workers launched, from "launched N parallel vacuum workers for index vacuuming"
    with N ≥ 1 (vacuumparallel.c:709).
  - **M6. Check commands.** `check.sh` runs the whole suite, so Tasks 9 and 10 name `CHECK18` and
    `CHECK17` without a subset, and `CHECK17` runs with `BITBM25_PREV_INSTALL` unset (Global
    Constraints; ledger, Task 8).
- **R34. A buffer released while unwinding a PostgreSQL ERROR keeps the interrupt count
  balanced** (C7, round 2). New. Round 3: did not stand for local buffers (C11); corrected below.
  **Pre-existing**: the defect is in W0 (3896a05) and in the built Tasks 0–8, not only in Task 9's
  held region. Task 9 Step 0 fixes it as its own commit.
  - **The defect.** errfinish's ERROR path sets `InterruptHoldoffCount = 0` before its longjmp
    (elog.c:534, PG18; 537, PG17). pgrx's `pg_guard_ffi_boundary` catches that longjmp, restores
    the exception stack, error context and memory context, but not the count, and panics with the
    caught error (pgrx-pg-sys 0.20.1, ffi.rs:160–212); the outer guard later rethrows with
    `pg_re_throw`, which doesn't touch the count either. Rust unwinding runs `Buf::drop`
    (page/mod.rs:52–55, the same at W0), which calls `UnlockReleaseBuffer` →
    `LWLockRelease` → `RESUME_INTERRUPTS`: `Assert(InterruptHoldoffCount > 0)`, then a decrement
    of a `uint32` (miscadmin.h:104, 136–140). PostgreSQL's own release-all path holds interrupts
    before each release for exactly this reason (`LWLockReleaseAll`, lwlock.c:1942–1962).
  - **Effect.** A cassert server (every test server here) fails the assertion: the backend aborts
    and the postmaster restarts the cluster. A release server wraps the count to 2^32 − 1;
    PostgresMain's recovery holds and resumes around it (postgres.c:4415, 4511), so the session
    then ignores cancel, terminate and timeouts until its next ERROR's errfinish zeroes the
    count. It is not transient.
  - **Which errors.** Only a native PostgreSQL ERROR raised by a `pg_sys` call while a `Buf` holds
    a content lock. A Rust raise (`Diag::raise` → `panic_any`) leaves the count alone; its
    errfinish runs at the outer guard, after the destructors. The built sites, all under the
    exclusive metapage `Buf`: `update_meta` (meta.rs:217–227) → `claim_within`
    (alloc.rs:167–190) → `extend`/`ensure_blocks` (alloc.rs:223–264), where
    `ReadBufferExtended(P_NEW)` raises on a full disk and `LockRelationForExtension` on exhausted
    lock memory; `free_now`'s manifest read (an I/O or checksum ERROR); `GenericXLogStart`'s
    palloc (out of memory); and the pending append's `extend` under the metapage
    (pending.rs:357). The other guards hold no LWLock: `StructureGuard` and `MergeGuard` release
    heavyweight locks, and `Wait`, `HeapVisibility` (a pin) and `ChainWriter` (an access
    strategy) don't resume interrupts.
  - **The rule.** `Buf::drop` calls `HOLD_INTERRUPTS()` before `UnlockReleaseBuffer` when the
    buffer is shared (`!BufferIsLocal`) and `InterruptHoldoffCount == 0`, as `LWLockReleaseAll`
    does. While a shared buffer's content lock is held the count is at least 1, so 0 means
    errfinish reset it; the hold makes the release's resume end at 0. A local buffer (a temporary
    index's) takes no content lock: `LockBuffer` returns at once for it (bufmgr.c:5628–5629, PG18;
    5227–5228, PG17), lock and unlock alike, so its release resumes nothing and a hold there would
    leak one holdoff on every release, the normal path included (C11, round 3). The lock and pin
    are still released at once, so code that catches through `catching()` (a subtransaction,
    diag.rs:617–660) finds them released, as today.
  - **Rejected:** leaving the buffer to PostgreSQL's abort whenever the thread is panicking. After
    a Rust raise the count was never reset; if `catching()` then catches it, its subtransaction
    abort releases the lock through `LWLockReleaseAll`, which holds before each release, so the
    acquire's hold is never undone and the session leaks a holdoff.
  - `HeldInterrupts` (revision 11's `Held`) keeps R7's rule (resume only on a normal exit) and its audit row changes for `Buf`.
  - Cost if wrong: none to data; a test server restart, or a session deaf to cancel.
- **R35. The round 2 minor findings, settled** (M7–M12). New.
  - **M7. The publication bound.** `structure_lock_polling` asks `abandon` after each sleep
    (manifest.rs:443–455), so `polls > 16` allows 17 sleeps (145 ms). The rule is
    `polls >= INSERT_PUBLISH_POLLS`: 16 sleeps, 135 ms requested. t/049 (i) asserts the waiting
    session's `measure_waits().polls` delta is exactly 16 for a give-up.
  - **M8. Exhaustive wait paths.** R33 M1's correction: Task 10 adds a `PathWaits` static and arm,
    keeping the compile-time coverage of the built match; no array, no `WAITERS`.
  - **M9. Writer boundaries.** A segment's length is a multiple of 8 (seg.rs:1850–1858, 2531), so
    `writer_boundaries`' segment cases use aligned lengths: CAPACITY rounded up to 8, and that
    + 8, and 65 × CAPACITY likewise (a claim past 64 pages, R14's extension path).
    `test_write_claimed` writes arbitrary bytes, not a
    segment, so its cases keep exact lengths (1 page + 1 byte). After `release`, the released
    claims stay in flight under `RELEASED_OWNER` until a swap: the test asserts that, then runs a
    swap and asserts them free.
  - **M10. Parallel VACUUM's output.** With two eligible btrees the leader takes one index and one
    worker is planned (vacuumparallel.c:589–598), and the message is singular: "launched 1 parallel
    vacuum worker for index vacuuming (planned: 1)" (vacuumparallel.c:709–712, ngettext). t/052
    accepts both forms with N ≥ 1. VERBOSE's index lines give page fields only (num_pages,
    pages_newly_deleted, pages_deleted, pages_free; vacuumlazy.c:1081–1094); the tuple fields are
    compared from the trace's `bulkdelete-end` and `cleanup-end` lines.
  - **M11. Parallel attribution:** R32's "Attribution".
  - **M12. A prepare-only helper.** `test_merge_run` publishes on success, so it can't estimate two
    candidates and leave both for the real attempt. Task 9 adds `test_prepare_run(index, inputs)
    -> estimate`: verified mappings and `prepare`, with no admission, returning R14's estimate
    (the engine's and the AM's terms), nothing claimed or published;
    `newest_over_budget_tries_older` and `budget_underflow` use it.
- **R36. The round 3 minor findings, settled** (M13–M16). New.
  - **M13. GUC types.** pgrx registers `i32`, `bool`, `f64`, strings and enums (guc.rs:330–335);
    there is no `int8` GUC. Every new integer GUC is `i32`, and a value that needs more (a packed
    id, a pair) is a checked string, as Global Constraints already require: Task 9's
    `test_fail_reservation` (I34, round 4) and `test_cancel_in_expansion` and Task 10's
    `test_merge_relabel_tid` are checked strings; `measure_publication_gate`, an advisory key, is
    `i32`.
  - **M14. `estimated_count`.** The `bulkdelete-end` and `cleanup-end` trace lines carry
    `estimated_count` (genam.h:98–106; set at vacuum.rs:114), and t/052 compares it with the
    others.
  - **M15. One merge-lock bypass.** Task 9 needs it for t/057 (f), so Task 9 lands the GUC
    `bitbm25.test_skip_merge_lock` (bool, test builds), and Task 10 uses it; there is no
    `test_skip_merge_lock()` function.
  - **M16. Operation keys.** `(MyProcNumber << 32) | lxid` is unique within a run, not until
    restart: the local transaction id is 32 bits and wraps (sinvaladt.c:701–709). The contract
    no longer claims more; `accounting()` rejects an evidence interval in which one (index, op)
    key opens twice (`duplicate-op`), with a test.
- **R37. The round 4 minor findings, settled** (M17–M20). New.
  - **M17. A nullable estimate.** `test_last_merge().estimate` is `Option<i64>`, SQL NULL when no
    estimate was made, following `testing.rs`'s convention for nullable columns.
  - **M18. Two superseded statements deleted.** The builder adds an analyzed row in two passes
    (seg.rs:3157–3198, as built in Task 1), so the contract's staging sentence is gone. Review
    Focus 2 names the verified mapping used, a competitor's when it verifies (R31), not the
    build's own temporary mapping.
  - **M19. Manifest page counts.** A manifest of E encoded bytes takes ⌈E / (CAPACITY − 8)⌉
    pages (manifest.rs:341–344). CAPACITY = 8192 − 24 − 24 = 8144, so 4 MiB is 516 pages, not 513.
  - **M20. W0m is rebuilt.** The observer at 69b3852 (pg/src/measure.rs:232–234) has three
    columns and can't pass the new smoke. Task 11 Step 2 rebuilds and installs W0m from
    `piece-wp-w0m` at its Task 10 commit, and records its digest before the smoke.
- **R38. The round 5 minor findings, settled** (M21–M23). New.
  - **M21. The bound limits admitted estimates.** The counting allocator counts what Rust code
    requests, each `Layout`'s size (measure.rs:86–116), not the process heap: allocator
    overhead, fragmentation and PostgreSQL's palloc'd memory are outside it. So R14 claims no
    heap bound. Its bound is the admission rule: an attempt runs only if its estimate +
    `FIXED_BYTES` ≤ the budget, and the tests check the bytes the allocator counts against that.
  - **M22. Reloption values are integers in their own units.** `max_mutable_segment_size` is
    registered in bytes (options.rs:455; minimum 131072) and `max_merged_segment_size` in KiB
    (options.rs:480; minimum 64). An integer reloption takes no unit: reloptions.c calls
    `parse_int` with no unit flag (:1713 PG17, :1724 PG18), which rejects a suffix (guc.c:2916–2919
    PG17). So the tests set integers: 1048576 and 67108864 bytes, 1024 and 8192 KiB. The cap is
    min(4 × the threshold, `max_merged_segment_size` × 1024), in checked u64.
    `wide_output_left` asserts its two inputs' combined bytes ≤ the cap before it judges the
    budget.
  - **M23. The older notes and tables are historical.** A note before revision 10's paragraph,
    and a line under each review table before round 5's, say so. They record what each revision
    changed at the time; the rulings and the Tasks govern.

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
  parsed as u64), `test_skip_completion_check`, `test_error_in_cleanup`, `test_position_limit`,
  `test_error_at`, `test_pending_target_block`, `test_pending_alloc_blocks` (string),
  `test_pause_worker`, `test_strict_pending_walk`, `test_manifest_cap`, `test_merge_relabel_tid`
  (I26), `test_fail_reservation` (I34), `test_cancel_in_expansion` (I11, I20),
  `test_publish_polls` (I3), and revision 13's `test_stamp_mismatch` (I3), `test_stop_after`
  (I6), `test_skip_pruned_credit` (I9) and `test_skip_scratch_attach` (I10, the meter-control
  hook; M3), and every injection point a task names
  (`bitbm25-extend-locked`, R34; `bitbm25-claim-repaired`, `bitbm25-append-repaired`,
  `bitbm25-claim-pre-extending`, `bitbm25-merge-claim-repaired`,
  `bitbm25-merge-claim-pre-extending` (RC-I17), `bitbm25-extend-sized` and
  `bitbm25-insert-merge-before-claim-lock`, R14; `bitbm25-validate-end-logged`, I35; among
  them). `test_pause_chain` takes a checked string, since a chain id is a full-width u64
  (RC-M2).
- **Test files:** as listed under "Files".
- **Task 10's test mechanisms** (revision 13; each test below names the observation it
  asserts, and these are the mechanisms behind them, chosen here so the builder doesn't guess):
  - an interrupt at a known count: `bitbm25.test_stop_after` sets a backend-local flag after the
    n-th probe, checksum or preparation completes, which `HeldInterrupts::pending()` reads in
    test builds (I6);
  - a stamp mismatch without touching the file: `bitbm25.test_stamp_mismatch` ('plan' or
    'draft') fails only that read-only check (I3);
  - per-claim holds: `test_claim_holds()`, drained from a static array (alloc.rs contract; I11);
  - page sets after recovery: `test_page_map(index)` (I12);
  - a paused reader's position: the `bitbm25-chain-after-first-page-of` callback logs
    `bitbm25 chain pause: pid=<p> chain=<id> next=<block>` before it waits (test builds), since
    the parked process can't answer a query; TAP reads the standby's log (I12);
  - the relabelled row: an engine hook under its `oracle` feature (which pg's test builds
    enable, pg/Cargo.toml `pg_test`), `bitbm25::oracle::set_merge_relabel(Option<(u64, u64)>)`,
    applied where `assemble` builds the output ids (E3, src/prepared.rs:1168–1175) and nowhere
    else, with its mutation marker and inventory row; the pg GUC sets it before assembly (I13);
  - header metadata from SQL: `test_segment_metadata(index, chain_id) -> int8` (I9);
  - registration before the holdoff: `test_held_interrupts_registration()` (M1);
  - fixture sizes are the builder's, the assertions aren't: every limit and boundary test
    asserts from the attempt's record that it reached the named limit or boundary, and fails,
    never passes, when the fixture misses it (I8).
- **`ambulkdelete` and missing cache files** (as built by Task 9; RC-M2): it takes the merge lock,
  verifies the segments' mappings before it takes the structure lock (building a missing file
  then), and flushes under the structure lock, verifying the flushed segments after it
  (vacuum.rs:40–60). Task 11's maintenance rows measure the waits.

## Open for the owner

1. **The default when a cost remains** (§6). R17 gives the procedure. The choice is between two
   columns:
   - **Favour searches:** the first eligible tuple in preference order.
   - **Favour single-row inserts:** the first cost-free tuple.

   The second ships until the owner chooses. *Recommendation:* keep the cost-free tuple unless G4
   brings the INSERT and first-use costs to "no cost". A later flip is one constant plus a
   confirmation.
2. **The extension version** (R22): 0.1.1, or fold the functions into the unreleased 0.1.0.
   *Recommendation:* 0.1.1, since the upgrade test needs a step. Task 10 builds 0.1.1 as the
   owner's provisional choice (RC-M3).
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
     - (b) apply the inserter's enforced budget to VACUUM too, which bounds memory but leaves
       some wide-schema merges undone at a given setting;
     - (c) (b) with a VACUUM budget multiple.
   - *Recommendation:* (a) now, and (b) as its own follow-on with a matched gate on cleanup
     completeness.
   - The owner's decision, as revision 12 builds it: VACUUM's enforced budget is built after
     Task 10, not in it. Task 10 leaves VACUUM's `merge` on W0's admission (P6).
6. **The CRC check on VACUUM's mappings** (R31), now before bulk delete and grouping as well as
   merges, only if its cost alone fails K0's autovacuum row. *Recommendation:* keep the check,
   since without it a damaged cache file can exclude a live row permanently.
   - Carried cost (revision 12). The bulk-delete slowdown Task 9's verification measured
     (checksumming every segment file once; ledger) is not Task 10's. A separate fix, checking
     only what a bulk delete's exclusion reads, is being built on `piece-wp` and lands before
     Task 10 starts. Task 10 Step 4's BASE includes it.
7. **The waiting-insert trade** (R29), only if a waiting-statement row (threshold wait, `extend`,
   publication) measures a cost. Polling keeps autovacuum workers from being cancelled, but each
   sleep can run 10 ms plus scheduling and a waiter has no queue position, so short holds under
   contention can cost more than W0's queue. Polling has no switch, so a cost here is a cost of
   K0 too. The choices: accept the measured cost as a named trade (an `Approval` bound to its
   maximum), or ask for a design that shortens how long `ambulkdelete` holds the structure lock
   (spec §9's deferred alternative). *Recommendation:* decide on the matched-contention numbers;
   the plan grants nothing.
8. **Merge-on as a default when its WAL exceeds W0's limit** (new, R26). Merge-on can be eligible
   at up to 1.5× its merge-off control, but a default must also meet the merge-off limit against
   W0. *Recommendation:* offer such a tuple as an option only, unless the owner names the trade.
9. **The measurement tolerances** (R28): τ = 0.005 for instruction counts, 0.01 for bytes, 0.02
   for foreground latency and throughput, 0.03 for goal runs, standby and autovacuum. Each is also
   the cap on that class's A/A noise. τ never makes a reproducible slowdown free: a result with
   every pair worse is a cost even inside τ. Two readings need the owner's word:
   - on an L = 1 row (autovacuum, reads, every "n/c" row), the plan judges eligibility and the
     median rule at 1 + τ, so a reproducible 2.9% autovacuum slowdown is eligible but a cost (it
     can't be the cost-free default and goes to the owner). That is a practical equivalence margin
     for eligibility only. The alternative fails such a row outright, which no tolerance can then
     rescue;
   - the 95.80% and 90.23% confidences hold per decision, not across all rows and alternatives
     of a selection.

   *Recommendation:* confirm τ before Task 5 Step 4, keep the margin for eligibility only (every
   reproducible cost still reaches the owner by name), and accept per-decision confidence, since
   confirmation reruns every deciding row.
10. **Rows past the position limit** (new, C16; a compatibility note). W0 narrows positions
    silently, so a row whose positions or span total reach 2^32 (for example a Preserve array of
    about 43 million one-token elements) indexes with wrong positions today. Head refuses such a
    row at INSERT and at CREATE INDEX with `row-positions-over-limit`, and a pending record W0
    already wrote past the limit raises that error at read, flush and VACUUM, naming REINDEX;
    REINDEX succeeds once the row is deleted (it refuses it while it is live). *Recommendation:*
    accept, as the no-silent-failure rule requires; the upgrade note says so.
11. **Answered by the owner** (2026-12-16): option A, the controller's ruling in R14. The
    budget is an admission-time estimate over every class that grows with the data or the
    schema, as PostgreSQL treats `maintenance_work_mem`, validated in measure and test builds.
    Revision 9 asked here whether metered enforcement with an overshoot met §4.3. That design is
    deleted.
12. **Task 10 Step 4's machine time** (new, revision 13). The per-task release check now judges
    every path Task 10 touches by R28 (23 paths, each an A/A set and then 4 to 10 pairs, every
    run on a fresh data directory), where revision 12 timed six statements five times each. Two
    revision 12 calls change with it: release timing of in-flight pressure is restored
    (`fragmented_in_flight`), and the BASE-vs-BASE spread rule is replaced by R28's decision.
    - Choices: run every path (the plan); or run the merge-off paths against `t9` here and
      leave the merge-on paths, which are judged against W0 anyway, to Task 11's rows.
    - *Recommendation:* every path. The merge-on paths' early reading finds a merge-on
      regression before the gate's 24-hour judgments, not after. The builder ledgers the hours
      the first three paths take, so the owner can narrow it with numbers in hand.

## Review Focus

1. **Writer and reader agree** (C14, R21): `max_term_bytes` from the emission path.
   Tests: `ngram_terms_round_trip` (Task 1), `analyzer_options_round_trip` (Task 2).
2. **Verified mappings** (C13, C15, R31): the verified mapping is the one used (a competitor's
   when it verifies, R31), verified open, exclusions and parts built from the verified segment.
   Tests: `bulk_delete_damaged_tid`, `verified_open_reverifies_new_mappings`, t/057 (Task 9);
   `barrier_control` (an above-cap entry neither mapped nor checksummed, RC-I4),
   `stamp_mismatch_defers` (an injected mismatch that wipes nothing, I3),
   `merged_inputs_slots_dropped` (M2), t/057 (b) and (f) (Task 10).
3. **Merge memory and output** (C10, C17, I27, R14; C1–C4; rounds 3 and 4): W0's path
   untouched; admission by one estimate over R14's class table, before the chain ID and claim;
   exact reservations; fixed worker shares; the two locked checks; the batch bound over
   assembly's keys with names; exact claims with the file extended before the metapage hold,
   spare blocks counted first and pins released before any stop; the analyzed expansion fallible
   and polled in all three passes.
   Tests: `estimate_covers_each_class`, `no_large_growth`, `batch_bound_counts_names`,
   `mixed_schema_cuts`, `analyzed_expansion_fallible`, `positions_loop_polls`,
   `pending_oom_is_53200` (Task 9), `claim_exact`, `claim_hold_bounded`, t/051 (l)–(q)
   (`stop_reasons_typed` is (q)), t/052's attempt memory, t/020's short recovered file (Task 10);
   `unprepared_merge_is_w0` is preservation. Revision 12 (RC-I1, RC-I2, RC-I6, RC-I9–I11,
   RC-I13): the chain ID taken in the first admitted hold (t/051 (n), (o): `chain_ids_taken` and
   `test_next_chain_id`), the bridge and its charge gone together (`streaming_admits_without_bridge`),
   A1–A6 per site against their charges, each with a floor showing it reached its site (t/052;
   revision 13 deletes the halved-charge controls), the budget tests
   split at the planning floor (`insert_below_planning_floor`, `insert_left_over_budget`), the
   pruning callback (`planner_state_stops_growing`), and the prepared output's scratch
   accounting (`tests/prepared_scratch_meter.rs`, `tests/scratch_observer.rs`, t/052's server
   meter case).
4. **Cancellation** (I2, I29, R7; I3): the states, `swap_then`'s commit callback, the guard audit,
   the 10 ms timed receive, `HeldInterrupts`' balance, publication's bound. Revision 12
   (RC-I5, RC-I8, RC-I15–I17, RC-M1): publication's three endings, outstanding claims marked
   per hold, typed stops in the walk and before the first hold with the stopping site recorded,
   finish's own point, the merge's own claim points, and wait-event registration before the
   holdoff. Revision 13 (I1, I2, I5, I6): one Attempt whose Drop adds every counter once, the
   scope opened once after the metadata capture, the guards dropped in a fixed order, the chain
   ID reported on every claim exit, and stops after pruning and inside the manifest walk.
   Tests: `cancel_while_workers_busy` (Task 9), `errors_at_each_boundary`, `attempt_errors_by_phase`,
   `plan_stats_survive_every_exit`, `held_balanced`, `cancel_after_finish`, t/049 (i) and (j),
   t/051 (a), (t), (u) and the rest (Task 10).
   **A buffer released while unwinding a PostgreSQL ERROR** (C7, R34; pre-existing): `Buf::drop`'s
   hold for a shared buffer when the count is 0, none for a local one (C11). Test: t/058 (Task 9
   Step 0), with its temporary-index and `catching()` controls.
5. **Raw rows the builder would refuse** (C16, I21, R21): the preflight, the W0-record error, the
   checked placement callers.
   Tests: `position_bound_is_conservative`, `placement_boundaries` (Task 1), t/050 (e) (Task 2).
6. **Positions** (C4, R16): same-generation acceptance at any size, `began_in_recovery` in every
   mismatch path, the replacement-suffix fixture.
   Tests: `accept_range_rule` (Task 3), t/050 (f) (Task 4).
7. **Block access** (C11): `Walk::read` under one lock, `check_tail`, `check_runs`.
   Tests: `walk_refusals`, t/055 (Task 2).
8. **Verdicts and selection** (C5, I28, R17, R28): τ never frees a reproducible slowdown, the
   evidence set, bound approvals.
   Tests: `test_verdict_rules`, `test_tuples_choose` (Task 5).
9. **Accounting** (C5, C6, I1, R18; C9, I14): anchors, the global identity, the census exact per
   table with late aborts ambiguous, the `MaintOp` map drained by its callback, one op format.
   Tests: `tests/test_writes.py`'s controls (`accounting_census_exact`, `accounting_op_format`),
   t/052 (Task 10).
10. **The gate registry** (C10; C18, I36; C23, I43–I45): every new row, outcome, control and
   observer registered, missing or failing observations rejecting a tuple, the outcome latency
   split from reachability, the ceiling summed once per declared run identity at selection, and
   the reader rows' driver, their windows by claim kind and the merge-off rows.
   Revision 13 (I17): the run identity carries its workload variant through the evidence store,
   and all four merge-off reader rows are controls.
   Tests: `registry_new_rows`, `registry_controls`, `observer_signatures`,
   `outcomes_deterministic`, `storage_row_all_sessions`, `ceiling_run_identities`,
   `run_identity_round_trip`, `commands_registered`, `extending_readers_overlap` (Task 10).
11. **Costs under the metapage and structure locks** (RC-I20, RC-I21; revisions 12 and 13): one
   effective free set per claim and no decode in its extension holds, one sort and sweep per
   swap, the merge swap's sorted inputs counted per phase, reader windows by site with each
   site's exposure counted apart, release-build twins, matched observer round trips, the
   verified pressure server, and Step 4's release check judged by R28 over every path Task 10
   touches.
   Tests: `free_now_one_sweep`, `merge_swap_inputs_sorted` (Task 10),
   `extending_readers_overlap`, `observer_round_trips_matched`, `pressure_case_verified`,
   `reader_release_rows`, `pertask_decisions` (osb, Task 10); Task 10 Step 4's ledger table.

---

## Files

Engine (`src/`):
- `analyzed.rs` (new: T1, T6; T9), `seg.rs` (T1, T4, T9, T10), `lib.rs` (T1, T4, T9, T10),
  `prepared.rs` (T9, T10), `analyzer.rs` (T1, T6), `column.rs` (T9), `query.rs`, `highlight.rs`,
  `rescore.rs`, `tin.rs` (T1: placement);
- `tests/write_path.rs` (new: T1, T4, T6), `tests/merge_memory.rs` (new: T9),
  `tests/prepared_scratch_meter.rs` and `tests/scratch_observer.rs` (new: T10).

Extension (`pg/`):
- `src/pending.rs` (T2, T3, T8, T10), `src/row.rs` (T2), `src/view.rs` (T2, T3, T4), `src/verify.rs`
  (T2), `src/am.rs` (T2, T10), `src/vacuum.rs` (T9, T10), `src/merge.rs` (new: T9, T10),
  `src/measure.rs` (new: T3 onward), `src/inject.rs` (T10);
- `src/options.rs` (T2, T10, T11), `src/descriptor.rs` (T2, T8);
- `src/page/manifest.rs` (T2, T8, T9, T10), `src/page/meta.rs` (T3, T10), `src/page/alloc.rs`
  (T2, T9 Step 0, T10), `src/page/chain.rs` (T2, T10), `src/page/stamp.rs` (T2),
  `src/page/blocks.rs` (new: T2; T10), `src/page/mod.rs` (T9 Step 0: `Buf::drop`, R34);
- `src/mutations.rs` (new: T2, extended by every task that adds a mutation; read by T11);
- `src/scan/exec/parallel.rs` (T2, T3, T4), `src/scan/exec.rs` (T4), `src/scan/count.rs` (T3),
  `src/scan/shape.rs`, `src/functions.rs` (T1: placement errors), `src/cache.rs` (T8, T9, T10);
- `src/scale.rs` (T11), `src/sql.rs` (T10), `src/testing.rs` (T2, T3, T4, T9, T10), `src/inspect.rs`
  (T1, T2, T9), `src/diag.rs` (T1, T9), `src/lib.rs` (T2, T3, T9);
- `src/write_path_tests.rs` and `src/test_helpers.rs` (new: T2 onward), `src/merge_tests.rs`
  (new: T9; T10);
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
  - `t/057_verified_maintenance.pl` (T9, T10);
  - `t/053_pending_parts.pl` (T4);
  - `t/054_release_boundary.pl` (T11);
  - `t/055_block_access.pl` (T2, run from T3);
  - `t/056_deferred_commit.pl` (T10);
  - `t/058_error_under_buffer.pl` (T9 Step 0);
- `t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl` (T10);
- `sql/pg_bitbm25--0.1.0--0.1.1.sql` (new: T10; `pg/sql/` doesn't exist before it), and
  `Cargo.toml`'s version and `measure` feature with `Cargo.lock`'s version (T3, T10);
- docs:
  - `README.md` (T2, T4, T8, T10, T11);
  - `docs/errors/*` and `docs/errors/README.md` (T1, T2, T9);
  - `docs/functions/backend_merges.md`, `segment_count.md` (new: T10); `docs/functions/internal.md`
    (each `measure_*` function, in the task that adds it: T3, T4, T5, T8);
  - `docs/llms.txt`.

`piece-wp-w0m` (T5): `pg/Cargo.toml` (`measure`), `pg/src/measure.rs` (W0's subset, per the
observer matrix), and its producer call sites: `pg/src/scan/count.rs` (passes and corrections),
`pg/src/view.rs` (pending build counters), `pg/src/descriptor.rs:892–899` and
`pg/src/pending.rs:151–165` (structure-lock waits and flush durations), the pending TIDs, the
`SEGMENTS` slots, the engine's scratch writers (`src/seg.rs`, `src/column.rs`), `pg/src/lib.rs`;
in T10, the engine's scratch observer (`src/seg.rs`, `src/lib.rs`, `tests/scratch_observer.rs`)
and `measure_scratch_server` with its registration in `pg/src/lib.rs` (I8; RC-I7), the
path-split structure-lock waits and head's `measure_waits` columns (I21), mapping identity
with `unlinked_bytes` and `metadata_bytes` (I23; RC-I12), and `measure_extension_windows`' five
columns (RC-I20).
bitbm25 `bench/det/backend_ab.py` (T5: per-side files).

open-search-bench (`wp-bench`):
- T5:
  - `bench/writes.py`;
  - new: `bench/writepath.py`, `bench/writepath_rows.py` (ported from bitbm25-wpcheck's
    `bench/wpcheck/gen_rows.py` and `cjk_rows.py`), `bench/analyzers.py`, `bench/footprint.py`,
    `bench/walattr.py`, `bench/tuples.py`;
  - `tests/test_writes.py`, `tests/test_writepath.py` (new).
- T10: `bench/writes.py` (`accounting()`, R18; `MERGE_COLUMNS`, `OUTCOMES`, C10),
  `bench/writepath.py` (the publication waits case through the gate, I16; the server-wide scratch
  meter; unlinked mapped bytes, I18; the deterministic outcome workload, I22; the cold race,
  I23; the `extending_readers` command, I36, with windows by claim kind, I44), `bench/tuples.py`
  and `bench/summary.py` (the new rows, outcome, controls, observers, pairing and extractors,
  C10, C14; the outcome split, the storage predicate and extractor, C18; run identities and
  `ceiling_decision`, C23; the merge-off reader rows, I45), `gates/gate-wp/writepath.sh`
  (`COMMANDS` gains `extending_readers` and `cold_race`, I36, I43), and their tests
  (`tests/test_writes.py`, `tests/test_writepath.py`, `tests/test_writepath_commands.py`,
  `tests/test_summary.py`).
- `bench/reports/write-path.md` (new: T6, T7, T11).

Gate scripts: `/Volumes/ExternalData/exp/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}` (T5;
`writepath.sh`: T10), with a tracked copy in open-search-bench's `gates/gate-wp/` (RC-M2).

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
    merge with and without `memory` (W0's admission walk in `merge_needs` included, I27) and per
    `CREATE INDEX` of the 10,000-row fixture (counted by a local patch to W0's loops, not
    committed).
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
  - `src/analyzer.rs`: `try_place` checks the position before narrowing (212); `try_field_tokens`,
    `field_terms`; `max_term_bytes`, `positions_per_byte`;
  - `src/query.rs`, `src/highlight.rs`, `src/rescore.rs`, `src/tin.rs`: the placement callers
    (R21), and pg's `scan/shape.rs` and `functions.rs` callers;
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
  - `try_field_tokens` and `field_terms` replace `field_tokens`, each caller traced to its error
    boundary as R21 lists (ledgered); highlight.rs's own placement paths take the checked step;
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
  - `position_bound_is_conservative` (C16): for every analyzer of `every_tokenizer()` under both
    gap modes, over the property test's rows plus 1,000 one-token array elements: Some(bound) ≥
    each field's last position + 1 and ≥ the row's span total; an analyzer whose
    `positions_per_byte()` is None makes the bound None.
  - `check_row_matches_builder` (C16; `--features oracle`): with `oracle::set_position_limit(1000)`,
    a Preserve array of 11 one-token elements (last position 1,000) → `check_row` refuses with
    `row-positions-over-limit` and `add_row` with `builder-limit`; 10 elements → both accept. The
    same for the span limit at 1,000 over two fields.
  - `placement_boundaries` (I21; `--features oracle`, limit 1,000): over a 1,001-position value,
    `add_row` refuses; `matches_value` returns Err; `highlights` and `placed_tokens` return Err;
    rescoring's `field_terms` succeeds (it computes no positions); `Query::parse_tin_field` on a
    1,001-token word returns Err. Each at 1,000 positions succeeds.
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
      page, then runs `check_tail` under the tail's exclusive lock before writing;
    - `read_pending` removed;
  - `pg/src/page/blocks.rs` (new): `Walk`, `check_tail`, `check_runs`; `pg/src/page/chain.rs`:
    `read_chain` and `copy_chain` through `Walk::read`, allocating as they walk;
    `pg/src/page/manifest.rs`: `chain_pages` and `read_manifest` through `Walk::read`, and
    `check_runs` after every decode and before every swap's metapage update;
    `pg/src/page/stamp.rs`: `get` refuses a `pd_special` other than `BLCKSZ − SIZE` instead of
    clamping;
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
/// Overwrites one metapage endpoint: 'pending_head', 'pending_tail', 'pending_tail_offset', 'manifest_first' (Generic WAL).
fn test_set_meta_endpoint(index: pg_sys::Oid, which: &str, block: i64);
fn test_row_analyzer_bytes() -> i64;                                     // retained RowScratch + live RowAnalyzers' own bytes (R1)
fn test_segment_sha(index: pg_sys::Oid, n: i32) -> String;              // SHA-256 of manifest segment n's chain bytes
// GUC bitbm25.test_strict_pending_walk (bool, SUSET, test builds): applies the terminator rule to pending walks (t/055's control)
fn test_entropy_text(seed: i32, bytes: i32) -> String;
fn test_search_bits(index: pg_sys::Oid, query: &str, k: i32) -> String;  // "id:bits,..." through Search::in_schema on that index's view
fn test_twin_bits(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>) -> String;  // 'ok' | the first difference
// GUC bitbm25.test_body_limit (int, SUSET, test builds): 0 = MAX_BODY
// GUC bitbm25.test_position_limit (int, SUSET, test builds): 0 = 2^32; sets oracle::set_position_limit and set_span_limit (C16)
```
How the pieces behave:
- `aminsert` analyzes after the final descriptor is known (after `extend` and the second
  conversion), through `with_row_analyzer(&desc, ..)`. The body is encoded in full against
  `body_limit()` before `link` takes any buffer lock and before any overflow chain is claimed.
- `Head::parse` is the only reader of head bytes. A record's field count is
  `field_count_for(head.paths)` and its column count `columns().count_for(head.paths)`. A head
  whose paths exceed the captured descriptor's is `index-corrupted`, as W0's check.
- **Raw records:** the texts half strictly (ascending, unrepeated field numbers within the
  record's own prefix; each field's `many` byte and item count per its own multiplicity, R21),
  then the values half through `decode_values` with the record's prefix (I9). Before `append`,
  the raw row passes R21's preflight (`position_bound`, else `check_row`); a raw record over the
  limits met by a reader, flush or VACUUM raises `row-positions-over-limit` (C16).
- **Analyzed records:** the framed section through `decode_analyzed` with `CheckOnly` at decode
  (stored as validated bytes), then `decode_values`. Every byte must be consumed. A failure of
  either kind raises `index-corrupted` with the engine's message. `verify` decodes every record.
- Every full build decodes under its view's captured descriptor and `Capture`.
- **Block access** (C11). Every walk goes through `Walk::read`, which checks and uses each page
  under one shared lock (the stamp check and the copy never separate), and refuses, before
  `Buf::read`:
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
  - `link` runs `check_tail` (contract) under the tail's exclusive lock before writing, so a tail
    that names a segment page, or an offset moved back onto an earlier record, is refused before a
    byte is written.
  - `check_runs` (contract) runs whenever the manifest is decoded or the allocation state
    changes; the full ownership check is `verify`'s.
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
      `many` 0 with two items; a repeated field number; descending field numbers; for a scalar
      `text` key and a discovered jsonb text path, `many` 1 with two items (scalar as array) and
      `many` 1 with one item; for a `text[]` key, `many` 0 with one item (array as scalar). Each
      gives `index-corrupted`. Accepted, against the raw twin: a zero-element array (`many` 1, 0
      items), an empty scalar `''` (`many` 0, one empty item), and NULL (field absent).
    - `raw_preflight` (C16), with `SET bitbm25.test_position_limit = 1000` (test builds; sets
      `oracle::set_position_limit` for this backend): a raw INSERT of a Preserve array of 11
      one-token elements fails with `row-positions-over-limit`, and `test_pending_bodies`,
      `test_page_accounting` and the overflow-chain count are unchanged; 10 elements succeed and
      flush. The same for the span limit over two fields. `position_bound` passes a 10-element row
      without analysis (`measure_pending_counters`' new `preflight_checked` stays 0) and sends an
      analyzer with no bound through `check_row` (`preflight_checked` +1).
    - `values_shapes_both_kinds` (I9): both record kinds, raw twin compared, for: NULL; `''`;
      `ARRAY[]::text[]`; `ARRAY[NULL]::text[]`; `ARRAY['a', NULL, 'b']`; an int array column with a
      NULL element; a scalar column given a `Multi` by rewrite (refused); an array column's element
      of the wrong kind by rewrite (refused).
    - `analyzer_options_round_trip` (C14), each with `pending_analyzed` true beside a raw twin:
      `tokenizer = 'ngram'` with (`ngram_min`, `ngram_max`) = (2, 2), (1, 255) and (255, 255);
      `tokenizer = 'edge_ngram'` with (1, 255); over rows of emoji, CJK and mixed text up to 300
      characters (a 255-character emoji gram is 1,020 bytes, above the text form's `maxtoken=256`).
      Every insert succeeds; `twin_bits` is equal; `flush_all` succeeds and the flushed segment is
      byte-equal to the twin's (`test_segment_sha`); `test_helpers::cleanup` succeeds; `verify` is
      clean.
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
      - **interior block:** a segment chain's second page overwritten with a pending page's stamp:
        a query gives `index-corrupted` from `Walk::read`'s stamp check, under the same lock as the
        copy;
      - **tail offset:** the metapage's `tail.offset` moved back onto the start of the tail page's
        second record (`test_set_meta_endpoint(idx, 'pending_tail_offset', n)`): an INSERT gives
        `index-corrupted` before writing, and `test_pending_bodies` is unchanged;
      - **free list:** a manifest whose free list names the pending tail block, and separately a
        free run overlapping a retired run: the next claim gives `index-corrupted` before touching
        any page (`check_runs`).
      (The retirement case, which needs VACUUM proper, is t/055 (b).)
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
    - (a) a reader captures its view and parks at `bitbm25-pending-before-decode`, before it reads
      any pending page; another session appends rows that extend the tail with new pages; the
      reader wakes and returns exactly its captured rows, with no `Link` error (a pending walk stops
      at its captured tail). Positive control: with the terminator rule applied to pending walks
      (`test_strict_pending_walk`, test builds), the same schedule errors.
    - (b) **retirement:** a retired chain's second page relinked to another chain's page
      (`test_corrupt_chain_link`); the VACUUM that retires it gives `index-corrupted`, and no page
      of the other chain is freed (`test_page_accounting` before and after).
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
    - (e) **Raw rows past the limits** (C16), with `bitbm25.test_position_limit = 1000` in
      `postgresql.conf`:
      1. a transaction inserts an 11-element Preserve array: `row-positions-over-limit`, and it
         aborts; another session then queries, flushes (`backend_flushes` +1 after a flushing
         insert), runs VACUUM and `bitbm25.verify`, all clean;
      2. **a W0-era record:** with the limit unset, a 1,001-position row is inserted and stays
         pending; the server restarts with the limit at 1,000. A query, a flush and VACUUM each raise
         `row-positions-over-limit` naming the index and the TID, with the REINDEX hint; REINDEX
         raises the same while the row is live; once the row's DELETE commits with no older snapshot
         open, REINDEX succeeds and a query answers.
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
    `injection_points` turning it on; `pg/docs/functions/internal.md` entries for every head
    observer whose producer is Task 3 in Task 5's matrix: `measure_count_passes`,
    `measure_count_corrections`, `measure_pending_counters`, `measure_heap_scope`,
    `measure_pending_ids`, `measure_page_accounting`, `measure_manifest_state`, `measure_waits`
    and `measure_hold_structure_lock` (timing W0's blocking waits until Task 8 moves them to the
    polling loop), `measure_scratch_peak` (W0's scratch writers, counted as written), and
    `trace_swaps`' flush and exclusion lines;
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
- The Task 3 observers land here, so Task 7 can call them (I18). The counting allocator is a
  `#[global_allocator]` in `measure.rs`, compiled only with `measure`; its scope is per process and
  stays open across statements until reopened. Each is named in `internal.md`.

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
  - `pg/src/measure.rs`: `measure_pending_peaks` (one row per participant, R25),
    `measure_single_reference`, and their `internal.md` entries;
  - `pg/src/scan/exec/parallel.rs`'s `part_search` (514–524): pending accounting for every
    i ≥ entries, not only `i == parts.len()`;
  - `pg/src/testing.rs`: `test_pending_parts`, `test_exclusion_swap`, `test_hold_worker_report`,
    `test_pending_pages`, `test_last_pending_tids`, `test_release_worker`, and the GUCs
    `bitbm25.test_pause_worker`, `bitbm25.test_pending_target_block` and
    `bitbm25.test_pending_alloc_blocks`;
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
/// C2: workers wait on a DSM condition variable before reporting their counters. The leader's
/// child-shutdown hook (parallel.rs:468–494), which runs before Gather waits for its workers,
/// snapshots its accounting state ("incomplete" while any worker hasn't reported) and then sets
/// the release flag, so nothing waits on a release issued after the statement returns.
fn test_hold_worker_report(hold: bool);
fn test_pending_pages(index: pg_sys::Oid) -> TableIterator<'static, (name!(ordinal, i64), name!(block, i64), name!(lower, i32))>; // the list in order (C4)
fn test_last_pending_tids() -> Vec<pg_sys::ItemPointerData>;            // TIDs this backend's last pending build decoded, before any heap check (C4)
fn test_release_worker(n: i32);                                          // sets worker n's DSM release flag (I6)
// GUC bitbm25.test_pending_alloc_blocks (string, SUSET): blocks `link` takes, in order, for new pending pages; each must be free (C4)
// GUC bitbm25.test_pause_worker (int, SUSET): armed before the query starts, serialized to workers with the leader's GUCs (I6)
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
  - `heap_scope_sees_coexisting_parts` (I22; measure): `measure_heap_scope(true)` before the first
    pending allocation; batches that leave parts of 200 and 100 rows, then one of 50 that makes
    `merge_plan` compact the run while a newer part is live. The scope's `peak` ≥ the three parts'
    sizes plus the compaction output's (each from `test_pending_parts`), and `live` after the
    query equals the retained parts within 64 kB. Negative control: reopening the scope per query
    (revision 5's bracket) reports a peak below that sum, so the test fails there.
  - t/053's last case, **a fresh reference** (I22; TAP, two sessions): `measure_single_reference`
    in a new backend, over a capture read in session A with writers paused, returns `complete`, and
    its peak is the same (within 64 kB) whether A holds 100 MB of parts or none.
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
    - `parallel_limit_incomplete`: with `test_hold_worker_report(true)`, a LIMIT 1 returns; the
      leader's shutdown hook snapshotted "incomplete" before releasing the workers, and EXPLAIN
      prints it. Positive control: without the hold and without LIMIT, "complete".
    - Each case also asserts an actual parallel partial scan: per-worker output of the bitbm25 node
      shows at least one worker with rows or claims > 0, so no serial count path stands in (C2).
    - `pending_counters_respect_rls` (I30): the data-dependent pending counters ("Pending Built",
      "Pending Bytes", "Pending Peak", "Pending Rewritten", "Pending Claims") print under the same
      `may_see_stats_through` decision as W0's engine counters (scan/exec.rs:412–432): an owner sees
      them; a role whose scan is restricted by a row-level security policy sees none, also over a
      partitioned table. Positive control: the restricted role's W0 engine counters are hidden too.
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
    1. The list's pages from `test_pending_pages`: X is the second, and every row has the same
       record length (fixed-size `test_entropy_text`, pinned raw). Reader R sets
       `bitbm25.test_pending_target_block = X` and parks at `bitbm25-pending-before-page`, after
       reading the first page and before reading X; its capture (tail block, ordinal and offset)
       has `began_in_recovery`.
    2. On the primary: `flush_all`, two VACUUMs with `pg_current_xact_id()` between them (the
       list's pages retire and recycle; X and every later captured block are free, asserted).
       Then `test_set_pending_ordinal(idx, o_X − 1)` on the empty list, `SET
       bitbm25.test_pending_alloc_blocks` to the captured blocks from X through the old tail, and
       inserts new rows of the same record length until the list reaches the old tail's offset.
       So the replacement suffix has the captured shape: `test_pending_pages` shows each captured
       block at its captured ordinal, and the tail at the captured block, ordinal and offset
       (asserted page by page), every captured boundary a record boundary.
    3. `test_advance_generation(idx, n)` with n = ⌈2^32 / B⌉, the flushes 2^32 appended pages
       would imply, so the state matches a real history.
    4. Replay catches up. R wakes, reads X (now the replacement), and gets 40001
       (`replica-page-reused`); its retry is exact.
    5. Negative control: the same with `SET bitbm25.test_skip_completion_check = on` in R. R
       doesn't raise, and `test_last_pending_tids()` in R lists the replacement rows' TIDs (read
       from the primary at step 2), recorded as decoded before any heap visibility check, so R
       consumed the replacement bytes whatever its answer shows.
    6. **Promotion variants:** as above, but the standby is promoted while R is parked, before it
       wakes. R's read began in recovery, so the completion check still runs: 40001. Then the same
       with X replaced by a page of another chain (a stamp mismatch met before `accept_range`): W0's
       early mismatch path tests the captured flag (R16), so R gets 40001, not `index-corrupted`.
    7. **Kind-2 variant** (I6): `parallel_leader_participation = off`, one worker, cap 0. R sets
       `bitbm25.test_pause_worker = 1` and `test_pending_target_block = X` before the query starts
       (the leader serializes them with its GUCs), and prewarms its own view first, so the leader
       never reads X itself. The worker parks at `bitbm25-pending-before-page`; the test asserts by
       pid in `pg_stat_activity` that the parked process is the parallel worker, and that the
       target block X belongs to the kind-2 range. After the primary's steps 2–3 and replay, it
       wakes the point and `test_release_worker(1)`. Same outcome, and its control's
       `test_last_pending_tids()` (reported by the worker through DSM) shows the replacement rows.
    8. **Fresh large-index reader:** with `test_validity_blocks = '4294967295'` and no writes, a
       new standby session's query is exact with no retry (same generation accepted at any size).
    9. **Inside-window control:** no recycling, no ordinal rewrite, and `test_advance_generation`
       by an n with (n + 1) × B < 2^31. R wakes and its answer is exact, with no retry.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the engine suite, the new tests, `scale_tests` and `parallel_tests` on 18 and
  17, then `CHECK18` (t/009, t/040, t/050, t/053) → pass. Then the optional experiments moved here
  (I31), one at a time, each kept only if it improves its own measurement (parallel
  initialization time with kind-1 shipping, reader construction, flush latency; n₁ = 5 pairs,
  class F) and passes every exactness test: a segment's serialized length cached at build;
  kind-1 parts framed from cached lengths; pending decoding streamed into the builder.
- [ ] **Step 5: Commit** `pg: per-backend pending parts, the parallel claim contract with complete accounting, standby range checks`.

### Task 5 (open-search-bench + gate scripts + W0m): Measurements for both gates

**Files:**
- `piece-wp-w0m` (bitbm25, from `3896a05`): `pg/Cargo.toml` (`measure = []`), `pg/src/measure.rs`
  with W0's subset, `pg/src/lib.rs` (`mod measure`), and the producer call sites the subset
  needs: `count.rs` (PASSES is W0's; CORRECTIONS added at count.rs:588–608), `view.rs`'s
  `build_pending` (builds, build_us), the structure-lock waits and flush durations at
  `pending.rs:151–165` and `descriptor.rs:892–899` (W0's blocking `LockPage`: a wait is counted
  only when `ConditionalLockPage` first fails, so uncontended acquisition isn't a wait), the
  pending list's TIDs from the entry heads, the `SEGMENTS` slots, and W0's real scratch writes
  (the engine's scratch `BufWriter`s and column sinks, seg.rs:2638 and column.rs:2186, count
  bytes as written, so VACUUM's merges report their scratch).
- **The observer matrix** (I18), by gate and binary, in `bench/tuples.py` as `OBSERVERS`, read by
  `writes.py`, which calls only what the side has. Release builds carry only `backend_flushes`
  (both sides) and, from Task 10, head's `backend_merges` and `segment_count`; W0 has neither, so
  segment-count rows are measure-pair rows (from `measure_manifest_state`).

  | Observer | head producer | W0m producer | first decisive gate |
  |---|---|---|---|
  | `backend_flushes` | W0 | W0 | T7 |
  | `measure_count_passes`, `measure_count_corrections`, `measure_pending_counters` (W0m: builds, build_us; others NULL), `measure_heap_scope`, `measure_pending_ids`, `measure_page_accounting`, `measure_manifest_state`, `measure_waits`, `measure_hold_structure_lock`, `measure_scratch_peak` | T3 | T5 | T7 |
  | `measure_pending_peaks`, `measure_single_reference` | T4 | T5 | T7 |
  | `trace_swaps`, flush and exclusion lines (head only) | T3 | — | T7 |
  | `backend_merges`, `segment_count` (head only) | T10 | — | T11 |
  | `measure_mappings` | T9 | T5 | T11 |
  | `trace_swaps`, maintenance (`MaintOp`) and merge lines (head only) | T10 | — | T11 |

  Task 5 Step 4's smoke runs against Task 4's actual artifacts before Task 7, calling every
  observer whose gate is T7 on each binary and checking every other is absent; Task 11 Step 2
  repeats it for the whole matrix.
- open-search-bench `wp-bench`:
  - Modify `bench/writes.py`, `tests/test_writes.py`.
  - Create `bench/writepath.py`, `bench/writepath_rows.py`, `bench/analyzers.py`,
    `bench/footprint.py`, `bench/walattr.py`, `bench/tuples.py`, `tests/test_writepath.py`.
- Create `/Volumes/ExternalData/gate-wp/{setup.sh,gate.sh,writes.sh,writepath.sh}`, copied from
  `gate-esd/` with this plan's ports, paths, builds and the shipped analysis features.
- bitbm25 `piece-wp`: `bench/det/backend_ab.py` takes per-side work and open files (I19), with a
  reversed-files check that must fail both sides' SQL assertions.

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
@dataclass(frozen=True)
class Decision: L: float; tau: float; n: int; m: float; U: float; Lo: float; verdict: str; cost: str
def decide(row: Row, pairs: list[tuple[float, float]]) -> Decision: ...  # verdict: "pass" | "fail" | "needs n2" | "ineligible" | "invalid";
                                                                          # cost: "no cost" | "cost" | "needs n2" | "invalid"
def false_pass_bound(n1: int, n2: int) -> float: ...                       # 2**-n1 + (n2 + 1) * 2**-n2
@dataclass(frozen=True)
class Digests: release: str; measure: str; w0: str; w0m: str   # SHA-256 of each installed package (I28)
@dataclass(frozen=True)
class Member:                                                # one observation of the evidence set, never edited
    digests: Digests; settings: frozenset[tuple[str, str]]; workload: str; seed: int
    baseline: str; fsync: bool; role: str                    # role: "preservation" | "control" | "candidate" | "neighbour"
    tuple_: Tuple; row: str; pairs: tuple[tuple[float, float], ...]; decision: Decision
class Evidence:                                              # one per release candidate, append-only (JSON lines)
    def add(self, m: Member) -> None: ...
    def get(self, t: Tuple, row: str, role: str, baseline: str, fsync: bool) -> Member | None: ...
        # only a member whose digest matches the row's build (release or measure) and whose settings
        # read back equal the tuple's
@dataclass(frozen=True)
class Approval: tuple_: Tuple; row: str; baseline: str; statistic: str; max_U: float  # an approved cost (R17)
@dataclass(frozen=True)
class Amendment: row: str; limit: float                      # an owner amendment of a hard limit (R17)
def eligible(ev: Evidence, t: Tuple, amendments: list[Amendment]) -> bool: ...
def cost_free(ev: Evidence, t: Tuple, approvals: list[Approval]) -> bool: ...   # an approval covers U ≤ max_U only
def choose(ev: Evidence, approvals: list[Approval], amendments: list[Amendment]) -> Choice: ...
    # R17 steps 1-3 with R10, G2 read per fsync from ev; may return NeedJudging(tuples)
def confirmation_set(choice: Choice, ev: Evidence) -> list[tuple[Tuple, str]]: ...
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
  - R25's release row: per pair, a fresh backend per reader class reads its footprint after
    connecting and its `EXPLAIN`, and its lifetime peak at its end; the row is the delta;
  - count readers follow R24's contract (measure runs);
  - in measure runs, each reader opens `measure_heap_scope(true)` before its first query and
    reads `(live, peak)` after each; every 20th query of every class runs through
    `measure_pending_peaks` (per participant); the reference comes from
    `measure_single_reference` in a fresh backend at a quiesced capture (R25);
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
    writer in the same transactions, so the captured row boundaries match by construction; the
    run asserts equal `pending.rows`, and the measure pair's smoke asserts equal (ordinal, id)
    lists from `measure_pending_ids` once per configuration (I18). `pending.bytes` differs
    between record kinds and is reported apart, never compared;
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
- **`waits`** (R29, I23; measure pair), one schedule per path (the 4× threshold wait,
  `descriptor::extend` with a new jsonb path, and from Task 10 the publication wait): per event,
  the driver holds `pg_advisory_lock(k)`; a holder session calls
  `measure_hold_structure_lock(index, k, reacquire)`; the driver starts the waiting statement,
  confirms it is blocked (W0: `pg_locks` ungranted on page 0 for its pid; head: `wait_event =
  'Bitbm25StructureLock'`), then releases k. It records client-side statement start and
  completion, the helper's release time and `measure_waits`' acquisition time. Holds come from one
  seeded list (1–50 ms, a quarter at 1 ms), with `reacquire` 0 for half the events and 3 for the
  rest (competing holders). The row is completion − release per path, p50, p99 and max, head
  against W0 directly. An event whose waiter wasn't confirmed blocked is invalid; over 10%
  invalid makes the run invalid.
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
  writer's footprint delta and peak, and their sum, against W0 plus the budget (the safety ceiling)
  and against unadjusted W0 (the direct cost, R27).
- **`disk`:** peak scratch and cache bytes during a write run with merges, from
  `measure_scratch_peak` (every file's growth counted where it is written) plus the cache files'
  sizes at install; the 1 s filesystem sample is kept as a cross-check. Cache bytes after the
  final VACUUM. Then 20 merges cancelled at random points (`statement_timeout`), after which no
  scratch file and no unpublished cache file may remain (zero row). Then (m on, C18) one pooled
  writer-only backend runs 200 insert-merge/VACUUM cycles; after each VACUUM its
  `measure_mappings` (slots, mapped bytes, unlinked files) is sampled; the row is the mapped
  storage, unlinked files included, after the last VACUUM.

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
      - **all lines of a zero-swap VACUUM operation removed** (C7): no generation gap, but the
        census (Δ `vacuum_count + autovacuum_count` = traced VACUUM operations) fails;
      - a `kind=validate` operation is not counted against the census; an `abort` line ends its
        operation;
      - a sample whose count disagrees with the replayed trace.
    - `test_autovacuum_runs`, `test_standby_validity`.
    - `test_waiting_inserts`: `measure_waits` deltas mark exactly the transactions that waited.
    - `test_waits_handshake` (I23): a synthetic event log where the waiter was not confirmed
      blocked before the release is invalid; completion − release is computed per path; the three
      paths are never pooled.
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
      - `calibrate("F", [1.00, 1.01, 0.99, 1.02, 1.40])` → invalid, and no verdict is issued from
        it; a candidate at 1.20 × 5 pairs → `cost` "cost" and an n/c `verdict` "fail";
      - 0.99, 1.40, 1.40, 1.40, 1.40 against a 1.5 ceiling → `verdict` "pass", `cost` "needs n₂";
        the same pattern at n₂ → "cost";
      - five 1.51s against 1.5 → "fail" and "cost" (the old fixture expected "inconclusive");
      - **Codex's autovacuum example:** W0/W0 calibration all 1.000, head/W0 all 1.029, class G
        (τ = 0.03): n₁ → "needs n₂" (Lo > 1); n₂ → `verdict` "pass", `cost` "cost", and the
        decision record shows L = 1.0, τ, m, U and Lo;
      - throughput 0.96 → q = 1.0417;
      - zeros: both zero → 1; lower-is-better base 0, head 2 → ∞, base 2, head 0 → 0;
        higher-is-better base 0, head 2 → 0 (improvement), base 2, head 0 → ∞;
      - q = L exactly → pass; ratios 0.99, 1.00, 1.01, 1.02, 1.03 on an autovacuum row → pass, and
        "no cost" (U ≤ 1.03, Lo < 1); one at 1.031 → inconclusive;
      - median under the limit but U over it at n₁ → inconclusive → n₂, and still → ineligible
        and "cost";
      - `false_pass_bound(5, 10)` = 43/1024 and `false_pass_bound(4, 8)` = 25/256, documented as per
        decision;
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
        without an `Approval` (R26);
      - an `Approval` for (tuple, row, baseline, statistic, max_U = 1.04) makes that row an
        approved cost at U = 1.03; at a confirmation U of 1.06 it is a cost again and needs fresh
        approval (I28); a second costly row still blocks the tuple;
      - an approved cost never makes a failed limit pass; an `Amendment` of that row's limit does,
        recorded apart;
      - **four results for one tuple** (I28): the same (tuple, row) observed on the release and the
        measure digest, as `candidate` and as `preservation`, against W0 at reuse off and on, at
        fsync on and off; each decision reads only the member its key names, and a member whose
        digest is from before the flip is never used after it;
      - only the default is run optionless in `confirmation_set`;
      - a neighbour with a cost → fallback.
- [ ] **Step 2: Run** `uv run --quiet pytest tests/test_writes.py tests/test_writepath.py` → fails.
- [ ] **Step 3: Implement**, including the gate scripts and the `piece-wp-w0m` commit (`measure: W0's
  read-only observers for paired measurement`).
- [ ] **Step 4: Run** → pass. Then, on the parent's go only:
  - every script's `--smoke` against the release and measure installs of W0 and of Task 4's head
    (the Design 1 artifacts Task 7 will judge), including the matrix's T7 observers (each called
    on each binary that has it; every other absent) and a check that a sampler pass leaves
    `cache_bytes()` unchanged;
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
      as a literal. `backend_ab.py` today takes one work and open file pair for both sides
      (69–81), so Task 5 extends it with `--work-a/--open-a/--work-b/--open-b` (the shared form
      kept), and `gate.sh g4` passes the off files with the off data directory and the on files
      with the on one. A driver test runs with the files reversed and requires both executions to
      fail their SQL assertions. Each file raises an SQL error on any wrong state (`backend_ab.py`
      hides output under `\o /dev/null`, so only an error is seen):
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

  The optional experiments that G4's INSERT workload can't exercise move to their consumers
  (I31): caching a segment's serialized length at build (seg.rs:1211–1218) and framing kind-1
  parts from cached lengths go to Task 4, judged on parallel initialization and reader
  construction; streaming pending decoding into the builder goes to Task 4 too, judged on reader
  construction and flush latency; the exact output claim is no longer optional (R14, Task 10).
  Each is kept only if it improves its own measurement and passes every exactness test and the
  full regression gate.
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
  Every result is appended to the release candidate's evidence set with its digests, settings,
  baseline, fsync and role (R17).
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
- [ ] **Step 9: Record** each tuple's rows and decisions (`tuples.decide`: L, τ, n, m, U, Lo,
  verdict, cost) in the evidence set:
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
  - `pg/src/measure.rs`: Task 3's `measure_waits` now counts the polling loop's waits and
    acquisition times, per path (threshold wait, `extend`, publication);
  - `pg/specs/vacuum.spec`: its last permutation (82) moves to t/049 (f), since its insert now
    waits by polling (I15), and is deleted from the spec; `expected/vacuum.out` is updated;
  - `pg/README.md` ("How it stores and maintains the index", line 350): `lock_timeout` no longer
    applies; each sleep is at most 10 ms plus scheduling, and a waiter has no queue position, so a
    competing holder can take the lock first; the wait event; the scope below.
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
    - (e) **The backoff, uncontended** (R29; a measure build, whose `measure_waits` gives
      `wait_us` and `flush_us`): the worker is woken t ∈ {5, 50, 500} ms after the INSERT is seen
      waiting, 20 repetitions each. The overshoot is return − wakeup − the INSERT's `flush_us`.
      Asserted: its median ≤ min(10, t + 1) ms + 5 ms of scheduling slack, a check of the sleep
      schedule, not a latency guarantee. Its max is ledgered.
    - (g) **No queue position** (I23): the holder is `measure_hold_structure_lock(idx, k, 3)` after
      the handshake (the INSERT confirmed on `Bitbm25StructureLock` before k is released). The
      INSERT completes after the helper's last reacquisition releases, `measure_waits` counts
      exactly one wait, and the README's statement that a waiter can lose the lock is what the
      test shows.
    - (f) **vacuum.spec's last permutation**, moved here with independent connections: s1 deletes
      and starts VACUUM (parked); s2's big insert polls; the test waits until `pg_stat_activity`
      shows s2 on `Bitbm25StructureLock`, then wakes VACUUM; s2 returns; the counts equal the old
      expected output's.
- [ ] **Step 2: Run** `CHECK18` (t/049, vacuum) → fails ((a) logs the cancel today).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `CHECK18` and `CHECK17` → pass. Run the pending and descriptor pg suites →
  pass.
- [ ] **Step 5: Commit** `pg: inserters poll for the structure lock (no autovacuum cancel)`.

### Task 9 (engine + pg): The admitted merge budget, verified mappings, the merge lock, lock order, input checks, candidates

**Files:**
- Engine:
  - `src/lib.rs`: `Merge::prepare()` walking assembly's output keys and handing assembly its cut
    table (C1), `Merge::prepare_bound` (E13), `MERGE_FIXED`, `PreparedMerge` (`estimate` over
    R14's classes E1–E12, `queue_bytes`, `batch_bounds`, `scratch_limit`, `output_limit`,
    `assemble`), `Assembled`, on the inserter's path only; `Merge::write_to` and `finish`
    unchanged (R14). `merged`'s row maps, ids and per-field arrays are reserved exactly from the
    sizing pass's counts (E1–E4; lib.rs:2922–2925 and 2944 grow today), and each worker's term
    scratch once, at its fixed share (E10). The parallel encoder gets a byte quota over the
    bound in R14's engine detail (item 2), tested and reserved under the queue's mutex, with
    every `Encoded` vector reserved exactly, and the backend's 10 ms timed receive
    (lib.rs:3036–3096; R7, I29). `oracle::{TERM_WALKS, WORK, QUEUED_PEAK, hold_batch,
    take_batches, estimate_terms}`;
  - `src/seg.rs`, `src/column.rs`:
    - the assembler's lexicon and the positions of fields after the first are reserved exactly
      at the sizing pass's totals (E12; seg.rs:2765, 2834);
    - scratch counted as files grow, and the stop inside position decoding, sorting (runs of
      2^20), sort-run merging, encoding and section copies;
    - `Segment::checksum`; `Segment::metadata_bytes` (A3);
    - `add_analyzed`'s fallible, interruptible expansion (R14's engine detail, item 3; C4; the
      ledger's Task 1 carry), with every expansion buffer fallible, `lexicon_key` included (I20).
      Each reservation goes through one helper that the engine feature `fail_reservation` can
      fail by pass, site and ordinal (I34). The polling is in the decoder (I11);
    - `column_bounds_with` (I12); `prepare` records the longest output key, which sizes each
      worker's share (C8);
  - `src/analyzed.rs`: `decode_analyzed` takes a stop, called every 4,096 terms, 1 MiB of expanded
    bytes and 2^18 positions within a term, for every sink; its term buffer and position list
    grow fallibly, through the same helper (I11, I20, I34);
  - `Cargo.toml`: the feature `fail_reservation`, in no default set (R30's inventory);
  - create `tests/merge_memory.rs`, which reads the `tests/data/w0_merge.json` Task 0 committed
    (M3).
- Create `pg/src/merge.rs`: the merge lock, `candidates` (shared by VACUUM and the inserter,
  global newest-member order, `Singleton`, saturating target trimming), `Groups`, `admits`,
  `am_bytes`, `FIXED_BYTES`, `Rejections`, and `merge_run` for the prepared path, which
  `test_merge_run` drives. Until Task 10 adds `try_claim`, it writes through W0's `write_exact`,
  and nothing in production calls it: VACUUM keeps W0's unprepared entry (P6, ledgered).
- Modify:
  - `pg/src/vacuum.rs`:
    - `bulk_delete` takes the merge lock, waiting and timed, before the structure lock, holds it,
      builds exclusions only from `verified_part` results (R31), and raises `exclusions-refused`
      on a refused `ReplaceExclusions`. The test GUC `bitbm25.test_unlock_before_exclusion_swap`
      releases the structure lock at the new point `bitbm25-bulkdelete-unlocked` and retakes it
      before the swap; with `bitbm25.test_skip_merge_lock` the competing session skips the merge
      lock too (I15: both protections bypassed);
    - `merge_all` takes the merge lock, waiting, groups by `verified_part` bounds, and its loop uses
      `candidates(.., Who::Vacuum)` with its own dynamic count, target trimming and skipped set;
    - `merge` keeps W0's unprepared entry (P6), with W0's admission (`memory_needed()` against W0's
      `budget()`) and verified inputs;
    - `merge_all` handles a refused swap (R8, I13): it lowers its count only after a published
      swap, drops `Installed` on refusal instead of calling `published()`, marks the inputs done
      for the pass and logs at `LOG`; the new point `bitbm25-vacuum-merge-before-swap` parks it;
    - the comment at 131–134 is rewritten;
  - `pg/src/cache.rs`: `Verified` with its slot token, `build` returning the mapping of the file
    left at the path, the competitor's when it checksums equal (I6, I18), `open_verified`,
    `verified_part`, `prune_slots`, `map_existing` counting probes (R31, R19);
  - `pg/src/pending.rs`: `add_pending` and the pending readers route an analyzed error by kind:
    OutOfMemory 53200, interrupt serviced, invalid data `index-corrupted` (I11);
    `read_pending_under`'s `CheckOnly` validation passes its stop to `decode_analyzed` (I20);
  - `pg/src/view.rs`: the `SEGMENTS` slot holds the `Verified` and its token;
  - `pg/src/page/manifest.rs`: `MergeInput`, `ExclusionUpdate`, the atomic checks, a refused
    swap's claims published unused, `Swapped.refused`;
  - the `ReplaceSegments` callers in `pg/src/testing.rs:301` and `pg/src/page/tests.rs:130`, and
    `test_exclusion_swap`'s `ReplaceExclusions` (testing.rs:820), now with `ExclusionUpdate` (M2);
  - `pg/src/lib.rs`: `mod merge;`; `pg/src/measure.rs`: the allocator, still in measure and
    `pg_test` builds only, counts a realloc's new block before it frees the old, and keeps the
    attempt scope (contract; C15, C17); `measure_mappings` with `unlinked_bytes` (C18, I18);
  - `pg/src/testing.rs`: `test_manifest`, `test_retired`, `test_merge_run`, `test_prepare_run`
    (M12), `test_widen_paths`, `test_replace_cache_file`, `test_mapping_state`,
    `test_put_cache_file`, and the GUCs `bitbm25.test_fail_reservation` (I34),
    `bitbm25.test_cancel_in_expansion` (I11, I20) and `bitbm25.test_skip_merge_lock` (M15);
  - `pg/Cargo.toml`: the features `diag_skip_input_crc` and `negative_control` (R30), outside
    every default and package set; `pg_test` and `injection_points` enable the engine's
    `fail_reservation`;
  - `pg/src/diag.rs` (`merge-scratch-limit`, `merge-batch-bound`; an engine
    `io::ErrorKind::OutOfMemory` raised as 53200, C4), `pg/src/write_path_tests.rs`;
  - `pg/docs/errors/exclusions-refused.md`, `merge-scratch-limit.md`, `merge-batch-bound.md` and
    their README rows, `ERROR_PAGES`, `docs/llms.txt`.
- Create `pg/t/057_verified_maintenance.pl` (the VACUUM-proper and cross-session cases, I15): (a)
  and (c) here; Task 10 adds (b), (d) and (e), which need its attempt (P9).

**Interfaces:** the contract's engine `Merge`/`PreparedMerge`/`MERGE_FIXED`/`Assembled`,
`Segment::checksum`, `Segment::metadata_bytes`, `manifest.rs`, `cache.rs` and `merge.rs` blocks.
```rust
fn test_manifest(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(exclusion_id, Option<i64>), name!(rows, i64),
    name!(excluded, i64), name!(bytes, i64), name!(pages, String))>;
fn test_retired(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(horizon, i64), name!(pages, String))>;
fn test_merge_run(index: pg_sys::Oid, inputs: Vec<i64>, stale_exclusions: bool, budget: i64, output_limit: i64)
    -> TableIterator<'static, (name!(outcome, String), name!(chain_ids_taken, i64), name!(claims, i64), name!(estimate, i64), name!(heap_peak, i64))>;
//   budget: the admission budget in bytes (R14); heap_peak: the attempt scope's peak above its base (C17)
/// M12: verified mappings and `prepare`, with no admission; nothing assembled, claimed or
/// published, so the inputs stay for a real attempt.
fn test_prepare_run(index: pg_sys::Oid, inputs: Vec<i64>) -> i64;          // R14's estimate: engine and AM terms
// GUC bitbm25.test_fail_reservation (checked string '<check|pass1|pass2>:<site>:<ordinal>', test builds; '' = off):
//   I11, I20, I34, M13. site: term | positions | key | map | posting | lexicon_key. In that decoder pass (CheckOnly's
//   validation, the builder's pass 1 or pass 2), the <ordinal>th reservation at that site fails with OutOfMemory,
//   whatever its size (the engine's fail_reservation hook).
// GUC bitbm25.test_cancel_in_expansion (checked string '<check|pass1|pass2>:<poll>', test builds; '' = off): I11, I20.
//   At that poll of that pass the pg stop sets QueryCancelPending and InterruptPending, as a user's cancel does,
//   and reports the stop.
// GUC bitbm25.test_skip_merge_lock (bool, test builds): M15. The prepared merge and VACUUM's merge skip the merge
//   lock (t/057 (f), I15); Task 10 uses the same GUC.
// bitbm25.measure_mappings gains unlinked_bytes int8: the mapped bytes of files no longer at their path (I18).
fn test_widen_paths(index: pg_sys::Oid, n: i32);                          // publishes n new number paths
/// Writes a copy of the cache file with one payload byte changed (header intact) beside it and
/// renames it over the original: an atomic replacement that never touches a live mapping (C13).
/// With `id_of_row` set, the change rewrites that row's stored id to `new_id` instead.
fn test_replace_cache_file(index: pg_sys::Oid, chain_id: i64, offset: i64, id_of_row: Option<i64>, new_id: Option<i64>);
/// Places a file with a valid header and a damaged payload at the chain's cache path (C13's
/// competing destination), for use while a builder is parked at bitbm25-cache-build-after-copy.
fn test_put_cache_file(index: pg_sys::Oid, chain_id: i64);
/// This backend's SEGMENTS slot for the chain: 'absent' | 'unverified' | 'verified', and its token.
fn test_mapping_state(index: pg_sys::Oid, chain_id: i64) -> TableIterator<'static, (name!(state, String), name!(token, i64))>;
```
Lock order everywhere: the merge lock, then the structure lock. `merge_lock` asserts `HELD == 0`.
Cleanup's flush, `Recycle` and `ReclaimInFlight` take only the structure lock.

- [ ] **Step 0 (pre-existing, C7; R34): release a locked buffer safely while unwinding a
  PostgreSQL ERROR.** Its own commit, built and reviewed before Step 1. It fixes code that W0 and
  Tasks 0–8 already ship; nothing in it depends on this task.
  - Files: `pg/src/page/mod.rs` (`Buf::drop`: `HOLD_INTERRUPTS` first only for a shared buffer
    (`!BufferIsLocal`) with the count at 0 (C11, round 3); `HOLD_INTERRUPTS` is a macro, so the
    drop increments `pg_sys::InterruptHoldoffCount`);
    `pg/src/page/alloc.rs` (the injection point `bitbm25-extend-locked` at the start of `extend`,
    under the metapage in both callers); `pg/src/testing.rs` (`test_holdoff_count() -> i32`,
    moved here from Task 10); create `pg/t/058_error_under_buffer.pl`.
  - Test, RED (`t/058`, both majors, autovacuum off for the table; `CREATE EXTENSION
    injection_points`, then in the test's session `injection_points_set_local()` and
    `injection_points_attach('bitbm25-extend-locked', 'error')`, whose action is `elog(ERROR, ..)`
    in injection_points.c's `injection_error`: a native PostgreSQL ERROR, not a Rust raise):
    - (a) the cleanup flush's claim: rows inserted under the threshold with the point detached,
      then the point attached and `VACUUM` run: its flush's `claim_within` extends a fresh
      index's file under the exclusive metapage;
    - (b) the pending append: the point attached before the first row of a fresh index, whose
      append extends under the metapage (pending.rs:357).
    - Each case: the statement fails with "error triggered for injection point
      bitbm25-extend-locked"; `pg_backend_pid()` and `pg_postmaster_start_time()` are unchanged;
      the server log has no `TRAP` line and no "terminated by signal"; `test_holdoff_count()` in
      the next statement is 0; a `pg_sleep(30)` in that session is cancelled by
      `pg_cancel_backend` from another session within 5 s; after `injection_points_detach` the
      same statement succeeds and `verify` is clean. Positive control: the same statements with
      the point never attached succeed.
    - Controls (C11, round 3), each followed by the same `test_holdoff_count()` = 0 and
      `pg_cancel_backend` checks: (c) a temporary table's index (local buffers, no content lock):
      rows inserted and flushed with the point detached, which succeed; (d) the same temporary
      index with the point attached, a native ERROR under a local metapage `Buf`; (e) a Rust raise
      under the exclusive metapage `Buf`, caught by `diag::catching` (diag.rs:629) in a test
      helper, which then returns normally. RED for (c) and (d) against a rule that holds for every
      buffer: the count is left at 1 and the cancel isn't serviced; (e) passes under either rule
      and guards the `count > 0` branch.
    - RED: the cassert server fails `Assert(InterruptHoldoffCount > 0)` in `RESUME_INTERRUPTS`
      (miscadmin.h:138) under `Buf::drop`, and the postmaster restarts.
  - Run t/058 on 18 and 17, then `CHECK18` and `CHECK17` (whole suites).
  - Commit `pg: release a locked buffer safely while unwinding a PostgreSQL ERROR (pre-existing)`.

- [ ] **Step 1: Write the failing tests.**
  - Engine (`tests/merge_memory.rs`, `--features oracle`, its own binary with a counting
    `#[global_allocator]`; `--test-threads=1`), RED:
    - `estimate_covers_each_class` (C10, C15; R14's table), threads 1 and 4:
      - cases: every engine case of R14's table (`rows_max`, `rowmap_max`, `fields_max`,
        `columns_max`, `long_key_max`, `term_max`, `queue_max`, `positions_max`); and the earlier
        list: narrow; 1,000 extra fields and 3,000 extra columns; dl 70,000; TIDs above 2^32;
        2^20 short terms; **disjoint skewed vocabularies** (each input's terms land in a
        different cut); **mixed one-field and three-field inputs** (Task 0's promoted-keys case).
      - each case: `assemble` succeeds with the peak above base ≤ `estimate()` + `MERGE_FIXED`;
        `QUEUED_PEAK` ≤ `queue_bytes` + the largest batch bound; every batch's encoded bytes ≤
        its bound (`take_batches`); the assembled bytes equal W0's `write_to` output for the
        same inputs.
      - a witness case also asserts that its class's term in `oracle::estimate_terms` is at
        least half of `estimate()` and above `MERGE_FIXED`.
      - RED: E2, E5, E6, E9 and E12 have no term in round 3's items 1–5, so their witnesses'
        peaks exceed such an estimate; at W0 nothing estimates.
    - `no_large_growth` (C15; R14's exact reservations): during `assemble`, over every case
      above, the counting allocator records no realloc that grows a block past 64 KiB. RED:
      `rows`, the extents, positions held in memory and the lexicon grow geometrically today
      (lib.rs:2922–2925, 2944; seg.rs:2765, 2834).
    - `prepare_bound_covers_sizing` (E13): every case's `prepare` peak above base ≤
      `prepare_bound()` + `MERGE_FIXED`, with `long_key_max` as its witness.
    - `queue_quota_atomic` (C15; R14's fixed worker shares): threads 4; `oracle::hold_batch`
      releases all four workers at once over batches whose bounds sum past `queue_bytes`, 1,000
      times: `QUEUED_PEAK` ≤ `queue_bytes` + the largest bound every time. RED: a mutant that
      tests and reserves under two separate lock acquisitions lets two workers past the quota.
    - `metadata_bytes_exact` (A3): over `metadata_max`'s file, `Segment::metadata_bytes` equals
      what `Segment::open` on those bytes allocates, measured. A file refused after its section
      table either fails `metadata_bytes` or allocates no more than it says before the refusal.
      RED: no such function.
    - `batch_bound_refused`: an oracle hook that makes one batch encode past its bound gives
      `merge-batch-bound`, scratch removed.
    - `batch_bound_counts_names` (C1): one 1 MiB term with one posting, and 4,096 terms of 255
      bytes each in one batch. Each batch's bound ≥ its names' bytes plus its terms ×
      `size_of::<(Meta, usize, usize)>()`; encoded ≤ bound; no `merge-batch-bound`. RED: round 5's
      formula (64 B × terms, no names) refuses both, and the 1 MiB case contradicts
      `estimate_covers_each_class`.
    - `mixed_schema_cuts` (C1): the promoted-keys inputs, a positions field at index 2 only, cut
      small enough for several batches: `prepare`'s cut table equals assembly's batches (first
      output key per batch from `take_batches`), and each bound counts the field-2 `pos` vectors'
      headers. RED: cuts taken over the original keys differ from assembly's.
    - `analyzed_expansion_fallible` (C4), in this binary, whose counting allocator can refuse past
      a ceiling: with `oracle::set_term_bytes_limit` at 64 MiB, a crafted section of about 40 kB
      (about 11,600 terms, each sharing the whole previous term plus one byte) rebuilds just under
      the limit. Pass 1's new-key sum equals the bytes pass 2 holds; with the ceiling below that
      sum, `add_analyzed` returns `OutOfMemory`, the process survives, and every later call on
      that builder returns the error. The case runs in a child process of the test binary, so RED
      (the refused allocation aborts) is observed as the child's abnormal exit.
    - `analyzed_expansion_interruptible` (C4, I11, I20): the same section with a counting stop:
      the largest gap between calls is ≤ 4,096 terms and ≤ 1 MiB of expanded bytes in each of the
      three passes, `decode_analyzed` with `CheckOnly` included; a stop that turns true in the
      check or in pass 1 returns `Interrupted` before the next pass starts. RED: no call in any
      pass.
    - `positions_loop_polls` (I20): a section whose one term carries 2^22 positions: in each
      pass the largest gap between stop calls is ≤ 2^18 positions. RED: no poll inside a term
      (analyzed.rs:543–553).
    - `analyzed_decoder_fallible` (I11, I20): the ceiling set below the decoder's term buffer for
      a row whose one term is 1 MiB, below its position list for a term with 2^22 positions, and
      below the lexicon key of that 1 MiB term: each returns `OutOfMemory` and the child
      survives. Then, through the `fail_reservation` hook, every (pass, site) pair the pass
      reaches, at ordinal 1 and at its last ordinal, each `OutOfMemory`; and separately, a
      three-field schema with `lexicon_key` failed (I34). RED: the decoder's `extend_from_slice`
      and `push` and `lexicon_key`'s `extend_from_slice` abort (analyzed.rs:533, 550;
      seg.rs:3161–3165).
    - `column_bounds_polls` (I12): a column of 2^20 rows (over 4,096 block summaries) with a stop
      that turns true at its first call: `column_bounds_with` returns `Cancelled` having walked
      ≤ 4,096 summaries (`oracle::WORK`). RED: no stop.
    - `prepared_walks`: `prepare` walks each term dictionary once and `assemble` once more
      (`TERM_WALKS` = 2 × inputs' terms).
    - `output_limit_stops`, `scratch_limit_stops`: under each limit (the second crossed while the
      second section file grows), `merge-scratch-limit`, nothing returned, the directory empty.
    - `prepare_cancels`: a stop returning true → `Interrupted` within 4,096 terms.
    - `stop_gap_bounded` (I29): `oracle::WORK` counts postings, positions, bytes and rows done; the
      largest WORK between consecutive stop calls is ≤ 2^20 positions for one posting with 2^22
      positions; ≤ 2^20 postings for one term with 5,000,000 postings; ≤ 2^20 elements while
      merging sort runs; ≤ 1 MiB for `Segment::checksum` of a 64 MiB file and for
      `Assembled::copy_to`; ≤ 65,536 rows for a 2^20-row column.
    - `cancel_while_workers_busy` (I29): threads 4; `oracle::hold_batch` holds all four workers
      inside their first batches, so no batch reaches the backend; the stop turns true; within
      20 ms (two timed receives plus slack) the backend has called it, set the atomic, woken the
      quota's condition variable, and returned `Cancelled` with every worker joined (a worker
      count of 0, asserted).
    - `checksum_matches_manifest_crc`.
  - pg (`write_path_tests.rs`), RED:
    - `wide_schema_over_budget` (C10): two flushed segments of 10,000 rows, then
      `test_widen_paths(idx, 1000)`. `test_merge_run` at budget 64 MB → `no_run` with `estimate`
      > 64 MB, no chain id and no claim; at 1 GB with output limit 256 MB → `merged` with
      `heap_peak` ≤ its admitted estimate + `FIXED_BYTES` (R14); the answers equal an unmerged
      twin's (`twin_bits`) after. The claim is Task 10's (`claim_exact`).
    - `verified_open_reverifies_new_mappings` (C13): map and verify S1 (`verified`, token t1);
      `test_replace_cache_file` atomically replaces S1's file with a damaged payload; the slot still
      holds the old verified mapping. Then `crate::view::forget` evicts the slot; `open_verified`
      maps the replacement (token t2 ≠ t1), checksums it, and returns `Damaged` (the inserter);
      the file is removed and a LOG line names it.
    - `bulk_delete_damaged_tid` (C15): rows 1–1,000 flushed into S1; `test_replace_cache_file`
      rewrites live row 17's stored id to row 900's TID; row 900 is deleted;
      `test_helpers::bulk_delete` then `test_helpers::cleanup`: S1's mapping fails verification,
      is rebuilt from the chain, and the exclusions are built from the build's own `Verified`.
      Checked against the heap: row 17 is found by its terms, row 900's terms find nothing, and
      `verify` is clean. At W0, row 17's position is excluded permanently, so this fails there.
    - `grouping_uses_verified_bounds` (C15): under `partition_by`, a damaged file whose payload
      bounds are changed: `test_helpers::cleanup` groups by the rebuilt bounds, the same groups as
      an undamaged twin.
    - `replace_segments_refuses_changed_exclusion`:
      1. build three flushed segments;
      2. read the `MergeInput`s of two;
      3. exclude rows from one with `test_helpers::bulk_delete`;
      4. swap the stale `ReplaceSegments` with a real claim.

      Then: `Swapped.refused` is true; the segments are unchanged; `test_page_accounting` shows the
      claim's pages free and none in flight; `test_retired` lists no run twice; the excluded rows
      stay out of `test_search`.
    - `replace_segments_refuses_missing_input`.
    - `replace_exclusions_refuses_missing_segment` (`exclusions-refused`),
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
    - (`barrier_control`, `planning_reaches_fifth` and `manifest_cap_defers` need Task 10's attempt
      and are in Task 10, with `missing_files_progress`, which replaces
      `missing_cache_probes_bounded`; P9, ledgered.)
    - `merge_all_dynamic_kept`: `target_segment_count`, an all-dead run and a skipped run give the
      same merges and final manifest as W0.
    - `merge_lock_after_structure_lock_refused`.
    - `pending_oom_is_53200` (I11, I20), through the real callers: a row whose expansion reserves
      about 40 MB (the crafted section above), written as a flagged analyzed overflow record by
      `test_append_head` (testing.rs:576; bit 31 of `paths_field` marks it analyzed, bit 31 of
      `len_field` overflow), so it reaches `add_analyzed` rather than the raw path;
      `test_pending_kinds` reports it analyzed. For each (pass, site) pair the pass reaches
      (check: `term` and `positions`; pass 1's and pass 2's from Step 3's ledger), `SET
      bitbm25.test_fail_reservation = '<pass>:<site>:1'`: the flushing INSERT and a pending query
      each fail with SQLSTATE 53200, not `index-corrupted` (XX001), the session survives, and
      with the GUC reset both succeed. Then a record under a three-field schema with
      `'pass2:lexicon_key:1'`, the same (I34). RED: `add_pending` reports corruption
      (pending.rs:221–225), and the check pass has no fallible path. Revision 9's byte
      threshold never fired in the check pass, which reuses one term and one position vector
      (analyzed.rs:511–553; I34).
    - `pending_expansion_cancels` (I11, I20): the same record with `SET
      bitbm25.test_cancel_in_expansion = '<check|pass1|pass2>:2'` in turn (pg tests can't park,
      as with `test_cancel_after_bytes`): at that pass's second poll the stop sets a cancel
      pending as a user's cancel would, and reports it. The flushing INSERT and the pending query
      each end with 57014, not XX001, and the session survives. RED: the check pass and pass 1
      never poll, and an `Interrupted` from pass 2 is reported as corruption.
    - (a) **competing destination** (C13, I6): VACUUM's cache build for S1 parks at
      `bitbm25-cache-build-after-copy`; another session runs `test_put_cache_file(idx, S1)`; VACUUM
      wakes. Its build checksums the file it finds, logs `cache-file-mismatch` naming it, and
      renames its verified temporary file over it; VACUUM uses its temporary mapping, so its
      exclusions and merge are correct. Then at once a fresh session (new backend) answers
      exactly (`test_check` against the heap, and the same rows and score bits as a twin table
      that got the same statements, compared by the TAP test), and `verify` reports no cache
      file. Positive control: with a valid copy placed instead, no
      mismatch is logged, the file is kept (inode unchanged), and in the VACUUM session after it
      `measure_mappings(idx)` shows `unlinked` 0 and `unlinked_bytes` 0: the build returned the
      competitor's mapping (I18). RED: the damaged file stays and the fresh query reads it; for
      the positive control, revision 7's temporary mapping shows `unlinked` 1.
    - (c) **the rebuild race in bulk delete** (C13, C15): (a)'s schedule during `bulk_delete_damaged_tid`'s
      VACUUM; row 17 stays found.
    - (f) **a refused VACUUM merge** (I13): VACUUM's merge of S1 and S2 parks at
      `bitbm25-vacuum-merge-before-swap`; a second session with `bitbm25.test_skip_merge_lock`
      runs `test_merge_run` over S1 and S2, which publishes; VACUUM wakes, its swap is refused,
      and VACUUM completes without error with one `LOG` line naming the refusal. Then no cache
      file exists for VACUUM's output chain, the segment count is the manifest's,
      `test_page_accounting` is exact (the refused claims free) and `verify` is clean. RED:
      `installed.published()` keeps the output's cache file (vacuum.rs:199–215).
    - ((b), (d) and (e) need Task 10's attempt and are in Task 10, P9.)
  - Preservation:
    - `unprepared_merge_is_w0` (I27; M3: it passes at W0), against `tests/data/w0_merge.json`: for
      each frozen case, `memory_needed()` equals W0's; `write_to` with and without `memory` and
      `finish` give W0's output SHA-256 and W0's `TERM_WALKS` with and without `memory` (W0's
      admission walk included); `memory` without `scratch` gives W0's error id and kind; a budget
      one byte under `memory_needed()` gives `merge-memory-budget`. Positive control: the same
      case through `prepare` reports an `estimate()` other than `memory_needed()`.
    - `vacuum_tests` and `partition_by_tests` pass. Positive control: `merge_all_still_merges`.
    - `vacuum_admission_unchanged`: on the wide case at 64 MB, VACUUM merges exactly what W0
      merges (W0's estimate, unprepared), while the inserter's admission refuses it; it prints
      the allocator's measured peak for owner item 5.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.** First ledger R14's engine classes (E1–E13) against the code: one row
  per allocation site of the prepared path, with its class, its size from the sizing pass, and
  whether it is reserved exactly. A site no row covers is a new class, added to R14's table with
  its maximizing case. Derive `post_words` and `pos_words` from `write_term` and
  `write_positions` (C1), `MERGE_FIXED` from the engine's fixed structs, and each decoder pass's
  reservation sites for `test_fail_reservation` (I34).
- [ ] **Step 4: Run** `cargo test` (engine), `cargo test --test merge_memory --features oracle --
  --test-threads=1`, the new tests, `vacuum_tests`, `scale_tests`, `page::tests` and
  `partition_by_tests` on 18 and 17. Then `CHECK18`, the whole suite, with t/057, t/010,
  `vacuum.spec`, `count_stale` and `facet_stale` among it → pass (M6).
- [ ] **Step 5: Commit** `engine + pg: an inserter merge budget admitted from every growing class, with a byte-quota queue; W0's merge path kept; maintenance on the mapping it verified; a merge lock; swaps that re-check their inputs both ways`.

### Task 10 (pg): `merge_on_insert`: one capped merge per `IndexInfo`, owned claims, counted

**Files:**
- Modify:
  - `pg/src/options.rs`: the `merge_on_insert` reloption and its reader with the NULL branch
    (`MERGE_ON_INSERT_DEFAULT` exists, options.rs:404; M2);
  - `pg/src/am.rs`: `aminsert` passes its `IndexInfo` and marks `ii_AmCache`; `aminsertcleanup` in
    the handler;
  - `pg/src/pending.rs`: `FLUSHED_SEGMENTS`, `FLUSHED_BYTES` (`maybe_flush -> bool` exists,
    pending.rs:588; M2);
  - `pg/src/merge.rs` (Task 9 built it; Task 10 changes it, RC-C2): `aminsertcleanup`; `plan`
    with `PlanStats` and the `pruned` callback (RC-I8, RC-I11), `cache::stamp_matches` before
    the first probe (RC-I3), above-cap entries as barriers before any probe (RC-I4), and
    `keep_runs`/`inputs_of` polled (RC-I15); the publication states (`begin_writing`, `Writing`,
    `Finished`, `Cancelling`), `HeldInterrupts` (RC-C1, I3) with its stops, for cancellation
    only, and each stop's outcome typed where it happens (I32); the bridge and its charge
    deleted (RC-I2); `am_terms` and `Admission::terms`/`budget` (RC-I9); the bounded publication
    (`INSERT_PUBLISH_POLLS`, `publish_busy`, M7), the `Attempt` guard with `commit` and
    `outstanding` (I13, RC-I8), the counters; `merge_run` compiled in every build, moving from
    `write_exact` to `try_claim`, with the test adapter `merge_run_taken`;
    `AssembleFailure::Interrupted` and `CopyFailure` (RC-I16). Revision 13: the one metadata
    capture and `Attempt::arm`/`open_scope`/`took`, its Drop the single finalizer (I1, I6); the
    stops after pruning and before each `map_raw` (I2); the merge-lock bypass in test builds
    (I4); the draft through `Draft::stream_unrepaired` (I3); the inputs' slots dropped after a
    published merge (M2); Task 9's direct `merge_run` callers moved to `merge_run_taken`;
  - `pg/src/merge_tests.rs`: the tests below, and Task 9's tests that change with the bridge,
    the chain-ID order, the refusal's generation (RC-C3) and the barrier rule
    (`oversized_entry_barrier`, I8);
  - `pg/src/page/alloc.rs`: `RELEASED_OWNER`, `release(&[Claim])` (claim_within's room rule);
    `claim_within` (contract): repairing before its hold in 64-block `ExtendBufferedRelBy` steps,
    then the point `bitbm25-claim-repaired` or `bitbm25-merge-claim-repaired` (`Points`,
    RC-I17; I29); a stop just before the first hold (RC-I15); `admit` in the first hold, the
    chain ID taken in the first hold that passes `admit` and room (RC-I1), and
    `NoClaim::Grown` (C16); `recorded` after each recording hold (RC-I8); `TakeId`, `Unclaimed`
    and the chain ID reported on every exit (I5); `test_claim_holds`' static (I11); `free_now`
    over the effective free set, built once per claim (RC-I20, I14); extending a claim over 64 pages
    before its second hold, one
    `ExtendBufferedRelBy` call at a time with no lock of its own (I45), blocks past the first
    hold's watermark counted first (I28, I42), every returned pin released before the point and
    the stop (I29); `ClaimStats` on every exit, with `max_hold_extended` (I30, I42); `try_claim`,
    `Claimed`; `extend`'s size read moved under the extension lock; the points
    `bitbm25-claim-pre-extending`, `bitbm25-merge-claim-pre-extending` and
    `bitbm25-extend-sized` (test builds, after that read);
    `measure_claims`' counters (R14; C13, I27); and each extension's window with its claimant's
    kind (measure builds, I44);
  - `pg/src/pending.rs`: the pending append keeps W0's path for a record that fits the tail; one
    that needs a new page checks the file's length in its hold, and if it is short releases the
    hold, repairs in the same steps, runs the point `bitbm25-append-repaired` and starts again
    (R14; I29, I42, I45);
  - `pg/src/page/blocks.rs`: page accounting over max(`meta.blocks`, the physical length), with
    [physical, `meta.blocks`) reported as not in the file (I15);
  - `pg/src/page/meta.rs`: `update_meta_lsn`, `take_chain_id` (I5); `pg/src/page/manifest.rs`:
    `read_manifest_free` beside the decoder (M3), the in-flight update's one sort and sweep
    (I14), `swap_then` and its
    `on_commit`, the released pages added after every arm's assignment, the swap's and manifest
    claim's LSNs in `Swapped` (I7); the manifest-claim trace line with its `ClaimStats` (I7,
    I30); `read_manifest_with(rel, meta, stop)` (I3); `Waiter::Publication` (M1, M8); the
    stale-refusal ending (RC-I5); the merge arm's sorted inputs and the in-flight subtraction as
    one sweep (RC-I20); `Traced` finished from `Swapped`, every kind and `refused=` (RC-I19);
    publication's own poll count (RC-C2). The swap's admission is the caller's, in `publish`
    (R14, C16);
  - `pg/src/page/blocks.rs`: `effective_free(meta, m) -> Runs` factored out of `check_runs`
    (RC-I20, M3); `test_page_map`'s walk beside `page_accounting` (I12);
  - `pg/src/cache.rs`: `Installed::sync_list` and `disarm` (I2); `stamp_matches` (RC-I3);
    `Draft::stream_unrepaired` (I3);
  - `pg/src/view.rs`: `slot_segment`'s verified test for above-cap entries (RC-I4);
  - `pg/src/page/chain.rs`: `bitbm25-chain-after-first-page-of` under `bitbm25.test_pause_chain`,
    in the walk `read_chain` and `read_manifest_with` share, logging the pause line first (I2,
    I12);
  - `pg/src/vacuum.rs` (measure builds): the `MaintOp` map keyed by (index, lxid), with decimal
    op ids `(procNumber << 32) | lxid`, the table and the last observed generation and segments,
    validation closed and its entry removed at its bulk-delete return (I24), the point
    `bitbm25-validate-end-logged` right after it logs validate `end` (I35), one `XactCallback`
    that drains every remaining entry for
    commit and abort, and the trace's maintenance lines with the table and the returned stats
    (R18; C6, I1, M5, I14); `ambulkdelete` keeps PostgreSQL's stats struct unchanged;
  - `pg/src/measure.rs`: the `PUBLICATION_WAITS` static, its `path_waits` arm and the publication
    columns (M1, M8); `measure_claims` (R14), with `append_size_reads` (I45);
    `measure_extension_windows` with its `site` column and the measure-build scope through which
    each claimant names its kind (I44, RC-I20); `measure_mappings` unchanged at five columns
    (RC-I12); `measure_manifest_state`'s `free_runs`, appended to its five columns (I36, I43);
    the `measure_publication_gate` GUC (`i32`; I16, M13);
    `measure_scratch_server` over a `GetNamedDSMSegment` segment of three atomics (live, peak,
    missed), fed by the engine's `set_scratch_observer` installed at load, with
    `scratch_server_attach`, the exit callback and the safe reset (I8, RC-I7, I10);
    `measure_extension_windows`' `pages` column and the append's windows (I15);
    `measure_anchor` (C5); `Who::Inserter` entered for the whole cleanup attempt (RC-I19); the
    A1–A6 site scopes (`am_site!`, RC-I9); their `internal.md` entries;
  - engine (`bitbm25`, this repository's root; RC-I6, RC-I7): `src/prepared.rs` (the prepared
    output charged to its directory's own count; the relabel hook at E3, I13), `src/seg.rs` and
    `src/lib.rs` (`set_scratch_observer`; `oracle::set_merge_relabel`); create
    `tests/prepared_scratch_meter.rs` and `tests/scratch_observer.rs`, each
    `#![cfg(feature = "measure")]` as `tests/scratch_meter.rs` is (I10);
  - `pg/src/vacuum.rs`: the point `bitbm25-cleanup-before-merge` before `merge_all`; the trace's
    VACUUM lines; the refused merge's LOG line gains `output=<chain id>` (M2);
  - `pg/src/sql.rs`: two functions;
  - `pg/Cargo.toml` and `pg/Cargo.lock` (version 0.1.1, the owner's provisional choice; R22,
    RC-M3);
  - `pg/src/testing.rs`: `test_in_flight`, `test_free_pages`,
    `test_swap_recycle`, `test_last_merge`, `test_last_merge_sites` (RC-I9),
    `test_next_chain_id` (RC-I1), `test_forget_slots` (RC-I18), `test_claim_private`,
    `test_fill_in_flight`, `test_remove_cache_file`, `test_fragment_free`, `test_write_claimed`
    (M4), `test_twin_rows` (I5, with its statistics check, I17), revision 13's
    `test_claim_holds` (I11), `test_page_map` (I12), `test_segment_metadata` (I9) and
    `test_held_interrupts_registration` (M1), and the GUCs
    `bitbm25.test_cancel_after_bytes`, `bitbm25.test_error_in_cleanup`,
    `bitbm25.test_error_at`, `bitbm25.test_merge_relabel_tid` (I5, I26),
    `bitbm25.test_publish_polls` (I3), `bitbm25.test_stamp_mismatch` (I3),
    `bitbm25.test_stop_after` (I6), `bitbm25.test_skip_pruned_credit` (I9) and
    `bitbm25.test_skip_scratch_attach` (I10); revision 12's `bitbm25.test_halve_am_term` is
    not built (I9); the docs of `test_merge_run` and `test_prepare_run` lose the bridge
    (testing.rs:317–324; RC-I2);
  - `pg/src/test_helpers.rs`: `twin_tables` asserts the plan of each statement that scans the
    table uses that table's bitbm25 index, and compares other statements as metadata (I5, I17);
    `twin_rows` wraps `test_twin_rows`;
  - `pg/t/010_crash.pl`, `t/020_replica.pl`, `t/042_concurrently.pl`, `t/049_insert_waits.pl`
    (d), (i), (j) (RC-M1, RC-M3: (e) is taken), `t/050_pending_records.pl` (the catalog step and
    its skip count), `t/057_verified_maintenance.pl` ((b), (d), (e), moved from Task 9, P9; (f)
    tightened, RC-I18);
  - `pg/src/mutations.rs`: this task's GUCs and points (INVENTORY, mutations.rs:12–43),
    `test_manifest_cap` and `test_pause_chain` among them (RC-M2);
  - `pg/src/write_path_tests.rs`: the claim and flush tests below (RC-M2);
  - `pg/docs/functions/internal.md` and `docs/llms.txt`: every new function, `test_*` ones
    included, since `every_function_has_page` reads both (functions_tests.rs; RC-M2);
  - `pg/README.md`: "Index options"; "How it stores and maintains the index" (inserter merges, the
    memory bound, the equality contract, the counters, `ALTER EXTENSION .. UPDATE`, the per-cleanup
    guarantee). The item "That covers the extension's own locks" (README.md:380–384) names only
    the structure lock and a cache file's builder lock; it gains the merge lock (RC-M1, the
    Task 8 carry): a page lock on block −1 of the index, which an inserter's merge tries without
    waiting and skips when it is busy, and which VACUUM's bulk delete and merges wait for in
    Postgres's lock queue; and publication, which polls the structure lock as the item above
    describes but gives up after 16 sleeps (about 135 ms), leaving its merge for a later
    statement;
  - `docs/llms.txt`.
- Create:
  - `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` (R22; RC-M3: `pg/sql/` doesn't exist at Task 9's head);
  - `pg/specs/insert_merge.spec`, `pg/expected/insert_merge.out`;
  - `pg/t/051_insert_merge.pl`, `pg/t/052_segment_accounting.pl`, `pg/t/056_deferred_commit.pl`;
  - `pg/docs/functions/backend_merges.md`, `segment_count.md`.
- open-search-bench (`wp-bench`):
  - `bench/writes.py`: `accounting()` per R18 (anchors, every generation replayed, every sample
    matched, the census required and reconciled exactly per table, an abort after `cleanup-end`
    ambiguous, operations keyed by (index, op) and grouped by (table, op), one decimal op format,
    the global identity apart from each operation's contribution) (C5, I1, C9, I14);
    `MERGE_COLUMNS` gains `publish_busy` and `extended_blocks` and loses `scratch_peak_bytes`
    (RC-I8), and `OUTCOMES` gains `publish_busy` (writes.py:496–500; C10); `observe_txn`
    (writes.py:594–604) reads every observer of a transaction in one combined SELECT, on both
    binaries (RC-I21); each run's record exports its raw `backend_merges`
    deltas as `merge_counters` (merges, refused and publish_busy among them), not only
    statement counts (writes.py:700–730; C18), with its `run_id`: workload (the command),
    variant (the schedule within the command: `goal`, `autovacuum`, `mixed_reader` and so on,
    set by the run, never derived from the command; I17), seed, fsync, build (the package's
    digest) and repetition (`--repetition`, 1-based, which the gate passes to every run; C23);
    an (index, op) key opened twice in one evidence interval is rejected (`duplicate-op`, M16);
    `T9_KINDS = ("t9",)`: `index_options` gives a `t9` binary `pending_analyzed` and never
    `merge_on_insert`, which Task 9 lacks, and refuses a tuple with merge on (Step 4);
  - `bench/writepath.py`: `waits` runs the publication case on both binaries, W0's record naming
    the operation it waited on (I8, carried from Task 5), head's through the publication gate,
    and each record rejected unless its wait deltas show the intended path alone (R29, I16); the
    disk records read `measure_scratch_server` on both binaries and set `scratch_server_wide`
    true only when the meter answered without `scratch-meter-incomplete`, recording the error as
    `scratch_scope` otherwise (writepath.py:986–990; I8, I10), and the storage record adds
    `measure_mappings`'
    `unlinked_bytes` sampled in writer, reader and manual-VACUUM sessions (I18), on every tuple
    (I23); `outcomes` reaches each outcome deterministically, `publish_busy` through a holder and
    the publication gate, and marks those runs injected (I22), and records the `publish_busy`
    statement's gate release and W0m's statement start (C18); `cold_race` runs Task 11's cold
    cache race on both binaries (I23), over an index of exactly two segments that VACUUM merges,
    their cache files removed after a restart, so the queries and VACUUM's merge open the same
    cold inputs; its record keeps `segments.count` before and after and each query's and the
    VACUUM's start and end (I16); every record carries `run_id` as writes.py's do (C23);
  - `bench/writepath.py` and `gates/gate-wp/writepath.sh` (the tracked copy; the live script is
    `/Volumes/ExternalData/exp/gate-wp/writepath.sh`, RC-M2): the
    pressure case's server gets its own `shared_buffers` (writepath.sh:69–88 sets 1GB for all;
    RC-I21); new commands `extending_readers` (I36), `reader_release` (RC-I21, I16), `cold_race`
    (I23) and `release_paths` (Step 4, revision 13), each registered in `COMMANDS` and
    `HANDLERS` (writepath.py:41–42, 996–1002) and in the script's `COMMANDS` and usage lines
    (writepath.sh:5–6, 20; I43); `insert` (`cmd_single`) reads `pg_relation_size` of the index
    after each timed statement, outside its timing, and splits its statements into `tail` and
    `new_page` by whether the file grew, each split with its own p50 and p99 (Step 4).
    `writepath.sh` and `setup.sh` accept a third side, `t9`: `setup.sh install t9 <rev>` builds
    this task's base commit (Task 9 plus the bulk-delete fix) as a release build into `pg-t9`,
    and `writepath.sh <command> <name> t9` runs it as binary `t9` with the tuple as given (merge
    off), release builds only (Step 4). `extending_readers` runs on measure builds (I44):
    - Eight sessions run top-10 queries in a closed loop, each query's start and end recorded in
      Unix µs from the host's clock, which is the server's. Flushing writers run beside them.
      Head's merge-on runs: their merges claim cap-sized outputs. Merge off (the control, and the
      merge-off rows) and on W0m: their flushes claim.
    - Three cases. Empty: no free pages. Fragmented: a deterministic release schedule (alternate
      segments merged by VACUUM) leaves at least 500 free runs, read from
      `measure_manifest_state`'s `free_runs`. Pressure (I45): the server started with
      `shared_buffers = 16MB` and 8 more writers inserting without pause; valid only if client
      backends evicted and wrote dirty buffers during it (`pg_stat_io`, backend type `client
      backend`, context `normal`: `evictions` and `writes` deltas > 0).
    - Each writer drains `measure_extension_windows()` after every statement, so the record keeps
      every window with its kind, site, blocks, start and end.
    - The intended kind is `merge` on head's merge-on runs and `flush` on every other side. A
      reader query counts at a site if it overlaps a window of that kind at that site, and the
      record keeps four exposure counts apart, `extend`, `hold`, `swap` and `publish` (I15,
      revision 13: revision 12 accepted overlap with any of three, so a hundred extension
      overlaps and no publication passed). A case is valid only if each of the four counts
      reaches 100 (the case runs until they do, or its time cap makes it invalid), and the
      windows' blocks of every kind, `append` included, summed over every writer, equal the
      index's growth over the case (`pg_relation_size` at its start and end ÷ BLCKSZ), so no
      extension goes unattributed. The fragmented case's `hold` count is the cost it exists to
      measure (its in-hold `free_now`). A query that overlaps only other kinds (an append's
      page, a flush beside a merge) never counts. On head's merge-on runs the `merge` windows'
      blocks also equal the `backend_merges` `extended_blocks` delta. The merge-off rows cover
      small claims: each `hold` window's `pages` is recorded, and the record keeps their
      distribution, so a run whose flush claims aren't small is seen. A p999 row reads a case
      only with at least 10,000 counted queries (10 / (1 − 0.999)); fewer makes the run invalid
      (missing, R28);
    - The same schedule runs on release builds as `reader_release` (RC-I21): no windows exist
      there, so every reader query of the case counts, with no overlap filter. It times the
      measure build's attribution on the binary that ships. I16 (revision 13): a merge-on
      record is valid only if each writer's `backend_merges` `merges` delta is above zero and
      `index_info`'s `segments.count` and `generation` changed during the case, so a run with no
      merge can't pass; its p999 needs the same 10,000 queries;
  - `bench/tuples.py` (C10, C14): `OUTCOMES` gains `publish_busy` (so `outcome_p99`/`outcome_max`
    gain its case, `publish_busy` excepted, which gets its own measure-build row
    `publish_busy_p99`/`publish_busy_max` (F, baseline W0m), and `outcomes_deterministic` (C,
    zero, measure) counts the outcomes the workload missed; C18); `mapped_cache_storage`'s
    predicate becomes `_always` (tuples.py:294; C18).
    - **The ceiling's run identities** (C23). `RunId(workload, variant, seed, fsync, build,
      repetition)` (I17, revision 13: `variant` names the schedule, since the goal, autovacuum
      and mixed-reader runs all come from one command, `writes`), and `Member` gains `run_id:
      RunId | None`, None for every other row. `_to_json` and `_from_json` (tuples.py:462–472)
      carry every field, so an identity survives the evidence store. `CEILING_RUNS` declares the
      (workload, variant) pairs, seeds and fsync settings the row reads (the goal runs at both
      fsync settings, the autovacuum and mixed-reader runs); `ceiling_runs(t, n)` gives their
      identities for repetitions 1..n, build the evidence set's release digest.
    - `Evidence.runs(t, key)` groups the matching members by identity. Two members of one
      identity with the same counters are one run (a re-append); with different counters,
      `ValueError` names the identity.
    - `ceiling_decision(ev, t, row, amendments) -> Decision | None` takes n₂'s identities if all
      are present, else n₁'s, else returns None (missing). It sums each identity once and calls
      `decide`, with the amended limit if any, on the one pair ((0, 0), (Σ publish_busy,
      Σ exposure)).
    - `_state` (tuples.py:590–615) calls `ceiling_decision` once for a row of kind `"ceiling"`,
      in place of `ev.get(..).decision` and its amendment branch; None counts as missing. A
      stored member's precomputed decision is never read for the ceiling.
    - `ROWS` gains `publish_busy_rate` (class C, a new kind `"ceiling"` with limit 0.01 and
      baseline `"self"`); four merge-on reader rows `extending_reader_p999_w0`,
      `extending_reader_max_w0` (baseline `"w0"`), `extending_reader_p999_control` and
      `extending_reader_max_control` (baseline `"control"`), `_m_on`, registered as the WAL rows
      are (tuples.py:240–247) and not in `CONTROL_ROWS` (C14: `_needs` filters by `applies`
      first, tuples.py:567–576, so a merge-on row there is never required); and two merge-off
      rows `extending_reader_flush_p999` and `extending_reader_flush_max` (baseline `"w0"`,
      `_m_off`, a new predicate), in `CONTROL_ROWS` (I45). `CONTROL_ROWS` gains four rows in
      all: these two and their release twins below (I17). Every reader row is class G, n/c,
      `build="measure"`, with cases `("empty", "fragmented", "pressure")`.
    - Each of the six reader rows has a release twin (RC-I21), `reader_release_p999_w0`,
      `reader_release_max_w0`, `reader_release_p999_control`, `reader_release_max_control`
      (`_m_on`) and `reader_release_flush_p999`, `reader_release_flush_max` (`_m_off`, in
      `CONTROL_ROWS`), same class, baselines and cases, `build="release"`, read from
      `reader_release` records. The measure row attributes; the release twin confirms on the
      shipped binary. A tuple is eligible only if both pass (Build kinds).
    - The cold race's `cold_race_p99`, `cold_race_max` (F, W0, all, n/c) and
      `cold_race_unlinked_bytes` (C, zero, all) (I23).
    - `decide` (tuples.py:390–415) dispatches `"ceiling"` before its missing-value test and
      passes iff hx > 0 and he / hx ≤ the limit, zero exposure being missing. It judges the one
      pair `ceiling_decision` hands it (C18, C23).
    - `OBSERVERS` gains `measure_scratch_server` (w0m, head-m@T11), `measure_extension_windows`
      (w0m, head-m@T11; I44), `measure_anchor`, `measure_publication_gate` and `measure_claims`
      (head-m@T11);
  - `bench/summary.py` (C10, C14): `NEEDS["outside_peak"]` becomes `{"measure_scratch_server"}`,
    and `_disk_ctx` (summary.py:293–299) keeps reading `scratch_server_wide` and `scratch_scope`,
    now set by the meter's answer (I10). `NEEDS` gains the six `reader_release_*` twins, read
    from `reader_release` records (I16).
    `ceiling_members(records, t, digests)` emits one `Member` per run, with its `run_id` and the
    pair ((0, 0), (publish_busy, merges + refused + publish_busy)) from `merge_counters`; it
    rejects a record without `run_id` and skips injected ones (I22, C23), and `members` skips the
    ceiling row. `NEEDS` gains the reader rows (from `extending_readers`, valid per case as
    above; I22, I36, I44) and the cold-race rows. The storage extractor takes the largest of the
    writer, reader and VACUUM sessions' samples (summary.py:470 read the writer's last; C18).
    `waiting_publication`'s head side gains `measure_publication_gate`, and the row extractors
    (summary.py:415–430) read the new rows;
  - `bench/pertask.py` (new; Step 4, revision 13): its table of paths (case, split, statistic,
    baseline side `t9` or `base`, the row it is judged as) is the only list of what Step 4
    covers. It reads a set of `writepath.sh` records (HEAD and a baseline, or a baseline against
    itself for calibration), pairs them in R28's order, checks each record's evidence, forms
    each path's per-run statistic, and calls `tuples.calibrate` and `tuples.decide`; it prints
    the ledger table (m, U, Lo, verdict, cost) and exits nonzero on any `fail`, `cost`,
    `invalid` or missing path;
  - `gates/gate-wp/pertask.sh` (new, tracked copy beside writepath.sh): for one path, runs the
    A/A set, then HEAD's pairs, through `writepath.sh` in R28's order, n₁ pairs and then n₂
    when `pertask.py` says `needs n2`, and calls `pertask.py` on the records;
  - `tests/test_writes.py`, `tests/test_writepath.py`, `tests/test_summary.py`,
    `tests/test_writepath_commands.py`, `tests/test_pertask.py`: R18's controls, the waits case,
    the registry's controls, the commands' registration and Step 4's decisions (below; RC-M2).
- `piece-wp-w0m` (W0m, Task 5's branch): the engine's scratch observer and
  `measure_scratch_server`, as on head (I8); `structure_lock_waiting(rel, path)` with its two
  callers passing threshold (pending.rs:163) and `extend` (descriptor.rs:892), and
  `measure_waits` with head's columns, polls and publication 0 (I21); `measure_mappings`'
  identity test, `unlinked_bytes` and `metadata_bytes`, so it returns head's five columns
  (69b3852:pg/src/measure.rs:232 has three; I23, RC-I12); `free_runs` appended to
  `measure_manifest_state`'s five columns (69b3852:pg/src/measure.rs:256–261; I43);
  `measure_extension_windows` with head's six columns at W0m's extension sites, with the kinds
  append, flush, manifest, vacuum and other and the sites extend, hold, swap and publish (I44,
  RC-I20, I15); the scratch meter's missed atomic, load-time observer, exit callback and safe
  reset, as on head (I10); `observe_txn`'s one combined SELECT (RC-I21); and the engine's
  `tests/scratch_observer.rs` (RC-I7), run with `--features measure`. W0m has no inserter merge,
  so its meter's TAP check uses two concurrent `CREATE INDEX` builds whose sort spills to
  scratch: sampled while both run, peak ≥ live ≥ base plus the two builds' scratch files' sizes
  (listed from their directories) within a page each, and live back to base after both (I10).

**The built Task 9 this task starts from** (revision 12, RC-C2). Task 9 is built (764e0f6 on
`piece-wp`, plus the bulk-delete fix that lands before this task starts). The contract's
`merge.rs`, `cache.rs` and `view.rs` blocks are its interfaces as built, with this task's
changes marked; where revision 11 named an interface the code doesn't have, the contract now
names the built one. What revision 11 left open here is closed:
- **I37, the admission context.** One `Admission` (merge.rs:413) per admitted run serves the
  claim's `admit` and publication's re-check, and its `check` refuses an encoded manifest over
  `INSERT_MANIFEST_BYTES` at both. Task 10 deletes the bridge from it (RC-I2) and moves the
  chain ID into the first admitted hold (RC-I1); t/051 (n) and (o) test both.
- **I38, the attempt scope.** `AttemptScope::pruned` keeps the earlier peak (measure.rs:138–168).
  `plan`'s `pruned` callback feeds it (RC-I11). `disarm` (I2) follows Task 9's `PathBuf` fix.
- **I39, admission outcomes.** `PlanningRefused` and `Refused` are split (merge.rs:376–404).
  Task 9's `rejections_remember_every_over_budget` and `deferred_planning_bounded` exist and
  stay Task 9's (RC-C3); this task adds `insert_below_planning_floor`,
  `insert_left_over_budget` and the `insert_*_limit_reached` tests, and t/051 (k) uses the
  second.
- **C19–C22, the class table.** The engine's terms are `PreparedMerge::estimate_terms`
  (src/prepared.rs:704). The AM classes are validated per site (R14, RC-I9), never by the
  half-estimate witness.
- I40 and I41 are the engine's; no Task 10 text depends on them.

**Interfaces:** the contract's `merge.rs`, `alloc.rs`, `chain.rs`, `manifest.rs`, `cache.rs`, `am.rs`
and `sql.rs` blocks.
```rust
fn test_in_flight(index: pg_sys::Oid) -> TableIterator<'static, (name!(owner, i64), name!(pages, String))>;
fn test_free_pages(index: pg_sys::Oid) -> String;
fn test_swap_recycle(index: pg_sys::Oid);
/// This backend's last inserter attempt (test builds; RC-I17: a pg test reads it in its own
/// transaction, so single-session checks need no server log). Columns:
/// - outcome, chain_ids_taken, claimed_pages, holds, extended (Task 10's revision 11);
/// - budget, estimate: the admitted run's estimate, NULL when none was admitted (M17);
/// - heap_peak: the attempt scope's peak above its base (C17);
/// - inputs: the admitted run's chain ids, comma-separated, '' if none;
/// - reached: the last state entered (planning, assembled, claimed, copied, finished,
///   installed, swapped);
/// - stopped_at: the check that saw a pending interrupt (R7's names), '' if none (RC-I15, RC-I16);
/// - limit: the planning limit reached (probes, maps, prepares, examined), '' if none (RC-I14);
/// - walked_pages: the manifest pages the walk read (RC-I15);
/// - free_scans, max_hold_extended: the claim's `ClaimStats`;
/// - probes, maps, prepares, examined_bytes: PlanStats;
/// - probed, checksummed: chain ids in order; prepared: one '{a,b}' per prepared run (RC-I14);
/// - planned_generation: the manifest generation planning read (RC-I5);
/// - output_bytes: the assembled output's length, 0 if none (RC-I7).
/// Revision 13 (I5, I7, I8), all from the attempt's own capture and objects, never recomputed:
/// - manifest_bytes, next_chain_id: `meta.manifest.bytes` and `meta.next_chain_id` at step 5's
///   capture, after the statement's flush and before the merge;
/// - engine, bound, am: the admitted run's E1–E12 sum, its `prepare_bound` (E13) and its six AM
///   terms at manifest_bytes (`estimate` = engine + am); NULL when none was admitted;
/// - need: estimate + FIXED_BYTES for the admitted run, else the newest OverBudget refusal's
///   remembered value plus its AM terms plus FIXED_BYTES, else NULL;
/// - refusal: '' or the kind of the last admission refusal ('planning-floor', 'over-budget',
///   'manifest-too-large', 'header');
/// - limit_charge: the bytes of the charge the examined limit refused, 0 if none.
fn test_last_merge() -> TableIterator<'static, (name!(outcome, String), name!(chain_ids_taken, i64), name!(claimed_pages, String), name!(holds, i64),
    name!(extended, i64), name!(budget, i64), name!(estimate, Option<i64>), name!(heap_peak, i64), name!(inputs, String), name!(reached, String),
    name!(stopped_at, String), name!(limit, String), name!(walked_pages, i64), name!(free_scans, i64), name!(max_hold_extended, i64),
    name!(probes, i64), name!(maps, i64), name!(prepares, i64), name!(examined_bytes, i64), name!(probed, String), name!(checksummed, String),
    name!(prepared, String), name!(planned_generation, i64), name!(output_bytes, i64), name!(manifest_bytes, i64), name!(next_chain_id, i64),
    name!(engine, Option<i64>), name!(bound, Option<i64>), name!(am, Option<i64>), name!(need, Option<i64>), name!(refusal, String),
    name!(limit_charge, i64))>;
/// I11: this backend's claim holds since the last call, one row per hold (alloc.rs contract).
fn test_claim_holds() -> TableIterator<'static, (name!(claim, i64), name!(kind, String), name!(hold, i32), name!(recorded, String),
    name!(free_scans, i32), name!(hold_extended, i32), name!(pre_extended, i32), name!(extend_calls, String))>;
/// I12: every block in [0, max(meta.blocks, the file's length)): its state (live:<kind>,
/// pending, free, retired, in_flight, released, spare past meta.blocks, unaccounted), the chain
/// id for live and retired blocks (0 for a retired manifest or overflow chain, as test_retired),
/// and whether the block is in the file. Read under the structure lock, so it is one snapshot.
fn test_page_map(index: pg_sys::Oid) -> TableIterator<'static, (name!(block, i64), name!(state, String), name!(chain_id, i64), name!(in_file, bool))>;
/// I9: `Segment::metadata_bytes` of the segment's header, mapped or read for the call.
fn test_segment_metadata(index: pg_sys::Oid, chain_id: i64) -> i64;
/// M1: run as a fresh backend's first statement. Enters and leaves `HeldInterrupts` and reports
/// whether the wait events were registered before HOLD_INTERRUPTS, and the holdoff count when
/// registration ran.
fn test_held_interrupts_registration() -> TableIterator<'static, (name!(registered_before_hold, bool), name!(holdoff_at_registration, i32))>;
/// RC-I9: the last attempt's A1–A6 sites. For each AM class, its charge (`am_terms` at the
/// attempt's manifest size) and the heap its site held above the site's entry level (the
/// `am_site!` scope's peak; measure builds). The attempt's total stays `heap_peak`.
fn test_last_merge_sites() -> TableIterator<'static, (name!(class, String), name!(charge, i64), name!(peak, i64))>;
/// RC-I1: the metapage's next chain id, read under a share lock, so a test can show an attempt
/// refused at admission took none.
fn test_next_chain_id(index: pg_sys::Oid) -> i64;
/// RC-I18: drops this backend's SEGMENTS and EXCLUSIONS slots for the index (`view::forget`,
/// view.rs:624), so its next query maps every file afresh.
fn test_forget_slots(index: pg_sys::Oid);
fn test_claim_private(index: pg_sys::Oid, pages: i32) -> String;         // a claim under the current (sub)transaction, never linked;
                                                                         // logs its "bitbm25 claim:" line with the record's LSN first (I15)
fn test_fill_in_flight(index: pg_sys::Oid, leave_bytes: i32);            // fills the metapage's in-flight list to leave that many bytes
fn test_remove_cache_file(index: pg_sys::Oid, chain_id: i64);            // removes this server's cache file for that segment
fn test_fragment_free(index: pg_sys::Oid, runs: i32);                    // splits the free list into that many one-page runs (C17)
/// M4: `len` deterministic bytes through try_claim, ChainWriter::with_pages and a read-back,
/// then released; the claim's holds, its pages, the blocks it extended (pre_extended +
/// hold_extended, I30), and whether the read-back matched.
/// I11: `claim` is its number in `test_claim_holds()`, whose rows give the split totals.
fn test_write_claimed(index: pg_sys::Oid, len: i64) -> TableIterator<'static, (name!(claim, i64), name!(holds, i32), name!(total, i64), name!(extended, i64), name!(readback_ok, bool))>;
/// I5: 'ok' if `a` and `b` (opened by OID) answer every query with the same rows, all of them, and
/// score bits; queries on any field, phrases included; else the first difference.
/// I17: with `scores`, the two indexes' statistics for the queries' terms (rows, total lengths,
/// document frequencies) are compared first, and a difference is 'stats-differ'; without, rows only.
fn test_twin_rows(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>, scores: bool) -> String;
// test_holdoff_count() -> i32 is Task 9 Step 0's (C7)
// GUC bitbm25.test_error_at (string, a point's suffix: 'after-claim', 'finish', 'installed',
//   'before-meta', 'after-meta', 'refusal'): raises ERROR there ('before-meta'/'after-meta': just before and just
//   after update_meta inside swap_then; 'after-meta' runs after on_commit); '' = off (I2)
// GUC bitbm25.test_merge_relabel_tid (checked string '<from>=<to>', two packed ids): the inserter merge writes live
//   row <from> under <to>, an unused TID between <from>'s neighbours, statistics unchanged; '' = off. The twin
//   oracles' negative control (I5, I26). I13: applied only through the engine's `oracle::set_merge_relabel`, at the
//   E3 id construction in `assemble` (src/prepared.rs:1168–1175), set before assembly and cleared after it
// GUC bitbm25.test_publish_polls (i32): replaces INSERT_PUBLISH_POLLS; 0 = the constant (I3)
// GUC bitbm25.test_cancel_after_bytes (i32): the AM writer reports a stop after that many bytes (pg tests can't park); 0 = off
// GUC bitbm25.test_error_in_cleanup (string: an index name, resolved with to_regclass): aminsertcleanup raises
//   ERROR for that index right after `Attempt::arm` (step 2; I6), after any merge of an earlier index;
//   '<name>:after-claim' raises instead right after the attempt's first claim, inside the region; '' = off
// GUC bitbm25.test_cancel_after_bytes (i32) also takes -1: the stop is reported at publish's last check, and -2: at
//   the explicit check after Writing::finish, before the structure lock (RC-I16)
// GUC bitbm25.test_error_at also takes 'between-holds': raises after the first hold of a claim of more than 64
//   pages, whether it recorded pages or not, and before the extension calls (RC-I8; I11)
// GUC bitbm25.test_stamp_mismatch ('' | 'plan' | 'draft'): fails only `stamp_matches()` at planning, or only the
//   merge draft's check (I3); the file is never touched
// GUC bitbm25.test_stop_after ('' | '<probe|checksum|prepare>:<n>'): `HeldInterrupts::pending()` is true once the
//   n-th such operation of the attempt has completed (I6)
// GUC bitbm25.test_skip_pruned_credit (bool): the attempt's `pruned` callback does nothing (I9's control)
// GUC bitbm25.test_skip_scratch_attach (bool): the next entry point skips `scratch_server_attach` (I10's control)
// GUC bitbm25.test_manifest_cap (string: decimal bytes, checked; '' = INSERT_MANIFEST_BYTES) replaces the bound at
//   planning and both locked checks; GUC bitbm25.test_pause_chain (checked string: a decimal u64 chain id; '' = off)
//   parks `bitbm25-chain-after-first-page-of`. Neither exists at 764e0f6: this task adds both, with their
//   mutations.rs inventory rows (RC-M2)
```
`aminsertcleanup(index, info)`, step by step (§4.3; R5, R7, R14, R19, R31). Revision 13 fixes
where the metadata comes from, who owns the scope, and when each guard goes (I1):
1. Read `info->ii_AmCache` and set it to NULL first. Return unless it was set and
   `merge_on_insert(index)`.
2. `Attempt::arm(index)`: it enters `measure::Who::Inserter` and owns the `WhoGuard`, and in
   measure builds calls `measure::scratch_server_attach()` before anything can write scratch
   (RC-I7, RC-I19, I10). From here every exit is counted by the Attempt's Drop (I6), so
   `test_error_in_cleanup`'s entry form raises right after this step.
3. The merge lock: `merge_lock(index, false)`, or in test builds with
   `bitbm25.test_skip_merge_lock` on, `MergeGuard::bypassed(index)` (I4). Busy: `skipped_busy`.
4. `HeldInterrupts::enter()` (registers the wait events, then `HOLD_INTERRUPTS`; I3, RC-C1).
5. The one metadata capture: `meta = read_meta(index)`, then `desc = read_descriptor(index,
   &meta)` (descriptor.rs:902–928). The insert path keeps neither for cleanup (am.rs:183–217
   reads both per row in a temporary context), so cleanup reads them once here. A descriptor
   cache hit is a hash lookup. A miss (a concurrent `descriptor::extend` gave the schema a new
   chain) reads and decodes the schema chain, bounded by the schema's encoded size, into the
   per-backend descriptor cache, which outlives the attempt and so is not charged to it (the
   scope opens in step 6). `HeldInterrupts::pending()` is then asked once: set ends the attempt
   `interrupted` with `stopped_at = 'descriptor'`. The attempt records `meta.generation`,
   `meta.manifest.bytes` and `meta.next_chain_id`, which the trace and `test_last_merge` report
   (I5, I7).
6. `attempt.open_scope()`, the attempt's only `AttemptScope::open()` (C17, I1). The budget is
   `merge::budget()` (R14). Then `plan(index, &desc, &meta, budget, HeldInterrupts::pending,
   &mut attempt.stats, &mut |f| attempt.scope.pruned(f))` (RC-C2), whose order is R19's:
   - `cache::stamp_matches()`, false is `deferred_planning` with nothing probed (RC-I3);
   - `planning()`: a manifest above `INSERT_MANIFEST_BYTES` or its decode over the budget is
     `deferred_planning` (A1, A2); then it is read once with the stop (`read_manifest_with`);
   - `drop_planner_slots` and `prune_slots`, then `pruned` with what they freed (RC-I11), then
     the stop (I2);
   - grouping with `Examiner`: above-cap entries are barriers before any probe unless already
     verified (RC-I4); every other entry is probed through `map_raw`, the stop asked before each
     (I2), its header admitted (A3) before it is built from, else `deferred_planning`;
   - `candidates(.., Some(insert_cap(flush_bytes, max_merged_kb)), .., target, Who::Inserter,
     || ex.tick())`, skipping runs with a remembered miss, and runs whose remembered `over`
     entry `admits` still refuses with the current AM terms (I4, I12, I19, I31). Grouping
     consults the misses before it probes.

   R7's work-bound table gives every loop's stop or bound (RC-I15).
7. Newest first, R19's checks within its limits: input reasons, mapped, verified, then
   `prepare_bound` and `admits`, `prepare()` and `admits` (R14). Each rejection adds to its
   counter. A miss goes to `Rejections`, and so does an `OverBudget` run's estimate or lower
   bound with its inputs' metadata (I31). The first passing candidate proceeds with its
   `Prepared` and `Admission`; if none, `no_run` (and the wrap clears the misses); if a limit
   ran out, `deferred_planning`. PlanStats holds the counts on every exit (RC-I8). `plan_us`
   covers steps 5–7. The decoded manifest is dropped here.
8. `merge_run(index, prepared, &admission, &held, &guard, &mut attempt)`, through R7's states
   (RC-C2):
   - It logs `phase=selected` from `prepared`, `admission` and step 5's recorded size (trace
     on; RC-I9, I7).
   - `PreOutput`: the prepared merge, with its `scratch`, `output_limit(cap)`,
     `scratch_limit(cap)` and the stop, runs `assemble()`. `AssembleFailure` decides:
     `merge-scratch-limit` is `output_over_cap`; the engine's interrupted refusal is
     `interrupted` (RC-I16); nothing is taken. `merge-batch-bound` means an encoder exceeded
     its own bound, a bug, so it is raised as an internal ERROR (XX000) and the attempt ends
     `errored`, which the zero row catches (I13).
   - The point `-before-claim-lock`, then `begin_writing`: one `try_claim` of the exact page
     count with R14's `admit` and `TakeId::InFirstAdmittedHold`, the file extended before the
     metapage hold (R14). The first hold that passes `admit` and room takes the chain ID
     (RC-I1), and the attempt records it on every exit (I5). An `Err` is `Cancelling` with what
     earlier holds recorded, `interrupted` for `Stopped` and `deferred_planning` for `Full` and
     `Grown` (I32, C16).
   - `Writing::copy` (1 MiB at a time with the stop, teeing a `Draft::stream_unrepaired` draft;
     I3), then `finish`: the chain writer, the draft and `flush_wal`, then the point `-finished`
     and its explicit check (RC-I16). The scratch directory is dropped once `finish` returns.
   - In measure builds with `measure_publication_gate` set, the gate (I16). Then the structure
     lock by `structure_lock_polling(index, Waiter::Publication, Some(&abandon))` (R4), where
     `abandon` is `HeldInterrupts::pending()` or `polls >= INSERT_PUBLISH_POLLS` (M7), asked in
     that order, with its own `Cell<u32>` count (`Wait.polls` is measure-only), and records
     which in a `Cell<Option<Outcome>>` (I32), into a local `StructureGuard`; the wait in
     `publish_wait_us`. Abandoned: `Cancelling` with the recorded outcome, `interrupted` or
     `publish_busy`. Then the swap's admission (R14, C16): `admission.check` at the manifest's
     encoded size, fixed while the lock is held; else `Cancelling` with `deferred_planning` and
     the `phase=grown at=swap` line.
   - `Finished::publish(self, &guard, &mut attempt, delta)` (R8's sequence; the contract gives
     each ending and when `Installed` goes): `Ok((Swapped, DirSync))` is `merged` or `refused`
     (with the LOG line), already counted by `on_commit` (I13); `Err(Cancelling)` is a cancel
     after install. A refusal advances the generation and publishes the claims unused (RC-I5).
   - The `StructureGuard` is dropped as soon as `publish` returns. On `merged`, `DirSync::sync()`
     runs and then each input's slot is dropped (`view::drop_slot`; R19, M2).
9. On any `Cancelling`: `Cancelling::release` explicitly (R7), and the outcome it carries.
10. `attempt.end(outcome)`; the Attempt is dropped there, which adds its counters once (I6);
    then the `MergeGuard` is dropped (unlock), then `HeldInterrupts` (resumes, its count
    checked), then `CHECK_FOR_INTERRUPTS`.

Injection points: R7's for the inserter merge, `bitbm25-insert-merge-planning` before the
manifest read (I3's test) and `-before-claim-lock` before `try_claim` (C16), and alloc.rs's
claim points after every claim's repair and after each extension call of a claim over 64 pages,
no lock or pin held (R14, I29): `bitbm25-merge-claim-repaired` and
`bitbm25-merge-claim-pre-extending` for the inserter merge's claim, `bitbm25-claim-repaired`
and `bitbm25-claim-pre-extending` for every other (RC-I17); and pending.rs's
`bitbm25-append-repaired` after an append's repair of a short file, before it locks the metapage
again (I42). VACUUM's keep theirs.
With `bitbm25.trace_swaps` on, `-assembly` is preceded by the `phase=selected` line, and the
claim is followed by its `phase=claim` line and then `-after-claim`, outside the metapage lock
(I7, I15).

- [ ] **Step 1: Write the failing tests.**
  - pg tests (`write_path_tests.rs`; `max_mutable_segment_size = 131072`, `merge_on_insert = true`
    unless said). RED:
    - `insert_merge_once_per_statement`: one `INSERT .. SELECT` of 40,000 `entropy_text` rows.
      `backend_flushes()` rises ≥ 2, `attempts` and `merges` by exactly 1. `test_twin_rows`
      against a merge-off index on the same table is `ok` (I5).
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
      - `cleanup` on both. Now `twin_bits` reports a difference, and each index matches the
        heap-based `test_check` on its own.
    - `insert_merge_respects_cap`: a 2 MB segment in `merge_plan`'s tail group is never an input;
      `left_over_cap` ≥ 1.
    - `insert_merge_respects_target` (I4/I12): 10 flushed segments with a target of 8 → the merge
      takes only the newest 3 members of its run, and `segment_count` is 8 after. I8: asserted
      from the record, `inputs` are exactly the three newest chain ids of the run
      (`test_manifest` order) and their sizes are `test_manifest`'s.
    - `newest_over_budget_tries_older` (I4/I12), under one descriptor: the older run's two
      segments hold 200 short rows each; the newest run's two hold rows of the same total bytes
      with positions on and one term repeated 20,000 times per row, so its prepared need is larger.
      `test_prepare_run` reports both runs' `estimate` first, publishing nothing, so
      both stay for the real attempt (M12; the fixture checks the estimates differ by ≥ 2×), and
      `maintenance_work_mem` is set at their geometric mean, a margin the statement's own flush
      can't cross (I7): the newest is `left_over_budget`, the older merges. I8: the record's
      `inputs` are the older run's chain ids, its `need` ≤ `budget`, and the newest run's
      remembered value exceeds the budget (`REJECTIONS`, in-crate).
    - (`over_budget_recovers` is TAP, t/051 (k): its fixture holds a snapshot in a second session,
      I19.)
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
        both indexes equal a third, merge-off index on the table (`test_twin_rows`).
    - (`deferred_failure_keeps_merge` is TAP: `t/056_deferred_commit.pl`, below, I15.)
    - Budgets below and above the planning floor (C10, RC-I13, RC-C3: Task 9 already has a
      `budget_underflow`, merge_tests.rs, so these take new names). The floor is `planning()`'s
      need, (K_READ + K_PLAN) × E + `FIXED_BYTES`, at least 4 MiB:
      - `insert_below_planning_floor`: `SET maintenance_work_mem = '1MB'` → outcome
        `deferred_planning` at `planning()`; `test_last_merge()` shows probes 0, prepares 0,
        `chain_ids_taken` 0, no pages, `budget` 1,048,576, `estimate` NULL (M17) and `refusal`
        'planning-floor'; `test_next_chain_id(idx)` after the statement equals the record's
        `next_chain_id`, captured after the statement's own flush took its IDs (I5);
        `left_over_budget` and `over_count` unchanged. No panic and no claim.
      - `insert_left_over_budget`: a budget above the floor and at most half the run's need, read
        as `test_prepare_run` + `FIXED_BYTES` before the statement (M12; the 2× margin keeps the
        statement's own flush from crossing it, I7) → outcome `no_run`, `left_over_budget` 1,
        `refusal` 'over-budget', the record's `need` > `budget`, the run remembered
        (`over_count` + 1), nothing claimed. Raising the budget to twice the need: the next
        attempt prepares the run again and merges it.
    - `kb_conversion`: at `maintenance_work_mem = '64MB'` (a setting, which takes units; M22),
      `test_last_merge().budget` = 67,108,864, and a merged run's `estimate` + `FIXED_BYTES` ≤ it
      (R14).
    - `fixed_bytes_itemized` (R14's A7): the sum of the items Task 10 Step 3 lists (each a
      `size_of` or a named constant, `bitbm25::MERGE_FIXED` among them) ≤ `FIXED_BYTES`.
    - (`rejections_remember_every_over_budget` is Task 9's, merge_tests.rs, and stays there;
      RC-C3. Its changed-exclusion case moves to `planning_reaches_fifth` below, RC-I14.)
    - The planning limits, each reached on its own, so each limit is shown to end the attempt
      (I20, RC-I14; Task 9's `deferred_planning_bounded` stays as built):
      - `insert_map_limit_reached`: a `partition_by` index of 8 ranges × 200 segments whose
        cache files exist. I8: every run a mapping could make eligible is ineligible, so none can
        merge before the limit: each of the newest 80 segments carries an exclusion
        (`test_exclusion_swap`), so every run among them is `Excluded`. `test_forget_slots(idx)`
        first (cold). The attempt's `probed` lists exactly 64 chain ids, all among the newest 80,
        `maps` = 64, `limit` = 'maps' (the 65th mapping was asked and refused at the limit), and
        it ends `deferred_planning` with nothing claimed; the cache directory's files and the
        stamp's `pg_stat_file` (size, modification) are unchanged (nothing built or wiped).
        Absorbs revision 11's `map_limit`.
      - `insert_examined_limit_reached`: warm (every entry already mapped, none verified),
        segments sized so the checksums reach 2 × cap before 64 maps or 256 probes: `limit` =
        'examined', prepares 0, and (I8: `charge` refuses before passing the budget)
        `examined_bytes` ≤ 2 × cap < `examined_bytes` + `limit_charge`.
      - The probe and prepare limits are `missing_files_progress` and `planning_reaches_fifth`.
      - `stamp_mismatch_defers` (RC-I3, I3): the mismatch is injected, never written: with
        `bitbm25.test_stamp_mismatch = 'plan'`, the statement's own flush (before cleanup) sees the
        real stamp and makes its own cache file, and the attempt ends `deferred_planning` with
        probes 0, maps 0 and no build. The cache directory is listed before and after
        (`pg_ls_dir`): every file present before is still there, the flush's added. The stamp's
        `pg_stat_file` size, modification and change times are unchanged. With `'draft'`: the
        attempt merges, no cache file exists for the output's chain id, every other file is
        still there, the stamp is unchanged, and the next query builds the output's file. With
        the GUC off, the next attempt merges with its file. RED: Task 9's draft runs
        `check_stamp_file`, which wipes the root on a mismatch (cache.rs:247–263, 763–769).
    - `scratch_limit_left` (C10): an output whose assembly passes the cap (an input with a 70,000-
      term document widening lengths, with segments sized just under the cap) → `output_over_cap`,
      no chain id, no claim, scratch empty. I8: the record's `inputs` are the fixture's two chain
      ids with `test_manifest`'s sizes, `prepares` 1 and `refusal` '' (admission passed), so the
      refusal came from assembly's scratch limit, not from planning or the budget.
    - `wide_output_left` (C10): `max_mutable_segment_size = 67108864` (cap 256 MiB; M22), then
      `test_widen_paths(idx, 1000)` over two 10,000-row segments, whose combined bytes are
      asserted ≤ the cap first, so the run is a candidate. `test_prepare_run`'s `estimate` E is
      asserted first, with 128 MiB < E + `FIXED_BYTES` ≤ 512 MiB (RC-I2: without the bridge the
      need is the estimate alone; I7: a 2× margin on each side): at `maintenance_work_mem =
      64MB` → `left_over_budget`, nothing taken, the record's `need` > `budget` and `refusal`
      'over-budget'; at `1GB` → merged, its `inputs` the two widened segments' chain ids (I8).
    - `streaming_admits_without_bridge` (RC-I2; RED: Task 9's `check` adds `bridge()`): cap
      256 MiB (`max_mutable_segment_size = 67108864`). I7: the byte boundary is exact only in
      one state, so it goes through the byte-budget adapter, never the GUC. For a small
      two-segment run, with need = `test_prepare_run(idx, inputs)` + `FIXED_BYTES` read in the
      same state, `test_merge_run(idx, inputs, false, need, cap)` merges and `test_merge_run(idx,
      inputs, false, need − 1, cap)` is refused at admission with nothing taken. A cap-sized
      copy (two segments whose output is within 1 MiB of the cap), with its own need read the
      same way, merges through `test_merge_run` at its need with `heap_peak` ≤ its need and
      `heap_peak` < `output_bytes`: the copy streams, so no output-sized buffer is charged or
      held.
    - `not_cached_tries_next`: the newest run's input cache file is removed and
      `test_forget_slots(idx)` drops this backend's slots, so no surviving slot serves it (I8).
      An older run is merged (`left_not_cached` ≥ 1, `inputs` the older run's chain ids), and the
      cache files added are exactly the statement's flush segment's and the output's (their
      chain ids from `test_manifest` before and after).
    - Moved from Task 9 (P9), each through real flushing statements:
      - `barrier_control` (I4/I12, RC-I4; RED: Task 9's `groups` probes X): partitions A and
        B; a segment X in partition B with cap < X.bytes ≤ 2 × cap lies between two small A
        segments in manifest order, its cache file present and unmapped in this backend.
        Attempt 1: X is a barrier and the A run is split (`left_barrier` +1); X's chain id is in
        neither `probed` nor `checksummed`, and `test_mapping_state(X)` is still absent. Then X
        is mapped and verified explicitly (`view::open_verified`, view.rs:431;
        `test_mapping_state` = verified); its bounds are
        asserted to lie in B; the next attempt's `inputs` are exactly the two A segments and no
        merge input comes from B. I8, the already-mapped case: X mapped but unverified (a
        query's header-only open; `test_mapping_state(X)` = ('unverified', t)) is still a barrier
        with no probe and no checksum (X in neither list), and its state and token t are
        unchanged after the attempt; then X is verified explicitly and the attempt after reads
        its bounds from the verified slot.
      - `planning_reaches_fifth` (I20, I31, RC-I14): five runs, the four newest each over the
        budget, the fifth within it. I8, the fixture: `max_mutable_segment_size = 1048576` (cap
        4 MiB, so a 1 MiB key fits), `partition_by` over five ranges with exactly two segments
        each, so each range is one run; the four newest runs' text uses `maxtoken=none` with
        long terms (part 1: many distinct terms, so `prepare` refuses at the estimate; part 2:
        1 MiB keys, so `prepare_bound` refuses), the fifth short rows; ten segments of at most
        512 KiB, so `examine_budget` (8 MiB) is never reached. Asserted from the record before
        anything else: the five runs' members (`probed`, `test_manifest`), each refused run's
        remembered value (`REJECTIONS`) above the budget, the fifth's `need` ≤ `budget`, and
        `limit` 'prepares' (part 1) or '' (part 2). A fixture that misses any of these fails.
        - Part 1, the prepare limit: attempt 1 prepares four, `limit` = 'prepares', `prepared`
          lists the four runs newest first, and it ends `deferred_planning`; attempt 2 skips the
          four by their remembered estimates (I12; none of their chain ids in `probed`) and
          merges the fifth.
        - Part 2, bounds use no prepare slot: the four newest refused at `prepare_bound` (their
          inputs' longest keys 1 MiB). Attempt 1 prepares none of them (`prepared` holds only the
          fifth), remembers each at its bound, and merges the fifth in that same attempt. The next
          attempt probes none of the four.
        - Changed exclusion, read through `REJECTIONS` directly (the test is in-crate): after one
          rejected run's exclusion changes, its old key is gone from `over` and the other three
          keys are kept; the next attempt rejects that run as `Excluded` before any preparation
          (`left_excluded` +1, none of its chain ids in `prepared`). Revision 12's "the next
          attempt prepares only that run" can't happen, since an excluded run never reaches
          preparation; eligibility coming back is t/051 (k)'s, and is not repeated here (I8).
        RED: revision 9 kept nothing for a preparation that failed before its estimate, and its
        fresh decision counted live bytes the cached one didn't, so the two could disagree (I31).
      - `missing_files_progress` (I4; replaces Task 9's `missing_cache_probes_bounded`, whose
        "next attempt at the same generation" never happens in production): consecutive real
        flushing statements, one attempt each, every one moving the generation. Ahead of an older
        eligible run (two cached segments) lie 600 entries in runs of two whose cache files are
        removed (`test_remove_cache_file`). Each statement's own flush lands as an above-cap segment
        (`max_merged_segment_size` lowered after the fixture is built; sizes asserted), so `OverCap`,
        a free reason, is all else in the way. I8: the exact counts depend on the runs each
        remembered miss leaves, so the test asserts the invariants from each attempt's record,
        not revision 12's 256/44 and 256/256/88: every attempt's `probes` ≤ 256; the union of
        `probed` over the attempts before the wrap has no chain id twice; every probed id is a
        removed file's or the older run's; the older run merges within ⌈M / 256⌉ + 1 attempts
        (M the missing entries probed), its `inputs` its two chain ids; the attempt after it
        finds only remembered misses and free reasons, ends `no_run` and wraps; and the one after
        that probes removed files again.
        RED: misses forgotten at each generation make every attempt probe the same 256.
        It runs twice: unpartitioned, and under `partition_by` with 8 ranges, where grouping
        probes for bounds, one probe per missing entry; the same invariants hold, since grouping
        consults the misses first (I12). RED for the second: grouping probes every missing entry
        each attempt.
      - `manifest_cap_defers` (I20): with `INSERT_MANIFEST_BYTES` lowered by a test GUC
        (`bitbm25.test_manifest_cap`), the attempt ends `deferred_planning` without decoding
        (`walked_pages` 0; `test_last_merge().estimate` NULL; `chain_ids_taken` 0).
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
    - `claim_exact` (C17, C3, I10; round 3, R14; replaces `claim_steps_exact`): merges whose
      outputs are one page, one page + 8 bytes, 64 pages + 8 bytes, and cap-sized (the cap 4 ×
      `max_mutable_segment_size`); segment lengths are multiples of 8 (M9), asserted:
      `test_last_merge()` shows max(1, ⌈len / CAPACITY⌉) pages, one hold up to 64 pages and two
      beyond, and `extended` = pages − the free pages taken, the free pages read with
      `test_free_pages` before the statement and the merge's claim picked out of
      `test_claim_holds()` by kind `merge` (I11); after the swap no claimed page is free. The cap-sized case runs again over one-page free runs (`test_fragment_free`), with
      `heap_peak` ≤ its estimate + `FIXED_BYTES` (R14's A5). RED: revision 8's steps take
      ⌈pages / 64⌉ holds.
    - `claim_hold_bounded` (I10, C13, I27), from the merge claim's rows of `test_claim_holds()`
      and `test_last_merge()`, never the log (RC-I17) and never `measure_claims`, which sums
      every claim of the process (I11). The bound is per hold (I42): every row's
      `hold_extended` ≤ 64, and the rows' `pre_extended` + `hold_extended` = the claim's
      `extended`:
      - every page extended (an empty free list): a 2 MB output at `max_mutable_segment_size =
        1048576` (cap 4 MiB; at 131072 the cap is 512 KiB, under the output, I30), and a 32 MB
        output at `67108864` from segments flushed by VACUUM's cleanup (M22): each claim's rows
        show one free scan, every `hold_extended` ≤ 64, the rest `pre_extended`;
      - the manifest claim needs a second session's snapshot, so it is TAP, t/051 (s) (RC-I17);
      - the concurrent case is TAP, t/051 (m), since a `#[pg_test]` is one session (I30).
      RED: revision 8's steps decode the free runs in every step (`free_scans` = steps) and its
      manifest claim extends all 516 blocks of a 4 MiB manifest in one hold (M19).
    - `append_fast_path` (I45; measure build): on a merge-off index with an empty list and a
      threshold no statement reaches, 1,000 single-row INSERTs whose records fit their tail
      pages. `measure_claims()`' `append_size_reads` rises by exactly the pages the list gained,
      its first page plus the tail's ordinal (`measure_manifest_state`'s `tail` >> 16), not by
      1,000. RED: revision 10's append repaired before every hold, reading the metapage and
      the file's length for each of the 1,000.
    - `writer_boundaries` (M4, M9): `test_write_claimed` writes arbitrary bytes, not a segment, at
      lengths 1, CAPACITY − 1, CAPACITY, CAPACITY + 1, 3 MB and 64 × CAPACITY + 1: pages
      max(1, ⌈len / CAPACITY⌉), one hold up to 64 pages and two beyond, `readback_ok`; after
      release the pages are in flight under `RELEASED_OWNER` (neither free nor live), and after
      `test_swap_recycle` they are free.
    - (`exact_claim_defers` is TAP, t/051 (i): the fill must come after the statement's own flush;
      M4.)
    - `held_balanced` (I3): `test_holdoff_count()` is 0 after statements ending `merged`,
      `interrupted`, `deferred_planning` and, inside `DO` blocks with `EXCEPTION`, `errored` and
      `refused` (`publish_busy` needs a second session: t/049 (i)). RED: a resume after the ERROR
      path's reset underflows the count (cassert build).
    - `twins_across_publication` (I5): `merge_on_insert` on one table and off on its twin, both
      given the same statements, with positions, two jsonb paths added mid-run (two descriptors),
      `partition_by` on a covered column, typed filters and covered outputs. After each merging
      statement (the rollback case is TAP, t/051 (c), since a `#[pg_test]` is one transaction,
      I17), and across the pending ordinal wrap
      (write_path_tests.rs:1407–1429's fixture, now with inserter publication), `test_twin_rows`
      over phrase and per-field queries is `ok` (each table's index opened by OID), and
      `twin_tables` over typed-filter and covered-output statements is `ok`, with each plan using
      its own table's index.
    - `merge_twins_detect_relabelled_row` (I5, I17, I26; negative control): with
      `bitbm25.test_merge_relabel_tid = '<from>=<to>'`, the next merge writes live row `<from>`
      under `<to>` through the engine's E3 hook (Interfaces; I13). Before the merging statement,
      on the uncorrupted merge-off twin: one query matches over 10,000 rows, and `<from>`'s rank
      in its full ordered result (`row_number()` over the twin's scores, no cap; `twin_bits`
      stops at 10,000, testing.rs:1078–1087) is past 10,000. After it: `<from>` lies in a
      segment that `test_last_merge().inputs` names (RC-I17); `test_twin_rows` with `scores`
      returns a row difference naming `<from>`, the missing original row, not `stats-differ`, on
      that query; and `twin_tables`, whose projection includes each row's `ctid`, reports a
      difference naming `<from>` too. Both oracles must name `<from>` (Global Constraints). The
      equal-statistics and rows-only cases stay separate. RED: none, as a control; it must fail
      the oracle.
    - `cancel_after_finish` (I2, RC-I16): `test_cancel_after_bytes = -2` → the explicit check
      after `Writing::finish` stops it: `reached` = 'finished', `stopped_at` = 'finished', outcome
      `interrupted`, the structure lock never taken. Released pages are exact. RED: Task 9 has no
      check between the copy's last read and the lock.
    - `cancel_after_install` (I2, RC-I5): `test_cancel_after_bytes = -1` → `Err(Cancelling)` at
      publish's last check, the installed file is gone, the lock released, then `release` as
      above; outcome `interrupted`; no swap, so the generation equals `planned_generation` and
      the segment identities are unchanged.
    - `errors_at_each_boundary` (I2), each inside a `DO` block with `EXCEPTION`, with
      `bitbm25.test_error_at` = `after-claim` (for a one-hold and a two-hold output), `finish`,
      `installed`, `before-meta`, `after-meta`, and `refusal` (a stale-exclusion run whose swap is
      refused, raising after `on_commit`; I4: made in one session by `test_merge_run(idx, inputs,
      stale_exclusions => true, budget, cap)`, the adapter path, so no second session is needed).
      The cache directory is listed and `test_in_flight` read independently after each:
      - `after-claim`, `finish`, `installed`, `before-meta`: no output cache
        file; the claims taken are listed under the aborted subtransaction; `errored` = 1 (what
        happens after the transaction ends is TAP, t/051 (r); RC-I17);
      - `after-meta`: the merge is published (`segment_count`), the output cache file is present
        (`on_commit` disarmed `Installed`), the claims' pages are live, and nothing is in flight
        (the ERROR skips the directory sync; the file is rebuildable, as after any crash);
        `merges` = 1 and `errored` = 0, counted in `on_commit` (I13);
      - `refusal` (RC-I5): the generation is `planned_generation` + 1 (the refused swap
        publishes), the segment identities are unchanged, no output cache file, the claims' pages
        are free; `refused` = 1 and `errored` = 0 (I13);
      - after every case, `attempts` equals the sum of the nine outcomes. RED (I13): revision 7
        counted after `publish` returned, so `after-meta` and `refusal` left `attempts` one more
        than the sum.
    - `errored_counted`, `counters_invariant` (`attempts` = the sum of the nine outcomes).
    - `attempt_errors_by_phase` (RC-I8), each in a `DO` block with `EXCEPTION`, reading
      `backend_merges` deltas: an ERROR at cleanup entry (`test_error_in_cleanup`, right after
      `Attempt::arm`) → `attempts` 1, `errored` 1, `release_deferred` 0; `test_error_at =
      'between-holds'` on a two-hold output whose first hold is seeded nonempty (I11: 10 free
      one-page runs left by a released claim, and `test_claim_holds()` shows hold 1 recorded
      exactly those 10 pages) → `errored` 1, `release_deferred` 1; the same over an empty free
      list (hold 1 records 0 pages) → `errored` 1, `release_deferred` 0, `chain_ids_taken` 1
      (the admitted hold took the ID, I5); `after-meta` → `merges` 1, `errored` 0, and the
      attempt's `probes`, `prepares` and `plan_ms` still added once (I6). RED: an unwinding Drop
      that can't tell whether pages were recorded counts `release_deferred` for the empty case or
      misses it for the seeded one; revision 12's `end` dropped the planning counts after
      `commit`.
    - `plan_stats_survive_every_exit` (RC-I8; merge_tests.rs): attempts ending
      `deferred_planning` at the planning floor and at a limit, `no_run` and `merged` each add
      `test_last_merge()`'s probes, maps, prepares and examined_bytes to `backend_merges`
      exactly. The `interrupted` exit is reached with known nonzero counts (I6):
      `test_stop_after = 'probe:3'` → outcome `interrupted`, probes 3 (a stop is asked before each probe, so none follows); `'checksum:2'` → two
      chain ids in `checksummed` and `examined_bytes` > 0; `'prepare:1'` → prepares 1; each
      time the `backend_merges` deltas, read in the same backend, equal the record's counts.
      RED: Task 9's `Planned::Deferred` and `Interrupted` carry no counts.
    - `batch_bound_is_errored` (I13, RC-I16): `merge_run`'s outcome mapping, given the engine's
      `merge-batch-bound` refusal, raises XX000 and counts `errored`, not `deferred_planning`; an
      interrupt in `assemble` is `interrupted` through `AssembleFailure::Interrupted` (I32); in
      the copy, the engine's Interrupted and the writer's Cancelled are `interrupted`, and an
      injected I/O error raises by its kind.
    - Task 9's tests that change (RC-C3, RC-I1, RC-I2, RC-I5; merge_tests.rs):
      - `merge_run_refused_cleans` (merge_tests.rs:648–650): the refused claim's pages are under
        `RELEASED_OWNER` and are exactly `Taken.pages`; `Taken.chain_ids` is 1 (the claim passed
        `admit`, the swap refused it; M3: Rust's field, SQL's column is `chain_ids_taken`); after
        `test_swap_recycle` they are free.
      - `oversized_entry_barrier` (merge_tests.rs:338–367): line 365 asserted that the above-cap
        entry is remembered as a miss; under RC-I4's rule it is a barrier that is never probed,
        never checksummed and never a miss, so the assertion flips to those three (I8).
      - `admission_rechecks_manifest_bound` (line 131) and the arithmetic at lines 598 and 627
        drop the bridge; a refusal at the claim's admission takes no chain ID.
      - `wide_schema_over_budget` (1376–1406) is sized from the estimate alone.
    - `segment_count_reads_manifest`, `merge_option_default_without_reloptions`.
    - `copy_64_flushes_target_128` (R18, I4): a target of 128 and a COPY of 64 flushes end with 64
      segments and `left_under_target` ≥ 1, and `segment_count` equals `test_manifest`'s row
      count. The global identity over the trace is t/052's (R18; RC-I17: a pg test can't read
      the log).
  - pg tests for the costs under the metapage lock (RC-I20; test builds count the work):
    - `free_now_one_sweep` (I14, revision 13 counts each site apart): with k = 1, 8 and 64
      in-flight records under distinct owners (k internal subtransactions, each taking a
      `test_claim_private` claim and then released, so its record stays in flight until the
      transaction ends), and claims of 10 and 200 pages, test-build counters show, per claim:
      `effective_free` built exactly once (its first hold), no other `Runs::minus` inside any of
      its holds, and no manifest decoded in its later (extension) holds; per swap: one sort of
      the in-flight runs and at most R + D sweep steps (R in-flight runs, D done runs), at k = 1,
      8 and 64 with one and eight runs per record. RED: Task 9's `free_now` subtracts once per
      owner (alloc.rs:201–205), and the swap's `publish` closure subtracts per record: k each.
    - `merge_swap_inputs_sorted` (I14): `ReplaceSegments` swaps with n = 2, 8 and 64 inputs over
      manifests of 1,000 and 20,000 segment entries, with three test-build comparison counters:
      the sort ≤ n⌈log2 n⌉; the stale test ≤ entries × ⌈log2(n + 1)⌉; the replacement ≤ entries ×
      ⌈log2(n + 1)⌉ (a 64-input binary search takes up to 7). RED: the arm's three linear
      `inputs.contains` per entry (manifest.rs:288–432) make 3 × n × entries.
    - `merged_inputs_slots_dropped` (M2, R19): after a published inserter merge,
      `test_mapping_state(idx, input)` in the same backend is 'absent' for each input; a query
      then maps the output (its state 'unverified'), the remapping control.
  - Engine tests (RC-I6, RC-I7), each its own test binary, since the meter is process-wide (one
    test per binary, as `tests/scratch_meter.rs`), and each `#![cfg(feature = "measure")]`,
    so Step 4 runs them with `--features measure` (I10; a plain `cargo test` compiles them out):
    - `tests/prepared_scratch_meter.rs`, `prepared_scratch_released`: ten assembles of a small
      prepared merge, one whose output `output_limit` refuses partway, and one cancelled through
      its stop; after every assembled file and directory is dropped, `take_scratch_peak()` is
      called twice and the second reading is 0. RED: `assemble` charges the output file to a
      fresh `Held` count (src/prepared.rs:1249) that no drop releases, so the second reading is
      the leaked bytes.
    - `tests/scratch_observer.rs`, `scratch_observer_counts_threads` (both branches): an
      observer set with `set_scratch_observer` sums what it is told. Two threads write scratch
      and hold at a barrier mid-write: the observer's sum equals the meter's live bytes; after
      both drop, it is 0. RED: no observer exists.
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
  - `t/051_insert_merge.pl`. Every park in it is confirmed before the test acts on it:
    `pg_stat_activity.wait_event` for the parked pid equals the point's name (RC-I17). The
    inserter merge's own claim parks at `bitbm25-merge-claim-repaired` and
    `bitbm25-merge-claim-pre-extending`; `test_write_claimed`'s claims ((l), (p)) and every
    flush park at the generic `bitbm25-claim-*` names, so a flush of the merging statement can't
    take the merge's park.
    - (a) **Interrupts at each stage** (R7). For each of R7's points (`-after-claim` on a one-hold
      and a two-hold output, and `bitbm25-merge-claim-pre-extending` on the latter) ×
      {`pg_cancel_backend`, `statement_timeout = '300ms'`}, in `BEGIN; SELECT
      pg_current_xact_id(); <flushing INSERT>`:
      - at the park, capture `test_in_flight` for that xid and the scratch and cache files;
      - send the interrupt; for the timeout, wait until `now() − query_start` of the parked pid
        (`pg_stat_activity`) passes 400 ms, so the 300 ms timer has fired before the wake (I12);
        wake, and check (each in the same session after its `ROLLBACK`, which ends the failed
        transaction before its counters are read):
        - before `-in-publish`:
          - the error is 57014 or the timeout error;
          - `RELEASED_OWNER` holds exactly the captured pages (none at `-planning` or
            `-assembly`; the first hold's at `bitbm25-merge-claim-pre-extending`, whose extended blocks
            stay past `meta.blocks`, which test accounting counts free, blocks.rs:221–228);
          - after `test_swap_recycle` they are free;
          - no scratch file and no output cache file remain;
          - `verify` passes;
        - at `-installed` (cancellation before publication): as above, and the installed cache
          file is gone;
        - at `-in-publish` and `-after-swap` (an interrupt during the swap): the merge is published
          (`segment_count`, `merges` = 1), then the statement errors with 57014, serviced after
          the non-abandonable interval;
        - inside the walk (I3, RC-I15; I2, revision 13: revision 12 parked before the first
          manifest read, which can't show the walk's own interval), over a manifest near
          `INSERT_MANIFEST_BYTES` (`test_fragment_free`): `bitbm25.test_pause_chain` = the
          manifest's chain id (`test_chains(idx)` with kind 'manifest', testing.rs:1108–1119,
          which also gives its page count P) parks the walk at
          `bitbm25-chain-after-first-page-of`. The interrupt is sent there and s1 woken: the
          walk's own stop ends the attempt `interrupted` before selection (no `phase=selected`
          line), and a new statement of the session reads `test_last_merge()`: `stopped_at` =
          'walk', 1 < `walked_pages` ≤ 1 + 128 (at most one stride read after the flag) and
          `walked_pages` < P, and the `backend_merges` probes delta equals its `probes` (RC-I8).
          The acceptance is in pages; no time is asserted, and the park never counts as a check
          gap (R7). RED: the walk's ordinary check is inert under `HOLD_INTERRUPTS`, so planning
          runs on to its next explicit check;
        - after every case, `test_holdoff_count()` in a new statement of the session is 0.
      - **The deferred case** (I2): session U holds a live claim (`test_claim_private` in an open
        transaction). s1, inside `BEGIN; SAVEPOINT a; <flushing INSERT>`, parks at `-finished` (all
        claims made). Only then session F runs `test_fill_in_flight(idx, 16)` in its own open
        transaction, leaving less than `RESERVE`, so release can't fit. s1 is cancelled and woken:
        `release_deferred` = 1; `ROLLBACK TO a` aborts the subtransaction; `COMMIT`. F rolls back.
        VACUUM's `ReclaimInFlight` frees exactly s1's captured pages and F's filler, and U's claim
        is still listed and not free.
      - **The poll gap** (I29): with `bitbm25.trace_swaps` on in a measure build, the region logs
        the largest interval between two checks (`max_check_gap_us`) per attempt, its clock
        restarted after every injection point (I2); over unparked runs with a 64 MB output it is
        ledgered. The bound itself is on work (`stop_gap_bounded`).
    - (b) **Top-level abort** (R5): a statement that flushes, then errors on a later row, makes no
      attempt.
    - (c) **A swap survives its transaction**: `BEGIN; <flushing INSERT>; ROLLBACK`. The merge
      stays, `verify` passes, and `test_twin_rows` against a merge-off index on the table is `ok`
      (I5).
    - (d) **Counters are per backend.**
    - (e) **The forward mutation** (§7), with `SET bitbm25.test_skip_merge_lock = on` in both
      sessions (M15; I4: cleanup's lock take honours it, step 3). This is the case that keeps a
      missed exclusion from exposing a deleted row once its TID is reused, so each step asserts
      the state it relies on:
      1. the deletion of rows in S1 commits before s1 starts;
      2. s1 parks at `-assembly`, the trace's `phase=selected` naming S1 among its inputs. At the
         park: no session holds a page −1 lock (`pg_locks`), so neither protection is in play;
         the pending list is empty (`index_info(idx)->'pending'->>'rows'` = 0: s1's statement
         flushed it), so s2's bulk delete has nothing to flush; G0 = the generation;
      3. s2's VACUUM publishes an exclusion on S1, then parks at `bitbm25-cleanup-before-merge`;
         the generation is exactly G0 + 1 there (one swap, the exclusion's), and `test_manifest`
         shows S1 with its new exclusion id, every chain id G0's;
      4. a replacement row takes a deleted row's TID;
      5. s1 wakes: its swap is refused (LOG line, `refused` = 1, released pages exact, no output
         cache file). The generation is G0 + 2 (the refused swap publishes); the segment
         identities and S1's exclusion id are step 3's, judged apart from the generation; with
         `trace_swaps` on, s1's swap line shows `kind=merge added=0 removed=0 refused=1`
         (RC-I5, RC-I19);
      6. `test_search` returns none of the deleted TIDs, and `verify` passes.
    - (f) **The inverse mutation** (I5, I15): both protections are bypassed on purpose. s2's VACUUM
      runs with `test_unlock_before_exclusion_swap = on`: it releases the structure lock at
      `bitbm25-bulkdelete-unlocked` (still holding the merge lock) and retakes it before its swap.
      s1, the inserter, runs with `bitbm25.test_skip_merge_lock` on, so VACUUM's merge lock doesn't stop
      it; it merges S1 away while s2 is parked, and the test waits until s1's swap is visible
      (`measure_manifest_state` generation G1 + 2, G1 read before s1's statement, which publishes
      its flush and then its merge; S1 gone from `test_manifest`; RC-I5) before waking s2. s2's
      `ReplaceExclusions` is refused atomically, and VACUUM fails with `exclusions-refused`.
      I4: a third session reads the generation G1 + 3 (the refused exclusion swap publishes its
      claims unused, manifest.rs:310–315), and `test_manifest`'s chain ids and exclusion ids
      equal those at G1 + 2. A normal VACUUM then excludes the rows from the merged output.
    - (g) **A held old snapshot** (I7):
      1. Session A begins REPEATABLE READ and reads.
      2. An inserter merge swaps. Its inputs' ids and pages are captured from the trace and
         `test_manifest` at `-before-lock`, before publication.
      3. After the swap, `test_retired` lists exactly those pages under the inputs' chain ids,
         and the old manifest's pages apart under chain id 0 (I12: a swap retires its old
         manifest too); two VACUUMs leave them retired.
      4. A answers exactly, and commits.
      5. The horizon advances. VACUUM frees exactly those pages, and later inserts reuse some.
    - (h) **Three indexes merging at once**: three granted page −1 locks; all three swap.
    - (i) **No room for the claim** (`claim_defers`; C17, M4): s1's flushing statement parks at
      `-assembly`, after its own flush. Only then session F runs `test_fill_in_flight(idx, 16)` in
      its own open transaction. s1 wakes: the claim's first hold finds no room, the outcome is
      `deferred_planning`, nothing is claimed, `chain_ids_taken` is 0 and `test_next_chain_id` is
      unchanged (RC-I1), the scratch directory is empty, and no ERROR. F rolls back.
    - (j) **Extending outside the hold** (C3; R14), on an output over 64 pages from an empty free
      list: s1 parks at `bitbm25-merge-claim-pre-extending`. A reader session's query and a second
      session's flush complete while s1 is parked (neither the metapage nor the extension lock is
      held), the flush's own claim taking blocks s1 extended. s1 wakes: its second hold records
      what is left and the claim repeats for the rest; the claim covers its exact length,
      `test_page_accounting` is exact, and no block lies past `meta.blocks` after the swap.
    - (k) **An over-budget run comes back** (I12, I19; moved from the pg tests, since it needs a
      second session's snapshot): a REPEATABLE READ session holds retired runs while
      merge-and-VACUUM cycles grow the manifest; `maintenance_work_mem` is set so that the run's
      `test_prepare_run` estimate, whose AM terms grow with the manifest (R14), exceeds the budget
      with the large manifest and fits with the small one (both read from `test_prepare_run`). The
      attempt is
      `left_over_budget`. The session commits and `test_swap_recycle` shrinks the manifest; with
      nothing else changed, the next attempt prepares the run again (`prepares` +1) and merges it.
      Then a run refused at 1 MB merges after `SET maintenance_work_mem = '1GB'`. RED: revision
      7's key, budget included, kept the first refusal while the manifest shrank, and revision 8's
      continuation added a later phase's share to the estimate, refusing a run that fits.
    - (l) **No block jumped** (R14, round 3; I30, I42), from an empty free list, B its blocks.
      I11: R14 permits a short `ExtendBufferedRelBy` call, so the schedule's numbers below are
      asserted step by step from each session's `test_claim_holds()` (`extend_calls`), and the
      case fails, never passes, if s1's first call extended fewer than 64 blocks; the
      invariants (none unaccounted, none past `meta.blocks`, growth = the claims' pages, every
      hold ≤ 64) are asserted whatever the steps:
      1. s1's `test_write_claimed(idx, 200 × CAPACITY)` records nothing in its first hold, saves
         the watermark w = B, and parks at `bitbm25-claim-pre-extending` after its first
         extension call, holding no lock or pin: 64 blocks from B on, past `meta.blocks`;
      2. s3's `test_write_claimed(idx, 60 × CAPACITY)` takes 60 of them (`extended` 0);
      3. s2's `test_write_claimed(idx, 64 × CAPACITY)`, one hold, takes the other 4 and must
         extend 60, and parks at `bitbm25-extend-sized` inside its hold, holding the exclusive
         metapage and the extension lock;
      4. s1 is woken. It reads no metapage: its next call asks min(64, 200 − (B+64 − w)) = 64 from
         its saved watermark and a lockless size, and `ExtendBufferedRelBy` waits for the
         extension lock. The test sees that wait in `pg_locks` (s1's `extend` lock ungranted) and
         `pg_stat_activity` (`Lock`/`extend`), not an LWLock wait on the metapage.

      s2 is woken. After both, `test_page_accounting` shows 0 unaccounted and none past
      `meta.blocks`; all three claims are exact; s2's `extended` is 60; the file grew by exactly
      their 324 pages; and s1's claim line shows `holds=3` (its second hold took the 76 blocks
      past `meta.blocks` and extended 64, and the last 60 repeated) with `max_hold_extended` =
      64. RED: with `extend`'s size read before its lock (alloc.rs:251), s2 parks before taking
      the lock, s1's call extends 64 during the park, and s2's `meta.blocks` jumps them: 64
      unaccounted. Revision 9's case let s2 take all 64 spare blocks, extending nothing, so it
      couldn't fail (I30); revision 10's re-read `meta.blocks` between calls, so s1 blocked on the
      metapage, never on the lock the case observes (I42).
    - (m) **A fragmented free list under concurrent flushes** (I27; moved from
      `claim_hold_bounded`, I30): `test_fragment_free(idx, 500)`, then 8 sessions flushing at
      once while one merge claims a 32 MB output (`max_mutable_segment_size = 67108864`; M22).
      Each session's `test_claim_holds()` rows, read in that session after its statement (I11:
      per claim, never the process's cumulative `measure_claims()`), show one free scan per
      claim and every hold's `hold_extended` ≤ 64, the merge's whatever its holds (the flushes'
      claims may take its blocks, so rounds repeat and its summed `hold_extended` may pass 64;
      I42).
      Another session's flush completes while the merge is parked at
      `bitbm25-merge-claim-pre-extending` (no lock of the claim's held between calls).
    - (n) **The manifest grows before the claim** (C16): s1's flushing statement, its run
      admitted within 1 MiB of the budget (`maintenance_work_mem` set from `test_prepare_run`'s
      estimate + `FIXED_BYTES`), parks at `-before-claim-lock`. Session F runs
      `test_fragment_free(idx, N)`, with N computed from R14's K constants so that the estimate
      at the new encoded size exceeds the budget. s1 wakes: the claim's first hold refuses before
      `free_now` (its claim line shows `grown=`), the outcome is `deferred_planning`, nothing is
      claimed (`test_in_flight`), scratch is empty, and the INSERT commits. Chain IDs (RC-I1):
      N0 = `test_next_chain_id` at the park, N1 after F (F's own swaps take theirs), N2 after s1;
      N2 = N1 and s1's `chain_ids_taken` = 0. It runs twice, each refusal isolated from the
      other (I7): the estimate over the budget, with `test_manifest_cap` unset and the grown
      size under 4 MiB (`refusal` 'over-budget', the record's `need` > `budget`); and the encoded
      size over `bitbm25.test_manifest_cap` (set between the two sizes) with a 1 GB budget
      (`refusal` 'manifest-too-large'). Positive control: N = 0 merges. RED: nothing before `free_now` reads the
      manifest's size, so the claim decodes the grown manifest past the budget and merges; and
      Task 9 takes the chain ID before the claim, so N2 = N1 + 1.
    - (o) **The manifest grows before the swap** (C16): the same, with s1 parked at
      `-before-lock`, its claims made. s1 wakes: under the structure lock the swap's admission
      refuses (`phase=grown at=swap`), the outcome is `deferred_planning`, `chain_ids_taken` is 1
      (its claim passed admission), its claims are exactly under `RELEASED_OWNER` until a swap, no
      output cache file remains, and s1 makes no swap of its own: the generation after s1 is the
      one F left. Both kinds, as in (n). Positive control: N = 0 merges. RED: no check precedes
      the swap's work.
    - (p) **Repeated cancellations** (I28), from an empty free list: three sessions in turn run
      `test_write_claimed(idx, 200 × CAPACITY)`, each cancelled at
      `bitbm25-claim-pre-extending` after its first extension call; then a fourth completes it.
      The file grows by 200 blocks in all (`pg_relation_size`), and none is left past
      `meta.blocks`. RED: revision 9's pre-extension ignored the blocks already past
      `meta.blocks`, so the fourth extended its whole 200: 392 blocks, 192 left over.
    - (q) **`stop_reasons_typed`** (I32): one attempt ending at each kind of stop, each adding
      exactly one to one outcome, and `attempts` equal to the sum of the outcomes after each:
      - a cancel while parked at `bitbm25-merge-claim-pre-extending` → `interrupted`;
      - (i)'s full metapage and (n)'s grown manifest → `deferred_planning`;
      - a cancel while polling for publication (t/049 (d)'s schedule) → `interrupted`, not
        `publish_busy`;
      - t/049 (i)'s give-up → `publish_busy`.

      RED: revision 9's `abandon` returned None for both reasons (manifest.rs:447–448), so the
      cancel during publication counted `publish_busy`.
    - (r) **Errors at each boundary, after the transaction** (RC-I17; the in-transaction half is
      the pg test `errors_at_each_boundary`): for `test_error_at` = `after-claim` (one-hold and
      two-hold), `finish`, `installed` and `before-meta`, in `BEGIN; SELECT
      pg_current_xact_id(); DO $$ .. EXCEPTION .. $$; COMMIT`: `test_in_flight` read from a
      second session after COMMIT lists the claims under the ended transaction's owner; VACUUM's
      `ReclaimInFlight` then frees exactly those pages (`test_free_pages`), and no output cache
      file exists. For `between-holds` the first hold's pages are the ones freed.
    - (s) **The manifest claim's holds** (C13, I30; moved from `claim_hold_bounded`, RC-I17): a
      manifest grown past 64 pages (retired and free runs held by a REPEATABLE READ snapshot, as
      (k)) is swapped; the swapping session's `test_claim_holds()` rows of kind `manifest` show
      two holds, one free scan and each `hold_extended` ≤ 64 (I11: the claim trace lacks the
      per-hold fields).
    - (t) **An empty admitted hold, then a cancel** (I5): a claim over 64 pages from an empty free
      list, so the first hold passes `admit` and room and records no pages. s1 parks at
      `bitbm25-merge-claim-pre-extending` and is cancelled: `chain_ids_taken` 1, `claimed_pages`
      '', `release_deferred` 0, nothing in flight for its xid (`test_in_flight`), and
      `test_next_chain_id` = the record's `next_chain_id` + 1.
    - (u) **A later hold refused** (I5): a claim over 64 pages whose first hold records 10 seeded
      free pages; s1 parks at `bitbm25-merge-claim-pre-extending`, and only then session F runs
      `test_fill_in_flight(idx, 16)` in its own open transaction. s1 wakes: its second hold finds
      no room (`Full`), the outcome is `deferred_planning`, `chain_ids_taken` 1, and exactly the
      first hold's 10 pages are under `RELEASED_OWNER`. F rolls back.
  - `t/052_segment_accounting.pl` (R18; C5, C6, I1, M5; I20; measure trace):
    - eight concurrent inserters, a `partition_by = 'grp'` index of 8 ranges,
      `max_merged_segment_size = 1024` (KiB, 1 MiB; M22);
    - **anchors** (C5): `measure_anchor` at the start and the end, each quiescent (writers paused,
      no VACUUM of the table in `pg_stat_progress_vacuum`), with the census and `track_counts`
      (asserted `on`) read beside it; log collection spans both anchor lines;
    - **operation shapes** (C6, M5), each with one op id (one decimal `(procNumber << 32) | lxid`,
      the same on its swap lines, I14), one `start` and one `end`, and its bulk-delete pairs in
      between:
      - a VACUUM with no dead rows (cleanup only, no bulk delete);
      - one with `maintenance_work_mem` small enough for two bulk-delete rounds, on a table with
        **two bitbm25 indexes**, so the rounds interleave both indexes' callbacks: two index
        operations sharing one op id, each with two pairs, neither losing the other's state, and
        one table operation that the census counts once (I14, C9);
      - an ordinary one;
      - a parallel one (`VACUUM (PARALLEL 2, VERBOSE)` with two btree indexes beside bitbm25 and
        `min_parallel_index_scan_size = 0`): "launched N parallel vacuum worker(s) for index
        vacuuming" with N ≥ 1 is asserted in its singular or plural form (with two eligible btrees
        the leader takes one, so N is 1 and the message singular, vacuumparallel.c:589–598,
        709–712; M10), and bitbm25's returned `IndexBulkDeleteResult` equals a serial run's on the
        same data: its tuple fields from the trace's `bulkdelete-end` and `cleanup-end` lines, its
        page fields also from VERBOSE's index lines, which show only num_pages,
        pages_newly_deleted, pages_deleted and pages_free (vacuumlazy.c:1081–1094) (M5, M10);
      - **two concurrent validations**: `CREATE INDEX CONCURRENTLY` on two tables at once, each
        pass traced `kind=validate` with its own op id and `end` at its bulk-delete return
        (`validate_index` never calls `amvacuumcleanup`);
      - **validation then commit, and validation then abort** (I24, I35): one `CREATE INDEX
        CONCURRENTLY` that completes, and one whose validation raises an ERROR at the point
        `bitbm25-validate-end-logged` (attached with `error`), right after the AM logs validate
        `end`, before validation commits: each validate op has exactly one terminal record, its
        `end`. RED: the callback drains the entry at commit or abort and logs a second,
        `incomplete`, record. A cancel at the older-snapshot wait would abort a later
        transaction, since PostgreSQL commits validation first (indexcmds.c:1731, 1753, 1771
        PG17; 1776, 1798, 1816 PG18).
    - **the census, exact per table** (I1, C9): over each table's `kind=vacuum` table operations,
      Δ(`vacuum_count + autovacuum_count`) = C, the committed ones, with every tracked bitbm25
      index present in each, `index_cleanup` on and no failsafe (asserted from the log); the
      intervals below with no abort after `cleanup-end` are judged this way and pass;
    - **cancelled before the report** (I1, C9): `vacuum_truncate` on, the table's tail rows deleted,
      and another session holding `ACCESS SHARE` on the table, so the VACUUM waits in
      `lazy_truncate_heap` (`wait_event = 'VacuumTruncate'`, within its 5 s lock timeout) after
      bitbm25's cleanup. It is cancelled there: the trace shows `cleanup-end` then `abort`;
      PostgreSQL's census didn't count it (Δcensus = C, asserted directly), but the harness can't
      know that from the trace, so it classifies the interval as ambiguous (invalid, rerun), not
      passed. Negative control: a checker that counts `cleanup-end` as completion fails on this
      run. RED (round 5): `end` at `amvacuumcleanup`'s return reports a completed operation the
      census never counts;
    - a VACUUM cancelled while parked at `bitbm25-cleanup-before-merge` logs `phase=abort`, is not
      counted, and the next VACUUM opens a new operation;
    - `measure_manifest_state` sampled every 200 ms: every sample lies between the anchors and
      matches the trace replayed to its generation; `cache_bytes()` before and after a sampler pass
      is unchanged;
    - the global identity closes between the anchors, and each operation's own contribution is
      reported beside it;
    - over four times the flushes the count grows: B has no constant bound;
    - every inserter merge's claim covers its exact length, and across the run
      `measure_claims()` shows `max_hold_extended` ≤ 64 and `hold_repaired` = 0 (R14);
    - **attempt memory** (C15, C17; R14's validation), each attempt read through its own attempt
      scope (`test_last_merge().heap_peak`), not the statement's `measure_heap_scope`:
      - the AM's maximizing cases of R14's table, each validated per site (R14, RC-I9; I9,
        revision 13): after the attempt, `test_last_merge_sites()` shows, for the case's class,
        0 < peak ≤ charge with peak at least the class's floor (R14: A1 ≥ E, A2 ≥ entries ×
        `size_of::<usize>()`, A3 ≥ the inputs' summed `test_segment_metadata`, A4 ≥ E, A5 ≥ 8 ×
        the claim's runs from `test_claim_holds()`, A6 ≥ 2 × E), and every other class's peak ≤
        its charge. The floor shows the case reached its site; revision 12's halved-charge
        control is deleted, since a correct site may use far less than half its bound. Each case
        asserts its shape first. The per-class charge comes from the attempt's own `Admission`,
        never from a second prepare:
        - `manifest_runs_max` (A1, A2, A4, A6 over runs): a manifest whose encoded bytes are at
          least 90% one-page free runs (`test_fragment_free`), with two eligible small segments
          seeded first so there is a candidate (RC-I10). I7: `test_prepare_run` already includes
          the AM terms at the current size, so `maintenance_work_mem` is set to
          ⌈(`test_prepare_run(idx, seeded pair)` + `FIXED_BYTES` + 2 MiB) / 1024⌉ kB, the 2 MiB
          covering the statement's own flush entry and its claim's change to the free runs (E ≈
          2 MiB keeps the need near 100 MiB, not the 192 MiB a 4 MiB manifest would need).
          Asserted afterwards from the record: `inputs` are exactly the seeded pair, and `need` ≤
          `budget` < `need` + 4 MiB;
        - `manifest_entries_max`: the same with segment entries only;
        - `metadata_max` (A3; RC-I10): Task 9's wide fixture rebuilt in TAP through SQL, as
          `wide_index` builds it (merge_tests.rs:863–870: `CREATE INDEX` with the 190-word
          `stopword_list`, then `test_widen_paths(idx, 1000)`, each numeric path a field and
          three columns), with `max_mutable_segment_size` = 67108864 and
          `max_merged_segment_size` = 262144 (KiB), so `insert_cap` (min(4 × flush_bytes,
          max_merged × 1024)) is 256 MiB and admits the wide output. Asserted first: the
          inputs' bytes, the output's `output_bytes` ≤ the cap, and each input header's metadata
          over 64 KiB (`test_segment_metadata`, I9; the Rust-only `Segment::metadata_bytes`
          isn't reachable from TAP);
        - `claim_runs_max` (A4, A5): 500 one-page free runs beside two eligible segments, the
          in-flight list as the statement leaves it (I9: a near-full metapage can refuse the 500
          runs the case exists to claim), the budget sized as for `manifest_runs_max`;
        - `swap_max` (A6): retired one-page runs held by a REPEATABLE READ snapshot over 50
          merge-and-VACUUM cycles, the manifest at least 90% retired runs and its encoded size
          set so the need stays near 100 MiB;
        - `manifest_at_cap` (A1 at the bound; I9 keeps a 4 MiB case apart): a manifest of
          one-page free runs grown to within one page under `INSERT_MANIFEST_BYTES`, with
          `maintenance_work_mem = 1GB`, is planned and its A1 site's peak ≤ its charge; grown past
          the bound, the next attempt ends `deferred_planning` with `walked_pages` 0 and
          `refusal` 'manifest-too-large';
      - every attempt's peak ≤ the estimate it was admitted on + `FIXED_BYTES`, and every attempt
        ends in a counted outcome;
      - a second run over `metadata_max`'s inputs with `maintenance_work_mem` between two runs'
        estimates: some attempts are `left_over_budget`, with no chain id and no claim, while
        others merge;
      - consecutive statements in one backend: one merged, one cancelled at `-copy`, one errored
        (`test_error_at = 'finish'` in a `DO` block with `EXCEPTION`). Each has its own scope, and
        after each the backend's live bytes return to their level before it plus the slots'
        `metadata_bytes` delta (`measure_mappings`) plus at most 16 KiB of planner state
        (`Rejections`, slot tables and their capacities; RC-I11, as Task 9's retained-metadata
        test allows);
      - **planner state stops growing** (`planner_state_stops_growing`, RC-I11): 50 attempts in
        one backend over a fixed index, each with a rejected run remembered; live bytes after
        attempt 50 ≤ live bytes after attempt 10 + 16 KiB. That bounds what persists; it says
        nothing about the peak's accounting, which the obsolete-slots case below shows;
      - **the server-wide scratch meter** (RC-I7; RED: no producer at Task 9's head): sessions s1
        and s2 each park an inserter merge at `-copy` on two indexes; a third session reads
        `measure_scratch_server(false)`: live = base + L1 + L2 within one page each, L read from
        each session's `test_last_merge().output_bytes` after wake, since the copy reads the
        assembled file whole. `measure_scratch_server(true)` while both are parked leaves peak ≥
        live. After s1 merges and s2 errors at `finish`, live returns to base. The control (I10):
        s4 sets `bitbm25.test_skip_scratch_attach = on` and runs a merging statement, so its
        merge writes scratch unattached, then a second statement (which attaches and reports its
        missed bytes); the third session's next read raises `scratch-meter-incomplete`, and
        keeps raising until a reset with nothing writing. A second s4 variant disconnects
        instead of running the second statement: its exit callback reports, with the same
        result. RED: revision 12's flag was process-local and set only by an observer the
        skipped attach never installed;
      - an attempt in a backend holding obsolete slots (segments merged away, mapped by earlier
        queries there, their `metadata_bytes` M read from `measure_mappings`) reports the same
        peak, within 1%, as the same attempt in a fresh backend. Control (I9): with
        `bitbm25.test_skip_pruned_credit = on`, the same attempt in a fresh copy of that backend's
        state reports a peak lower than the fresh backend's by at least 0.9 × M, so the
        comparison can see a missing credit.

      RED: revision 9's base, taken before `prune_slots`, credits the freed slots, so that peak
      reads low; and E12's in-memory sections and A1's geometric growth pass an estimate without
      them;
    - **cold planning** (I20): with 200 and then 2,000 segments, a fresh backend's attempt keeps
      `maps` ≤ 64 and `probes` ≤ 256. Its `plan_ms` is recorded at both sizes (the manifest walk
      grows linearly; the file maps don't).
  - `t/056_deferred_commit.pl` (M5; I15): with independent connections, a `DEFERRABLE INITIALLY
    DEFERRED` constraint trigger that raises at commit. `BEGIN; <flushing INSERT>; COMMIT` fails;
    from a new connection the statement's merge is published (`segment_count` lower by the inputs
    minus one), `verify` passes, and a merge-off index on the same table gives `test_twin_rows`
    `ok` (I5).
  - `t/049` (d): **the publication wait** (R4), with `bitbm25.test_publish_polls = 1000` in s1 so
    the bound doesn't end it:
    1. s1 parks at `-before-lock`.
    2. An autovacuum worker's cleanup flush parks at `bitbm25-flush-after-write`.
    3. s1 wakes: `pg_stat_activity` shows `Bitbm25StructureLock`.
    4. No cancel is logged within 300 ms.
    5. The worker wakes, and s1 publishes with `publish_wait_ms` > 0; `measure_waits`'
       `publication_waits` rose by 1, its threshold and extend columns unchanged (M1, M8).

    Then the same with `pg_cancel_backend` during the wait: abandoned, with released pages as in
    (a), and the outcome `interrupted`, `publish_busy` unchanged (I32).
  - `t/049` (i): **publication gives up** (I3; R4; RC-M3: t/049 already uses (e) for its backoff
    test), at the default bound. s1 parks at
    `-before-lock`; `measure_hold_structure_lock` takes the structure lock and blocks on the
    driver's advisory lock; s1 wakes and polls. Within 135 ms plus scheduling (asserted < 2 s), s1's
    statement completes without error: `publish_busy` = 1, its `measure_waits().polls` delta is
    exactly 16 (M7), `RELEASED_OWNER` holds exactly its claims, no output cache file, no swap
    (the generation is `planned_generation`; RC-I5), and `test_holdoff_count()` 0. RED for the
    count: `polls > 16` polls 17 times. A VACUUM
    started in a third session while s1 polled, with dead rows committed so it enters
    `ambulkdelete`, queued on the merge lock (`pg_locks` page −1),
    then gets it as soon as s1 gives up, while the holder still holds the structure lock. The
    driver then releases the holder. RED: s1 polls until the holder lets go, holding the merge
    lock all the while.
  - `t/049` (j): **a fresh backend's first wait is named** (RC-M1; Task 8 fix round 1's Minor 9):
    a new connection whose first statement flushes and merges, with s1's publication held at
    the structure lock as in (d). The parked backend's `pg_stat_activity` shows
    `wait_event_type` = 'Extension' and `wait_event` = 'Bitbm25StructureLock', never the bare
    'Extension'. RED: registering the events after `HOLD_INTERRUPTS` (`can_catch` is false under
    holdoff, cache.rs:93) leaves the first wait unnamed. M1, revision 13: that name check stays
    as the user-visible result, but the statement's own flush registers the events before
    cleanup (its draft, cache.rs:583–595), so it would pass with cleanup registering too late.
    The order is shown apart: a new connection's first statement is `SELECT * FROM
    test_held_interrupts_registration()`, with no draft or flush before it, and returns
    `registered_before_hold` true and `holdoff_at_registration` 0; with registration moved after
    the holdoff (the mutation), it returns false and 1.
  - `t/010_crash.pl` (§7; I7):
    - Points `bitbm25-merge-claim-pre-extending` (RC-I17), `-after-claim`, `-in-publish` and
      `-after-swap`, each durable and at once, under `stop('immediate')` and separately with the
      backend killed (`kill 'KILL'`).
    - **Capture before publication**, at a separate first barrier (`-assembly` for the claim
      points, else `-before-lock`): the inputs from the trace's `phase=selected` line and their
      pages from `test_manifest`, and the free runs and in-flight records from `test_free_pages`
      and `test_in_flight`. Then the session is woken to the crash point.
    - **Actual WAL ends** (I7), from `update_meta_lsn`, each from its own trace line, logged after
      its record and before the next barrier (I15): each hold's `lsn=` (its "bitbm25 claim:" line,
      logged before `bitbm25-merge-claim-pre-extending`), the claim's `claim_lsn=` (`phase=claim`, the
      last hold's, logged before `-after-claim`, which runs outside `try_claim`),
      `test_claim_private`'s `lsn=` (its "bitbm25 claim:" line), the manifest
      claim's `lsn=` (the "manifest claim" line, written before the manifest chain, so present at
      `-in-publish`), and the committed swap line's `lsn=`. F = `pg_current_wal_flush_lsn()` read
      at the crash point, a guaranteed durable prefix only. Each record is judged against F on
      its own, in every case below: no case requires a record ending after F (I15).
    - **Valid recovered states:**
      - a record ending ≤ F must be present after recovery;
      - one ending after F may be present or absent, but complete: the merge's swap shows either
        the inputs (and no output) or the output (and no inputs), never a mix; a claim is either
        absent or recorded in flight;
      - a published claim is live (or its unused pages free), not in flight;
      - a recorded unpublished claim is freed by the first VACUUM after restart; a present swap
        leaves exactly the captured input pages in `test_retired` under the inputs' chain ids,
        plus the old manifest's pages under chain id 0, until that VACUUM (I12).
    - **Effective sets** (I7, I15, I12), from `test_page_map(idx)` (Interfaces): one snapshot
      before the case's claim (the merge parked at `-before-claim-lock`, or before
      `test_claim_private`), the pre-swap state, since a session parked inside publication
      holds the structure lock the map takes; and one each after recovery, before and after that
      VACUUM. The
      map classifies with the allocator's own rule (`free_now`: the free runs minus every
      in-flight claim) over max(`meta.blocks`, the physical length), not the physical length
      alone (`test_page_accounting` returns counts only, and blocks.rs:193–213 sizes its array
      from the file, while a recovered file may be shorter than `meta.blocks`): live chains,
      pending-owned, retired, in flight and effectively free are pairwise disjoint and cover
      every page in [1, `meta.blocks`); pages in [physical, `meta.blocks`) carry `in_file` false;
      pages at or past `meta.blocks` (a physical tail extended before the crash) are `spare` and
      must be unreferenced. Every block whose state changed between the pre-swap snapshot and
      the recovered one is accounted for by a record judged present (its claim, its swap's
      inputs and old manifest), and no other block changed.
    - **Cases** (I7):
      - an oversized claim never written: `test_claim_private(idx, 40)` in an open transaction,
        all 40 pages unused, then the crash: present in flight if its record (the "bitbm25 claim:"
        line's `lsn=`) ends ≤ F, else present or absent, and if present freed by the first
        VACUUM. (W0's flush claims exactly through `write_exact`, chain.rs:221–229, so
        a flush has no partly unused claim to crash after.)
      - a merge claim taken from free runs (the captured free list shrinks by exactly the claim);
      - a crash at `bitbm25-merge-claim-pre-extending`: the first hold's pages in flight if its `lsn` ≤ F
        (else present in flight or absent), and the blocks extended past `meta.blocks`
        unreferenced and counted free (R14);
      - `-in-publish` (the new manifest's chain written and its claim recorded, the metapage not
        updated): recovery shows the old manifest, and the manifest claim in flight if its `lsn=`
        ≤ F, else present in flight or absent (I25: its record precedes publication but nothing
        flushes it, manifest.rs:343–354).
    - The loop's checks stay: W0's heap-based `test_check`, `test_reference_check` (the pending
      representation), `verify`, VACUUM, and every page accounted for; a merge-off index on the
      same table gives `test_twin_rows` `ok` after recovery (I5).
  - `t/020_replica.pl` (§7 standby; I6). The handshake is kept: `pg_stat_replication.backend_xmin`
    per feedback setting (020:83–85). The index has `merge_on_insert = true`.
    - **Serial reader.** The standby query pauses at `bitbm25-chain-after-first-page-of` with
      `bitbm25.test_pause_chain` = S1's chain id (S1 has no standby cache file yet).
    - The primary's inserter merge replaces S1; the trace confirms it.
    - **Feedback on:** S1's pages stay retired through two VACUUMs; the query resumes exactly;
      VACUUM recycles them afterwards.
    - The paused reader's position comes from the standby's log: the pause callback logs
      `bitbm25 chain pause: pid=<p> chain=<id> next=<block>` before it waits (I12), since the
      parked process can't answer a query. The serial case and both worker cases read it.
    - **Feedback off:** two `test_swap_recycle` calls recycle S1's pages, with no heap VACUUM, so
      core has no snapshot conflict to raise (R32); inserts reuse exactly the logged next block
      (it is in a new chain's pages on the primary's `test_page_map`; I12: revision 12 accepted
      any later page of S1 here, so the reader might never touch the reused one); replay catches
      up; resume → 40001 with the HINT naming `replica-page-reused`, and the retry is exact.
    - **Parallel worker** (I6), a deterministic claimant:
      - `parallel_leader_participation = off`, one worker (`max_parallel_workers_per_gather = 1`),
        so the only claimant is that worker;
      - `test_pause_chain` = S1's chain id is set in the session before the query starts, so the
        leader serializes it to the worker (GUCs are serialized before the extension's DSM
        initialization); the leader's view is prewarmed first, so it never reads S1 itself;
      - the leader parks at the existing `bitbm25-parallel-after-dsm` (parallel.rs:526); the test
        removes the standby's S1 cache file (`test_remove_cache_file`) and attaches
        `bitbm25-chain-after-first-page-of`, whose callback waits only when the chain id matches
        and `IsParallelWorker()`;
      - the leader is woken; the pause line's pid is asserted to be the parallel worker's
        (`pg_stat_activity.backend_type` and `leader_pid`), its chain S1's, and its `next` is the
        exact block of S1 the worker will read next;
      - the feedback-off schedule recycles S1's pages, and inserts reuse exactly that recorded block
        (asserted in the new chain's page set); the worker resumes → 40001 with the HINT naming
        `replica-page-reused`, and the retry is exact.
    - **Kind-2 overflow** (I6, I9; R32): an analyzed overflow record in the pending list, cap 0,
      leader participation off. `publish` opens the leader's whole view before choosing a kind
      (parallel.rs:534), so the leader is prewarmed: the query runs once in its session before the
      pause is armed. The same worker filter pauses the worker's claimant read in the overflow
      chain (`test_pause_chain` = its chain id), and the pause line gives its exact next block.
      For the feedback-off run, the primary first flushes the pending list (a flushing
      statement), which retires the overflow chain, and `test_page_map` shows the logged block
      `retired` (chain id 0) before `test_swap_recycle` runs (I12: a live pending chain is never
      recycled, so revision 12's schedule couldn't reuse it). Feedback on
      → exact, and that run is attributed by R32's rule (M11): EXPLAIN ANALYZE reports every
      worker, its summed "Pending Prepared" is 0 and "Pending Built" > 0, the leader session's
      `test_pending_builds()` delta is 0, and the paused worker's recorded pid has the leader's
      `leader_pid`; feedback off, with `test_swap_recycle` and that block reused → 40001 with the
      HINT naming `replica-page-reused`, and an exact retry.
    - **Core's conflict, apart** (R32): feedback off, `max_standby_streaming_delay = 0`, a standby
      query paused as above while a heap VACUUM on the primary prunes rows its snapshot needs: the
      query fails with core's recovery-conflict message, not `replica-page-reused`, and the retry
      is exact.
    - Counts and aggregates on the standby overtaken by an inserter merge give the exact answer, or
      40001 and an exact retry.
    - **A short recovered file** (I10, C13): on the primary, `test_claim_private(idx, 300)`
      commits a claim whose 300 extended pages are never written, so the standby replays
      `meta.blocks` but its file lacks them. It runs twice, on a fresh standby each time, so that
      each path is the first allocation after promotion: (1) `test_write_claimed(idx, 65 ×
      CAPACITY)`, a claim through `try_claim`'s extension path; (2) a flushing statement whose
      pending append, needing a new page, comes first, then its inserter merge over an eligible
      run with an output over 64 pages (`max_mutable_segment_size = 1048576`, so the cap of 4 ×
      the threshold allows it; M22; the run's segments flushed on the primary). In both,
      `measure_claims()` shows `hold_repaired` = 0, `max_hold_extended` ≤ 64 and
      `max_repair_step` ≤ 64, and a reader's query completes while the repairing session is
      parked. The file reaches `meta.blocks` before the first hold that records: in (1) its
      length is read at `bitbm25-claim-repaired`, which every claim but the inserter merge's
      passes after its repair and before its first hold (I29; the merge's is
      `bitbm25-merge-claim-repaired`, RC-I17); in (2) at the append's own point `bitbm25-append-repaired`,
      after the append released its hold and repaired and before `pending::link` locks the
      metapage again (I42), and the merge's claim then finds nothing to repair. RED: the first
      allocation's `ensure_blocks` repairs the whole gap inside its hold (`hold_repaired` = 300);
      revision 9's observation at `bitbm25-claim-pre-extending` came after the first hold (I29);
      and revision 10 named no point for the append's repair, so (2) observed only the merge
      claim's point, after the append had repaired unobserved.
  - `t/042_concurrently.pl`: its CIC and REINDEX CONCURRENTLY cases with `merge_on_insert = true`,
    `max_mutable_segment_size = 131072` and concurrent flushing inserters. `validate_index`'s own
    `IndexInfo` merges at most once; digests match, a merge-off index on the table gives
    `test_twin_rows(.., scores => false)` `ok`: the concurrent builds have different histories
    (t/042:63–98), so §4.3 promises the same rows, not the same scores (I17); score bits are
    compared only when `test_twin_rows(.., scores => true)` reports the statistics equal, and
    `verify` passes.
  - `t/057_verified_maintenance.pl`, the cases moved from Task 9 (P9):
    - (b) **S1 kept live across two attempts** (C13, RC-I18): the first inserter merge over S1
      is cancelled at `bitbm25-insert-merge-finished` (so S1 stays in the manifest). A cancel
      keeps the verified slot, so the test evicts it, as `verified_open_reverifies_new_mappings`
      does (merge_tests.rs:671–686): `test_mapping_state(S1)` = ('verified', t1);
      `test_forget_slots(idx)`; a query maps S1 again, and `test_mapping_state(S1)` =
      ('unverified', t2) with t2 ≠ t1. The second attempt's `checksummed` contains S1 and its
      `inputs` contain S1, and it merges. Control without `test_forget_slots`: the second
      attempt's `checksummed` lacks S1 (the verified slot serves it).
    - (d) **inverse exclusion race** (I15): VACUUM sets `test_unlock_before_exclusion_swap` and
      parks at `bitbm25-bulkdelete-unlocked`, having released the structure lock while still
      holding the merge lock. A second session with `test_skip_merge_lock = on` (bypassing the
      merge lock) runs a flush-and-merge that removes the segment VACUUM read; the test waits until
      that session's swap is visible (`segment_count`, and `measure_manifest_state` generation
      G1 + 2 from G1 read before the statement: its flush and its merge; RC-I5).
      VACUUM wakes, retakes the structure lock, and its `ReplaceExclusions` raises
      `exclusions-refused`; nothing changes.
    - (e) **retained mappings** (C18): one pooled writer-only session, 200 cycles of insert,
      flushing merge and VACUUM in a second session. After each of the writer's attempts,
      `measure_mappings(idx)` in the writer shows slots ≤ the index's live segments + live
      exclusions (`test_manifest`) and `unlinked` = 0: pruning leaves no obsolete slot of this
      index (RC-I18). The eight-index limit is a different bound, on how many indexes keep
      planner slots, and stays Task 9's `planner_slots_follow_eviction`. A reader session holding
      a cursor over a part keeps its own mapping until it closes.
    - (f) **a refused VACUUM merge** (Task 9's case, tightened; RC-I18): Task 9's competing merge
      wrote no cache file, so (f) asserted none new. Task 10's winner installs one. (f) now
      asserts exactly one new cache file, whose chain id is the surviving segment's
      (`test_manifest`), and no file for the refused VACUUM output's chain id, read from the
      `output=` field of VACUUM's refused-swap LOG line (M2: vacuum.rs:242–251 logs no output id
      at Task 9's head, so Task 10 adds it). The inputs' slots: in the winning session,
      `test_mapping_state(idx, input)` is 'absent' for each input after its publication, and a
      query then maps the output, the remapping control.
  - `t/050` (a) gains the catalog step: `ALTER EXTENSION pg_bitbm25 UPDATE`, `extversion` 0.1.1,
    `\df` shows the contract's signatures, and both functions answer. Its skip count, six at
    Task 9's head (t/050:39–54) when the prior installation is absent, rises by the new
    assertions (RC-M3).
  - open-search-bench, RED (`uv run --quiet pytest tests/test_writes.py tests/test_writepath.py
    tests/test_summary.py tests/test_writepath_commands.py tests/test_pertask.py`; RC-M2):
    - `accounting_negative_controls` (C5; R18): each must be judged incomplete or invalid: an
      empty trace with the generation 10 → 11 and segments 2 → 3; an empty trace with no census;
      a sample whose generation has no replayed count; a missing anchor line; one op id on two
      tables; an operation with `cleanup-end` then `abort` counted as completed. All but the last
      pass at e98663c.
    - `accounting_positive_controls` (C5, I14), each required to pass: a VACUUM from 2 segments
      to 3 while an INSERT adds one (the global identity holds, the operation's own contribution
      is reported as 0 added, and no per-operation identity is asserted); one VACUUM of a table
      with two bitbm25 indexes (two index operations, one op id, Δcensus 1).
    - `accounting_census_exact` (C9): Δ = C passes; Δ = C − 1 and Δ = C + 1 fail; C9's history
      (a committed zero-swap VACUUM removed from the trace, one traced abort before
      `cleanup-end`, Δ = 1) fails; one abort after `cleanup-end` is ambiguous (invalid, not
      passed or failed); a table with two tracked indexes whose VACUUM traced only one is
      incomplete. RED: revision 7's inequality passes C9's history.
    - `accounting_op_format` (I14, M16): ops printed as one decimal u64 parse; `3/17`, hex, a
      negative number, a swap line whose op differs from its maintenance lines', and an (index,
      op) key opened twice in one evidence interval (`duplicate-op`) are each rejected (trace
      invalid).
    - `outcomes_deterministic` (I22): the `outcomes` command schedules each outcome on purpose,
      `publish_busy` through a structure-lock holder and the publication gate, and marks those
      records `injected`; a record whose `backend_merges` delta lacks its scheduled outcome is
      rejected, and `publish_busy_rate`'s extraction skips injected records. The six other
      outcomes' latency rows read release records; `publish_busy`'s reads measure records, timed
      from the gate's release on head and from statement start on W0m, and a head record timed
      from statement start is rejected; the reachability row counts the outcomes a run missed
      (C18). RED: e6cdeb8's `outcomes` (writepath.py:777–821) runs ordinary inserts and timeouts
      and never reaches `publish_busy`, and tuples.py:232–234 puts every outcome row on release
      builds, where the gate doesn't exist (C18).
    - `storage_row_all_sessions` (C18): `mapped_cache_storage` applies to a merge-off tuple
      (`_always`), and its statistic is the largest session's: samples of writer 10, reader 50
      and VACUUM 20 give 50; a record missing the reader's sample is missing. RED: tuples.py:294
      applies it only `_m_on`, and summary.py:470 returns the writer's last sample, 10.
    - `ceiling_run_identities` (C18, C23), through the real path: synthetic run records with
      `run_id` and `merge_counters`, extracted by `summary.ceiling_members`, appended with
      `Evidence.add`, and judged by `tuples.choose` over an evidence set where one merge-on tuple
      and its control are otherwise eligible (positive control: `choose` picks it when the
      declared identities pass). The fixture declares the goal runs at fsync off and on, the
      autovacuum run and the mixed-reader run, per repetition; n₁'s identities carry 400
      publications and no give-up, n₂'s others 400 and 9. Each case fails first:
      - **n₁, then an overlapping n₂**: the n₂ append repeats n₁'s identities, same counters,
        beside the new ones. Each identity counts once, so 9 / 800 fails (0.01125), where summing
        every member gives 9 / 1200 and passes;
      - **a duplicate passing run**: one (0, 100) identity appended twice counts once, so 9 / 800
        still fails, where counting it twice gives 9 / 900 = 0.01 and passes. The same identity
        with different counters raises `ValueError` naming it;
      - **a missing workload**: without the autovacuum runs the row is missing, and `choose`
        returns `NeedJudging` naming the tuple, though the runs present pass;
      - **both fsync settings**: without the fsync-on goal runs the row is missing; with them,
        give-ups in fsync-on runs alone count against both settings' publications summed;
      - an `Amendment` of the limit to 0.02 makes the 9 / 800 tuple pass, recomputed from the
        sums; a run with the measure build's digest, or another release package's, is left out,
        and its identity is then missing; `refused` counts in the exposure.

      RED: 5ba592c's `Evidence` keys members by (tuple, row, role, baseline, fsync) and returns
      the latest (tuples.py:443–455, 521–547), `_state` reads one member's stored decision
      (tuples.py:598–612), and revision 10's `Evidence.all` summed every member, n₁'s twice.
    - `commands_registered` (I36, I43, I16): `extending_readers`, `reader_release`, `cold_race`
      and `release_paths` are in writepath.py's `COMMANDS` and `HANDLERS` and in writepath.sh's
      `COMMANDS` and usage lines, writepath.sh accepts side `t9` only with `--build release`, and
      `--smoke` dispatches each against `FakeConn` (tests/test_writepath_commands.py). RED: all
      four absent at 5ba592c (writepath.py:41–42, 996–1002; writepath.sh:5–6, 20, 26).
    - `extending_readers_overlap` (I36, I44, RC-I20), against `FakeConn` with synthetic windows:
      - valid: each case has at least 100 reader queries overlapping each of the four sites
        (`extend`, `hold`, `swap`, `publish`) of the intended kind, `merge` on head's merge-on
        side and `flush` on W0m and the control, counted apart, with `append` windows' blocks in
        the growth sum;
      - invalid (I15): a case with hundreds of `extend` overlaps and no `publish` or no `swap`
        overlap; a p999 read from under 10,000 counted queries; a head merge-on case whose
        readers overlap only `append` and `flush` windows; a
        control or W0m case whose readers overlap only `append` windows, unrelated growth;
        windows whose blocks fall short of the file's growth (an unattributed extension); a
        fragmented case whose readers overlap only `extend` windows; a pressure case without
        client-backend evictions and writes in `pg_stat_io`; head's `merge` windows' blocks
        differing from its `extended_blocks` delta; a record of four-column windows (no site).

      RED: revision 10's 10 ms `pg_relation_size` intervals counted a reader beside an append's
      new page as overlapping a merge, and revision 11 counted extension calls only, so a reader
      stalled behind a hold's `free_now` was never attributed.
    - `reader_release_rows` (RC-I21, I16, I17): a `reader_release` record yields the six release
      twins with no overlap filter; a tuple whose measure row passes and whose release twin
      fails, or the reverse, is not eligible; a release twin with a measure digest is rejected;
      a merge-on record with a zero `merges` delta or an unchanged `segments.count` is invalid;
      for each of the six twins, a tuple missing that twin's member is not known (one negative
      case per twin); `CONTROL_ROWS` holds all four merge-off reader rows.
    - `run_identity_round_trip` (I17): a `RunId` with each variant survives `_to_json` and
      `_from_json`; `ceiling_runs` selects the goal, autovacuum and mixed-reader runs of one
      `writes` workload apart after an evidence reload; one negative case per missing variant
      leaves the ceiling not known. RED: 5ba592c's identity has no variant, so the three
      schedules collide.
    - `pertask_decisions` (Step 4; tests/test_pertask.py): from synthetic records, a path whose
      HEAD is 5% slower in 9 of 10 pairs is `cost`; one 1% faster in every pair is `pass`/`no
      cost`; a calibration set over τ makes every path of the set `invalid`; a record without
      its path's evidence (a merge-on run with no merge, a `new_page` split with no growth, a
      `recovered_repair` run with no repair step) is `invalid`; a missing path is reported and
      exits nonzero; the pair order read back from the records must be R28's or the set is
      refused.
    - `observer_round_trips_matched` (RC-I21; Task 5's Minor g): `observe_txn` against a
      `FakeConn` that counts `execute` calls makes exactly one round trip per transaction on both
      binaries, whatever the observer set, and returns every observer's columns. RED:
      writes.py:594–604 runs one SELECT per observer, and W0m's set differs from head's, so the
      two sides paid different costs inside the timed loop.
    - `pressure_case_verified` (RC-I21): the pressure record carries `SHOW shared_buffers` read
      on its server; '16MB' is accepted and any other value (the gate's 1GB) rejects the record.
      `writepath.sh` starts the pressure case's server with its own `shared_buffers`. RED:
      writepath.sh:69–88 sets 1GB for every case.
    - `accounting_refused_merge_replay` (RC-I19): a trace whose merge swap line has
      `kind=merge added=0 removed=0 refused=1` replays to the next generation with the segment
      count unchanged; a line without `refused=` parses as 0 (Task 3's format, extended only);
      a swap line with an unknown kind is rejected.
    - `waits_publication_case` (I8, I16): the `waits` command runs the publication case on both
      binaries; W0's record names its waited operation (`flush`), head's `publication`. Head's
      schedule sets the gate, confirms the park, then starts the holder, releases the gate, and
      confirms the publication wait (`Bitbm25StructureLock`) before it releases the holder; a
      schedule log that releases the holder first is rejected (I21). Its record is accepted only
      with deltas `publication_waits` 1, `threshold_waits` 0,
      `extend_waits` 0 and the attempt `merged` or `publish_busy`; W0's only with one threshold
      wait and nothing else. Negative controls: a head record with a threshold wait, and one with
      no publication wait, are rejected; a W0 record with an extend wait is rejected. RED:
      e98663c's schedule takes the lock before the statement, so head's statement never
      publishes.
    - `observer_signatures` (I21, I23, I43): the parser for `measure_waits` and
      `measure_mappings` takes head's columns from both binaries and rejects the 4-column
      `measure_waits` and the 3-column `measure_mappings` of W0m at 69b3852 (recorded fixtures).
      `measure_manifest_state` has six columns on both (generation, segments, incarnation, head,
      tail, free_runs): `capture` still reads its four (writes.py:1086–1094), the fragmented
      case reads `free_runs`, and revision 10's three-column signature is rejected.
      `measure_extension_windows` has the same five columns on both (kind, site, blocks,
      start_us, end_us; RC-I20), and a four-column result is rejected. Task 11 Step 2's smoke
      compares `pg_get_function_result` of these four functions on the installed W0m and head-m,
      requires them equal, and reads every column. RED: e6cdeb8 reads W0m's four `measure_waits`
      columns, and revision 10's contract dropped incarnation, head and tail.
    - `registry_new_rows` (C10, C14, I23, I45): `tuples.ROW` has `publish_busy_rate`, the four
      `extending_reader_*_{w0,control}` rows with baselines `"w0"` and `"control"`, the two
      `extending_reader_flush_{p999,max}` rows (`_m_off`, baseline `"w0"`), every reader row on
      measure builds with cases empty, fragmented and pressure, and the three cold-race rows;
      `Member` has `run_id` and `CEILING_RUNS` declares the ceiling's workloads (C23);
      `tuples.OUTCOMES` and `writes.OUTCOMES` include `publish_busy`; `writes.MERGE_COLUMNS`
      equals the contract's `backend_merges` columns (`publish_busy` and `extended_blocks`
      included, `scratch_peak_bytes` gone, RC-I8); the six `reader_release_*` twins on release
      builds (RC-I21); the `publish_busy` latency row is on measure builds and the other outcome rows
      on release, with `outcomes_deterministic` registered; `CONTROL_ROWS` gains exactly the two
      merge-off reader rows; `OBSERVERS["head-m@T11"]` has `measure_scratch_server`,
      `measure_extension_windows`, `measure_anchor`, `measure_publication_gate` and
      `measure_claims`, and `OBSERVERS["w0m"]` has `measure_scratch_server` and
      `measure_extension_windows`; `NEEDS["outside_peak"]` is `{"measure_scratch_server"}`. RED:
      each is absent at e6cdeb8.
    - `registry_controls` (C10, C14), through the real path: synthetic run records, extracted by
      `summary.members` and paired by `_pair`, then judged by `tuples.choose`, over an evidence
      set where one merge-on tuple and its merge-off control are otherwise eligible (positive
      control: `choose` picks the tuple). Each new observation (the `publish_busy` and
      `extended_blocks` columns, the `publish_busy` outcome rows, the
      `publish_busy_rate` row, each of the six reader rows, the cold-race rows,
      `measure_scratch_server`, `measure_anchor`) mutated to **missing** makes the tuple not
      eligible (missing is not zero, R28), and mutated to **failing** (a rate of 0.02; a reader
      U above 1 + τ against W0 or against the control; outside bytes above 1.5×; unlinked bytes
      1; an anchor whose census mismatches) makes it not eligible. A merge-off reader row
      failing on the merge-on tuple's control makes the tuple not eligible (I45). A head reader
      run with no counted query over a `merge` window is invalid (I22, I44). The ceiling kind:
      0.01 exactly passes, 0.0101 fails, zero exposure is missing, and no baseline is read;
      adding forced give-ups to the outcome workload's injected runs leaves the rate unchanged
      (I22). RED: at e6cdeb8
      `decide` rejects the ceiling row for its absent baseline (tuples.py:398–410), and a reader
      control row placed in `CONTROL_ROWS` is never required (tuples.py:567–576).
    - `disk_scratch_server_wide` (I8, I10): the disk records read `measure_scratch_server` on
      both binaries; `scratch_server_wide` is true when the meter answered and false with
      `scratch_scope` naming `scratch-meter-incomplete` when it raised, and summary.py's
      `_disk_ctx` reads both (one case each). RED: writepath.py:988 sets it to `not concurrent`,
      so every concurrent run is invalid and no run checks the meter.
- [ ] **Step 2: Run** → fails.
- [ ] **Step 3: Implement.** Check whether `cargo pgrx install` copies `sql/` upgrade scripts, and
  ledger it (R22). Ledger R7's guard audit against the code, `HeldInterrupts` included, and R7's
  work-bound table row by row (RC-I15). Ledger R14's AM classes (A1–A7) against the code, as
  Task 9 did the engine's: derive K_READ, K_PLAN, K_CLAIM and K_SWAP from `size_of` and the
  encoding's least sizes (manifest.rs:166–169), and itemize `FIXED_BYTES` for
  `fixed_bytes_itemized`: GenericXLog's palloc'd state (generic_xlog.c:47, 64–69), `Draft`'s
  writer and pages, the copy buffer, `ExtendBufferedRelBy`'s buffer slots, `HeldInterrupts`,
  `Attempt` and the closures, the metapage copies, allocator overhead, and
  `bitbm25::MERGE_FIXED`.
  - The engine step (RC-I6), first, on both branches where it applies: `assemble`
    (src/prepared.rs:1093) makes its root directory's count with both limits,
    `Held::limited(limit, out_limit)`, and passes that same count to `to_file_held` (line 1249)
    in place of a fresh one, so the output's bytes are released when the root drops.
    `set_scratch_observer` (src/seg.rs's meter, exported from src/lib.rs) is called beside
    LIVE and PEAK (RC-I7); pg installs its observer at library load (`_PG_init`), unattached
    until the first entry point attaches (I10). The relabel hook (I13): `assemble` reads
    `oracle::merge_relabel()` once where it builds the output's id list (E3,
    src/prepared.rs:1168–1175) and nowhere else, compiled only under the `oracle` feature, so
    a release or measure build has no hook to call.
  - The bridge and its charge go in one change (RC-I2): `merge_run` streams the copy before
    `BRIDGE_OUTPUT` and `bridge()` are deleted, never one without the other, and
    `streaming_admits_without_bridge` turns green in that change.
- [ ] **Step 4: Run** every pg suite on 18 and 17, `CHECK18` and `CHECK17` (whole suites;
  `CHECK17` with `BITBM25_PREV_INSTALL` unset, M6), `every_function_has_page`, the engine's
  `cargo test` and `cargo test --features measure` (the measure-only binaries,
  `tests/prepared_scratch_meter.rs` and `tests/scratch_observer.rs`, compile only under the
  second; I10), and the osb tests above → pass.
  - **The per-task release check** (RC-I21, I16; owner call 5 as revised in revision 13: R28's
    procedure, not revision 12's BASE-vs-BASE spread, which had no estimator, confidence or
    direction). Every path Task 10 touches is timed on release builds, HEAD against side `t9`
    (this task's base commit, Task 9 plus the bulk-delete fix, installed by `setup.sh install
    t9`), and judged by `bench/pertask.py`:
    - **Pairs.** Each path's pairs run through `writepath.sh <command> <name> <side> --build
      release` on fresh data directories, R28's order (head, base, base, head, …). Merge-off
      paths pair HEAD with `t9`, the same tuple on both sides: that is the regression check
      against the previous task. Merge-on paths pair HEAD with W0 (side `base`, the gate's
      release baseline, which writepath.sh runs as `off,r,off,t`), since `t9` has no inserter
      merge to pair with; they are judged as the matching Task 11 row would judge them
      (`outcome_p99`'s `merges` and `no_run` cases, `at_merge_p99`, the reader release twins:
      class and L from `tuples.ROWS`), an early reading that Task 11's judgment supersedes. One
      run is one call; its statistic is the path's p50 or p99 over the run's statements.
    - **Decisions.** `pertask.py` calls `tuples.decide`. A merge-off path is an n/c row (L = 1,
      so L′ = 1 + τ): p50 class F (τ 0.02, 5 pairs, then 10 when the first five can't decide),
      p99 and reader p999 class G (τ 0.03, 4 then 8). Before HEAD's pairs, an A/A set of the
      same count (the baseline side against itself) goes to `tuples.calibrate`; an invalid
      calibration makes the path invalid, and the noise is investigated before any rerun, as
      the ledger's pg A/B did (progress.md:600–612). Maxima are ledgered, never judged.
    - **Samples.** A quantile p needs at least 10 / (1 − p) statements per run: p99 1,000,
      p999 10,000. A run below that is invalid (R28's missing), never a pass.
    - **Evidence that the path ran**, read from the run's own record on both binaries (public
      JSON and `pg_relation_size` only, since the release build has no measure functions):
      each path below names it, and a run without it is invalid.
    - **Verdict.** `fail`, `cost`, `invalid` or a missing path stops the task until it is fixed
      or the owner approves the cost (R17). A `cost` is a reproducible slowdown (R28's lower
      bound above 1), however small; this is the check that holds "no performance regression"
      for this task. The ledger gets pertask.py's table (path, statistic, n, m, U, Lo, verdict,
      cost) and the A/A set's noise.

    The paths, each a `release_paths` case unless named (writepath.py), one row or more for
    each row of the re-check's section 7. Evidence is read on HEAD's run; the baseline's run
    needs only its statement count:

    | Path | Case | Statistic | Evidence it ran |
    |---|---|---|---|
    | Single-row INSERT into a fitting tail | `insert`, split `tail` | p50, p99 | the file didn't grow |
    | Single-row INSERT that allocates a page | `insert`, split `new_page` | p50, p99 | the file grew by one page |
    | Merge-off flushing INSERT: small claim | `flush_small` (a flush of one to eight pages) | p50, p99 | `segments.count` +1 per statement |
    | … large claim | `flush_large` (a flush over 64 pages) | p50, p99 | the same, and `segments.bytes` rose by over 64 pages per statement |
    | … fragmented free space | `flush_fragmented` (500 one-page free runs, left by alternate-segment VACUUM merges) | p50, p99 | `index_info` `segments.count` +1 per statement; growth below the flush's pages |
    | … concurrent flushers | `flush_concurrent` (four sessions) | p50, p99 per session | each session's flushes counted |
    | Pending-list flush with large overflow chains | `pending_flush_overflow` (a pending list over 1,000 pages) | p50 | `pending.bytes` over 1,000 pages before, `pending.rows` 0 after; `segments.count` +1 |
    | Recovered-file repair | `recovered_repair` (an immediate-shutdown restart after flushes, then the first query) | p50 of the first query | the measure twin's run of the same schedule reports `max_repair_step` > 0; on release, the first query's cache files count rises |
    | Fragmentation with in-flight pressure | `fragmented_in_flight` (the fragmented index, plus abandoned claims left by cancelled flushes) | p50, p99 of flushing INSERTs and top-10 queries | `metapage.claims` ≥ 8 before timing (seeded with at most 200 cancellations, else invalid) |
    | Merge-on flushing INSERT, merging | `merge_on`, split `merged` (vs W0) | p50, p99 | per statement, `generation` +2 and `segments.count` rose by less than one |
    | Merge-on flushing INSERT, nothing merged | `merge_on`, split `not_merged` (vs W0) | p50, p99 | `generation` +1 and `segments.count` +1; release can't tell `no_run` from a deferral, so the measure twin's `backend_merges` deltas, run on the same schedule, give the mix and must show `no_run` |
    | Search while flushes claim | `reader_release` merge off (empty, fragmented, pressure), vs t9 | reader p50, p999 | each writer's flushes counted; growth or free runs used as the case names |
    | Search while merges claim and publish | `reader_release` merge on, vs W0 | reader p50, p999 | each writer's statements merged: `generation` advanced by more than its flushes, and `segments.count` fell during the case (I16) |
    | Publication under ordinary contention | `reader_release` merge on with four writers, vs W0 | writers' flushing INSERT p99 | the same; the injected waits schedule stays measure-only (Task 11) |
    | VACUUM cleanup, no-op | `vacuum_noop` | p50 | `generation` unchanged |
    | VACUUM cleanup with a merge | `vacuum_merge` | p50 | `segments.count` fell, `generation` advanced |
    | VACUUM recycling | `vacuum_recycle` (retired runs past every snapshot) | p50 | a flush after the VACUUM doesn't grow the file (it reused recycled pages) |
    | VACUUM reclamation | `vacuum_reclaim` (released claims of rolled-back transactions) | p50 | `metapage.claims` fell to 0 |
    | Bulk delete, warm | `bulk_delete` warm (inputs mapped) | p50 | `segments.excluded` rose by the deleted rows |
    | Bulk delete, cold, with pending work | `bulk_delete` cold (cache files removed, a pending list of 1,000 rows) | p50 | the same, and `pending.rows` 0 after |
    | Cache rebuild race | `cold_race` | query p99 | VACUUM merged the index's two segments into one (`segments.count` 2 → 1, so it read the cold input), and at least one query overlapped VACUUM's run (I16) |
    | Error and cancellation aftermath | `aftermath` (100 cancelled flushes, then a VACUUM, then the timed statements; merge off, vs t9) | flushing INSERT p50, p99; top-10 p999; VACUUM p50 | `metapage.claims` > 0 before the VACUUM and 0 after |
    | Static search | `static` (Task 5's command) | top-10 p50, p99 | none needed |

    `bench/pertask.py` reads these rows from a table in the module, so a path can't be skipped
    silently: a missing record is a missing path.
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
  - the upgrade note, including the raw-row position limit: a row whose positions or span total
    reach 2^32 is refused at INSERT and at CREATE INDEX, and a pending record an earlier version
    wrote past it raises `row-positions-over-limit` until the row is deleted and the index rebuilt
    (R21);
  - `lock_timeout`, the polling scope, its backoff and what it doesn't guarantee (R29);
  - the tolerances τ and sample counts, stated as per-decision confidence (R28), and every
    approved cost and amended limit (R17);
  - the memory bound (R14): the inserter's merge is admitted only if its estimate, over every
    buffer class that grows with the data or the schema plus a fixed allowance, fits
    `maintenance_work_mem`, as PostgreSQL's own maintenance operations size themselves; mapped
    segment files are not counted, as shared buffers and the page cache aren't counted against
    `work_mem`; VACUUM keeps W0's admission (P6); the allocator peaks Task 9 and Task 10 recorded
    against their estimates;
  - the equality contract;
  - G3's verdict.
- Modify `docs/llms.txt` and open-search-bench `bench/reports/write-path.md` (Design 2).

- [ ] **Step 1: Ask the parent before running.**
- [ ] **Step 2: Install** head (Task 10) release and measure. Rebuild W0m from `piece-wp-w0m` at
  its Task 10 commit and install it (M20: the W0m at 69b3852 has the old observer columns).
  Record the digests of all three and W0's in a new evidence set for this release candidate,
  then rerun Task 5 Step 4's smoke over the whole observer matrix (I18). It reads every column
  of the four observers that differ between the binaries, `measure_waits`, `measure_mappings`,
  `measure_manifest_state` (six columns) and `measure_extension_windows` (six), on W0m and
  head-m, and requires each one's `pg_get_function_result` equal on both (I43, I17;
  `observer_signatures` compares the same four). W0's pair stays.
- [ ] **Step 3: Screen** (R17): all 18 tuples of `tuples.ORDER`, one equal-work goal run each at
  `fsync` off and on, set explicitly. A tuple whose upper bound fails a write-benchmark row is
  removed (K0 and K0r never), with the failed rows ledgered. Screening only removes; Task 7's
  results don't carry over.
- [ ] **Step 4: Judge in full** (R17 step 3): K0 and K0r first (`preservation`, then
  `candidate`), then survivors in `ORDER` until `tuples.choose` decides both columns.
  - Every judged tuple gets every applicable row of `ROWS` on these artifacts, n₁ then n₂ (R28),
    appended to the evidence set with its digests, settings read back, baseline, fsync and role.
  - Every judged merge-on tuple's merge-off control is run as `control` (R26).
  - The outcome workload (`writepath outcomes`) per judged merge-on tuple, reaching each outcome
    deterministically, `publish_busy` through a holder and the publication gate (I22), and the
    `deferred_planning` latency rows from Task 10's warm and cold fixtures. The six other
    outcomes' latency runs on release builds; `publish_busy`'s latency and the reachability row
    run on measure builds (R28, R29; C18).
    `INSERT_PUBLISH_POLLS` is judged by the `publish_busy_rate` row: Σ `publish_busy` ÷ Σ
    (merges + refused + publish_busy) over the run identities `CEILING_RUNS` declares, each
    summed once at selection by `tuples.ceiling_decision`, against the absolute ceiling 0.01
    (R28, C10, I22, C23). The waits schedule and the outcome workload are not among them. Every
    run is launched with its `--repetition`, so its record carries its identity.
  - The reader-latency rows during extending claims (R28; C3, I10, C14), from `writepath
    extending_readers` (I36) on measure builds, in the empty, fragmented (8 concurrent flushers;
    I27) and pressure cases (I45):
    - per judged merge-on tuple, the four merge-on rows, against W0 and against its merge-off
      control;
    - per judged merge-off tuple, and per merge-on tuple's control, the two merge-off rows
      against W0 (I45);
    - each case valid only if each of its four sites' exposure counts reaches 100 and the
      windows, `append` included, account for the file's growth (I44, I15);
    - the claims' WAL, metapage room and `measure_claims` recorded beside them, and the
      publication waits on W0m's flushing statement and head-m's, measure builds only (I8, I16);
    - the same schedule on release builds, `writepath reader_release` (RC-I21, I16): its six
      release twins per judged tuple, each merge-on record valid only with merges observed
      (`segments.count` and `generation`, Task 10's Files), the merge-off rows against W0.
  - The cold cache race (`writepath cold_race`, I43; I18, I23), on every judged tuple, merge-off
    ones included: cold queries
    and a manual VACUUM building one file at once, against W0: the `cold_race_p99` and
    `cold_race_max` rows, and `cold_race_unlinked_bytes` in every session after it (zero). A run
    is valid only if the VACUUM merged the two-segment fixture (`segments.count` 2 → 1, so it
    read the cold input) and a query overlapped it (I16).
  - A cost the owner accepts is recorded as an `Approval` (tuple, row, baseline, statistic,
    max_U); an amended limit as an `Amendment`; every other limit stays enforced (R17). The direct
    W0 cost rows (R27) go to the owner with the trade.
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
- [ ] **Step 10: Release boundary** (R30, `t/054_release_boundary.pl`), for PostgreSQL 17 and 18,
  run on its own, never in a suite with `injection_points`:
  - build the archive with `packaging/build.sh` as `.github/workflows/package.yml` runs it, with
    that major's `pg_config` and the release feature set only; record its SHA-256;
  - unpack that exact archive into a fresh copy of a Postgres built without test options; clean
    `initdb`; before `LOAD`, `SET bitbm25.test_skip_merge_lock = on` (a placeholder); then `LOAD
    'pg_bitbm25'` (the placeholder is removed with a warning) and `CREATE EXTENSION`;
  - after `LOAD`, setting each mutation GUC of the inventory fails as unknown; ordinary merge
    behaviour is checked on its own (a flushing `merge_on_insert` statement ends `merged` while a
    second session sees the merge lock taken);
  - R30's absence checks (packaged SQL, `pg_proc`, `pg_settings`, `strings` against every
    `mutations.rs` marker, `cargo tree -e features`);
  - **negative controls:** the same t/054 against an archive built with `negative_control`, and
    one with `diag_skip_input_crc`, each must fail, and the failure must name that marker.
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
  - **VACUUM's enforced budget** (owner item 5): `vacuum_admission_unchanged`'s measured peak and
    the wide-schema rows.
- [ ] **Step 2:** Add each missed goal (R9) with the stage it points to, the owner's pending choices,
  and the order the numbers suggest, as the author's call for the owner to approve.
- [ ] **Step 3: Commit** `write path: inputs for the follow-on designs`.

---

## Spec coverage (self-review)

| Spec | Task |
|---|---|
| Direction: no regression; no silent failures; Postgres mechanisms | Global Constraints; R9, R11, R17, R21, R26–R29; T12 |
| §2 G1–G4 | T7, T11 (R9, R18); T6 |
| §4.1 records, head and CRC, body, empty vs NULL, covered and impure, jsonb, path sub-columns | T2 (`PendingRow`, `decode_values`, `ColumnTable`), T1 (layout, R21) |
| §4.1 one descriptor per build | T2, T3 (t/050 (d)), T4 (parts, straddle) |
| §4.1 format hook; encoded-record limit; every published record buildable (edited) | T2 (R15, R23, `body_limit_exact`, `raw_preflight`, t/050 (e)), T1 (`position_bound_is_conservative`) |
| §4.1 W0 fails loudly; upgrade note | T2 (t/050 (c)), T10 (catalog step), T11 |
| §4.1 engine API, property test, writer within reader's limits | T1 (R1, R2, R21) |
| §4.1 standbys; `p.bytes` | T2 (t/050 (b)) |
| §4.2 parts, compaction, wrap-safe positions; exact statistics; parallel shipping | T3 (R16), T4 (R20, t/053, the claim contract) |
| §4.2 the switch: off keeps endpoint reuse | T3 (`off_mode_reuses_across_moved`, `static_list_reused_on_huge_index`), T4, T7 |
| §4.3 flush unit and threshold | T11 (R10, R17) |
| §4.3 the polling waits (edited) | T8 (t/049), R4, R29 |
| §4.3 one capped merge per `IndexInfo`; plan, caps, target, newest run, try-lock | T10 (R5, R19), T9 (`candidates`) |
| §4.3 no input with exclusions; inputs checked | T9 (R31, t/057), T10 |
| §4.3 equality; README | T10 (`equality_contract_after_vacuum`, `twins_across_publication`, `merge_twins_detect_relabelled_row`), T11 |
| §4.3 merge memory, refused before chain ID or claim | T9 (R14's controller ruling and class table, `estimate_covers_each_class`, `no_large_growth`, `prepare_bound_covers_sizing`, `queue_quota_atomic`, `metadata_bytes_exact`, `batch_bound_counts_names`, `mixed_schema_cuts`, `analyzed_expansion_fallible`, `positions_loop_polls`, `unprepared_merge_is_w0`), T10 (`claim_exact`, `claim_hold_bounded`, `fixed_bytes_itemized`, `rejections_remember_every_over_budget`, t/051 (i), (k), (n), (o), t/052's attempt memory) |
| §4.3 lock order; merge lock; input check; retire then recycle | T9 (R6, R8), T10 (t/051 (g), t/010) |
| §4.3 segment accounting; G3 unmet | R18; T5 (`trace_gaps_detected`); T10 (t/052, osb `accounting_negative_controls`, `accounting_census_exact`), T11 |
| §4.3 interrupts; swap survives abort | T9 (Step 0 t/058, `cancel_while_workers_busy`, `analyzed_expansion_interruptible`, `positions_loop_polls`, `pending_expansion_cancels`), T10 (R7, `held_balanced`, `errors_at_each_boundary`, t/049 (e), t/051, t/056) |
| §4.3 counters | T10, T5 |
| §5 every row, the added gates, equal work, goals | T5, T7, T11; R11, R24–R29 |
| §6 tuples, eligibility, fallbacks, confirmation, optionless run; README table, TIN mapping | R17, R28; T5, T7, T11 |
| §7 exactness, crash, interrupts, locks, no autovacuum cancel, upgrade (edited), standby | T1–T4, T8, T10 |
| §8 order and instrumentation; step 8 | T1–T11 (R12); T3–T5 before T7; T12 |
| §10 calls | "Calls left to the builder" |

## Spec edits (this revision)

| Spec place | Edit | Reason |
|---|---|---|
| §4.1, after the format hook | every published record can be built: a raw INSERT checks the builder's position and span limits first (a cheap bound, full checked analysis only where needed); a record an earlier binary wrote past them raises a named error naming REINDEX; never wraps | C16 and the parent's no-silent-failure ruling: the builder's new limits applied to the ordinary builder too, so a raw record could be published that no reader, flush or VACUUM could build |
| §4.3, the 4× wait | the guarantee stated exactly: each sleep can run longer under scheduling, and a polling waiter has no queue position | I23: the previous wording ("a short hold costs a short wait") claimed an acquisition latency polling can't give |
| §7, Upgrade | the raw-row limit test: refused INSERT, abort, then read, flush, VACUUM and verify; the earlier-binary record's error and REINDEX | C16's required test |
| §9 call 5 | the cost now includes no queue position; measured as statement completion after a confirmed contended release, per path | I23 |
| Header status line | the round-5 note | records the edits |

Revision 7 (the T9/T10 review) edits nothing in the spec: none of its findings shows the spec
wrong. The spec fixes neither the publication wait's length, the claim's granularity, nor a
per-operation identity, so R4's bound, R14's claim steps and R18's global identity refine it
within its words.

Revision 8 (T9/T10 review round 2) edits nothing in the spec either. C8 asked that the plan
resolve its tension with §4.3's "A merge over budget is refused before it takes a chain ID or a
claim"; the spec isn't wrong there. R14 refuses every merge over budget at admission, before
either, and treats a manifest grown by a concurrent writer after admission as a release of the
attempt (`deferred_planning`, claims released), with the budget never exceeded. That reading is
the plan's, within the spec's words.

Revisions 9 and 10 (T9/T10 review rounds 3 and 4) edit nothing in the spec. No finding shows the
spec wrong. Revision 9's metered enforcement is replaced by the controller's ruling (R14),
which reads §4.3 literally, and the owner chose that ruling on 2026-12-16, answering owner item
11 with option A. The merge's memory is budgeted from its
output schema, every buffer class that grows with the data or the schema counted, the AM's
included. A merge whose estimate exceeds the budget is refused before it takes a chain ID or a
claim. Manifest growth by a concurrent writer after admission ends the attempt at one of the two
locked checks, as `deferred_planning` with its claims released, which is revision 8's reading.

Revision 11 (round 5) edits nothing in the spec: no finding shows it wrong, and C23 and I42–I45
change only how the plan measures and extends within §4.3's words.

## Review findings (round 5), where each is fixed

*Historical* (M23, R38): what that revision changed at the time. Where a later revision replaced
it, the rulings and the Tasks govern.

| Finding | Disposition | What changed |
|---|---|---|
| C16 raw INSERT can leave an unreadable list | fixed (parent's ruling) | R21: raw preflight (`position_bound`, else `check_row`) before `append`; W0 records over the limit raise `row-positions-over-limit` naming REINDEX; spec §4.1 and §7 edited; T1 `position_bound_is_conservative`, `check_row_matches_builder`; T2 `raw_preflight`, t/050 (e); owner item 10 |
| C11 `Walk` separates validation from use | fixed | `Walk::read` runs the caller's closure under the one lock; `check_locked`; `check_tail` (stamp, exact special space, `pd_lower` = offset, empty-list invariant); `check_runs` (arithmetic, disjointness, endpoints, manifest pages) with the full ownership check in `verify`; `stamp::get` stops clamping; T2 `walk_refusals` (interior block, backward tail offset, overlapping free run), t/055 |
| C13 verification doesn't follow the build's mapping | fixed (design 1) | R31: `build` returns the temporary mapping it verified, whatever `publish` found; `open_verified` with a slot token; T9 `verified_open_reverifies_new_mappings`, t/057 (a) competing destination, (b) S1 kept live by cancelling at `-finished` |
| C15 bulk delete and grouping inherit the proof | fixed (design 1) | R31: `verified_part` builds the exclusion and `Part` from the verified segment; bulk delete, grouping and merge inputs consume only it; T9 `bulk_delete_damaged_tid`, `grouping_uses_verified_bounds`, t/057 (c) the rebuild race |
| I2 publication states can't transition | fixed (parent's ruling) | R7: `PreOutput`, `Writing` (writer, draft, claim), `Finished`, `Cancelling` (only what survives); one exact claim; `swap_then`'s nonthrowing `on_commit`; release uses `claim_within`'s room rule; the guard audit table; T10 `errors_at_each_boundary`, `cancel_after_install`, t/051 |
| C10 sizing pass and live sets | fixed (parent's ruling R14) | R14: enforced `Budget` charged before each allocation; sizing pass = W0's walk, charged first, over actual cuts; queue byte quota (design 3); worker scratch apart; writers, row arrays and finalization charged; T9 `budget_enforced` (disjoint vocabularies, 1 MiB term, slow first batch, three non-first position fields), `sizing_pass_charged_first`, `batch_bound_refused` |
| C17 AM reservation from the entry count | fixed (parent's ruling R14) | R14: manifest decode charged from its encoded length, one decoded manifest at a time, growth rechecked before claim and swap; one exact claim (design 2) via `try_claim`; T10 `exact_claim_once`, `exact_claim_defers`, t/052 attempt memory (long snapshot, 50 cycles, fragmented free list, 8 flushers, 64 KiB cap) |
| C7 extended stats not preserved | fixed (parent's ruling) | R18: `IndexBulkDeleteResult` unchanged; `MaintOp` keyed by index and lxid, cleared on abort; `PROC_IN_VACUUM` tells VACUUM from validation; cleanup-only handled; census against `vacuum_count + autovacuum_count` plus manifest reconciliation; T5 zero-swap deletion test; t/052 parallel VACUUM |
| C5 repeatable slowdown passes | fixed (parent's ruling) | R28: cost iff m > L′ or Lo > 1 at n₂, even within τ; no cost needs U ≤ 1 + τ and nothing reproducible; L kept in the record; 1.51 fixture now fail; Codex's 1.029 autovacuum case returns cost; confidence per decision; owner item 9 |
| I28 selection can't reproduce the decision | fixed (parent's ruling) | R17 and T5: one immutable evidence set per release candidate keyed by artifact digests, settings, workload, baseline, fsync, role, pairs and decisions; `Approval` bound to comparison, statistic and max U; `Amendment` separate; T5 four-results and growing-approval tests |
| I22 reader memory gates | fixed | R25: footprint delta from a matched baseline; heap scope open across the whole sequence with live and peak apart; fresh-backend reference at a quiesced capture; T4 `heap_scope_sees_coexisting_parts`, t/053 fresh reference |
| C18 obsolete mappings retained | fixed | R19: planning prunes slots against the manifest, drops consumed inputs after publication, keeps 8 indexes' planner slots; `measure_mappings`; T9 t/057 (e); T5 `disk` and a row |
| I20 planning without progress | fixed | R19: 256 probes (misses included), 64 maps, 4 preparations, examined bytes, manifest cap; `Rejections` continuation keyed by inputs, schema and budget; T9 `planning_reaches_fifth`, `missing_cache_probes_bounded`, `manifest_cap_defers` |
| I29 workers can't see an unpublished cancel | fixed | R7: 10 ms timed receive, stop on each timeout and batch, condvar wake, join before `Cancelled`; sort-run merging and manifest decoding polled; T9 `cancel_while_workers_busy` |
| I23 polling claim and W0 comparison | fixed | R29: accurate guarantee (spec edits); advisory-lock handshake confirming contention on both binaries; client start and end, release and acquisition times; three paths apart; short holds and reacquisition; T5 `waits`, T8 t/049 (g) |
| I24 inflated or self-referential baselines | fixed | R27: direct costs against unadjusted W0 (writer and wide-schema footprint, peak size, maintenance completion) beside the safety ceilings; R28 table row |
| I18 observers not yet produced | fixed | T5 matrix by gate and binary with producer tasks; Task 3 lands the T7 observers on head; W0m instruments real scratch; `measure_pending_ids` replaces the test-only ids; smoke on Task 4's artifacts before T7 and the full matrix in T11 |
| I7 crash accounting | fixed | `update_meta_lsn`; per-claim and manifest-claim LSNs; effective sets with `free_now`'s semantics; logical bound vs physical tail; T10 t/010 cases (partly unused claim, claim from free runs, `-in-publish`) |
| C4 strongest negative control unreachable | fixed (executor) | t/050 (f): replacement suffix with the captured shape via `test_pending_alloc_blocks`, page identities from `test_pending_pages`, decoded TIDs from `test_last_pending_tids`; captured recovery flag in W0's early mismatch paths (R16) |
| I25 t/054 can't pass | fixed (executor) | R30 and T11 Step 10: placeholder before `LOAD`, unknown after; `packaging/build.sh` per `pg_config`; markers kept with `black_box`; controls name their marker; run apart |
| C2 incomplete-accounting test can deadlock | fixed (executor) | T4: the leader's shutdown hook snapshots and releases before the join; an actual parallel partial scan asserted |
| I6 worker GUC armed too late | fixed (executor) | T4 t/050 (f) kind 2 and T10 t/020: armed before the query, released by DSM flag, leader prewarmed, worker, chain and block asserted |
| I21 position-error API vs callers | fixed (executor) | R21: `try_place`/`try_field_tokens`, `field_terms` for position-free callers, each caller traced to its error boundary; T1 `placement_boundaries` |
| I9 text multiplicity | fixed (executor) | R21: per-field multiplicity from key type and path; T2 scalar-as-array, array-as-scalar, zero-element, empty scalar, NULL |
| I4 / I12 barrier control | fixed (executor) | T9 `barrier_control`: above-cap segment in another partition, verified explicitly, bounds, selected ids, no cross-partition merge |
| I15 harness and barriers | fixed (executor) | VACUUM-proper cases to TAP (t/055 (b), t/057); t/055 parks before the walk; inverse race bypasses both locks and waits for the competing swap (t/057 (d), t/051 (f)) |
| I19 driver lacks per-side files | fixed (executor) | T5/T6: `backend_ab.py` per-side work and open files; reversed-files check fails both |
| I30 EXPLAIN counters and RLS | fixed (executor) | T4 `pending_counters_respect_rls` under `may_see_stats_through` |
| I31 experiments on the wrong workload | fixed (executor) | T6 Step 4: moved to T4 (serialized length, framing, streaming) and T10 (exact claim, now adopted) |
| I27 W0's path | kept, with the qualification | R14: W0's walk count with and without `memory`, admission walk included; T0 freezes both; T9 `unprepared_merge_is_w0` |
| C14, C3, I10, M4, §4.2 off mode, I16, I17, I26, M2, M5 | confirmed fixed in round 5 | kept |
| Review designs 1, 2, 3 | adopted | R31, R14 (with R7), R14 |
| Review design 4 | kept | R14 |

## T9/T10 review (Codex), where each is fixed

*Historical* (M23, R38): what that revision changed at the time. Where a later revision replaced
it, the rulings and the Tasks govern.

Revision 7. Each finding was checked against the code at 2d42ecb and 8f366b2 and PostgreSQL
17.12 and 18.7 before it was taken.

| Finding | Disposition | What changed |
|---|---|---|
| C1 the encoded-batch bound is false | accepted | R14 item 2: bound(b) counts names, `terms` × the `(Meta, usize, usize)` size, posting and position words, `inline`, and one `Vec<u64>` header per field up to the highest; exact reserves; `prepare` walks assembly's own output keys and hands assembly its cut table (`batch_bounds`, `oracle::take_batches`); T9 `batch_bound_counts_names`, `mixed_schema_cuts`, `budget_enforced` asserts every batch ≤ its bound |
| C2 the AM exceeds its budget around publication | accepted | R14: the AM's share charged per phase (planning, claiming, swapping); the swap holds one decoded manifest (`claim_for_swap` reuses the swap's own free runs, one encode); growth checked in `try_claim` under the metapage lock and in `publish` under the structure lock (`Charged`); T10 `am_share_phases` (t/052) |
| C3 one exact claim can block every reader | partly accepted | Not new: W0's flush already holds the exclusive metapage for one exact claim through `write_exact` (chain.rs:221–229, pending.rs:213). Fixed anyway: the output is claimed in steps no larger than a flush's claim (`claim_step` = max(64, ⌈`max_mutable_segment_size` / CAPACITY⌉) pages; at most 4 steps at the cap), with the held region's stop between steps; a reservation protocol was rejected as new machinery for a bound the steps give. T10 `claim_steps_exact`, t/051 (j) (a reader completes between steps), t/010 `-between-claims`; T11's reader-latency row |
| C4 the 4 GiB analyzed allocation is outside Task 9 | partly accepted | R14 item 6: pass 1 sums the new keys' bytes exactly; the expansion reserves fallibly (`try_reserve_exact`), checks interrupts every 4,096 terms and 1 MiB, maps OutOfMemory to 53200, and poisons the builder on error; T9 `analyzed_expansion_fallible`, `analyzed_expansion_interruptible`. Not taken: a new memory limit on flush or readers. Neither W0 nor the spec has one, and a cap would refuse rows W0 accepts, which is an owner trade nobody has asked for |
| C5 C7 can pass with missing segments | accepted | R18: quiescent anchors (`measure_anchor`, log markers, `track_counts` asserted), every generation replayed, every sample matched, the census required, a global identity apart from each operation's contribution; osb `accounting()` fixed with six negative controls (the review's three and three more) |
| C6 `MaintOp` can't represent maintenance's lifecycle | accepted | R18: a map keyed by (index, lxid), op id the VXID; validation ends at its bulk-delete return (`validate_index` never calls `amvacuumcleanup`, index.c:3491 PG18); one `XactCallback` logs `end`, `incomplete` or `abort`; t/052 two indexes × two rounds, concurrent validations |
| I1 the census measures another boundary | accepted | R18: C ≤ Δcensus ≤ C + A at `pgstat_report_vacuum` (vacuumlazy.c:929, after `lazy_truncate_heap` at 853), with `track_counts`; t/052 cancels a VACUUM in heap truncation (`cleanup-end` then `abort`); osb `accounting_census_boundary` |
| I2 publication loses ownership in its interfaces | accepted | R7: consuming transitions (`Writing::copy(self)`), `claims: Vec<Claim>` carried through `Cancelling`, `Finished` carries its entry and `WalFlushed`, `publish` returns `(Swapped, DirSync)` with `Installed::sync_list` taken before the swap and `disarm` in `on_commit` (which allocates nothing); `release(&[Claim])` |
| I3 the held region has unchecked work | accepted | R7: `Held` registers the wait events and balances `HOLD_INTERRUPTS` on every exit; the manifest walk and decode take the stop (`read_manifest_with`); the remaining unchecked items are listed with their bounds; R4: publication gives up after `INSERT_PUBLISH_POLLS` = 16 polls (`publish_busy`); T10 `held_balanced`, t/049 (e), t/051 (a) at `-planning` |
| I4 R19 can't deliver its progress | partly accepted | R19: misses remembered by stable chain id across generations, cleared at the wrap; `OverBudget` keys kept; static reasons recomputed; progress within ⌈M / 256⌉ + 1 attempts with nothing else costly ahead; T10 `missing_files_progress` over consecutive real flushing statements. Rejected: cap and target in the key; cached checks don't read them, and a changed run changes its inputs |
| I5 the exactness tests share their error | accepted | Global Constraints and T10: `test_reference_check` is never the oracle after a merge; independent twins (`test_twin_rows` over all rows, any field and phrases; `twin_tables` checks each plan uses its own index); negative control `merge_twins_detect_dropped_row` (`bitbm25.test_merge_exclude_tid`); twins across publication, rollback and the ordinal wrap |
| I6 maintenance can leave a damaged file serving queries | accepted | R31 and cache.rs `build`: a competing destination is checksummed and kept if equal, else replaced by the verified temporary file with `cache-file-mismatch` logged; T9 t/057 (a): a fresh query right after is exact, with a positive control |
| I7 the crash test can't observe its WAL evidence | accepted | R18 trace: separate `phase=selected`, `phase=claim` (per step, with its `claim_lsn`), "manifest claim" and swap lines, each logged after its record; T10 t/010 judges each record against F on its own; the oversized never-written claim (`test_claim_private`) replaces the flush with a partly unused claim, which W0's exact flush can't produce |
| I8 the gate misses the reader stall and two producers | accepted, except restating the default | R28: the reader-latency row during extending claims; the publication-wait row's W0 side is W0's same flushing statement (harness `waits` on both binaries); the scratch row reads `measure_scratch_server` (head and W0m). The default is not restated: the spec already ships off unless every row passes, and restating it would be an owner decision |
| I9 the standby test assumes the wrong leader behaviour | ruling R32 | leader prewarmed (parallel.rs:537 opens the full view first) and checked by EXPLAIN on the completing run; the worker's exact next block; the HINT `replica-page-reused` asserted; feedback off recycles with `test_swap_recycle`; a separate core-conflict case |
| M1 a third `Waiter` indexes past two counters | ruling R33 | `Waiter::Publication`, `WAITERS = 3`, arrays sized from it, `measure_waits` publication columns; t/049 (d) reads them |
| M2 callers and existing items | ruling R33 | T9 migrates testing.rs:820 and names testing.rs:301; T10 registers the reloption and reader only and leaves `maybe_flush` as built |
| M3 preservation and the executor's rulings | ruling R33 | `unprepared_merge_is_w0` moved to Preservation with a positive control; Task 9 reads Task 0's committed JSON; P6 (VACUUM keeps W0's entry) and P9 (attempt tests in Task 10) written into the plan |
| M4 the claim tests | ruling R33 | `claim_defers` is TAP and fills after the flush (t/051 (i)); `test_write_claimed(index, len)` tests the writer's boundaries at arbitrary lengths (`writer_boundaries`) |
| M5 parallel VACUUM's stats | ruling R33 | t/052 compares the AM's returned `IndexBulkDeleteResult` from the trace and VERBOSE, not `pg_stat_all_indexes`, and asserts workers launched (vacuumparallel.c:709) |
| M6 check commands | ruling R33 | Tasks 9 and 10 run `CHECK18` and `CHECK17` as whole suites; `CHECK17` with `BITBM25_PREV_INSTALL` unset |
| Retain: merge-before-structure lock order, `Build::Alone`, two-way exclusion checks, `GlobalVisCheckRemovableFullXid` retirement | kept | unchanged |
| Retain: VACUUM's W0 admission apart (P6); the enforced guarantee stated for the inserter | kept | R14 states the enforced budget for the inserter only; VACUUM's wide-schema overrun stays owner item 5 |

## T9/T10 review round 2 (Codex), where each is fixed

*Historical* (M23, R38): what that revision changed at the time. Where a later revision replaced
it, the rulings and the Tasks govern.

Revision 8. Each finding was checked against the code at c493073 (W0 at 3896a05 for C7's
scope), open-search-bench at e98663c, pgrx-pg-sys 0.20.1 and PostgreSQL 17.12 and 18.7 before
it was taken. Where a revision 7 fix was the problem, it was redesigned, not patched (C9, I10,
I12, I18).

| Finding | Disposition | What changed |
|---|---|---|
| C7 a PostgreSQL ERROR can underflow the interrupt count | accepted; pre-existing | Confirmed: errfinish zeroes `InterruptHoldoffCount` (elog.c:534 PG18, 537 PG17); pgrx's FFI guard doesn't restore it (ffi.rs:160–212); `Buf::drop`'s `UnlockReleaseBuffer` then resumes below zero (miscadmin.h:136–140), which `LWLockReleaseAll` guards against (lwlock.c:1942–1962). It affects W0 and Tasks 0–8 (the metapage `Buf` across `claim_within`/`extend`, `free_now`, `GenericXLogStart`, the pending append), only for native ERRORs: an assertion abort and cluster restart on cassert, and on release a wrapped count that leaves the session deaf to cancel until its next ERROR. R34: `Buf::drop` holds interrupts first when the count is 0. Task 9 Step 0, its own commit: t/058 with the `injection_points` `error` action at the new `bitbm25-extend-locked`, both majors, backend and postmaster survive, cancel serviced |
| C8 R14 can't enforce the advertised peak | accepted | R14: `F_READ`, `F_CLAIM`, `F_SWAP` cover `check_runs`/`apart` and `combine`'s cuts, not only the decoded value; mapping metadata charged from the header (`Segment::metadata_bytes`) and retained for inputs; the inserter builds no exclusion (bounds through `column_bounds_with`); workers' per-input term and name buffers charged from `prepare`'s longest key; `measure_last_merge_phases` observes each phase; growth barrier at `-before-claim-lock` after every earlier read, swap growth tested apart. §4.3's refusal rule: admission refuses before chain ID and claim; concurrent growth after it releases the attempt within the budget ("Spec edits": no edit). T9 `metadata_bytes_bounds_open`, `budget_enforced` (eight 1 MiB-name inputs), `am_share_factors`; T10 `am_share_phases` |
| C9 the census can certify a missing operation | accepted; redesigned | R18: exact per table (Δcensus = committed table operations, grouped by (table, op), every tracked index present); an abort before `cleanup-end` isn't counted; one after it is ambiguous, so the run is invalid and rerun. Revision 7's inequality removed. osb `accounting_census_exact` with the review's counterexample; t/052's truncation cancel classified ambiguous |
| C10 Task 11 can omit the new gate rows | accepted | Task 10's osb files: `writes.py` `MERGE_COLUMNS`/`OUTCOMES`; `tuples.py` `OUTCOMES`, `publish_busy_rate` (new `"ceiling"` kind, 0.01), `extending_reader_p999`/`_max`, `CONTROL_ROWS`, `OBSERVERS`; `summary.py` `NEEDS` (`measure_scratch_server`) and extractors. R28: the ceiling rule; Task 11 judges `INSERT_PUBLISH_POLLS` by it. `registry_new_rows`, `registry_controls` (missing and failing each reject the tuple) |
| I10 the claim step uses the wrong unit | accepted; redesigned | R14: `CLAIM_STEP` = 64 pages (W0's ChainWriter `CLAIM`), any number of steps; `try_claim` extends and catches up at most 64 blocks per hold and decodes free runs once per generation; extending outside the lock rejected (a concurrent claimant orphans the blocks). T10 `claim_steps_exact`, `claim_hold_bounded` (a small compressible flush, a 64 MB threshold, trace `extended`/`caught_up`/`decoded`), t/020's promoted standby with a short file |
| I11 pending OOM reaches the wrong error path | accepted | R14 item 6: the decoder's buffers, map slots and posting appends fallible; polling in the decoder, so both passes; `add_pending` and the readers route OutOfMemory to 53200, interrupts to PostgreSQL, only invalid data to corruption. T9 `analyzed_decoder_fallible`, `analyzed_expansion_interruptible` (pass 1), `pending_oom_is_53200` and `pending_expansion_cancels` through the real callers (`test_fail_alloc_over`, `test_cancel_in_expansion`) |
| I12 the continuation can preserve a stale refusal | accepted; redesigned | R19: `RejectionKey` without the budget; `Rejections` keeps the engine estimate, and each attempt recomputes admission at the current E and budget; grouping consults misses before probing; `column_bounds_with` polls the stop. T9 `column_bounds_polls`; T10 `over_budget_recovers` (a Recycle shrink, a raised budget), `missing_files_progress` partitioned |
| I13 publication accounting loses committed outcomes | accepted | R7/R8: `on_commit` counts `merges` or `refused` and disarms (`Attempt::commit`); VACUUM's `merge_all` handles refusal (file dropped, count kept, LOG); `merge-batch-bound` is an internal ERROR (`errored`). T9 t/057 (f); T10 `errors_at_each_boundary` with the counter identity after each, `batch_bound_is_errored` |
| I14 the maintenance trace's producers and tests disagree | accepted | Contract and R18: the callback drains stored entries without the current VXID (PG18 clears it first); entries keep the table and the last generation and segments; one decimal op format on maintenance and swap lines; two indexes sharing an op id and the concurrent writer are positive controls; malformed formats rejected (`accounting_op_format`) |
| I15 the crash barriers precede some evidence | accepted | R7: `-after-claim` after `try_claim` returns and its trace line, outside the metapage lock; `test_claim_private` logs its claim line with the LSN; t/010 judges every record against F alone; page accounting over max(`meta.blocks`, physical) with [physical, `meta.blocks`) not in the file (blocks.rs) |
| I16 the publication benchmark blocks the wrong operation | accepted | R29: head's case parks the merge at the measure-only `measure_publication_gate` after its flush, claims and copy, then starts the holder; a record counts only with one publication wait and no threshold or extend wait; W0's only with one threshold wait. osb `waits_publication_case` with negative controls |
| I17 the twin tests have impossible assertions | accepted | Global Constraints: plan assertions only on scanning statements, metadata compared apart; rollback cases in TAP (t/051 (c)); `test_twin_rows(.., scores)` compares statistics before bits, rows only for t/042's different histories; the dropped-row control checks the TID's run and queries and a difference past hit 10,000 |
| I18 a valid cache race keeps duplicate storage | accepted; redesigned | R31 and the cache contract: when the competitor checksums equal, `build` returns its mapping and drops the temporary one; the temporary mapping only when placed or repairing. `measure_mappings.unlinked_bytes`; t/057 (a)'s positive control asserts no unlinked mapping; the storage row samples writer, reader and VACUUM sessions; Task 11 measures the cold race with merge off |
| M7 publication polls once too often | ruling R35 | `polls >= INSERT_PUBLISH_POLLS`: 16 sleeps, 135 ms; t/049 (e) asserts exactly 16 polls |
| M8 `PathWaits` is already exhaustive | ruling R35 | `Publication` arm and `PUBLICATION_WAITS` static; R33 M1's array text and `WAITERS` removed |
| M9 unaligned segment lengths; released pages | ruling R35 | `claim_steps_exact` uses lengths that are multiples of 8; `writer_boundaries` (arbitrary bytes) keeps exact lengths and asserts released pages in flight under `RELEASED_OWNER` until a swap |
| M10 the parallel VACUUM message and VERBOSE fields | ruling R35 | singular and plural accepted, N = 1 expected with two btrees; tuple fields from the trace, page fields from VERBOSE |
| M11 EXPLAIN sums participants | ruling R35, R32 | the leader's `test_pending_builds()` delta 0, complete accounting, the worker's `leader_pid`, and the summed counters |
| M12 `test_merge_run` publishes | ruling R35 | `test_prepare_run(index, inputs) -> (estimate, am_share)`, prepare-only; used by `newest_over_budget_tries_older`, `budget_underflow`, `over_budget_recovers` |

Round 1's partly closed and open items, as round 2 judged them, and where each is now answered:

| Round 1 | Round 2 status | Answered by |
|---|---|---|
| C1, I6, M2, M3, M6 | closed | unchanged |
| M1 | closed (text stale) | M8 |
| C2 | partly closed | C8 |
| C3 | partly closed | I10 |
| C4 | partly closed | I11 |
| C5, I1 | partly closed; open | C9 |
| C6 | partly closed | I14 |
| I2 | partly closed | I13 |
| I3 | partly closed | C7 (the guard audit's missing path), I12 (grouping's bounds walk) |
| I4 | partly closed | I12 |
| I5 | partly closed | I17 |
| I7 | partly closed | I15 |
| I8 | partly closed | C10 (registry), I16 (schedule), I18 (storage row) |
| I9 | partly closed | M11 |
| M4 | partly closed | M9 |
| M5 | partly closed | M10 |

## T9/T10 review round 3 (Codex), where each is fixed

*Historical* (M23, R38): what that revision changed at the time. Where a later revision replaced
it, the rulings and the Tasks govern.

Revision 9. Each finding was checked against the code at c493073, W0m at 69b3852,
open-search-bench at e6cdeb8, pgrx 0.20.1 and PostgreSQL 17.12 and 18.7 before it was taken.
Two classes had failed three rounds on one premise each, so their premises were tested first
and replaced, and what they superseded deleted:
- **(a) the budget is enforced by listing every allocation's charge**: replaced (C2 → C8 →
  C12). The extension's allocator meters live bytes in every build; admission is the intrinsic
  estimate against the headroom; a check at every stop ends an attempt that crosses the budget,
  with overshoot ≤ G. Deleted: `Phase`, `am_share`, `F_READ`/`F_CLAIM`/`F_SWAP`, `DRAFT_FIXED`,
  `Charged`, `Segment::metadata_bytes`/`metadata_len`, the growth checks,
  `measure_last_merge_phases`, `am_share_phases`, `am_share_factors`, `metadata_bytes_bounds_open`.
  §4.3's refusal rule under metering is owner item 11;
- **(b) the metapage hold is bounded by stepping claims under it**: replaced (C3 → I10 →
  C13/I27). Revision 8 rejected extending outside the lock, saying a concurrent claimant would
  orphan the blocks. The exact unsafety is narrower: `extend` reads the file's size
  (alloc.rs:251) before taking the extension lock (:255), so a block extended in that window is
  jumped by `meta.blocks = max(meta.blocks, last + 1)` (:263) and leaks; nothing is ever doubly
  owned. Reading the size under the extension lock closes the window (t/051 (l)); then `extend`
  takes every block past `meta.blocks` before it extends (:252), and those blocks already count
  free (blocks.rs:221–222). Every claim now repairs before its hold, and a claim over 64 pages extends under the relation
  extension lock alone (`ExtendBufferedRelBy`, which takes that lock itself, bufmgr.c:2674–2675)
  and records in a second hold. Deleted: `CLAIM_STEP`, `claim_steps`, `Step`, `NoClaim::Grown`,
  the cached free runs, `-before-claim-lock`, `-between-claims`.

| Finding | Disposition | What changed |
|---|---|---|
| C11 R34 leaks a holdoff on local buffers | accepted | Confirmed: `LockBuffer` returns at once for a local buffer (bufmgr.c:5628–5629 PG18, 5227–5228 PG17), so its release resumes nothing. R34: hold only for a shared buffer with the count at 0. Task 9 Step 0: controls for a temporary index's success path and native ERROR, and a Rust raise caught by `catching()`, each followed by a cancel; the R7 audit row and Review Focus 4 |
| C12 the phase budget excludes live allocations | accepted; superseded by premise (a) | Claims, page lists and mapping construction are counted by the meter, so no class can be left out. Engine `overshoot_bounded`, `sizing_pass_metered`; T10 `memory_stops_each_phase` (`test_meter_bump` at five points); t/052's attempt memory over a wide schema within budget + G |
| C13 the 64-block bound stops before publication | accepted; via premise (b) | `claim_for_swap` takes `claim_within`'s path, so a 513-page manifest claim extends outside the hold. Repair runs before every hold, so no hold repairs (`hold_repaired`). `claim_hold_bounded` (manifest claim ≤ 64 per hold); t/020 runs twice so that the extension path and the pending append each come first, with the threshold at 1 MB so an eligible output passes 64 pages |
| C14 the gate can omit required comparisons | accepted | Confirmed: `_needs` filters by `applies` before `CONTROL_ROWS` (tuples.py:567–576), and `decide` rejects absent baselines before dispatch (tuples.py:398–410). Four explicit reader rows (`_w0`, `_control`) as the WAL rows are; the ceiling kind with baseline `"self"`, paired ((0, 0), (events, exposure)) in `_pair`, zero exposure missing; `registry_controls` through `summary.members`, `_pair` and `choose`, with a positive control |
| I19 admission disagrees between paths | accepted | `merge::admits(estimate, &budget)` is the one test; only estimates `prepare` returned are remembered; `test_last_merge` reports `headroom`; `over_budget_recovers` moves to TAP t/051 (k) |
| I20 the analyzed decoder has unpolled passes | accepted | `decode_analyzed` takes a stop used by `CheckOnly`'s validation and both builder passes, polling every 2^18 positions within a term too; `lexicon_key` fallible; failures and cancels injected per pass (`'<check|pass1|pass2>:<n>'`); the pg fixture is a flagged analyzed overflow record (`test_append_head`); engine `positions_loop_polls` |
| I21 W0m can't give path deltas | accepted | W0m: `structure_lock_waiting(rel, path)` with threshold and `extend` callers, `measure_waits` with head's columns (polls and publication 0). R29 step 3: the driver confirms the publication wait before releasing the holder. osb `observer_signatures`; `waits_publication_case` rejects a schedule that releases the holder first |
| I22 the outcome workload can't reach `publish_busy` | accepted | `outcomes` schedules each outcome, `publish_busy` through a holder and the gate, and marks those runs injected; `publish_busy_rate` excludes them; positive extension evidence is `extended_blocks` > 0. osb `outcomes_deterministic` |
| I23 the unlinked test can't see the losing mapping | accepted | Mapping identity (device, inode) from the opened file; unlinked when the path's differs or is missing; head and W0m both report `unlinked_bytes`. R28: the storage row on all tuples, the cold-race p99, max and unlinked-bytes rows |
| I24 validation entries are drained twice | accepted | The validate entry leaves the `MaintOp` map when `end` is logged. t/052: commit and abort after validation, each with one terminal record |
| I25 t/010 demands an unflushed manifest claim | accepted | `-in-publish`: the manifest claim in flight if its `lsn=` ≤ F, else present or absent |
| I26 the twin control fails on statistics first | accepted | `test_merge_relabel_tid` (`'<from>=<to>'`): a TID-only substitution, statistics unchanged; `merge_twins_detect_relabelled_row` requires a row difference naming the row, not `stats-differ`, past hit 10,000 |
| I27 every step rescans the free list | accepted; via premise (b) | Free runs decoded once per claim (`free_scans=1` in the claim line). `claim_hold_bounded` and the reader rows add a 500-run free list with 8 concurrent flushers |
| M13 `int8` GUCs | ruling R36 | `i32` or checked strings: `measure_publication_gate` `i32`; `test_fail_alloc_over`, `test_cancel_in_expansion`, `test_merge_relabel_tid`, `test_meter_bump` checked strings |
| M14 the trace omits `estimated_count` | ruling R36 | on the `bulkdelete-end` and `cleanup-end` lines; t/052 compares it |
| M15 two merge-lock bypasses | ruling R36 | the GUC `bitbm25.test_skip_merge_lock`, landed in Task 9; Task 10's function removed, its TAP cases `SET` the GUC |
| M16 op keys aren't unique until restart | ruling R36 | the claim dropped; `accounting()` rejects a key opened twice in one evidence interval (`duplicate-op`) |

Round 2's partly closed items, as round 3 judged them, and where each is now answered:

| Round 2 | Round 3 status | Answered by |
|---|---|---|
| C9, I13, M7, M8, M9, M11 | closed | unchanged |
| C7 | partly closed | C11 |
| C8 | partly closed | C12, premise (a) |
| C10 | partly closed | C14 (reader controls, ceiling), I23 (cold race) |
| I10 | partly closed | C13, premise (b) |
| I11 | partly closed | I20 |
| I12 | partly closed | I19 |
| I14 | partly closed | I24 |
| I15 | partly closed | I25 |
| I16 | partly closed | I21 |
| I17 | partly closed | I26 |
| I18 | partly closed | I23 |
| M10 | partly closed | M14 |
| M12 | partly closed | I19 (the helper returns the estimate only; `admits` decides) |

## T9/T10 review round 4 (Codex), where each is fixed

*Historical* (M23, R38): what that revision changed at the time. Where a later revision replaced
it, the rulings and the Tasks govern.

Revision 10. Each finding was checked against the code at c493073, W0m at 69b3852,
open-search-bench at 5ba592c, pgrx 0.20.1 and PostgreSQL 17.12 and 18.7 before it was taken. None
was rejected. The two premises revision 9 replaced were judged on the controller's instructions:
- **(a) memory metered at polls**: replaced by the controller's ruling (R14), which supersedes
  owner item 11. Metering failed as C15–C17 and I31–I33: a poll per MiB processed doesn't bound
  capacity allocated, workers raced for one headroom, an always-on allocator cost every query,
  and a base taken before `prune_slots` credited freed caches. The budget is now an
  admission-time estimate, as PostgreSQL treats `maintenance_work_mem`:
  - one table of every class that grows with the data or the schema, each with its site and the
    case that maximizes it (E1–E13, A1–A7);
  - exact reservations; fixed worker shares; one fixed constant; mapped files not counted;
  - the counting allocator back in measure and test builds, validating the estimate;
  - two locked checks.

  Deleted: `pg/src/meter.rs`, `Budget` (`check`, `check_for`, `headroom`), `memory_stops`,
  `test_meter_bump`, G, `POLL_BYTES` as a memory bound, `phase=stopped`, `overshoot_bounded`,
  `sizing_pass_metered`, `memory_stops_each_phase`, `test_last_merge`'s `headroom` and
  `memory_stopped`, and `test_fail_alloc_over` (replaced, I34). Nothing of the meter was kept:
  the stop polls remain, for cancellation only. Rounds 2 and 3 failed on missed classes and on
  a claimed proof. The table, the per-class witnesses and a measured validation in place of a
  proof are the difference;
- **(b) extending before the metapage hold**: kept. Codex found no double allocation or standby
  replay defect in it, and confirmed that the locked size read closes the race. What was left is
  fixed: spare blocks are counted before extending more (I28), pins are released before any stop
  or point and the repair is chunked and observed before the first hold (I29), and the evidence
  can now fail (I30). The plan's claim that VACUUM and `verify` prove spare blocks' ownership is
  corrected: only test accounting counts them free (blocks.rs:221–228; vacuum.rs:116;
  verify.rs:32–73), and ownership rests on `extend` taking them first.

| Finding | Disposition | What changed |
|---|---|---|
| C15 G is not an allocation bound | accepted; via premise (a) | Confirmed: whole row maps and field arrays (lib.rs:2922–2945), copied position lists (3027–3028, 3048), geometric manifest growth (chain.rs:318–325), whole decodes and sorted cuts (manifest.rs:171–189; alloc.rs:75–90), mapping metadata before any check (seg.rs:1894–1898, 1938–1978, 2033), a realloc's overlap uncounted (measure.rs:107–114), GenericXLog palloc (generic_xlog.c:64–69). R14's class table counts each; exact reservations (`no_large_growth`); the queue quota reserved under its mutex (`queue_quota_atomic`); mappings not counted and GenericXLog in `FIXED_BYTES`; the allocator counts a realloc's new block before freeing the old. Engine `estimate_covers_each_class` (a witness per class), `prepare_bound_covers_sizing`, `metadata_bytes_exact`; T10 `fixed_bytes_itemized`, t/052's AM cases |
| C16 the claim can decode a grown manifest; the swap can exceed the budget | accepted | R14's two locked checks: `admit` in the claim's first hold before `free_now` (`NoClaim::Grown`), and the swap's admission in `publish` under the structure lock, before install and the last cancellation point. The manifest can't change while the structure lock is held, and the in-flight list is bounded by the metapage, so that check bounds the whole swap. `-before-claim-lock` restored. t/051 (n) and (o), each with a positive control |
| C17 the meter loses memory across attempts | accepted | An attempt scope apart from `measure_heap_scope`, opened at `Held::enter` and re-based after `prune_slots` by what it freed; closed by `Attempt::end` or its unwinding Drop. t/052: consecutive merged, cancelled and errored statements in one backend; an attempt after obsolete slots reads the same peak as in a fresh backend; `metadata_max` with `max_merged_segment_size` 8 MB, since its header alone passes 64 KiB (seg.rs:1384–1387, 1417–1419) |
| C18 the gate needs observations its builds can't give | accepted | Outcome latency for the six other outcomes on release; `publish_busy` latency a measure row timed from the gate's release, against W0m (R29); reachability its own count row. `mapped_cache_storage` `_always`, the largest session's sample. `merge_counters` exported per run; `Evidence.all` sums every required run with matching digests for the ceiling. osb `outcomes_deterministic`, `storage_row_all_sessions`, `ceiling_aggregates_runs` |
| I28 repeated cancellation grows the file | accepted | Each pre-extension, under the extension lock, asks for min(64, the rest − (size − `meta.blocks`)). t/051 (p): three cancelled 200-page claims, then a successful one, grow the file by 200, not 392 |
| I29 repair and bulk-extension lifetimes | accepted | Every pin `ExtendBufferedRelBy` returns (bufmgr.c:866–875 PG17, 872–881 PG18) released before the lock, the point and the stop; `ensure_blocks` in 64-block steps releasing the lock and polling between (alloc.rs:234–239 held it throughout); `bitbm25-claim-repaired` after the repair, before the first hold; `measure_claims`' `max_repair_step`. t/020 reads the length there |
| I30 the extension evidence can't establish its claims | accepted | `ClaimStats` on every exit (`Err` carries it); the manifest-claim line gains holds, free scans and extension counts; `claim_hold_bounded` at a 1 MB threshold (cap 4 MB ≥ the 2 MB output); the 8-session case is TAP t/051 (m); t/051 (l) has s3 take 60 of s1's 64 spare so s2 must extend 60, and fails RED with 64 unaccounted; `test_write_claimed` reports `extended` |
| I31 continuation can starve the fifth run | accepted | One formula, with nothing measured: `admits(estimate + FIXED_BYTES ≤ budget)`, the estimate the run's remembered engine estimate or lower bound plus the current AM terms, in cached and fresh decisions alike. `prepare_bound` admits the sizing pass first, so every `OverBudget` is remembered, the ones refused before `prepare` included (u64::MAX on overflow). `planning_reaches_fifth` adds four runs refused at `prepare_bound`; `rejections_remember_every_over_budget` |
| I32 memory-stop routing is contradictory | accepted | No memory stop remains. Outcomes are typed where each stop happens: `abandon` records its reason in a `Cell<Option<Outcome>>`, the interrupt asked first (manifest.rs:447–448 returns None for both); `NoClaim::{Full, Grown, Stopped}`; the swap's admission `deferred_planning`; workers stop on cancel only. t/051 (q) `stop_reasons_typed`; t/049 (d) asserts the cancel is `interrupted` |
| I33 an always-on allocator needs a timing gate | accepted; via premise (a) | The counting allocator stays in measure and test builds (measure.rs:80–122, as at c493073), so release builds pay nothing and no timing row is needed |
| I34 the OOM trigger misses `CheckOnly` | accepted | Confirmed: the decoder reuses one term and one position vector (analyzed.rs:511–553), so a 1 MiB byte threshold never fires on the 12 KiB fixture. `bitbm25.test_fail_reservation = '<pass>:<site>:<ordinal>'` (sites term, positions, key, map, posting, lexicon_key) through the engine's `fail_reservation` hook; every (pass, site) pair the pass reaches; a three-field `lexicon_key` case in the engine and in pg |
| I35 the validation-abort control aborts a later transaction | accepted | Confirmed: validation commits before the older-snapshot wait (indexcmds.c:1731, 1753, 1771 PG17; 1776, 1798, 1816 PG18). The point `bitbm25-validate-end-logged` right after the AM logs `end`, attached with `error`; exactly one terminal record |
| I36 the reader workload has no producer | accepted | `writepath extending_readers`, registered in writepath.py's `COMMANDS` and `HANDLERS` and writepath.sh's `COMMANDS`; empty and fragmented cases, the fragmented one from a deterministic release schedule read through `measure_manifest_state.free_runs`; `pg_relation_size` every 10 ms; reader queries must overlap extension intervals in both cases. osb `extending_readers_registered`, `extending_readers_overlap` |
| M17 `estimate` must be nullable | ruling R37 | `Option<i64>` |
| M18 superseded staging and temporary-mapping text | ruling R37 | the staging sentence deleted; Review Focus 2 names the verified mapping used |
| M19 the 513-page figure | ruling R37 | ⌈E / (CAPACITY − 8)⌉: 516 pages for 4 MiB |
| M20 W0m must be rebuilt | ruling R37 | Task 11 Step 2 rebuilds and installs W0m from `piece-wp-w0m` at its Task 10 commit and records its digest before the smoke |

Round 3's findings, as round 4 judged them, and where each is now answered:

| Round 3 | Round 4 status | Answered by |
|---|---|---|
| C11, I21, I25, I26, M13, M14, M15, M16 | closed | unchanged |
| C12 | open | the controller's ruling (R14): C15, C16, C17 |
| C13 | partly closed | I28, I29, I30 |
| C14 | partly closed | C18 (builds, ceiling), I36 (producer) |
| I19 | partly closed | I31 |
| I20 | partly closed | I34 |
| I22 | partly closed | C18 (outcome latency split from reachability) |
| I23 | partly closed | C18 (storage predicate and extractor) |
| I24 | partly closed | I35 |
| I27 | partly closed | I30 (concurrent case in TAP) |

## T9/T10 review round 5 (Codex), where each is fixed

Revision 11. Each Task 10 and Task 11 finding was checked against the code at c493073, W0m at
69b3852, open-search-bench at 5ba592c and PostgreSQL 17.12 and 18.7 before it was taken. None
was rejected. By the controller's ruling the Task 9 plan review stops here: Task 9 is built from
revision 10 (cbe6a7b), its round-5 findings go to the implementer as a must-resolve list, each
closed in code with a test that fails first, and Codex then reviews the code. Task 10 records the
Task 9 interfaces it consumes that the build may change, without settling them. Pre-extension
stands: round 5 found no defect in it, and revision 11 changes only its lock and its evidence.

**I45's lock decision: victim selection and zeroing stay outside the extension lock.**
`ExtendBufferedRelShared` acquires and zeroes its victims first, then takes the lock, reads the
size, extends and releases (bufmgr.c:2224–2243, 2256, 2265 PG17; 2643–2662, 2675, 2684 PG18). A
pre-extension now holds no lock of its own across the call, so a dirty victim's write and WAL
flush no longer block the index's other extenders. Its size read moves outside the lock, which
is safe because it records nothing: ownership comes only from a hold's `extend`, whose size read
stays under the lock. An overtaken read can extend at most 64 spare blocks, which the next hold
takes. `ExtendBufferedRelTo` would trim under the lock (bufmgr.c:2273–2301 PG17, 2692–2720
PG18), but it doesn't report what it extended, and the counters must be exact. `extend` inside a
hold keeps W0's explicit lock: it must know exactly which blocks it records, it extends at most
64, and its victim selection runs under the metapage lock either way. The merge-off reader rows'
pressure case measures the outcome.

| Finding | Disposition | What changed |
|---|---|---|
| C19 preliminary admission needs metadata the segment lacks | resolved in Task 9's implementation (controller ruling) | Task 9 is built from revision 10. Task 10 records that the `terms=` line and t/052's witnesses follow Task 9's terms |
| C20 multi-valued keyword columns are undercounted | resolved in Task 9's implementation (controller ruling) | as C19 |
| C21 growing worker and finalization storage escapes the estimate | resolved in Task 9's implementation (controller ruling) | as C19 |
| C22 the witness criterion is impossible | resolved in Task 9's implementation (controller ruling) | Task 10 records that t/052's AM witness criterion follows Task 9's per-site validation |
| C23 the ceiling can pass incomplete or duplicated evidence | accepted | Confirmed: `Evidence` keys members by (tuple, row, role, baseline, fsync) (tuples.py:443–455, 521–547), `_state` reads one member's stored decision (:598–612), a member holds a whole set of pairs (summary.py:624–635), and revision 10's `Evidence.all` would count n₁'s runs twice and drop a missing workload. Every record carries `run_id` (workload, seed, fsync, build, repetition); `CEILING_RUNS` and `ceiling_runs` declare the required identities; `Evidence.runs` keeps one member per identity and raises on a conflict; `_state` calls `ceiling_decision` (n₂'s identities, else n₁'s, else missing; amendments applied to the sums). `Evidence.all` is deleted. `ceiling_run_identities` judges through `choose`: an overlapping n₂, a duplicate passing run, a missing workload, both fsync settings and an amendment |
| I37 admission state has no owner | resolved in Task 9's implementation (controller ruling) | Task 10 records its dependency: `admit`, the swap's admission, aminsertcleanup steps 3–6, t/051 (n) and (o) |
| I38 the attempt peak loses its first phase | resolved in Task 9's implementation (controller ruling) | Task 10 records its dependency: t/052's attempt memory and retention, and `cache.rs`' `disarm` |
| I39 three admission tests expect unreachable outcomes | resolved in Task 9's implementation (controller ruling) | Task 10 records that `budget_underflow`, `rejections_remember_every_over_budget`, `deferred_planning_bounded` and t/051 (k) follow Task 9's split of planning from candidate refusal |
| I40 worker tests can deadlock | resolved in Task 9's implementation (controller ruling) | the engine's; no Task 10 text depends on it |
| I41 OOM tests are not wired consistently | resolved in Task 9's implementation (controller ruling) | the engine's; no Task 10 text depends on it |
| I42 extension evidence conflates holds and claims | accepted | Confirmed: a repeated round extends up to 64 in each hold, so a claim's summed `hold_extended` can pass 64; revision 10 re-read `meta.blocks` between calls, and `read_meta`'s share lock waits behind s2's exclusive metapage (meta.rs:167–174, 217–222). `ClaimStats.max_hold_extended` and the claim lines' `max_hold_extended=`, asserted per hold (`claim_hold_bounded`, t/051 (m)); the first hold's watermark, so pre-extension reads no metapage, and t/051 (l) sees s1 wait on the extension lock in `pg_locks` (s1 `holds=3`, the file 324 pages longer); the point `bitbm25-append-repaired` after an append's repair, before `pending::link` locks the metapage again (pending.rs:327–340), observed in t/020 (2) |
| I43 the observer contract drops existing columns | accepted | Confirmed: `measure_manifest_state` returns five columns at c493073 (measure.rs:416) and W0m (:256–261), and writes.py:1086–1094 requires four of them. `free_runs` is appended on both; `observer_signatures` and Task 11 Step 2's smoke check all six. `cold_race` is registered beside `extending_readers` in writepath.py's `COMMANDS` and `HANDLERS` and writepath.sh's `COMMANDS` and usage lines (both absent at 5ba592c); `commands_registered` |
| I44 reader overlap isn't attributed to a merge | accepted | Confirmed: a 10 ms growth interval can hold only an append's new page (pending.rs:340–357), and `extended_blocks` can rise elsewhere in the run. `measure_extension_windows` (head and W0m) gives every extension's kind, blocks and µs window; a reader query counts only over the intended kind's windows (`merge` on head's merge-on runs, `flush` otherwise); the windows must sum to the file's growth; growth of another kind alone is invalid (`extending_readers_overlap`). Release artifacts carry no measure function or trace setting (R30), so the reader rows run on measure builds against W0m, as R29's waiting rows do |
| I45 an unconditional cost lacks its comparison | accepted | Confirmed: revision 10's append repaired before every hold, a metapage read and a length check where a fitting tail needed neither (pending.rs:329–340), and its pre-extension held the extension lock across victim selection and zeroing. The append keeps W0's fitting-tail path (`append_fast_path`, `append_size_reads`); the lock decision above; two merge-off reader rows against W0 (`_m_off`, in `CONTROL_ROWS`) and a pressure case (`shared_buffers = 16MB`, client-backend evictions and writes required) |
| M21 the claimed heap bound | ruling R38 | R14's bound is a limit on admitted estimates; the allocator counts requested sizes (measure.rs:86–116) |
| M22 reloption units | ruling R38 | integer values in bytes and KiB (an integer reloption takes no unit), the cap in checked u64, `wide_output_left`'s combined input bytes asserted ≤ the cap |
| M23 older tables read as current | ruling R38 | a history note after revision 11's header paragraph, and a line under each older review table |

Round 4's findings, as round 5 judged them, and where each is now answered:

| Round 4 | Round 5 status | Answered by |
|---|---|---|
| I28, I32, I33, I35, M17, M18, M19, M20 | closed | unchanged |
| C15 | partly closed | C19–C22, in Task 9's implementation |
| C16 | partly closed | I37, in Task 9's implementation |
| C17 | partly closed | I38, in Task 9's implementation |
| C18 | partly closed | C23 |
| I29 | partly closed | I42 (the append's barrier), I45 (its fast path) |
| I30 | partly closed | I42 |
| I31 | partly closed | I39, in Task 9's implementation |
| I34 | partly closed | I41, in Task 9's implementation |
| I36 | partly closed | I43, I44 |

## Codex re-check of Task 10 (revision 12), where each is fixed

Source: `/Volumes/ExternalData/esd-logs/t10-plan-recheck.md`, checked against `piece-wp` 764e0f6.
Every finding was confirmed in the code; none is rejected.

| Finding | Status | Fixed in |
|---|---|---|
| RC-C1 the interrupt guard's name collides with the planner's `Held` | accepted | `HeldInterrupts` in the merge.rs and alloc.rs contracts, R7's checks and guard audit, A7, Task 10 steps 4 and 8, Step 3, Review Focus 4 |
| RC-C2 the merge.rs contract predates the built Task 9 | accepted | merge.rs contract replaced by the built interfaces with Task 10's additions (`PlanStats`, `pruned`, `am_terms`, states with `rel` and `outcome`, `Attempt` with `outstanding`, production `merge_run`, test adapter `merge_run_taken`, nine outcomes); "The built Task 9 this task starts from"; publication's own poll count |
| RC-C3 new tests collide with built names | accepted | `insert_below_planning_floor`, `insert_left_over_budget`, `insert_*_limit_reached`; Task 9's `budget_underflow`, `deferred_planning_bounded` and `rejections_remember_every_over_budget` stay Task 9's; merge_tests.rs in Files |
| RC-I1 the chain ID is taken before admission | accepted | alloc.rs contract (`Claimed.chain_id`, first admitted hold); `begin_writing`; step 6; t/051 (i), (n), (o) with `test_next_chain_id`; `merge_run_refused_cleans` |
| RC-I2 the bridge outlives the buffer it charged | accepted | `Admission` contract; Step 3's one change; `streaming_admits_without_bridge`; `wide_output_left`; Task 9's tests that summed the cap |
| RC-I3 cache interfaces are not the built ones | accepted | cache.rs and view.rs contracts; `stamp_matches`; R19's grouping; `stamp_mismatch_defers` |
| RC-I4 above-cap entries are examined | accepted | R19's grouping; merge.rs contract note on `Examiner::groups`; `barrier_control` |
| RC-I5 a refused or cancelled publication's generation | accepted | manifest.rs contract; R8's refusal; `Finished::publish`'s three endings; `cancel_after_install`, `errors_at_each_boundary`, t/051 (e), (f), t/057 (d), t/049 (i) |
| RC-I6 the prepared output leaks its scratch count | accepted | Step 3's engine step; `tests/prepared_scratch_meter.rs` |
| RC-I7 the server-wide meter has no accounting test | accepted | `set_scratch_observer`, `scratch_server_attach` and MISSED in the measure.rs contract; t/052's server meter case; `tests/scratch_observer.rs` on both branches |
| RC-I8 counters have no producer on some exits | accepted | `PlanStats`; `Attempt.outstanding` via `recorded`; `scratch_peak_bytes` dropped from `Counters`, `backend_merges` and `MERGE_COLUMNS`; `plan_stats_survive_every_exit`, `attempt_errors_by_phase` |
| RC-I9 the AM witnesses can't meet the criterion | accepted | R14's witness definition; `am_terms`; `test_last_merge_sites` and `test_halve_am_term`; t/052's per-site cases; `phase=selected` from the attempt's own objects |
| RC-I10 the wide and fragmented fixtures are invalid | accepted | t/052's `metadata_max` (Task 9's `wide_index`, both cap controls), the manifest fixtures seeded with candidates and sized from the K constants |
| RC-I11 the retained-memory check credits the wrong objects | accepted | measure.rs contract (`pruned` keeps the earlier peak); `plan`'s `pruned` callback; t/052's allowance and `planner_state_stops_growing` |
| RC-I12 `measure_mappings` has five columns on head | accepted | measure.rs contract; W0m ports two columns; `observer_signatures` |
| RC-I13 the budget tests don't reach their boundary | accepted | `insert_below_planning_floor`, `insert_left_over_budget`, t/051 (k) |
| RC-I14 continuation fixtures reach no named limit | accepted | `planning_reaches_fifth`, `missing_files_progress` counts, `insert_map_limit_reached`, `insert_examined_limit_reached`; `limit`, `probed`, `prepared` in `test_last_merge` |
| RC-I15 unpolled work in the held region | accepted | R7's work-bound table; stop before the first hold; `stopped_at`, `walked_pages`; t/051 (a) `-planning` |
| RC-I16 no cancellation point after finish; untyped failures | accepted | `-finished` and its check; `test_cancel_after_bytes = -2`; `AssembleFailure::Interrupted`, `CopyFailure`; `cancel_after_finish`, `batch_bound_is_errored` |
| RC-I17 pg tests check what they can't see | accepted | Test boundaries; `test_last_merge`'s columns; t/051 (r), (s); merge-named claim points; parks confirmed by `wait_event` |
| RC-I18 t/057 rejects the winner's cache file | accepted | t/057 (b) with `test_forget_slots`, (e)'s per-index bound, (f) tightened |
| RC-I19 the trace lacks the swap's result | accepted | swap line's `refused=` and kinds; `Traced` from `Swapped`; `Who::Inserter` for the attempt; `accounting_refused_merge_replay` |
| RC-I20 readers miss work under the metapage lock | accepted, one part refined | `read_manifest_free`, one sweep per swap, sorted inputs; `measure_extension_windows`' site; reader overlap at holds and swaps; `free_now_one_sweep`, `merge_swap_inputs_sorted`; Step 4's release measurement. The combined fragmented-and-in-flight timed case is replaced by the structural test (revision 12 note) |
| RC-I21 two performance obligations sit outside the gate | accepted | Build kinds' release twins; `reader_release_*` rows; one-round-trip observers; the verified 16 MB pressure server; Step 4's per-task release timing check |
| RC-M1 the README carry and registration order | accepted | README "own locks" item gains the merge lock; t/049 (j) |
| RC-M2 file inventory and anchors | accepted | Files sections; `test_manifest_cap` and `test_pause_chain` inventoried; anchors (options.rs:404, pending.rs:588); worktree locations; bulk delete's order |
| RC-M3 upgrade and TAP corrections | accepted | the upgrade script as a new file, `Cargo.lock`, t/050's skip count, t/049 (i) and (j), 0.1.1 provisional |
| Carried: swap-time release test | accepted | `merge_run_refused_cleans` asserts `RELEASED_OWNER`, exact pages and reclamation |
| Carried: bulk-delete regression | not Task 10's | Open for the owner, item 6: a separate fix on `piece-wp` lands before Task 10; Step 4's BASE includes it |

## Codex re-check of Task 10 (revision 13), where each is fixed

Source: `/Volumes/ExternalData/esd-logs/t10-rev12-recheck.md`, plan bd908ca, checked against
`piece-wp` 764e0f6 and the bulk-delete fix (699f71c). Every finding was confirmed in the code;
none is rejected. Line numbers are 764e0f6's unless marked.

| Finding | Status | Fixed in |
|---|---|---|
| I1 one publication and attempt-lifetime contract | accepted | aminsertcleanup steps 1–10, step 5 the one capture (am.rs:183–217 keeps no `meta` or descriptor for cleanup; descriptor.rs:902–928); merge.rs contract: `Attempt::arm`, `open_scope`, `took`, Drop the only finalizer, `Finished::publish` with its local `Installed`; measure.rs's `AttemptScope` note (one process peak, measure.rs:145–168, so one open); R7's Publication paragraph and guard order; R8's steps 3–5 |
| I2 cancellation work understated | accepted | merge.rs contract: `candidates`' poll true stops (merge.rs:186–205), a stop after pruning and before each `map_raw` (none at merge.rs:725–743); R7's work-bound table (pruning, `RejectionKey` sort, `prepare_bound` charged with no stop, src/prepared.rs:625–629); t/051 (a) parked inside the walk, P from `test_chains` (testing.rs:1108–1119), acceptance in pages; `max_check_gap_us` restarts after each injection point |
| I3 the stamp test can wipe unrelated files | accepted | `stamp_matches` and `Draft::stream_unrepaired` (the draft's `check_stamp_file` wipes the root, cache.rs:247–263, 763–769); `bitbm25.test_stamp_mismatch`; `stamp_mismatch_defers` ('plan', 'draft'); R19's stamp bullet; R31's two openers (view.rs:432, 474, 491 after dd363fc; `Examiner`, merge.rs:700–759) |
| I4 the exclusion races can't exercise the check | accepted | step 3's test bypass (`MergeGuard::bypassed`, as testing.rs:308–314 and vacuum.rs:150–155 do); t/051 (e) asserts no page −1 lock, an empty pending list, the inputs, G0 + 1 and G0 + 2 and the identities apart; (f) G1 + 3 (manifest.rs:310–315); `errors_at_each_boundary`'s `refusal` through `test_merge_run(.., stale_exclusions => true, ..)` (testing.rs:327–341) |
| I5 chain-ID ownership on every claim exit | accepted | alloc.rs contract: `TakeId`, `Unclaimed`, `Claimed.chain_id: Option<u64>`; meta.rs `take_chain_id` with the unlogged reset (meta.rs:241–258); `begin_writing` records `attempt.took` first; `test_last_merge().next_chain_id` captured after the flush (`insert_below_planning_floor`); t/051 (t) and (u); `attempt_errors_by_phase`'s empty first hold |
| I6 counters with untested exits | accepted | the Attempt's Drop adds every counter once (`commit` adds outcome and attempts only); `test_error_in_cleanup` after `Attempt::arm`; `bitbm25.test_stop_after`; `plan_stats_survive_every_exit` at probe:3, checksum:2, prepare:1, deltas from the same backend; `attempt_errors_by_phase`' `after-meta` keeps planning counts |
| I7 admission tests mix states | accepted | `test_last_merge`' new columns from the attempt's capture; `phase=selected` with E1–E12 by name and E13 apart (src/prepared.rs:701–705); exact boundaries through `test_merge_run`'s byte budget (testing.rs:327–351) in `streaming_admits_without_bridge`; 2× margins with `need` asserted in `insert_left_over_budget`, `wide_output_left`, `newest_over_budget_tries_older`; `manifest_runs_max` counts the AM terms once (testing.rs:348–351); t/051 (n)'s two refusals isolated, and (o)'s |
| I8 selection tests miss their limits | accepted | `oversized_entry_barrier` flipped (merge_tests.rs:338–367); `barrier_control`'s mapped-unverified case; `insert_map_limit_reached` (every run excluded, `limit` 'maps'); `insert_examined_limit_reached` (`limit_charge`); `planning_reaches_fifth`'s fixture; the changed exclusion (zero preparations); `missing_files_progress`' invariants; `not_cached_tries_next` (`test_forget_slots`); target, older-run and both output-cap tests assert inputs and refusal site; Calls left: a fixture that misses fails |
| I9 memory criteria reject valid code | accepted | R14's witnesses: floors, peak ≤ charge, shape; halved-charge control deleted; `manifest_at_cap` for the 4 MiB bound; `claim_runs_max` without a near-full in-flight list (meta.rs:201–204); A3's fixture in TAP (merge_tests.rs:863–870) with `test_segment_metadata`; the pruning control `bitbm25.test_skip_pruned_credit` |
| I10 the meter's control can't see a missing attach | accepted | measure.rs contract: observer at load, shared `missed` atomic, exit callback, raise while missed ≠ 0, store-then-`fetch_max` reset; `bitbm25.test_skip_scratch_attach`; engine tests `#![cfg(feature = "measure")]` run with `--features measure` (Cargo.toml:34–38, tests/scratch_meter.rs:4); W0m's two spilling builds; the disk extractor and `_disk_ctx` together (writepath.py:988, summary.py:294) |
| I11 claim tests lack per-claim observations | accepted | `test_claim_holds()` (alloc.rs contract); `test_write_claimed` gains `claim`; `claim_exact` and `claim_hold_bounded` read per-claim rows, never `measure_claims` (alloc.rs:220–224); `between-holds` seeded nonempty, the empty first hold apart; t/051 (l) asserts its steps and fails if s1's first call is under 64 |
| I12 recovery and standby page sets | accepted | `test_page_map` (Interfaces; `test_page_accounting` counts only, testing.rs:168–175); t/010's sets against a pre-claim snapshot; the old manifest apart under chain id 0 (manifest.rs:386–405) in t/010 and t/051 (g); the `bitbm25 chain pause` log line; exact reuse in the serial and worker cases; the overflow chain flushed and retired before recycling; t/051 (a) waits out the timeout and rolls back first |
| I13 the twin control has no implementation point | accepted | `oracle::set_merge_relabel` at E3 (src/prepared.rs:1168–1175) with its mutation marker; rank from the uncorrupted twin's full ordering (`twin_bits` stops at 10,000, testing.rs:1078–1087); both oracles name `<from>`; `twin_tables` projects `ctid` |
| I14 lock-cost tests don't prove complexity | accepted | alloc.rs contract: the effective free set built once per claim (`read_manifest_free` beside the decoder, `blocks::effective_free` from `check_runs`, blocks.rs:154–177), later holds decode nothing; manifest.rs: one sort of the in-flight runs, charged in `FIXED_BYTES`, then one sweep (records are per owner, manifest.rs:405–427); per-phase counters at several sizes; release pressure kept (Step 4) |
| I15 a reader case can pass with no publication overlap | accepted | `extending_readers`: four exposure counts, each ≥ 100; `append` windows in the growth identity (pending.rs:440, 470); `pages` column; p999 from ≥ 10,000 queries; the extension-only negative case; Task 11 Step 4 |
| I16 the release check can't run | accepted | `reader_release` registered (writepath.py:41–42, 996–1002; writepath.sh:5–6, 20) and in Task 11 Step 4, valid only with merges seen in `index_info`; waits measure-only (the command refuses release, writepath.py:693–739); the cold race needs VACUUM to merge its two-segment fixture; Step 4 rewritten (R28 over 23 paths; `release_paths`, `pertask.py`, `pertask.sh`, side `t9`) |
| I17 the gate can lose or miss evidence | accepted | `RunId.variant` through `_to_json`/`_from_json` (tuples.py:462–472); `CONTROL_ROWS` gains four (tuples.py:315); Task 11 Step 2's four observer comparisons; `run_identity_round_trip`; `reader_release_rows`' case per missing twin |
| M1 registration order unproved | accepted | `test_held_interrupts_registration()` as a fresh backend's first statement; t/049 (j)'s name check kept (the flush's draft registers first, cache.rs:583–595) |
| M2 the refused VACUUM output unobserved | accepted | VACUUM's refused LOG line gains `output=` (vacuum.rs:242–251); step 8 drops the inputs' slots after `DirSync` (`view::drop_slot`, view.rs:520); t/057 (f) and `merged_inputs_slots_dropped` with `test_mapping_state` and the remapping control |
| M3 interface and instrument inventory | accepted | the inventory gains `test_publish_polls` and the four revision 13 GUCs (mutations.rs:12–49); `read_manifest_free` beside the decoder (manifest.rs:204, 237–252) and `effective_free` from `check_runs` (blocks.rs:154–180); `Taken.chain_ids` (merge.rs:1025–1028); R8's VACUUM refusal as built (vacuum.rs:242–252); pending.rs:440 and :470, parallel.rs:526 and :534 |
| Owner call 2 (revision 12): no release timing of in-flight pressure | revised | Step 4's `fragmented_in_flight`; revision 12's ruling withdrawn (`ReclaimInFlight`, manifest.rs:366–378) |
| Owner call 5 (revision 12): the BASE-vs-BASE spread | revised | Step 4 judged by `tuples.calibrate` and `tuples.decide` (tuples.py:360–429); owner item 12 |
| Section 7, release coverage | accepted | Step 4's path table, one row or more per row of section 7 |
