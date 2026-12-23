# Task 9 report: the admitted merge budget, verified mappings, the merge lock, lock order, input checks, candidates

**Status: complete.** Task 9 Steps 1–5 are built and committed on `piece-wp` (8c2905c, 0cb4807, 840b837; not pushed). All nine must-resolve findings are closed, each with a test that fails under a mutant (or at BASE) and passes at the head. Final CHECK18, CHECK17 and the engine suite pass on 840b837. The engine A/B found W0's merge executing 0.7% more instructions; 840b837 fixed that, and W0's merge now matches BASE.

- Worktree `/Volumes/ExternalData/exp/bitbm25-wp`, branch `piece-wp`.
- BASE `344dcb8` (CHECK18 passed before any change: `t9-base-check18.log`, pgrx 820 passed, isolation 9/9, TAP Files=36 Tests=1142).
- Commits (not pushed; branch `piece-wp`):
  - `8c2905c` engine + pg: an inserter merge budget admitted from every growing class, with a byte-quota queue; W0's merge path kept; maintenance on the mapping it verified; a merge lock; swaps that re-check their inputs both ways (34 files, +6402 −293).
  - `0cb4807` pg: bulk delete's test-only relock shadows the guard instead of making it mut (the one warning 8c2905c added to release builds).
  - `840b837` engine: W0's encoders keep BASE's code; the ticked copies serve the prepared merge (found by the A/B: W0's merge had +0.7% instructions).
- Step 0 (C7/R34) was already built; skipped. The two Step 0 Minors carried into Task 9 are done: t/058 now asserts that `$before` is a number; `update_meta`'s doc names GenericXLogStart's palloc as the only raise, with the metapage `Buf` held and released by R34's rule.

## Must-resolve findings

RED runs are mutants applied to the committed tree (8c2905c) and reverted with `git checkout` after each run; each log's first line names its mutants. GREEN is the committed tree.

| Finding | Test(s) | RED (log: line) | GREEN (log) | Ruling |
|---|---|---|---|---|
| C19 prepare_bound needs longest keys; E13 omits name, heads, per-batch/per-field records | `prepare_bound_covers_sizing` (long_key_case: a 64 KiB non-head key among 100 groups' terms, many batches, threads 1 and 4); `estimate_covers_each_class` (long_key_max) | t9-red-engine-a.log (mutant: `longest_key_bound` = longest group head; sizing_bound without records/fields/inputs): `the long key is in the bound: 4585` (merge_memory.rs:657); `long_key_max threads 1: assemble: a merged term's name passed its worker's share (merge-batch-bound)` | t9-engine-final2.log | The bound is derived from the lexicon's group spans (head to next head, from the section lengths every format has), so no format stores a longest-key field and there is no format-specific path: the case uses current-format segments built by the test. Records kept by assembly are charged to E8, transients to E13 (ledger line 473). |
| C20 E7 multi-valued keyword columns | `estimate_covers_each_class` (wide_keyword_row: one row of 2,000 keyword entries of 200 B sharing 190-byte prefixes) | t9-red-engine-b.log (mutant: merge_column_bound without the widest row's Value slots and decoded payload): `wide_keyword_row threads 1: site E7 columns peaked at 1315868 past its charge 1223661` (and threads 4) | t9-engine-final2.log | E7 charges the widest row's `Value` slots plus its decoded payload capped at the column's value bytes, plus 4 × payload of summary. |
| C21 worker and finalization storage | `estimate_covers_each_class` (alternating: batches alternating between terms in every row and terms in one; plus every case's E6/E9/E10/E11/E12 sites) | t9-red-engine-b.log (mutant: finalization_bound without its tables): `columns_2000_extra threads 1: site E6 finalization peaked at 777381 past its charge 288660`, `dl_70000 threads 1: site E6 finalization peaked at 17381 past its charge 16660`; t9-red-engine-e.log (mutants: E11 at threads 1 charged at the first batch's bound; E10's share without the largest term's postings): `alternating threads 1: site E11 queue peaked at 2380713 past its charge 2048646`, `alternating threads 1: site E10 term scratch peaked at 256304 past its charge 64304` (and threads 4) | t9-engine-final2.log | Iterator keys and LexWriter.prev reserved at `longest_key_bound` (never grown); each batch's `Encoded` is a fresh one reserved at its bound (no serial reuse); E6 counts `Closed`, parts, secs, heads, cols and the header. |
| C22 witness criterion impossible | `charges_are_load_bearing` (drops each charge in turn with `oracle::drop_charge` and requires a violation naming it); `estimate_covers_each_class` (per-site peaks) | t9-red-engine-c.log (mutant: `oracle::Site::enter` records no site): `all_sites threads 4: assembly's uncharged peak 2153342 past MERGE_FIXED` (charges_are_load_bearing, merge_memory.rs:636) and estimate_covers_each_class failing | t9-engine-final2.log | Replaced, as the must-resolve list says, by per-site attribution: every allocation is tagged with its charge's site; each site must peak within its charge, the untagged rest within MERGE_FIXED (ledger line 472). |
| I37 admission state has no owner | `admission_rechecks_manifest_bound` (second check refuses E > INSERT_MANIFEST_BYTES at a budget of u64::MAX/4; tight budget refuses a larger manifest); `deferred_planning_bounded` (planning refuses E > INSERT_MANIFEST_BYTES at budget u64::MAX); `merge_run_refused_cleans` (second check at the swap after the manifest grew → DeferredPlanning, claims published unused) | t9-red-pg.log: M1 (check without the bound) `left: Ok(187800230) right: Err(ManifestTooLarge { manifest_bytes: 4194305 })`; M8 (planning without the bound) `left: Ok(()) right: Err(ManifestTooLarge { manifest_bytes: 4194305 })` | t9-pg-merge-4.log; t9-check18-final3.log, t9-check17-final3.log | `merge::plan` returns an owned `Admission` (budget, cap, estimate, metadata, new mappings, `Vec<MergeInput>`), immutable; `merge_run` takes it and calls the same `check` under the structure lock before the swap (ledger line 487). |
| I38 attempt peak loses its first phase; measure_mappings; cache.rs leak; retained heap | `attempt_scope_keeps_first_phase`; `mappings_report_retained_heap`; `temp_disarm_frees_path` | t9-red-pg.log: M4 `peak 102400 lost the first phase`; M5 (metadata reported as mapped) `left: 1880 right: 1824`; M3 (disarm as mem::forget) `74000 bytes retained by 1000 disarmed names` | t9-pg-merge-4.log; t9-check18-final3.log, t9-check17-final3.log | `AttemptScope { base, earlier }`: `phase()` keeps the earlier peak and rebases; `measure_mappings` returns (mappings, mapped_bytes, metadata_bytes) apart; `Temp::disarm` moves the PathBuf out of a ManuallyDrop. measure.rs realloc counts the new block before freeing the old. |
| I39 three admission tests unreachable | `budget_underflow` (maintenance_work_mem 1MB: planning's refusal, nothing probed or remembered; exact planning boundary); `rejections_remember_every_over_budget` (budget above planning's cost, under every run's: OverBudget at the lower bound, 0 prepares, remembered, answered from memory, admitted at a larger budget); `deferred_planning_bounded` | t9-red-pg.log: M2 (plan skips planning) `Runs { ..., rejected: Some(OverBudget) }], prepares: 1, ...}` where Deferred was expected; M9 (candidate prepared before its lower bound) `refused at the bound, unprepared left: (1, true) right: (0, true)` | t9-pg-merge-4.log; t9-check18-final3.log, t9-check17-final3.log | Planning's refusal (`PlanningRefused`, `Planned::Deferred`) is split from a candidate's (`Refused`, `Reason::OverBudget`); tests use budgets above planning's cost. |
| I40 cancellable latch, rendezvous before quota, termination apart from 20 ms | `cancel_while_workers_busy` (asserts Interrupted, workers joined, scratch removed, then the time separately); `queue_quota_atomic` (with its own two-hold mutant) | t9-red-engine-d.log (mutant: rendezvous after quota acquisition): `four workers held` (merge_memory.rs:697) | t9-engine-final2.log | `oracle::Latch::hold` returns false on the merge's stop flag; `hold_point` runs before `acquire` (prepared.rs:1228). |
| I41 engine test command enables fail_reservation | `analyzed_decoder_fallible`, `analyzed_expansion_fallible`, `pending_oom_is_53200` (pg) | t9-red-engine-a.log (mutant: the hook fires one reservation late): `check:term:2: no error`; at BASE no `fail_reservation` feature exists, so `merge_memory` (required-features oracle, fail_reservation) cannot build; t9-red-pg.log M7: `left: "XX001" right: "53200"` | t9-engine-final2.log | Cargo.toml: `fail_reservation = ["oracle"]`, `[[test]] merge_memory required-features = ["oracle", "fail_reservation"]`; pg's pg_test/injection_points enable `bitbm25/fail_reservation`. Injection is at `analyzed::reservation(site)` (analyzed.rs:551), by (pass, site, ordinal). |

## Task 10 interfaces

All paths are under `/Volumes/ExternalData/exp/bitbm25-wp` at 8c2905c.

### Engine (bitbm25)

- `Merge::prepare_bound(&self) -> Option<u64>` — src/prepared.rs:581. E13, from metadata alone; check it (as a candidate's lower bound) before `prepare`.
- `Merge::prepare(self) -> io::Result<PreparedMerge>` — src/prepared.rs:568 (runs the sizing pass; honours `Merge::interrupt` (src/lib.rs:2754) and `Merge::scratch`).
- `PreparedMerge::estimate(&self) -> Option<u64>` — src/prepared.rs:651 (E1–E12; None on overflow). Take it before `assemble` consumes the merge.
- `PreparedMerge::queue_bytes(self, u64)` :661, `batch_bounds(&self) -> &[u64]` :667, `scratch_limit(self, u64)` :673, `output_limit(self, u64)` :679, `assemble(self) -> io::Result<Assembled>` :691.
- `Assembled::len(&self) -> u64` :713, `info(&self) -> &SegmentInfo` :721, `copy_to(&self, out: &mut impl Write, stop: &dyn Fn() -> bool) -> io::Result<()>` :727.
- `Segment::checksum(&self, stop) -> io::Result<(u64, u32)>` :1354, `Segment::metadata_bytes(bytes: &[u8]) -> io::Result<u64>` :1393, `Segment::held_metadata_bytes(&self) -> io::Result<u64>` :1399, `Segment::column_bounds_with(&self, column, stop)` :1342.
- `bitbm25::MERGE_FIXED: u64 = 1 << 20` — src/prepared.rs:21.
- `decode_analyzed(schema, record_fields, section, sink, stop: &dyn Fn() -> bool)` — src/analyzed.rs:519.
- Tests only (feature `oracle`): `oracle::estimate_terms(&PreparedMerge) -> Vec<(&str, u64)>` src/oracle.rs:994 (the per-class terms for the `terms=` trace line), `oracle::charge_sites()` :961, `oracle::drop_charge(u8)` :966; feature `fail_reservation`: `oracle::fail_reservation(Option<(&str, &str, u64)>)` :1089, `oracle::expansion_polls()` :1117.
- W0 unchanged (I27): `Merge::write_to` src/lib.rs:2760, `Merge::finish`, `Merge::memory_needed`.

### pg (merge.rs and friends)

- I37 (`admit`, the swap's admission, aminsertcleanup steps 3–6, t/051 (n), (o)):
  - `merge::Admission` pg/src/merge.rs:337; `Admission::new(budget, cap, estimate, inputs_metadata, new_mappings, inputs: Vec<MergeInput>)` :347; `inputs(&self) -> &[MergeInput]` :351; `cap(&self) -> u64` :356; `check(&self, manifest_bytes: u64) -> Result<u64, Refused>` :362 — the one check for planning and again before the swap; refuses `manifest_bytes > INSERT_MANIFEST_BYTES` whatever the budget.
  - `merge::Refused { ManifestTooLarge { manifest_bytes }, OverBudget { need: Option<u64> } }` :324.
  - `merge::plan(index, desc, incarnation, entries, manifest_bytes, budget) -> (Planned, Option<Prepared>)` :487; `Planned::{Deferred(PlanningRefused), Runs { runs, prepares, admitted: Option<(usize, Admission)> }}` :466; `Prepared { merge: PreparedMerge, scratch }` :475.
  - `merge::merge_run(index, desc, prepared, &Admission, &MergeGuard) -> Outcome` :620; `Outcome::{Merged, DeferredPlanning, OutputOverCap, Refused}` :604. Task 9's draft: output buffer `try_reserve_exact` (else 53200), copy, write, structure lock, `admission.check(meta.manifest.bytes)` (refusal: claims published unused, `DeferredPlanning`), then `swap(ReplaceSegments { inputs: admission.inputs() })`. Task 10 adds the claim, the cache file and the counters.
  - `merge::admits(estimate, budget) -> bool` :280 (estimate + FIXED_BYTES ≤ budget), `merge::am_bytes(inputs_metadata, new_mappings, manifest_bytes, cap) -> Option<u64>` :288, `merge::budget() -> u64` :272 (maintenance_work_mem × 1024), `FIXED_BYTES` :226, `INSERT_MANIFEST_BYTES` :235, `K_READ` :257, `K_PLAN` :264, `K_CLAIM` :268, `K_SWAP` :269.
- I38 (t/052 attempt memory and retention; cache.rs `disarm`):
  - `measure::AttemptScope` pg/src/measure.rs:138; `open()` :145, `phase(&mut self)` :151, `peak(&self) -> usize` :158; `measure::live_heap()` :129.
  - SQL `bitbm25.measure_mappings(index regclass) → (mappings, mapped_bytes, metadata_bytes)` pg/src/measure.rs:347; `view::mappings(rel) -> (usize, u64, u64)` pg/src/view.rs:497.
  - `cache::Temp::disarm(self) -> PathBuf` pg/src/cache.rs:702 (private to cache.rs; every former `mem::forget(temp)` uses it).
- I39 (`budget_underflow`, `rejections_remember_every_over_budget`, `deferred_planning_bounded`, t/051 (k), the planning vs candidate split):
  - `merge::planning(manifest_bytes, budget) -> Result<(), PlanningRefused>` :311; `PlanningRefused { ManifestTooLarge { manifest_bytes }, OverBudget { need, budget } }` :304.
  - A candidate's refusal is `Run.rejected = Some(Reason::OverBudget)` (`Reason` :83, `Run` :105), remembered in thread-local `merge::REJECTIONS` (:457) under `RejectionKey::of(index, incarnation, entries, run, schema)` :387; `Rejections::remembered` :444, `over_count` :452.
  - Limits: `INSERT_PROBE_LIMIT` :228, `INSERT_MAP_LIMIT` :230, `INSERT_PREPARE_LIMIT` :232, `examine_budget(cap)` :238.
- C19–C22 (`terms=` trace line, t/052 AM witnesses, per-site criterion): the engine's terms come from `oracle::estimate_terms` (oracle builds only; see open concerns); the AM terms are `am_bytes`' (K_READ + K_PLAN + K_CLAIM + K_SWAP) · E + metadata + mappings + 12 · ⌈cap / CAPACITY⌉ + 12 · ⌈E / CAPACITY⌉; the per-site criterion is tests/merge_memory.rs `run` (:527) and `charges_are_load_bearing` (:632).
- Shared:
  - `merge::merge_lock(index, wait: bool) -> Option<MergeGuard>` :43 (refused with XX000 when the structure lock is held); `MergeGuard::bypassed` :32 (test builds); `MERGE_LOCK_WAIT_US` :38.
  - `merge::candidates(entries, groups, cap, threshold, target, who: Who) -> Vec<Run>` :148; `merge::trim(members, live, count, target)` :132; `Groups` :117.
  - `page::manifest::MergeInput { chain_id, exclusion }` pg/src/page/manifest.rs:89, `MergeInput::of(&SegmentEntry)` :95; `ExclusionUpdate { segment, replaces, chain, excluded, crc }` :108; `swap(rel, Delta) -> Swapped { recycled, refused }` :288 / :280.
  - `view::open_verified(rel, incarnation, e, how, stop) -> cache::Opened` pg/src/view.rs:423; `view::verified_part` :462; `view::verify_view(rel, &mut View)` :477; `cache::Verified` pg/src/cache.rs:308, `cache::Opened` :326, `cache::map_existing(rel, incarnation, e) -> Option<Segment>` :349, `cache::checksum_matches` :336, `cache::remove_damaged` :355, `cache::PROBES` :345.
  - `diag::out_of_memory(detail) -> !` pg/src/diag.rs:666; `diag::engine_interrupt()` :674.

## Class ledger (R14), against the code at 8c2905c

Engine: `PreparedMerge::charges` (src/prepared.rs:592–646) returns E1–E12; `estimate()` is their checked sum. E13 is `prepare_bound` (`sizing_bound`, src/prepared.rs:337). Each class's allocation sites run under `site!(Charge::…)`, so tests/merge_memory.rs measures each site's peak against its own charge (C22).

| # | Charge in code | Line | Witness case(s) in `estimate_covers_each_class` |
|---|---|---|---|
| E1 rows | 12 · live + 20 · inputs (rows, the length merge's heap entries and cursors) | prepared.rs:598 | rows-heavy r14 cases, all_sites |
| E2 row maps | 4 · every input row + 24 · inputs + 8 | :599 | half-excluded inputs |
| E3 ids | 16 · live (ids and the packed copy) | :600 | all cases |
| E4 field rows | per field 4 · live + live if NULLs + 8 · extended + analyzer texts, + field inputs table | :601 | fields-heavy cases |
| E5 field copies | `field_copies_bytes(nf, live)` (Arc<[u32]> copies, rounded to 8) | :602, seg.rs:3026 | fields-heavy cases |
| E6 finalization | `finalization_bound(fields, columns, live)`: every field's packed arrays plus `Closed`, parts, secs, heads, cols and the header (C21) | :603, seg.rs:3041 | columns_2000_*, dl_70000 (RED B) |
| E7 columns | the largest `merge_column_bound` (buffers, statistics, dictionary, widest row's `Value`s and decoded payload: C20) + each kept column's `Out` with its four paths + the column directory | :612, column.rs:2099 | wide_keyword_row (RED B), columns cases |
| E8 cuts and sizing records kept | cut keys' capacities, the cut table, batch records, position records, bounds, field shapes, key bounds | :613–619 | long_key_max |
| E9 iterators | threads · Σ inputs (TERM_ITER_BYTES + key bound + head) + 16 | :621 | long_key_max |
| E10 worker scratch | threads · (longest + 24 · postings + 8 · positions of the largest term + 32 · stop runs + 8 · inputs) | :622–624 | term-heavy cases, alternating |
| E11 queue | threads 1: the largest bound; otherwise `queue_bytes` + largest bound + `ready`'s slots | :625–626 | queue cases, alternating |
| E12 assembler | lexicon bytes + group heads + LexWriter.prev (longest) + non-first fields' position words + header + two section writers | :628–634 | positions cases, long_key_max |
| E13 sizing | per input an iterator with its key at `longest_key_bound` + heads + the cut table at the longest key + per-batch and per-field records + per-input slots + 4 KiB | prepared.rs:337–351, seg.rs:1888 | long_key_max (`prepare_bound_covers_sizing`) |

`longest_key_bound` (seg.rs:1888) is the longest span between consecutive group heads in the lexicon (a front-coded key never exceeds its group's encoded bytes), so it needs no stored field (C19).

AM (pg/src/merge.rs:288 `am_bytes`; planning's share is `planning` :311):

| # | Term in code | Status in Task 9 |
|---|---|---|
| A1 planning's decoded manifest | K_READ · E (:257, from `size_of` over the encoding's least sizes and the decode ratio) | in `planning` and `am_bytes`; witness (manifest_runs_max, manifest_entries_max at INSERT_MANIFEST_BYTES) is Task 10's t/052 |
| A2 planning's collections | K_PLAN · E (:264) | in `planning` and `am_bytes`; witness Task 10 |
| A3 mapping metadata | inputs' `held_metadata_bytes` + new mappings' `metadata_bytes` (plan sums them per run) | in `am_bytes`; `measure_mappings` reports it apart from mapped bytes (I38) |
| A4 the claim's decode | K_CLAIM · E (:268) | in `am_bytes`; the claim is Task 10's |
| A5 retained claims and output pages | 12 · ⌈cap / CAPACITY⌉ | in `am_bytes`; uncapped runs use 2 × the run's input bytes as cap and output limit (ruling, ledger line 488) |
| A6 the swap's working storage | K_SWAP · E + 12 · ⌈E / CAPACITY⌉ (:269) | in `am_bytes`; witness Task 10 |
| A7 fixed | `FIXED_BYTES` = 4 MiB (:226), including MERGE_FIXED 1 MiB | in `admits`; itemized in Task 10 Step 3 |

Admission: `admits(estimate, budget)` is estimate + FIXED_BYTES ≤ budget, budget = maintenance_work_mem × 1024 (`budget()` :272); planning's own admission ((K_READ + K_PLAN) · E + FIXED_BYTES) is decided before any candidate, chain ID or claim; mapped files are not counted.

## RED/GREEN evidence for every new test

TDD order slipped in both halves (ledger rulings: the prepared path was drafted before tests/merge_memory.rs; merge_tests.rs was written beside merge.rs). RED is therefore shown three ways: (1) the test against BASE, where the API it calls does not exist (t9-red-base-merge-memory.log for the engine file); (2) failures seen while the code was incomplete (t9-mm-1..4, t9-mm-all1, t9-mm-sweep, t9-pg-merge-1..3); (3) one mutant per behaviour on the committed tree (t9-red-engine-a..e.log, t9-red-pg.log), reverted after each run. GREEN for everything: t9-engine-final.log (engine) and the final CHECK18/CHECK17 (pg).

Engine, tests/merge_memory.rs (23 tests; `cargo test --test merge_memory --features oracle,fail_reservation -- --test-threads=1`):

| Test | RED |
|---|---|
| estimate_covers_each_class | runs A (long_key_max: merge-batch-bound), B (E6, E7 past charges), C (attribution off), E (alternating E10/E11); t9-mm-sweep during development |
| charges_are_load_bearing | run C (`assembly's uncharged peak 2153342 past MERGE_FIXED`); t9-mm-1..3; drops each charge itself (`oracle::drop_charge`) and requires its violation |
| prepare_bound_covers_sizing | run A (`the long key is in the bound: 4585`) |
| queue_quota_atomic | run D (`four workers held`); t9-mm-4, t9-mm-all1; carries its own two-hold mutant (`set_quota_mutant`) that must be caught |
| cancel_while_workers_busy | BASE (no prepared path, no `hold_batch`) |
| analyzed_decoder_fallible | run A (`check:term:2: no error`) |
| analyzed_expansion_fallible, analyzed_expansion_interruptible, positions_loop_polls, batch_bound_refused, batch_bound_counts_names | t9-mm-1 (failed before the fallible decoder, the polls and the batch bound existed) |
| stop_gap_bounded | t9-mm-all1 (found assembly's missing start-of-stretch stop, ledger line 480) |
| no_large_growth, metadata_bytes_exact, mixed_schema_cuts, checksum_matches_manifest_crc, prepared_walks, output_limit_stops, scratch_limit_stops, prepare_cancels, column_bounds_polls, input_size_is_w0s | BASE (the API they call does not exist: t9-red-base-merge-memory.log) |
| unprepared_merge_is_w0 | BASE; carries a positive control (`prepare`'s estimate differs from `memory_needed`) and compares `finish`'s bytes with the frozen W0 sha256 |

pg (`cargo pgrx test pg18 <filter>`; all also in CHECK18/CHECK17):

| Test | RED |
|---|---|
| merge_tests: admission_rechecks_manifest_bound, deferred_planning_bounded, budget_underflow, rejections_remember_every_over_budget, temp_disarm_frees_path, attempt_scope_keeps_first_phase, mappings_report_retained_heap, pending_oom_is_53200, pending_expansion_cancels | t9-red-pg.log (M1, M8, M2, M9, M3, M4, M5, M7, M7). M7's cancel test fails because the mutant's XX001 is raised with the cancel still pending, so 57014 escapes the handler |
| page::tests: replace_segments_refuses_changed_exclusion, replace_segments_refuses_missing_input, replace_exclusions_refuses_missing_segment, replace_exclusions_refuses_changed_exclusion | t9-red-pg.log (M6: `A's exclusion changed since the merge read it`, `B was replaced since`; M6b: `assertion failed: s.refused`, `checked above`) |
| merge_tests: merge_run_merges, merge_run_refused_cleans | t9-pg-merge-1 (failed before plan/merge_run were complete) |
| merge_tests: candidates_structured, merge_lock_after_structure_lock_refused, verified_open_reverifies_new_mappings, bulk_delete_damaged_tid | BASE (no `merge::candidates`, merge lock, `open_verified`, `test_put_cache_file`) |
| t/057_verified_maintenance.pl (a) competing destination, (c) rebuild race in bulk delete, (f) refused VACUUM merge | BASE (no `test_put_cache_file`, `test_merge_run`, injection point `bitbm25-vacuum-merge-before-swap`); (f) failed three times while its file expectation was settled (t9-tap-1..3) |
| t/058 `$before` is a number (Step 0 Minor) | not RED-able by a mutant of the code: it guards the test's own read |

## Release builds carry no allocator cost (t9-release-alloc.log)

- Feature tree (`cargo tree -e features,no-dev -i bitbm25`, features `pg18`, the release set): bitbm25 is built with `default` only; no `measure`, `oracle` or `fail_reservation`. The positive control with `pg18 measure` shows `bitbm25 feature "measure"` from `pg_bitbm25 feature "measure"`. (`oracle` reaches bitbm25 only through pg's `[dev-dependencies]`, which a release build does not use.)
- Symbol check of a release build (`cargo build --release --no-default-features --features pg18`, 8.6 MB dylib, 8c2905c): no `GlobalAlloc` impl, no `__rg_alloc`, no symbol from `pg_bitbm25::measure` (0) or `alloc_probe` (0); `__rust_alloc` disassembles to a direct branch to `malloc` (the System allocator, inlined under LTO). The counting allocator (`measure::COUNTING`, pg/src/measure.rs:124) exists only under `feature = "measure"` (pg/src/lib.rs:34–35); `alloc_probe` only under `cfg(test)`. The engine's own tagged test allocator is in tests/merge_memory.rs (a test binary). pg_bitbm25::merge has 3 symbols in the release dylib (the merge lock and helpers VACUUM uses).

## Engine timing A/B (merges off: W0's build and merge)

Harness: ab-build/bench-{base,final,final3} (scratch crate, release, fat LTO, codegen-units 1) over exported trees of each commit; synthetic Zipf text (60,000-word vocabulary, 30–120 words a row). `build`: `Builder` over 300,000 rows, timed through `finish`. `merge`: 8 inputs of 75,000 rows (600,000), timed `Merge::new(..).threads(t).write_to(Vec)`, threads 1 and 4. 7 rounds, order alternating each round, under the bench lock (`/Volumes/ExternalData/bench.lock`, owner.txt, removed on exit). Raw output in `ab-logs/` with a header naming both commits and the load. Sets 2 and 3 add each timed call's own retired instructions (`proc_pid_rusage` `ri_instructions`, all threads), the load-independent measure.

Set 1, BASE 344dcb8 vs 8c2905c (`ab-logs/t9-ab-20261216-235701.log`; whole-process instructions):

| Case | BASE median s [min, max] | 8c2905c median s [min, max] | Δ s | Δ process instructions |
|---|---|---|---|---|
| build 300k | 3.553 [3.414, 3.729] | 3.427 [3.371, 3.587] | −3.55% | +0.10% |
| merge t1 | 1.094 [1.060, 1.234] | 1.070 [1.055, 1.103] | −2.20% | +0.11% |
| merge t4 | 0.343 [0.330, 0.385] | 0.349 [0.334, 0.446] | +1.60% | +0.17% |

Set 2, BASE vs 8c2905c, phase instructions (`ab-logs/t9-ab2-20261217-004139.log`):

| Case | BASE median s [min, max] | 8c2905c median s [min, max] | Δ s | BASE phase instr. median [min, max] | 8c2905c phase instr. | Δ instr. |
|---|---|---|---|---|---|---|
| build 300k | 3.489 [3.358, 4.310] | 3.432 [3.371, 3.972] | −1.64% | 49.845 G [49.812, 49.946] | 49.955 G [49.932, 49.970] | +0.22% |
| merge t1 | 1.063 [1.058, 1.107] | 1.069 [1.056, 1.075] | +0.57% | 14.028 G [14.007, 14.035] | 14.135 G [14.099, 14.146] | +0.76% |
| merge t4 | 0.341 [0.336, 0.350] | 0.336 [0.335, 0.352] | −1.35% | 14.101 G [14.093, 14.126] | 14.195 G [14.175, 14.227] | +0.67% |

Set 2 showed W0's merge executing 0.7% more instructions (ranges disjoint), though wall time had not moved. Cause, found with scratch variants (ab-build/v1, v2): W0's `write_term`, `write_positions` and `Ef::write` had been routed through the prepared merge's ticked copies with a never-stopping ticker. A fast path in `write_pos_ticked` alone (v1) made it worse (14.17 G); restoring BASE's four encoder functions for W0 (v2) measured 14.02–14.03 G against BASE's 14.02 G, with identical output bytes. Commit 840b837 does that in the worktree.

Set 3, BASE vs final head 840b837 (`ab-logs/t9-ab3-20261217-011236.log`):

| Case | BASE median s [min, max] | 840b837 median s [min, max] | Δ s | BASE phase instr. median [min, max] | 840b837 phase instr. | Δ instr. |
|---|---|---|---|---|---|---|
| build 300k | 3.539 [3.369, 5.518] | 3.481 [3.383, 3.623] | −1.65% | 49.853 G [49.818, 49.937] | 49.903 G [49.872, 49.969] | +0.10% |
| merge t1 | 1.066 [1.061, 1.083] | 1.075 [1.066, 1.090] | +0.83% | 14.021 G [13.996, 14.033] | 14.026 G [14.011, 14.036] | +0.04% |
| merge t4 | 0.338 [0.333, 0.348] | 0.338 [0.330, 0.361] | +0.15% | 14.098 G [14.087, 14.103] | 14.096 G [14.056, 14.117] | −0.01% |

Verdict: W0's merge path is not slower at the final head — its instruction counts match BASE's within 0.04%, and its wall-time medians sit inside BASE's spread. The build's +0.10% instructions is inside BASE's own run-to-run spread (49.82–49.94 G; the build's count varies by about 0.2% between runs). The machine is shared (load 3–5 throughout), so the wall-time differences of about ±1% are noise.

## Rulings (verbatim from progress.md, in order)

- the engine's "Cancelled" is the existing `interrupted()` (ErrorKind::Interrupted, refusal id "interrupted") — one stop error across build, merge and decode, which pg already services — cost if wrong: a rename of the kind in tests and pg's mapping.
- TDD order slipped for the engine half: the prepared path was drafted before tests/merge_memory.rs existed. RED is shown instead by (a) the test binary against BASE (no such API) and (b) per-finding reverts and mutants (oracle::drop_charge per charge, set_quota_mutant, set_overrun_batch, reverted fixes for C19–C21), each recorded with its failing line — cost if wrong: a reviewer may ask for the reverts to be rerun; they are scripted in the report.
- C22's witness criterion ("a class's term ≥ half of estimate() and > MERGE_FIXED") is replaced, as the must-resolve list says, by per-site attribution: the engine tags each allocation with its charge (oracle::Site, a test allocator with a per-block header), each site's peak must stay within its charge, untagged within MERGE_FIXED, and `charges_are_load_bearing` drops each charge in turn (oracle::drop_charge) and requires the per-site check to name it. The ratio is unattainable for E1 (E3 = 16·live > E1 = 12·live in every case) — cost if wrong: a stricter witness per class would need new cases.
- the sizing pass's records that assembly keeps (cut keys, batch records, pos records, bounds, field shapes, key bounds) are charged to E8 (`charged!` in prepared.rs), its transients to E13; prepare_bound covers both (prepare peak ≤ prepare_bound + MERGE_FIXED and sites E8+E13 ≤ prepare_bound) — cost if wrong: E8 counted twice is only an overestimate.
- a prepared merge sizes its batch count by `Index::section_bytes` (the section lengths summed without building the section table or checksumming), equal to W0's `size_bytes` (`input_size_is_w0s`): `size_bytes` allocated 430 B per column and CRC'd every input byte inside prepare — cost if wrong: different batch counts than W0, caught by that test.
- R14 E1 is 12·live + 20·n (the rows, plus the length merge's heap entries and cursors), E4 adds each field's analyzer texts (FieldCfg's clone), E5's Arc<[u32]> copies are rounded to 8, E7 adds each merged column's kept Out with four exact-length paths under the scratch directory and the column's fixed state 64·(n+4), the ids' packed copy is tagged E3 (its charge) — all found by the per-site check, not by inspection — cost if wrong: an overestimate of a few hundred bytes per column.
- the analyzed decoder calls its stop first, then every 4,096 terms, before a term that would take the expanded bytes past 1 MiB since the last call, and every 2^18 positions in a term; a single term longer than 1 MiB is one interval (the decoder copies it whole) — cost if wrong: a 2^20-byte term limit per stretch would need a chunked copy.
- pass 1 (RowCheck) now looks each term up and counts the row's new keys and their bytes exactly (NewTerms removed; the distinct-term limit uses the exact count); before pass 2 the term map and posting-list vector are reserved for them (site `map`, ordinals 1 and 2); pass 2 posts through `post_checked` (new key try_reserve_exact, posting list try_reserve before append); add_row keeps W0's infallible `post` for build speed; an error in pass 2 poisons the builder (every later add_row/add_analyzed/finish returns it) — cost if wrong: one more hash lookup per analyzed term in pass 1.
- reservation sites per pass for test_fail_reservation (I34): check {term, positions}; pass1 {term, positions, map, lexicon_key (several fields)}; pass2 {term, positions, key, posting, lexicon_key (several fields)}; ordinals count per pass run (oracle::Pass resets them) — cost if wrong: pg's pending_oom_is_53200 iterates the wrong pairs.
- stop_gap_bounded measures the backend's own intervals at threads 1; at threads 4 workers read the atomic every TICK units each and the host stop runs on each 10 ms receive, so a global WORK gap is not R7's interval there; cancel_while_workers_busy bounds that path (termination asserted before, and independently of, the 20 ms best-of-three timing) — cost if wrong: a per-worker WORK counter would be needed.
- assembly calls its stop once at its start, so the sizing pass's last stretch and assembly's first are separate intervals (found by stop_gap_bounded: 1,910,176 units across the boundary) — cost if wrong: none.
- queue_quota_atomic runs on a five-batch uniform case with the quota at the largest held bound, so any second held batch admitted beside the next one shows; the two-hold mutant sleeps 1 ms between its test and its reservation (oracle only) so the race is reached every run — cost if wrong: none in production code.
- engine suite after the engine half: 528 passed, 0 failed, 1 ignored (t9-engine-1.log); merge_memory 23/23 (t9-mm-all2.log), with unprepared_merge_is_w0 now comparing `finish`'s bytes to the frozen write_to sha256 and a positive control (prepare's estimate differs from memory_needed) — the plan's Step 1 asked for both — cost if wrong: a W0 path routed through prepare would pass unnoticed.
- an analyzed row's OutOfMemory is PostgreSQL's own `out of memory` (ereport 53200, `diag::out_of_memory`), not a new diag id — first-party convention (a failed palloc raises the same), no docs page to keep — cost if wrong: one more id and page to add.
- the expansion's check pass is reached through `verify` (check_sections); at BASE read_pending_under no longer runs CheckOnly, so pending_oom_is_53200/pending_expansion_cancels drive `check` via verify and pass1/pass2 via a pending query; the reached (pass, site) pairs are read from the engine's own counts (`oracle::reservation_counts`), not hard-coded — cost if wrong: a site no host path reaches goes untested here (the engine test covers every site).
- small analyzed rows instead of the plan's crafted ~40 MB record; each small row's pass polls once (at its start), so the cancel test uses poll 1, and the engine counts polls per pass (`oracle::expansion_polls`, fail_reservation builds only) — the 40 MB size served revision 9's byte threshold, gone since I34 — cost if wrong: polls inside a term's positions are covered only by the engine's positions_loop_polls.
- pg tests for Task 9 live in a new pg/src/merge_tests.rs (plus four swap tests in page/tests.rs beside swap_keeps_concurrent_additions), not write_path_tests.rs, which Task 10 also grows — cost if wrong: a file move.
- the inserter's planning in Task 9 is `merge::plan` (planning's own admission, candidates, continuation, map_existing probes, prepare_bound, checksums within examine_budget, at most INSERT_PREPARE_LIMIT prepares) returning an owned `Admission` (I37); `merge_run` takes it and re-checks it before the swap at the manifest's size then; Task 10 adds the attempt (Held, claims, publication) around these — cost if wrong: Task 10 reshapes plan's return.
- with no max_merged_segment_size the inserter's output limit (and A5's cap term) is twice the run's input bytes; past it the merge stops with merge-scratch-limit (OutputOverCap), never growing past what was admitted. An uncapped A5 (u64::MAX) refused every run — cost if wrong: a merge whose output is more than twice its inputs is refused, not merged.
- Verified carries the mapping and its slot token only; the plan's chain_id/header_crc fields are the caller's entry (unread, so dropped); Opened has no Missing (open_verified builds or waits, never reports a missing file) — cost if wrong: Task 10 adds two fields.
- `build` keeps returning () and `ensure` maps the path after it; `publish` now checksums a header-valid competitor and replaces it on a mismatch (I6), and open_verified checksums the mapping once more (one extra read of a file just built) — cost if wrong: a built file is read twice by VACUUM.
- VACUUM's merge_all now verifies its view (verify_view: every part checksummed, a damaged file rebuilt) before grouping and merging, and bulk_delete before excluding (R31) — every VACUUM reads each segment's file once more — cost if wrong: VACUUM time grows by one sequential read of the cache files (A/B shows it).
- test_merge_run with bitbm25.test_skip_merge_lock gets a `MergeGuard::bypassed` (test builds only) rather than merge_run taking an Option — the guard keeps proving the lock in production — cost if wrong: none outside tests.
- unconstructed contract items are not added ahead of Task 10 (Outcome keeps Merged, DeferredPlanning, OutputOverCap, Refused; INSERT_PUBLISH_POLLS left to Task 10); merge.rs allows dead code outside test builds, since only the tests reach the inserter's path until Task 10 — cost if wrong: Task 10 adds the variants.
- TDD order slipped for the pg half too: merge_tests.rs was written beside merge.rs, and its first run (t9-pg-merge-1) failed 6 and passed 9. RED for every pg must-resolve test is shown by one mutant per behaviour on the committed tree (t9-red-pg.log: M1/M8 manifest bound dropped from each check, M2 planning skipped, M9 prepare before the lower bound, M3 disarm as mem::forget, M4 scope without its first phase, M5 metadata reported as mapped, M6/M6b swap re-checks dropped, M7 analyzed errors all corrupt), each failing its test — cost if wrong: a reviewer wants the tests rewritten first; the mutants show each test detects its behaviour.
- t/057 (f) expects no new cache file after the refused VACUUM merge: Task 9's merge_run (the competing merge) writes no cache file for its output (Task 10's draft does), and VACUUM removes its refused output's — cost if wrong: one assertion when Task 10 adds the inserter's file.
- bitbm25.measure_mappings is documented in docs/functions/internal.md (every_function_has_page); the refused-swap test checks that every page of the output is on the free list, not a count (the free list merges runs) — cost if wrong: none.
- Task 9 lands as one commit (8c2905c), engine and pg together, under Step 5's message — the pg half calls the engine's new API, so a split engine commit would build but the pg one could not be reviewed alone anyway — cost if wrong: a reviewer reads one larger diff.
- C19's "old-format segment" test is the current format: `longest_key_bound` reads only the lexicon's group heads and section length, which every format version has, so no path differs by format; long_key_case puts a 64 KiB key inside a group (not its head) among enough terms for many batches — cost if wrong: an old-format fixture to add if a format without group heads exists (none does).
- the engine A/B uses a scratch harness (ab-build/bench-{base,final}, synthetic Zipf text, no corpus) over exported trees of 344dcb8 and 8c2905c, timing W0's Builder::finish and Merge::write_to only — the merge path pg runs with merges off — cost if wrong: a corpus-based A/B could differ in the second digit.
- the release build's one new warning (vacuum.rs: `let mut guard` mutated only under test_unlock_before_exclusion_swap) is fixed in a second commit by shadowing the guard in the test-only block instead of `mut`, so pg18 is back to BASE's 10 warnings; CHECK18 and CHECK17 rerun in full on that head — cost if wrong: 50 minutes of checks for a lint.
- W0's encoders (write_term, write_positions, write_pos, Ef::write) return to BASE's code, byte for byte; the ticked copies serve only the prepared merge. Found by the A/B's second set (phase instructions via proc_pid_rusage): routing W0 through the ticked copies with a never-stopping ticker cost W0's merge +0.76% (threads 1) / +0.67% (threads 4) instructions and its build +0.22%, wall time unchanged within spread; a scratch variant with BASE's encoders restored measured 14.02-14.03 G against BASE's 14.02 G, same output bytes. tests/merge_memory.rs compares every prepared output with W0's bytes, so the two copies cannot drift — cost if wrong: about 190 duplicated lines of encoder.

## Open concerns

1. **The `terms=` trace in measure builds.** The engine's per-class terms are public only as `oracle::estimate_terms` (feature `oracle`); `PreparedMerge::charges` is crate-private. pg's `measure` feature enables `bitbm25/measure`, not `oracle`, so Task 10's `terms=` line in a measurement build needs a `measure`-gated accessor (or `measure` enabling `oracle`).
2. **AM witnesses are Task 10's.** A1, A2, A4 and A6 are in `am_bytes` and `planning` with K_READ/K_PLAN/K_CLAIM/K_SWAP derived from `size_of`, but nothing in Task 9 decodes a manifest at INSERT_MANIFEST_BYTES and checks a peak against them (t/052's witnesses). A3 is measured (`measure_mappings`); A5 and A7 are formula and constant.
3. **TDD order.** Both halves were written before their tests were watched failing. RED is shown by BASE build failures, failures seen during development, and one mutant per behaviour (see the evidence table); a reviewer may still want some tests rewritten test-first.
4. **VACUUM reads every cache file once more.** `merge_all` and `bulk_delete` now `verify_view` (R31): every part checksummed before excluding or merging. No VACUUM timing A/B was run; the engine A/B does not cover it.
5. **Task 9's `merge_run` writes no cache file** for its output (Task 10's draft does), so after a test-driven inserter merge the first reader builds it. t/057 (f) asserts "no new cache file" on that basis and will need one line when Task 10 adds the file.
6. **t/057 (a)** proves the valid competing destination is kept by inode and by the absence of the mismatch LOG, not by a `measure_mappings` unlinked-bytes column (none exists).
7. **Pending-row expansion tests use small analyzed rows**, not the plan's ~40 MB record, and reach the check pass only through `verify` (BASE's read path no longer runs CheckOnly). Under mutant M7, `pending_expansion_cancels` fails because 57014 escapes its handler, not at its assertion.
8. **Contract trims.** `cache::Verified` carries the mapping and slot token only (no chain_id/header_crc); `cache::Opened` has no `Missing`; `Outcome` has four variants; INSERT_PUBLISH_POLLS is left to Task 10. merge.rs, `Verified` and `AttemptScope` allow dead code outside test builds until Task 10 wires the inserter.
9. **Duplicated encoders.** W0's `write_term`, `write_positions`, `write_pos` and `Ef::write` now exist beside their ticked copies (about 190 lines). Byte equality is enforced by tests/merge_memory.rs (every prepared output compared with W0's), not by sharing code.
10. **The build path's instruction count** is +0.10% against BASE at the final head, inside BASE's own run-to-run spread. I did not trace it further.
11. **Warnings.** Release (pg18) and pg_test builds are back to 10 warnings, measure 9, injection_points 20, all pre-existing (functions.rs, ids.rs, am.rs, build.rs, view.rs `options`, scan/*, testing.rs helpers). The engine has 0.

## Final checks and totals (head 840b837)

- CHECK18 (`t9-check18-final3.log`, header `CHECK18 on 840b837`): pgrx 839 passed, 0 failed; isolation 9/9; TAP Files=37, Tests=1165, Result: PASS; rc=0.
- CHECK17 (`t9-check17-final3.log`, header `CHECK17 on 840b837`, BITBM25_PREV_INSTALL unset): pgrx 837 passed, 0 failed; isolation 9/9; TAP Files=37, Tests=1165, Result: PASS; rc=0.
- Engine (`t9-engine-final2.log`, the 840b837 engine sources): `cargo test` 528 passed, 0 failed, 1 ignored; `cargo test --test merge_memory --features oracle,fail_reservation -- --test-threads=1` 23 passed; `cargo check` and `cargo check --features oracle,fail_reservation` 0 warnings.
- pg warnings (`t9-warnings-final.log`): pg18 10, pg18 measure 9, pg18 pg_test 10, pg18 injection_points 20, all pre-existing (8c2905c's one new release warning was fixed in 0cb4807).
- Earlier runs, for the record: CHECK18 round 1 on the uncommitted tree (`t9-check18-1.log`: 837/839, the two failures fixed before 8c2905c: a missing internal.md entry for `measure_mappings`, and a free-page count assertion); t/057 iterations `t9-tap-1..4.log`; CHECK18 and CHECK17 on 8c2905c both passed (`t9-check18-final.log`: 839, 9/9, 37/1165; `t9-check17-final.log`: 837, 9/9, 37/1165); `t9-check18-final2.log` (on 0cb4807) was stopped by me partway, once the A/B showed the encoder regression. Engine on 8c2905c: `t9-engine-final.log` (528/0/1, merge_memory 23).
- The release-allocator evidence was taken at 8c2905c; 0cb4807 and 840b837 touch neither `measure` nor any allocator.
- Scratch: `ab-build/` (1.4 GB: exported trees, bench crates and their targets, the v1/v2 variants, red-base) can be deleted.

## Fix round 1

Base 840b837. Engine fixes F7–F12, F15 and F18 (engine part) were done by a fork in `bitbm25-wp-eng` and cherry-picked: 7a10381, e1f98c7, 75dfb43, 55d0bcb, 7247efa, c588962, 0d16f94. Then my commits:
- 98f4663: engine helpers (`seg::Metadata`, `Segment::retained_metadata_bytes`, `Segment::map_file`, `oracle::stored_id_at`).
- 1724856: pg (F1–F7, F11–F14, F16, F18).
- c7fdcd1, then its revert 1c2728f: an F20 attempt that made W0 slower.
- 03a9e4c: t/048 adapted to F6. The first CHECK18, on 1c2728f, failed there (`t9-fr1-check18-1c2728f.log`).

The final tree, 03a9e4c, is 1724856's tree plus that test. Nothing pushed. The ledger has the fr1 rulings (`Task 9: Ruling (fr1):`, progress.md 503 on).

RED method. Every pg test below was run against the unfixed 840b837 pg code (`t9-fr1-red-pg-a.log`, plus `-a2` after two fixture fixes). A finding that was already right on 840b837 got a mutant, reverted after its run, in `t9-fr1-red-pg-mutants-{a,b,d}.log`. The R31 tests also ran with the `diag_skip_input_crc` negative control (`t9-fr1-red-pg-diag-probe.log`). The fork's engine RED logs are `t9-fr1-red-eng-*.log`. GREEN: `t9-fr1-green-pg-3.log` (merge_tests 43/43) and `t9-fr1-pgrx-all.log` (pgrx 867/867 before commit).

### F1–F20

| F | Tests | RED (log: failure line) | Fix or ruling |
|---|---|---|---|
| F1 | header_admitted_before_open, planning_reuses_slots, manifest_admitted_before_decode, planning_cost_covers_decode, budget_underflow (probes) | red-pg-a2: "nothing built before its header was admitted: peak 8923502, header 4717339". red-pg-a: planning_reuses_slots "the slots' mappings, reused" left 3 right 0. mutants-a M8 (decode before admission): "planning's peak 61288 against the decode's 61288: decoded before it was admitted" | `Examiner::examine` (merge.rs:598) reads the slot first (`view::slot_segment`). Otherwise it calls `cache::map_raw`, then `Segment::metadata_bytes`, and admits planning + held_new + header before `from_bytes`. Too big gives `Deferred(PlanningRefused::Header)`; a verified mapping goes to `view::put_verified`. `planning(meta.manifest.bytes)` runs before `read_manifest`. `cache::prune_slots` drops dead slots. new_mappings = the attempt's other new mappings. Rulings: planning_cost_covers_decode passes on 840b837 (peak 61,288 B against a 244,330 B charge), so it is coverage. A4/A6 follow the same per-byte rule; their witness is Task 10's. The wide fixture's texts are 1.5 KiB, because an option clause takes at most 1,536 bytes. |
| F2 | wide_schema_over_budget, merge_run_refused_cleans (m2 pre-write refusal; m3 swap-time refusal after BEFORE_SWAP grows the manifest), admission_rechecks | mutants-a M7 (bridge uncharged): "the bridge's buffer (the cap) is in it: 80734764" | `Admission::check` adds `bridge()` = the cap (merge.rs:353, 363). `test_merge_run(index, inputs, stale_exclusions, budget, output_limit) → (outcome, chain_ids_taken, claims, estimate, heap_peak)` runs through `run_inputs` (merge.rs:1030) under an AttemptScope. The pre-write refusal takes nothing (Taken::default; generation and next_chain_id unchanged). The swap-time refusal returns DeferredPlanning, Taken{1 chain id, its pages}; the claim stays in flight for ReclaimInFlight, with no generation change of its own. **Task 10 gap:** alloc::release under RELEASED_OWNER. |
| F3 | grouping_uses_verified_bounds; candidates_structured (interleaved groups) | red-pg-a: "run [0, 1, …, 19] spans ranges"; mutants-a M13 (one group): a 20-member run | `Examiner::groups` (merge.rs:664) walks newest to oldest and examines each entry before `column_bounds_with`. Unknown, missed and past-limit entries are barriers in every group. Ruling: the interleaved candidates_structured case passes on 840b837; `candidates` already ordered globally. |
| F4 | insert_cap_splits, run_not_refused_for_twice_inputs, scratch_limit_by_id | red-pg-a: "past 4 MiB: [Run { members: [0, 1], bytes: 7950288, rejected: None }]"; run_not_refused: left Some(OutputOverCap) right Some(Merged). mutants-b M14 (4×flush term dropped): "no run of both, refused or not: past 4 MiB" | `insert_cap` (merge.rs:502) is checked once; an overflowing term limits nothing. `scratch_limit` (508) = 2 × cap, set by merge_run. Ruling 488 overturned. In its first form insert_cap_splits passed M14 (it allowed a refused two-member run); it now fails it. No fixture separates the scratch limit from the output limit (both carry merge-scratch-limit; scratch_limit_by_id is the id's positive control). |
| F5 | rejections_remember_every_over_budget (probe counts), older_pair_reached, rejections_bounded_after_flushes, limit_defers | red-pg-a: "a remembered refusal is answered before any file is opened again" left 6 right 3; "12 remembered over 1 current refusals"; red-pg-a2: "the older pair was not reached". mutants-a M3 limit_defers, M11 keep_runs removed, M12 remembered after examining (two tests) | `Rejections::keep` (merge.rs:457) and `keep_runs` (470). A remembered estimate is checked before examining. A run's bytes are charged to the examination allowance before prepare. A limit is returned as `Planned::Runs{limit: Some(Limit)}` (515, 524) beside the runs found before it. Ruling: limit is a field, not a variant, so those runs survive. |
| F6 | vacuum_verification_scoped (cleanup reads nothing; a built file is not reread; bulk delete reads exactly the segments' bytes), foreign_file_under_exclusion_rebuilt, t/057 | red-pg-a: "nothing to merge: nothing read" left 6256 right 4496; "exclusion belongs to another segment". mutants-a M15b: "a file VACUUM built is not read again" | merge_all uses `open_for_maintenance` (view.rs:855) and `vacuum_part` (483) per member just before merging; `verify_view` runs only with ranges. `ensure_built` (cache.rs:451) returns build's verified mapping and the slot is marked verified. bulk_delete checksums under the merge lock before the structure lock. Rulings 490 and 491 overturned. Bulk delete keeps whole-file R31; a section subset needs an engine API (follow-up). t/057 (a) now runs each case on its own run (first TAP run timed out: `t9-fr1-tap057.log`). t/048 (c) likewise waited for a cleanup to build a file; its VACUUMs now bulk delete (03a9e4c; RED `t9-fr1-check18-1c2728f.log` and `t9-fr1-red-tap048.log`, GREEN `t9-fr1-green-tap048.log`). A/B below. |
| F7 | stopped_checksum_not_verified (pg); engine checksum_reads_held_bytes, checksum_stop_ends_it | mutants-a M1: "Runs { … rejected: Some(OverBudget) } … " (the stopped checksum taken as verified); red-eng-f7: checksum_reads_held_bytes left (864, 1092466972) right (864, 3243057328) | Engine 7a10381 (fork). pg: a None checksum gives `Planned::Interrupted`; `vacuum_part` raises 57014 through `diag::canceled` (diag.rs:665). |
| F8 | omissions_are_charged, dict_payload_is_load_bearing, sizing_arithmetic_checked, alternating_fields, … | red-eng-f8, red-eng-f8-arith | Fork, c588962 (its rulings at progress.md 509–512). |
| F9 | charges_are_load_bearing | red-eng-f9-new: left 21004419 right 20937527 | Fork, e1f98c7 (ruling 505). |
| F10 | error_after_acquisition_releases, host_unwind_joins_workers, spawn failure | red-eng-f10: left 393240 right 0 | Fork, 75dfb43 (ruling 506). |
| F11 | stop_gap_counts_operations, large_term_polls (engine); planning_polls_entries (pg) | red-eng-f11, red-eng-f11-analyzed; mutants-b M2 (no grouping poll): planning_polls_entries fails (planning ran past the stop) | Engine 7247efa, 0d16f94 (ruling 476 overturned). pg: `plan(index, desc, meta, budget, stop: fn() -> bool)` (merge.rs:745) polls every 64 entries. The manifest decode's polling belongs to Task 10's read_manifest_with. |
| F12 | engine_kinds_mapped, storage_full_is_disk_error, scratch_limit_by_id (pg); prepared_allocations_fallible (engine) | red-pg-a: engine_kinds_mapped left "58030" right "53200"; mutants-a M4: storage_full_is_disk_error; red-eng-f12 | `raise_kind` maps OutOfMemory to 53200 and Interrupted to 57014 (diag.rs:434–435). `assemble_failure` (merge.rs:902) matches the refusal id. Engine 55d0bcb (fork). |
| F13 | merge_all_still_merges, merge_all_dynamic_kept, vacuum_admission_unchanged, verified_open_finds_damaged_payload, bulk_delete_rewritten_id | All pass on 840b837 (kept behaviour). mutants-a M9 (trim bypassed): merge_all_dynamic_kept fails. diag-probe: verified_open_finds_damaged_payload "the replacement is damaged"; bulk_delete_rewritten_id and bulk_delete_damaged_tid "the rows of the first segment, from its own bytes"; foreign_file "exclusion belongs to another segment" | Coverage. The Damaged LOG is asserted by t/057 (c), since a pgrx test cannot read the log. |
| F14 | attempt_scope_keeps_outer_peak, attempt_scope_prunes_base, mappings_count_unlinked, mappings_report_retained_heap, every_function_has_page | red-pg-a: "the outer peak 89 lost what it saw (live 38)"; mutants-a M5 (unlinked never counted), M6: "the attempt's own 3 MiB: peak 1048576" | `AttemptScope` with ATTEMPT_PEAK (measure.rs:80, 143, 157). `measure_mappings` has 5 columns (measure.rs:354); `measure_estimate_terms` (363). Test helpers are in testing.rs:327–456. Features `diag_skip_input_crc` and `negative_control` are in pg/Cargo.toml. |
| F15 | seg::tests::short_scratch_writes_charged_once | red-eng-f15 | Fork, 7a10381 (ruling 504). |
| F16 | pending_flush_oom_is_53200, pending_flush_cancels (a flushing INSERT of analyzed rows) | Pass on 840b837 | Coverage; rulings 484/485 closed. |
| F17 | pg A/B | — | No measurable cost (below). |
| F18 | merge_memory mixed_schema_cuts (fork); candidates_structured (more than one run); t/057 (f) segment count; merge_run_refused_cleans (each refused page free); mappings_report_retained_heap (tight); rejections_remember_every_over_budget (no probes on repeat) | red-eng-f18: left 2 right 8. mutants-d M17 (claims kept on a refused swap): "each refused page is free: Runs([(12, 1)]) not all in Runs([])"; M16 (metadata halved): "the mappings retain their metadata: grew 1688078, metadata 843066"; M12 as F5 | Strengthened tests. Retained heap is within metadata + 16 KiB for two wide slots. |
| F19 | — | — | 56 `Task 9: Ruling (fr1):` lines (progress.md 503–558: 21 from the fork, 35 mine), covering every ruling the reviews overturned or qualified (471–473, 475–477, 479, 481, 483–485, 487–491, 493–496, 499, 501); old lines untouched. |
| F20 | engine A/B, attribution redone | — | **Not at parity: W0's merge is +0.68% instructions, from 55d0bcb's fallible encoder arrays.** The fork's bisect was void (stale binaries). The only layout measured at parity needs an infallible allocation, which F12 forbids, so the choice goes to review (below). c7fdcd1 (plain Vecs, +0.92%) was reverted in 1c2728f. |

### A/B numbers

**F6 VACUUM** (`ab-logs/t9-fr1-pgab-20261217-054033.log`).
- Setup: release PG 18.7 copies, release builds of 344dcb8 and 1724856, 10 alternating rounds, warm cache, a fresh backend per statement, v_idx 17 segments of 37,524,912 B, nothing merges.

| case | BASE median [range] | head median [range] | head − BASE |
|---|---|---|---|
| cleanup-only VACUUM | 2.046 ms [1.959–2.518] | 1.660 ms [1.595–20.670] | −0.39 ms (head builds no parts) |
| bulk delete, 1,000 rows | 8.113 ms [7.986–8.450] | 10.159 ms [10.078–11.134] | +2.05 ms (+25%; paired 1.21–1.38) |

- Bytes read from cache files. Cleanup: 0 at both. Bulk delete: head adds a checksum of every segment file, 37,524,912 B, about 18 GB/s from the page cache. vacuum_verification_scoped asserts that this equals the segments' bytes.
- Cold cost: one sequential read of those bytes. That is 12.5 ms at 3 GB/s and 75 ms at 500 MB/s.
- The first run (`…-053714.log`) is void for its labels. Plain `VACUUM v` bypassed index vacuuming, so its cleanup column carried the previous round's deferred bulk delete (+2.07 ms, the same cost).

**F17 pending_analyzed flush** (same runs).

| case | BASE median | head median | paired ratio |
|---|---|---|---|
| flushing INSERT, 30,000 rows | 161.7 ms | 160.9 ms | 0.998 |
| VACUUM flush, 5,000 analyzed rows | 8.62 ms | 8.36 ms | 0.972 |

The first run gave 0.993 and 0.994. Pass 1's lookup is not measurable at this size.

**F20 engine** (`ab-logs/t9-fr1-ab-final-20261217-054208.log`, the Task 9 harness, 7 rounds). BASE vs 98f4663, whose engine is the final tree's (0d16f94's engine plus the header helpers):

| case | time | phase instructions | instruction ranges |
|---|---|---|---|
| build | +0.59% | +0.21% | — |
| merge, 1 thread | +0.95% | +0.68% | 14.020–14.042 G vs 14.111–14.143 G, no overlap |
| merge, 4 threads | +0.35% | +0.51% | — |

- This reproduces the fork's A/B (+0.67%).
- The fork's bisect (+0.12%) is void. git archive gives files their commit times as mtimes, and tar kept those times, so cargo often kept the previous binary. My own first repeat showed this: `t9-fr1-ab-direct-0d16f94-*.log` built in 0.32 s, so it ran the 98f4663 binary and is void.
- Direct and `time -l` runs agree (`t9-fr1-ab-direct-98f4663-*.log`).
- The redo with `tar -m` (`ab-logs/t9-fr1-bisect2-20261217-055653.log`, each commit really rebuilt) attributes it:

| commits | W0 merge vs BASE |
|---|---|
| 840b837, 7a10381, e1f98c7, 75dfb43 | +0.00 to +0.03% |
| 55d0bcb | +0.66% |
| 7247efa, c588962, 0d16f94 | +0.63 to +0.77% |

- 55d0bcb changed the encoder's per-field lengths and widths from `Arc<[u32]>` to `Arc<Vec<u32>>`, and the fields from `Arc<[FieldEnc]>` to `Arc<Vec<FieldEnc>>`, so a prepared merge could reserve them fallibly (F12). Layouts measured, direct runs, 5 rounds each:

| layout | W0 merge vs BASE |
|---|---|
| BASE's (`Arc<[u32]>` arrays, `Arc<[FieldEnc]>`) | −0.05% |
| `Arc<[FieldEnc]>` alone | +0.56% |
| `Box<[u32]>` arrays | +0.69% |
| plain `Vec<u32>` arrays (c7fdcd1, `t9-fr1-ab-final-20261217-063534.log`) | +0.92% |

- The sensitivity is codegen's, not the indirection count: Box and Arc slices load the same way.
- The parity layout needs each `Arc<[u32]>` allocated infallibly: either copied from the fallible Vec, or by BASE's `new_uninit_slice`. F12 lists the shared field arrays as fallible, so I left 55d0bcb's layout in place.

### Not defects (with evidence)
- F3's interleaved candidates_structured passes on 840b837: `candidates` already ordered globally.
- F1's planning_cost_covers_decode passes on 840b837: A1/A2's charge already covered the decode (61,288 B of 244,330 B).
- F13's three VACUUM tests and the damaged-payload variants pass on 840b837: kept behaviour, and R31 already held. They are load-bearing by M9 and diag_skip_input_crc.
- F16's flushing-INSERT tests pass on 840b837.
- F12's merge-scratch-limit id already existed in the engine (ruling 508). The pg defect was matching on StorageFull (M4).

### Open concerns
1. **vacuum_admission_unchanged.** On the wide case (1,000 JSON paths) at maintenance_work_mem 64 MB, W0's `memory_needed` is 11,763,981 B, but VACUUM's measured heap peak above live is 492,759,577 B. W0's estimate is far under its own peak there. That is unchanged by Task 9: the owner kept W0's admission for VACUUM. It should be looked at before anyone relies on maintenance_work_mem bounding VACUUM's merge.
2. **A swap-time refusal's claim** stays in flight until ReclaimInFlight. Task 10's alloc::release (RELEASED_OWNER) closes this.
3. **Bulk delete reads whole files** (+2 ms per 37.5 MB warm here). A section-subset check needs a new engine API.
4. **W0's merge is +0.68% instructions (+0.65–0.95% time) over BASE**, from 55d0bcb's fallible encoder arrays (F20 above). Review must choose one of two options:
   - (a) keep the fallible layout and its cost;
   - (b) BASE's `Arc<[u32]>`/`Arc<[FieldEnc]>` layout (−0.05%). The arrays become infallible like E7 (ruling 507), built either by BASE's `new_uninit_slice` or as a copy from the fallible Vec; a copy needs one more array in E5's charge.
5. **The A/Bs before this round may share the stale-binary flaw**: any harness rebuilt from `git archive | tar -x` into a directory that already had a binary. Round 0's final A/B (ab3, 840b837) is backed by the redo, which measured 840b837 at +0.02%.
6. **A cleanup VACUUM with nothing to merge no longer finds a missing or damaged cache file** (F6 as ruled). Only a bulk delete, a merge or a query does. An autovacuum whose dead rows sit on under 2% of the table's pages skips index vacuuming, so it reads no cache file at all. t/048 now relies on a bulk delete for this.

### Task 10 interfaces (updated, file:line at 03a9e4c, the same as at 1724856 / 98f4663)
- `merge::plan(index, desc, meta: &Meta, budget, stop: fn() -> bool) -> (Planned, Option<Prepared>)` merge.rs:745.
  - `Planned { Deferred(PlanningRefused), Interrupted, Runs { runs, prepares, admitted: Option<(usize, Admission)>, limit: Option<Limit> } }` merge.rs:524.
  - `Limit { Probes, Maps, Prepares, Examined }` merge.rs:515.
  - `PlanningRefused { …, Header { chain_id, need, budget } }` merge.rs:304.
- `insert_cap(flush_bytes, max_merged_kb)` merge.rs:502 and `scratch_limit(cap)` merge.rs:508. `examine_budget(cap)` merge.rs:238; INSERT_PREPARE_LIMIT merge.rs:232. `planning(manifest_bytes, budget)` merge.rs:315.
- `Admission::new(budget, cap, estimate, inputs_metadata, new_mappings, inputs)` merge.rs:358 and `check(manifest_bytes)` merge.rs:382. `bridge()` merge.rs:363 is test-only and goes when Task 10 streams.
- `Rejections::keep(index, incarnation, live)` merge.rs:457 and `keep_runs(index, &HashSet<RejectionKey>)` merge.rs:470.
- `merge_run(index, desc, Prepared, &Admission, &MergeGuard) -> (Outcome, Taken)` merge.rs:929 (test/injection builds; Task 10 replaces its writer).
  - `Outcome` (+NoRun) merge.rs:861.
  - `Taken { chain_ids, pages }` merge.rs:888.
  - `assemble_failure` merge.rs:902.
  - `BEFORE_SWAP` merge.rs:913.
- `run_inputs(index, chain_ids, stale_exclusions, budget, output_limit, guard) -> Report` merge.rs:1030. `prepare_estimate` merge.rs:1015, `estimate_terms` merge.rs:1055.
- cache.rs:
  - `Verified { seg, chain_id, header_crc, token }` and `Verified::of`: cache.rs:308.
  - `Opened` (+Missing): cache.rs:335.
  - `checksum_matches -> Option<bool>`: cache.rs:348.
  - `FileId`/`file_id`: cache.rs:372–374.
  - `map_raw(rel, incarnation, e) -> Option<(bytes, Option<FileId>)>`: cache.rs:390.
  - `prune_slots(rel, live)`: cache.rs:400.
  - `ensure_built(…) -> (Segment, bool)`: cache.rs:451.
  - `publish(temp, mine, path, expect) -> io::Result<Segment>`: cache.rs:871.
- view.rs:
  - `open_verified`: view.rs:427.
  - `vacuum_part`: view.rs:483.
  - `verify_view`: view.rs:492.
  - `slot_segment`, `mark_verified`, `drop_slot`, `put_verified`, `prune_slots_at`: view.rs:506–538.
  - `Mappings`: view.rs:556.
  - `open_for_maintenance`: view.rs:855.
- `diag::canceled()` diag.rs:665; `raise_kind` arms diag.rs:434–435.
- `measure::AttemptScope` measure.rs:143 (`pruned` 157); `measure_mappings` (5 columns) measure.rs:354; `measure_estimate_terms` measure.rs:363.
- testing.rs:
  - `test_merge_run`: testing.rs:327.
  - `test_prepare_run`: testing.rs:348.
  - `test_manifest`: testing.rs:378.
  - `test_retired`: testing.rs:387.
  - `test_mapping_state`: testing.rs:399.
  - `test_widen_paths`: testing.rs:413.
  - `test_replace_cache_file`: testing.rs:429.
  - `test_raise_engine`: testing.rs:456.
- Engine:
  - `Segment::checksum(stop)`: prepared.rs:1508.
  - `Segment::metadata_bytes`: prepared.rs:1565.
  - `held_metadata_bytes`: prepared.rs:1571.
  - `retained_metadata_bytes`: prepared.rs:1578.
  - `map_file`: prepared.rs:1585.
  - `PreparedMerge::estimate_terms`: prepared.rs:698.
  - `bitbm25::diagnostic`: lib.rs:276.
  - `bitbm25::negative`: lib.rs:50.

### Final checks and totals
- **Findings: 20.**
  - Fixed in code: 14 (F1–F12, F14, F15).
  - Fixed by stronger tests: F18.
  - Coverage, already right on 840b837 and with load-bearing evidence: F13, F16.
  - Measured: F17 has no cost. F20 is not at parity: W0's merge is +0.68% instructions, attributed to 55d0bcb, and the choice goes to review.
  - Ledger: F19.
  - Every deviation and declined point has a ledger line (progress.md 503–558).
- **Commits on piece-wp since 840b837: 12.**
  - 7 from the fork.
  - 98f4663, 1724856, c7fdcd1 and its revert 1c2728f, and 03a9e4c.
  - HEAD 03a9e4c. Nothing pushed.
- **Tests.**
  - pg merge_tests: 43, up from 15.
  - pgrx pg18 suite: 867/867.
  - Engine `cargo test`: 529 passed, 1 ignored (`t9-fr1-engine-2.log`, on c7fdcd1, whose revert restores 98f4663's engine; `t9-fr1-engine-1.log` on 98f4663 also gave 529).
  - merge_memory with oracle, fail_reservation and negative_control: 37/37.
  - Warnings: engine 0 in every feature set. pg is at its baselines (`t9-fr1-warnings-2.log`).
- **CHECK18.**
  - On 1c2728f (`t9-fr1-check18-1c2728f.log`): failed in t/048 (c). Fixed in 03a9e4c (see F6).
  - On 03a9e4c (`t9-fr1-check18.log`): rc 0. pgrx 867/867, isolation 9/9, TAP 37 files and 1,169 tests PASS. Three Lead comparisons were skipped because no LEAD_PORT was set.
- **CHECK17** on 03a9e4c (`t9-fr1-check17.log`): rc 0. pgrx pg17 865/865, isolation 9/9, TAP 37 files and 1,169 tests PASS. The same three Lead comparisons were skipped.
- **Experiment folder.** `bitbm25-wp-eng` was torn down with `exp done`. Its text was archived in /Volumes/ExternalData/archive/2026-12-17-bitbm25-wp-eng, and its untracked ab-pg was saved on attic/2026-12-17/bitbm25-wp-eng. ab-build/ was reused; ab-build/final3 holds an experiment tree (c7fdcd1 with Box arrays) and is rebuilt from a commit before every use.

## Fix round 2

### Part A

Commits on piece-wp, on top of 03a9e4c, not pushed:
- 053187d engine: the encoder's arrays are Arc slices again, allocated infallibly (F20 (b))
  - W0's `Assembler::new` is byte-identical to 344dcb8.
  - `new_exact` builds `Arc<[u32]>` with `new_uninit_slice` and collects `Arc<[FieldEnc]>` from a known-length iterator, so there is no copy from a fallible Vec.
  - `field_copies_bytes` is back to 840b837's form, so E5 stays charged.
  - `prepared_allocations_fallible` now covers E1–E4 and E6. Its RED is in `t9-fr2-red-fallible.log`: "E5 field copies #1: the process aborted ... memory allocation of 22304 bytes failed".
- 02e5121 bench: the engine A/B harness, which measures only binaries it really built (`bench/engine_ab/ab.sh`, `bench/engine_ab/main.rs`)
  - Each side is extracted with `tar -m` and then built.
  - The harness refuses to measure unless build.log has "Compiling bitbm25 v" and the binary is newer than the extraction marker. Rounds then run on private copies of the binaries.
  - With a plain `tar`, it refuses at the first side: `t9-fr2-harness-guard.log`.

Engine A/B, freshly built on both sides, 7 rounds each, median phase instructions, head (053187d's engine) vs BASE 344dcb8:

| mode | run 1 (ab-t9-fr2-final-20261217-082126) | run 2 (ab-t9-fr2-final-2-20261217-083018) |
|---|---|---|
| build 300k | +0.09% (49.909 vs 49.862 G) | +0.14% (49.904 vs 49.836 G) |
| merge, 1 thread | −0.11% (14.020 vs 14.036 G) | −0.00% (14.025 vs 14.025 G) |
| merge, 4 threads | +0.00% | +0.06% (14.102 vs 14.093 G) |

- **Merge.** Both thread counts are within ±0.1% in run 2. Run 1's −0.11% is on the fast side and inside BASE's own run-to-run spread (14.020–14.036 G).
- **Build.** It sits at +0.09% and +0.14%, pooled +0.12%. Run 2's ranges don't overlap. The same offset already shows in round 0's 840b837 (+0.10%, t9-ab3). The build path's only code changes since BASE are a poison check per row and the reserved per-row sections at finish, so I ruled it rather than chased it (progress.md, "F20 build"). It is re-measured after part B.

Engine tests on 053187d's tree:
- `cargo test`: 529 passed, 1 ignored (`t9-fr2-engine-1.log`).
- merge_memory with oracle,fail_reservation,negative_control: 37/37 (`t9-fr2-mm-1.log`).
- Warnings: 0 in all six feature sets.

The controller's merge_memory run on 03a9e4c did not start, because it left out the negative_control feature (`t9-fr1-ctl-engine.log`, rc=101). This part A run is the record for it.

Audit of earlier A/B logs, Tasks 4–9, read only, no reruns:
- **Void:** both are already superseded by ruling 556.
  - `t9-fr1-bisect-20261217-033546`: extracted without `-m`, and `cargo build -q` printed nothing. Its bc5652d row is 14.04 G against 14.11–14.14 G fresh. It supported ruling 523's attribution ("bc5652d +0.12% merge").
  - `t9-fr1-ab-direct-0d16f94-20261217-055420`: round 5 also ran 840b837's binary, because bisect2's build replaced bench-final3's binary mid-run. It supports nothing.
- **Fresh:**
  - The Task 6 fr1 pg A/Bs: each side's hashes match its install log.
  - t6fu-ab-A, t9-ab (Compiling 35 s/46 s), t9-ab2 (only t9bench rebuilt, which is correct), t9-fr1-ab-032830 (Compiling 31.6 s), t9-fr1-bisect2, the box experiment.
  - t4-timing, t8-timing-set1..4, t9s0-timing-set1..3.
- **Weak:** no build output was kept, but other evidence says the binaries were fresh.
  - t9-ab3: 840b837 matches bisect2. It supports ruling 502.
  - Both t9-fr1-pgab runs: builds of 2m33 and 2m25, and the dylibs differ. They support rulings 554–555.
  - t9-fr1-ab-final-054208, t9-fr1-ab-final-063534 and t9-fr1-ab-direct-98f4663: reproduced by fresh runs. They support ruling 557.
- **No provenance:**
  - The Task 6 follow-up summaries (t6fu-ab-A-read, -A-insert, -bundle, -final, -item10) give medians only, and pg-fuA10 has no install record. They support rulings 435, 438 and 444 and task-6-report.md :392, :409, :427, :440, :465.
  - The fr1 layout experiments arcslice and fields-slice have their numbers but no saved build output or diff. arcslice was the parity evidence for option (b); the two fresh runs above now replace it.
- Task 5 ran no A/B. The bench-base binary is the same in every engine A/B after 00:05.

Ledger: the five `Task 9: Ruling (fr2):` lines (F20 (b), F20 build, the harness, the audit, the controller's merge_memory run).

### Part B

Commits on piece-wp after part A's 02e5121, not pushed, head 04a4519. Sub-agents did the engine half and the pg minors in their own worktrees (`exp done` on both). Their branches were fast-forwarded (engine) or cherry-picked (pg minors).

Per item: commit, RED (before the fix), GREEN (after it). Every RED log is in W. pg GREEN for the planner items is `t9-fr2-green-pg-1.log`, merge_tests 59/59 on the tree committed as fa0d7c9 + 04a4519. Every pg test also ran again in CHECK18 and CHECK17 on 04a4519. Engine GREEN is `t9-fr2-eng-tests.log` and `t9-fr2-eng-mm.log` on 9aa38f8, and `t9-fr2-final-engine.log` and `t9-fr2-final-mm.log` on 04a4519. The engine sources are identical between those two commits.

| item | commit | test | RED: the failing line before the fix | GREEN |
|---|---|---|---|---|
| G1 barriers kept once | 04a4519 | barriers_kept_once (32 groups, 10,000 unknown entries; no `Groups::all`) | 320000 barrier runs for 10000 (`t9-fr2-red-pg-G1.log`) | 10,000 barrier runs, planning's peak ≤ K_PLAN × E |
| G2 oversized entry is a barrier | 04a4519 | oversized_entry_barrier (4 MiB cap; a 12,155,912 B unmapped segment behind a 2,437,200 B pair) | no run admitted, limit Examined (`t9-fr2-red-pg-G2.log`) | the pair in front of it is admitted and prepared; the big entry is remembered as a miss |
| G3 one admission count | 04a4519 | remembered_admission_matches_fresh (remembered refusal, mappings evicted, budget raised to the need) | admitted [9,13,17], want [11,15,19] (`t9-fr2-red-pg-G3.log`) | refused a byte short, admitted at exactly its need |
| G4 planner mappings follow eviction | 04a4519 | planner_slots_follow_eviction (nine indexes, one backend) | 2 slots left for the first index, want 0 (`t9-fr2-red-pg-G4.log`) | 0 |
| G5 range boxes | 17fe47a | omissions_are_charged, fixture range_array_row | `t9-fr2-red-eng-G5-1.log` | merge_memory 42/42 |
| G5 E12 | none (ruling) | probe and fixture wide_plain_fields | peak 2,620,428 under its charge 2,876,813: it can't be made to fail (`t9-fr2-red-eng-G5-2.log`) | – |
| G5 fixture runner | 0ec017c | run_checks_its_own_estimate | `t9-fr2-red-eng-G5-3.log` | merge_memory 42/42 |
| G5 chain read (chain.rs) | fa0d7c9 | chain_read_holds_its_bytes | the read held 4,194,304 for a chain of 3,454,992 (`t9-fr2-red-pg-G5-chain.log`) | holds its bytes (to the word), peaks ≤ twice them |
| G5 A4/A6 outputs (alloc.rs) | fa0d7c9 | run_sets_reserve_exactly | union peaked at 84,352, charged 52,800 (`t9-fr2-red-pg-G5-runs.log`) | within the charge |
| G5 planning's collections (merge.rs) | 04a4519 | planning_collections_charged (10,002 entries) | planning peaked at 2,708,480, charged 2,430,486 (`t9-fr2-red-pg-G5-collections.log`) | within K_PLAN × E |
| G6 examination before the bound | 04a4519 | bound_read_charged; rejections_remember_every_over_budget strengthened | examined 10,320, want 20,640 (`t9-fr2-red-pg-G6.log`) | 20,640. Mutant with remembered refusals off: fails, "a remembered refusal is answered before any file is opened again" (`t9-fr2-mutant-pg.log`) |
| G7 planning polls | 04a4519 | planning_polls_entries strengthened (PLAN_WORK gap ≤ 64) | 300 units of planning's work between two stop calls (`t9-fr2-red-pg-G7.log`) | ≤ 64 |
| G7 length-ordered copy | 1ddd9d8 | length_order_copy_polls | `t9-fr2-red-eng-G7-1.log` | engine tests |
| G7 inline re-encode | c9b8845 | inline_reencode_polls | `t9-fr2-red-eng-G7-2.log` | engine tests |
| G7 analyzed position count | 608856a | positions_poll_across_terms | `t9-fr2-red-eng-G7-3.log` | engine tests |
| G7 column sizing | 9aa38f8 | column_sizing_polls | `t9-fr2-red-eng-G7-4.log` | engine tests |
| G8 N5 exclusions | 04a4519 | test_merge_run_refuses_excluded | Ok("merged") (`t9-fr2-red-pg-G8-N5.log`) | error naming the exclusion |
| G8 N6 admit before opening | 04a4519 | test_merge_run_admits_first | 2 probes at a 1-byte budget, want 0 (`t9-fr2-red-pg-G8-N6.log`) | no_run, 0 probes, peak < 1 MiB |
| G8 M3 past 64 inputs | 04a4519 | test_merge_run_past_map_limit | a panic, "segment 131 has no verified cache file" (`t9-fr2-red-pg-G8-M3.log`) | error naming the 64 new mappings |
| G8 N9 test_widen_paths | 43152f2 | widen_paths_numbers_after_highest | `t9-fr2-red-pgminor-N9.log` | merge_tests 48/48 (`t9-fr2-pgminor-tests.log`) |
| G8 Sonnet I2 wide schema | 04a4519 | wide_schema_over_budget at an output limit 1/16 above the real output, negative control DROP_TERM = "engine" | at the old 256 MiB bridge the control can't fail: "peak 67846872 still fits 268851900 + FIXED_BYTES" (`t9-fr2-red-pg-I2.log`) | passes at the tight limit; the control would catch a missing engine term |
| G9 N7 file identity | 78f34dc | slot_identity_from_mapped_file | `t9-fr2-red-pgminor-N7.log` | `t9-fr2-pgminor-tests.log` |
| G9 N8 CHECKSUMMED | a2c86b7 | checksummed_counts_bytes_read | `t9-fr2-red-pgminor-N8.log` | same |
| G9 M1 moving shrink | 826a6fc | moving_shrink_counts_overlap; rebasing test keeps an allocation | `t9-fr2-red-pgminor-M1.log`; mutant `t9-fr2-mutant-m1-rebase.log` | same |
| G9 merge_memory command | 18482b4 | the header's command | `t9-fr2-red-eng-G9.log` | runs (`t9-fr2-final-mm.log`) |
| G9 F16 mutants | none | pending_flush_oom_is_53200, the cancel test | mutants fail: `t9-fr2-mutant-f16-oom.log`, `t9-fr2-mutant-f16-cancel.log` | – |
| G9 I6 scratch vs output limit | d0ed8b9 (test only) | scratch_limit_bounds_refused_run | no case separates them: scratch measured 1.000, 1.827 and 1.147 of the output, always under twice it (`t9-fr2-red-pgminor-I6-attempt.log`); mutant `t9-fr2-mutant-i6-no-scratch-limit.log` | same |

What changed in the planner (04a4519), in short:
- **G1.** Groups hold known members only. The barriers are kept once, sorted. `candidates` cuts each group's member slice at them and emits each barrier's run once.
- **G2.** An entry refused by the examination limit during grouping becomes a barrier, remembered as a miss, and grouping goes on. Reaching a limit no longer skips runs whose inputs are known.
- **G3.** `Examiner::others` is the one count of other new mappings. The remembered check and the fresh checks both use it.
- **G4.** view.rs records the slots planning put, by index (PLANNER). Evicting an index from the eight kept drops them.
- **G5.**
  - Chain reads grow to the chain's bytes and never past. `Runs::combine` and `Runs::first` reserve exactly.
  - Planning's collections are reserved at the entries' count, with mapping slots in a Vec and only the candidates' keys built.
  - K_READ is 8 (was 7). K_PLAN is derived from size_of and is 5 (was 3). Planning now charges 13 per manifest byte (was 10).
- **G6.** run.bytes is charged once before `prepare_bound`.
- **G7.** One counter, `Examiner::tick`, asks the stop every 64 units of work across grouping, candidates, keys and runs. VACUUM passes `candidates` a poll that never stops.
- **G8.** test_merge_run admits as planning does before it opens anything.

Final checks on 04a4519:
- **CHECK18** (`t9-fr2-check18.log`): rc 0. pgrx 883/883, isolation 9/9, TAP 37 files and 1,169 tests PASS. The three Lead comparisons were skipped (no LEAD_PORT).
- **CHECK17** (`t9-fr2-check17.log`): rc 0. pgrx 881/881, isolation 9/9, TAP 37 files and 1,169 tests PASS. The same three were skipped.
- **Engine `cargo test`** (`t9-fr2-final-engine.log`): 529 passed, 1 ignored.
- **merge_memory** with oracle,fail_reservation,negative_control (`t9-fr2-final-mm.log`): 42/42.
- **Warnings** (`t9-fr2-final-warnings.log`):
  - Engine: 0 in all six feature sets (`cargo check --tests`).
  - pg: 10 (pg18), 9 (measure), 10 (pg_test, with and without --tests), 20 (injection_points), 10 (negative_control), 10 (diag_skip_input_crc), 10 (pg_test,injection_points). This is fr1's baseline (`t9-fr1-warnings-2.log`), and none of the warnings is in a line this round touched.

Engine A/B, head 04a4519 vs BASE 344dcb8. Both sides were built fresh by `bench/engine_ab/ab.sh` (Compiling bitbm25 in each build log). 7 alternating rounds per run, median phase instructions, BASE first:

| mode | run 1 (ab-t9-fr2-partB-1-20261218-021735) | run 2 (ab-t9-fr2-partB-2-20261218-022526) |
|---|---|---|
| build 300k | **+0.24%** (49.876 vs 49.997 G, ranges disjoint) | **+0.22%** (49.870 vs 49.982 G, ranges disjoint) |
| merge, 1 thread | −0.09% (14.044 vs 14.032 G) | +0.00% (14.031 vs 14.031 G) |
| merge, 4 threads | +0.02% | −0.01% |

- **Merge** is within ±0.1% in both runs.
- **Build fails the ±0.1% bar.** It is +0.23% pooled, about 0.1 point above part A's +0.09%/+0.14% (053187d's engine).
  - Part B changed no W0 source line. The engine commits touch prepared-only and oracle-only code. c9b8845 added `Meta::write_ticked`, `LexWriter::push_ticked` and a self-contained `Assembler::append_checked`, so `Assembler::append`, which W0's finish calls, lost its other caller.
  - From reading the code, the step looks like codegen (inlining under fat LTO), not new work in W0's loop. It is not measured to a commit.
  - The one attribution run, c9b8845 against its parent (`ab-t9-fr2-attr-c9b8845-20261218-023513.log`), is void. Four node processes not started by this task held about 100% CPU each (load 8). Read loosely, it shows c9b8845 not moving build (−0.04%).
  - Not ruled acceptable here. It is open for the controller.

pg A/B, BASE 344dcb8 vs head 04a4519 (`ab-logs/t9-fr2-pgab-20261218-023252.log`):
- Setup: 10 alternating rounds, release PG 18.7 copies, release builds made fresh (each side's cargo compiled pg_bitbm25 and left a newer dylib; `t9-fr2-pgab-build*.log` has the logs and hashes), the same workload as fr1.

| statement | BASE median | head median | paired head/BASE (range) |
|---|---|---|---|
| VACUUM cleanup (nothing to do) | 3.302 ms | 2.232 ms | 0.740 (0.56–0.85) |
| VACUUM bulk delete (1,000 rows) | 9.225 ms | 11.601 ms | 1.254 (quiet rounds 1.264) |
| flushing INSERT (30,000 rows) | 183.9 ms | 178.6 ms | 0.978 (quiet rounds 1.010) |
| pending flush VACUUM | 13.3 ms | 10.1 ms | 0.998 |

- The bulk delete's +25% is fr1's (+25.2%, ruling 554: head checksums every segment file once), not new in part B. Cleanup is still faster.
- Flushing INSERT and pending flush are within noise. Rounds 6–8 were disturbed on both sides.
- The experiment folder bitbm25-wp-pgab2 is torn down.

Open concerns:
- The W0 build offset above, +0.23%.
- The I2 negative control drops the engine's whole estimate. No single engine term can fail the check on this case, because the engine sums each class at its maximum, about twice the peak here. An undercharge smaller than about 67 MB on the wide schema would pass this test. merge_memory's per-site fixtures are the finer check.
- G2 changes when a limit stops work. A limit reached during grouping no longer stops runs whose inputs are already verified. They are still prepared within INSERT_PREPARE_LIMIT and the examined budget.
- Planning's charge rose to 13 per manifest byte, from 10. At the 4 MiB manifest bound, planning needs about 56 MiB of maintenance_work_mem.
- For Task 10, read but not run: the prepared merge's output Held at src/prepared.rs:1249 is never released from the scratch meter (`meter::released` runs only in TempDir::drop, seg.rs:3554), so measure_scratch_peak may read high.

Rulings this part (progress.md, `Task 9: Ruling (fr2):` unless noted):
- Engine half:
  - G7's length-ordered copy;
  - G5 E12 (no change);
  - G5 channel messages and the impurity vector, under ruling 511.
- pg minors: F16 mutants, Codex I6, M1 (and its correction), N7, N8.
- Planner:
  - G1, G2, G3, G4, G6 and G7 (pg);
  - G5 A2 and G5 A1/A4/A6, plus a correction of their numbers: K_READ 8, K_PLAN 5 and a planning charge of 13 × E, read at compile time;
  - G8; Sonnet I2.
- The four `Task 9: Controller ruling (fr2):` lines (I11, I8, BRIDGE_OUTPUT, cleanup VACUUM).
- The A/Bs: the part B engine A/B (build not ruled acceptable), the void attribution run, the part B pg A/B.

### W0 build

Task: part B's A/B read W0's build at +0.24% and +0.22% instructions over BASE (344dcb8), past ±0.1%. The work was done in the experiment worktree /Volumes/ExternalData/exp/bitbm25-wp-build, branch piece-wp-build, two commits on 09b7d47, not pushed:
- **8faf1e5** `bench: each engine A/B side builds against its commit's Cargo.lock` (harness only).
- **20cf92e** `engine: the build reads each term's postings in a function of its own` (src/seg.rs only).

Every A/B cited below was built with rustc 1.100.0 by bench/engine_ab/ab.sh at 8faf1e5. Each log names the compiler. Each side compiled bitbm25 and pinned 33 registry packages, each as its Cargo.lock pins. Logs are in ab-logs/. Three exploratory runs used Homebrew's rustc 1.100.1, which comes first in PATH: the static bisect, null-1 and deps-1. They are records only.

**Cause.** The +0.23% has two parts. Part B's engine commits are not one of them.
1. **Part A's engine, about +0.12 to +0.17%.** This is the F20 build offset (ruling 563). Part A added no code to W0's build. Under fat LTO, `Builder::assemble` came out worse. Its term loop decodes each term's postings from the build bytes. In that byte loop, the bytes pointer is reloaded from the stack for every byte: `ldr x9, [sp, #0x168]; ldrb w9, [x9, x26]`. BASE keeps it in a register. Probes put the step there:
   - the term loop: 6.9249 to 7.0063 G (+1.18%, direct d4);
   - the build's finish: +0.71% on 1.100.0 (d6).
2. **The harness, about +0.06 to +0.07% on 1.100.0.** The bench crate is its own workspace, so cargo resolved its dependencies afresh in each new AB_DIR.
   - ab-build/bench-base (Dec 16) has the engine's pins: unicode-segmentation 1.13.3, memchr 2.8.3.
   - bench-partb (Dec 18 02:18) resolved newer versions: unicode-segmentation 1.14.0, memchr 2.8.4, crc32fast 1.5.6, serde 1.0.230, serde_json 1.0.157.
   - So part B's A/B compared BASE on old dependencies with the head on new ones.
3. **Part B's engine commits: nothing.** t9bench's machine code is the same for 053187d and every part B engine commit (17fe47a, 1ddd9d8, c9b8845, 608856a, 9aa38f8), compared function by function on normalized disassembly. The only difference is one unreachable `udf` after a call that never returns.

**Bisect.**

| run | sides | build | merge 1 thread | merge 4 threads | log |
|---|---|---|---|---|---|
| static, 1.100.1 | 053187d → 17fe47a → 1ddd9d8 → c9b8845 → 608856a → 9aa38f8 | 1145 functions, identical | | | .ab/static-bisect.txt in the worktree |
| static, 1.100.0 | 053187d vs 04a4519 | 1143 identical; `FieldCfg::texts` gains one unreachable `udf` | | | .ab/static-1.100.0.txt |
| bisect-ends-2 | 053187d vs 04a4519 | −0.08% | −0.07% | +0.01% | ab-t9-build-bisect-ends-2-20261218-055220.log |
| deps-1 (1.100.1, 09b7d47's ab.sh) | 344dcb8 pinned vs new deps | +0.19% | −0.08% | +0.10% | ab-t9-build-deps-1-20261218-042911.log |
| deps-2 | 344dcb8 pinned vs new deps | +0.07% | +0.07% | +0.20% | ab-t9-build-deps-2-20261218-054434.log |
| after-harness-1 | BASE vs 04a4519, both pinned | +0.17% | −0.05% | +0.12% | ab-t9-build-after-harness-1-20261218-060430.log |
| direct d6, split main, 7 rounds | BASE vs 04a4519, pinned | +0.125% (finish +0.706%, add +0.027%) | | | worktree .direct/d6-split-1.100.0.log |

Merge 4 threads is the noisiest mode. The same commit against itself read +0.20% in deps-2.

**Null A/B** (BASE vs BASE, 5 rounds):

| run | build | merge 1 thread | merge 4 threads | log |
|---|---|---|---|---|
| null-1 (1.100.1) | −0.04% | −0.17% | +0.01% | ab-t9-build-null-20261218-041018.log (fails the 0.03% bar; record only) |
| null-2 | +0.02% | −0.02% | +0.04% | ab-t9-build-null-2-20261218-053525.log (merge 4 threads 0.01 over the bar; another session's debug test held about 390% CPU, and load reached 11) |
| null-3 | −0.02% | +0.00% | −0.01% | ab-t9-build-null-3-20261218-070002.log (passes; load 2.9 at start) |

**Fixes.**
- **20cf92e.** The decode loop is now `read_postings`, `#[inline(never)]`. It runs the same statements on the same inputs and gives the same outputs, so its registers no longer depend on what else `assemble` holds. In the binary, only `Builder::assemble` (3110 → 2960 instructions) and the new `read_postings` (138) differ from 04a4519 (.ab/static-pb-fix-1.100.0.txt). W0's merge code is byte-identical, so merge deltas against 04a4519 are noise by construction.
- **8faf1e5.** Each side copies its commit's Cargo.lock into the bench crate and builds `--offline`. ab.sh refuses a side whose build used a registry package its Cargo.lock does not pin. Tested: bench-partb's lock is refused, naming the seven packages. The log names rustc.
- **Overlap with fr3.** piece-wp's d633487 (fr3 H4) also copies the engine's Cargo.lock into the bench crate. 8faf1e5 conflicts with it in bench/engine_ab/ab.sh. What 8faf1e5 adds is the pin check, `--offline` and the compiler in the log. 20cf92e applies cleanly on d633487 by itself (checked with git merge-tree).

**Before** (part B, from above): 04a4519 vs BASE, 7 rounds.

| mode | run 1 (ab-t9-fr2-partB-1-20261218-021735) | run 2 (ab-t9-fr2-partB-2-20261218-022526) |
|---|---|---|
| build 300k | +0.24% | +0.22% |
| merge, 1 thread | −0.09% | +0.00% |
| merge, 4 threads | +0.02% | −0.01% |

**After**: 20cf92e vs BASE, 7 alternating rounds, median phase instructions, BASE first.

| mode | run 1 (ab-t9-build-after-fix-1-20261218-061424) | run 2 (ab-t9-build-after-fix-2-20261218-064744) |
|---|---|---|
| build 300k | **−0.43%** (49.861 vs 49.649 G, ranges disjoint) | **−0.46%** (49.889 vs 49.660 G; one fix round at 49.846) |
| merge, 1 thread | +0.05% (14.039 vs 14.046 G) | +0.08% (14.028 vs 14.039 G) |
| merge, 4 threads | +0.05% | −0.03% |

- Direct d6 (7 rounds) agrees: build −0.383%, finish 7.0919 → 6.8717 G (−3.1%).
- Both merge modes are within ±0.1% in both runs.
- The build reads about 0.4% below BASE. That is outside the ±0.1% band on the fast side, and the older +0.1% offset (the stretch) is gone with it. Ruled as meeting the bar, not as a failure (progress.md).

**Tests** on 20cf92e, rustc 1.100.0, under the build lock:
- Engine `cargo test` (`t9-build-engine-tests.log`): 529 passed, 1 ignored. Same as fr2's final.
- merge_memory with oracle,fail_reservation,negative_control, `--test-threads=1` (`t9-build-mm.log`): 42/42.
- `cargo check --tests` warnings (`t9-build-warnings.log`): 0 in all six feature sets.
- pg/ is untouched, so no CHECK18.

**Rulings**: `Task 9: Ruling (build):` lines in progress.md.

## Fix round 3

Four Important findings from the fr2 re-checks, each fixed RED first, no review round after. Commits on piece-wp on top of 20de99b, not pushed: d257c26 (H1), 1ad1f79 (H2), c5cb01f (H3), d633487 (H4). Each commit holds its fix and its test.

| item | source | commit | test | RED: the failing line before the fix | GREEN |
|---|---|---|---|---|---|
| H1 chain reads grow only once full | Codex R1 | d257c26 | chain_read_grows_with_pages_read (merge_tests) | a reference declaring 11,988,360 bytes whose third page links to the metapage: "the read reserved 8388608 bytes for 24432 bytes of pages read (allowed 1048576)" (`t9-fr3-red-H1.log`) | `t9-fr3-green-H1.log` |
| H2 grouping keeps the examination limit | Codex R2, Sonnet Minor 1 | 1ad1f79 | grouping_limit_defers (merge_tests) | 4 MiB cap, three newest singletons in tenants 16, 32, 48, an older 1.6 MB pair in tenant 0: "deferred at the examination's limit, not no_run", left None, right Some(Examined) (`t9-fr3-red-H2.log`) | `t9-fr3-green-H2.log`; the pair's misses kept |
| H3 REINDEX releases old planner state | Codex N4 | c5cb01f | planner_slots_follow_reindex (merge_tests) | one OID, four REINDEXes, a plan after each: (slots, planner slots) [(2, 2), (4, 4), (6, 6), (8, 8)] (`t9-fr3-red-H3.log`) | `t9-fr3-green-H3.log`; equal to the first generation's after every one, the planner's 2 |
| H4 concurrent A/B runs keep their provenance | Codex R3 | d633487 | bench/engine_ab/test_ab.sh | two runs half a second apart on one AB_DIR, head=c111 and head=c222: the first measured id 222 under head=c111 in all three modes (`t9-fr3-red-H4.log`, against 20de99b's ab.sh) | PASS (`t9-fr3-green-H4.log`) |

The three pg REDs come from one run, `t9-fr3-red-pg.log` (merge_tests 59 passed, 3 failed, on 20de99b plus the tests). Their GREEN run is `t9-fr3-green-pg.log` (merge_tests 62/62, the fixes uncommitted on 20de99b, the same code as the commits).

What changed:
- **H1.** `chain::grow` reallocates only when the pages read exhaust the capacity, doubling but never past the chain's bytes. A read holds min(bytes, 1 MiB) up front, then at most twice what it has read. G5's exact reservation and K_READ's charge are unchanged.
- **H2.** Grouping's examination-limit refusal records `Limit::Examined` and keeps its miss. Older entries are still asked (G2); only the probes and maps limits make every older entry a barrier.
- **H3.** `prune_slots_at` drops the index's PLANNER keys under any other locator, with their SEGMENTS slots. `view::slot_counts` (pg_test builds) is the test's seam.
- **H4.** Each ab.sh run extracts, builds and measures in its own RUN folder, removed at exit. The commit a side extracted is written beside its binary, and the log names the side from there. The bench crate's Cargo.lock is the engine tree's, so a fresh crate needs no index update. test_ab.sh replays the race with a stub cargo on a throwaway repository.

Suites, all on the committed tree d633487, each step under build.lock (`t9-fr3-final.sh`):
- Engine `cargo test`: 529 passed, 0 failed, 1 ignored, the same as fr2 (`t9-fr3-final-engine.log`).
- merge_memory with `oracle,fail_reservation,negative_control`: 42/42 (`t9-fr3-final-mm.log`).
- CHECK18 (prev install set, port 29718): pgrx 886/886 (fr2's 883 plus the three new tests), isolation 9/9, TAP 37 files and 1,169 tests PASS, the three Lead comparisons skipped as before (`t9-fr3-check18.log`).
- CHECK17 (prev unset, port 29717): pgrx 884/884 and isolation 9/9, but TAP failed t/049 test 4 once, "(a) an Extension wait event", got '' (`t9-fr3-check17.log`, regress log `t9-fr3-check17-049-regress.log`). That test reads the wait event type in a query of its own, 12 ms after `seen_waiting` saw the INSERT waiting. The poll loop clears the wait event between sleeps, so the second sample can land in that gap. fr3 changes nothing on that path. t/049 alone then passed five times (`t9-fr3-049-rerun-1..5.log`), and CHECK17 run once more passed: pgrx 884/884, isolation 9/9, TAP 37 files and 1,169 tests PASS (`t9-fr3-check17-rerun.log`). A first rerun stopped in bindgen because its script lacked BINDGEN_EXTRA_CLANG_ARGS (`t9-fr3-check17-rerun-noenv.log`).
- Warnings equal fr2's (`t9-fr3-final-warnings.log`). Engine `cargo check --tests` gives 0 in all six feature sets. pg warning lines, counting the summary line: pg18 11, +measure 10, +pg_test 11, +injection_points 21, +negative_control 11, +diag_skip_input_crc 11, +pg_test,injection_points 11, and `--tests` with pg18,pg_test 11. None is on a line fr3 changed.
- test_ab.sh: PASS (`t9-fr3-green-H4.log`).

pg A/B for H1. `grow` runs in W0's chain reads, so I ran it on 20de99b against d633487. Both sides were release builds made fresh from `git archive` (`ab-logs/t9-fr3-pgab-build-base.log`, `ab-logs/t9-fr3-pgab-build-head.log`). Each side had a release PG 18.7 server of its own, and every round ran under bench.lock and build.lock (`ab-logs/t9-fr3-pgab-locked.sh`). Rounds alternate the order, and each statement runs in a fresh backend.
- Part 1, fr2's W0 statements, 10 rounds (`ab-logs/t9-fr3-pgab-20261218-073305.log`). Medians, head against base: cleanup VACUUM 1.735 against 1.808 ms (-4.0%), bulk-delete VACUUM 10.617 against 10.718 ms (-0.9%), flushing INSERT 165.0 against 164.2 ms (+0.5%), pending-flush VACUUM 8.762 against 8.718 ms (+0.5%). These statements read only manifest and exclusion chains under 1 MiB. On such chains base and head allocate alike, since neither ever reallocates past the up-front min(bytes, 1 MiB). So part 1 checks the common path.
- Part 2, the W0 reads of chains past 1 MiB, where H1 changes when a read reallocates (`ab-logs/t9-fr3-pgab-overflow.sh`). A raw pending record of 4.2 MB is stored as an overflow chain. A scan reads it whole through `read_pending_under`, and a flush through `flush_all`. Each round inserts two such rows (untimed), then times the scan and the flush. There were two runs, 10 and 20 rounds (`ab-logs/t9-fr3-pgab-overflow-20261218-073527.log`, `ab-logs/t9-fr3-pgab-overflow-20261218-080745.log`). Over the 30 pairs:
  - pendingscan: median 96.9 against 99.0 ms (-2.2%), paired-ratio median -3.0%, no round over 300 ms on either side. This statement reads the same two chains and writes nothing, so it isolates the read H1 changed.
  - overflowflush: median 134.4 against 130.4 ms (+3.1%), paired-ratio median +0.6%. In the 21 pairs with neither side over 300 ms: 125.7 against 128.7 ms (-2.3%). Rounds of 0.5–4.4 s hit both sides, 4 base and 8 head; 8 against 4 of 30 is within chance (Fisher p ≈ 0.3). With `fsync = off` they are page-cache write stalls on a loaded machine, not syncs. Each server's own shutdown checkpoint stalled the same way: 4.4 s on head after the first run, 7.0 s on base after the second, against 0.15 s for the other.
  - Why no difference was expected: on a chain past 1 MiB both versions reallocate about log2(bytes / 1 MiB) times, copying about the chain's bytes in all. Base did it within the first pages, reserving the whole chain early. Head does it as the pages fill the capacity.
- Result: no regression found on any W0 statement. The experiment folder is torn down (`exp done bitbm25-wp-pgab3`, its text archived in /Volumes/ExternalData/archive/2026-12-18-bitbm25-wp-pgab3).

Open concerns:
- Query slots under an index's old locator stay until the backend exits after a REINDEX. W0 (344dcb8) prunes the same way. H3 fixes the planner's share only.
- ab.sh now compiles each side's dependencies afresh in every run.
- d633487's commit message names 74ee7f7 for the offline Cargo.lock check. The tree built was c5cb01f's. Corrected in progress.md, not amended.

- t/049 test 4 samples the wait event type in a query of its own, so it can race the poll loop (above). Suggested test fix: check `wait_event_type = 'Extension'` inside `seen_waiting`'s own sample.

Rulings this round (progress.md, `Task 9: Ruling (fr3):`): H1, H2, H3 (with the base issue above), H4, the d633487 message correction, the t/049 race, and the H1 pg A/B.
