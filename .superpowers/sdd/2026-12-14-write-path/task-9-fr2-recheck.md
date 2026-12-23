Ready — 0 Critical, 0 Important, 4 Minor

# Task 9 fix round 2: final scoped re-check at 04a4519

Scope: read only. Source at HEAD 09b7d47 equals 04a4519 (09b7d47 adds only ledger files). I ran no builds, so every pass/fail below comes from the logs named. Paths are under the worktree; `pg/src/merge.rs` is "merge.rs".

## G1–G9

| Item | Verdict | Where, and the evidence |
|---|---|---|
| G1 barriers kept once | Closed | `Groups.barriers` is global and sorted (merge.rs:120). `groups` pushes barriers once (merge.rs:769–831). `candidates` cuts each group's member slice with `parted`/`is_barrier` and emits each barrier's run once with `NO_GROUP` (merge.rs:170–262). `barriers_kept_once` does not use `Groups::all`; its RED reads 320000 vs 10000 (t9-fr2-red-pg-G1.log). K_PLAN×E covers the measured peak (t9-fr2-green-pg-1.log, 59/59). |
| G2 oversized entry no longer starves the runs before it | Closed | An `Err(Halt::Limit(Examined))` in grouping is a remembered-miss barrier and grouping goes on (merge.rs:813). The run loop no longer skips on `limit` (merge.rs:909). RED in t9-fr2-red-pg-G2.log: no run admitted. See Minor 1 for the contract wrinkle. |
| G3 one admission count | Closed | `Examiner::others` (merge.rs:681) is used by the remembered check (917), the fresh check (940) and `run_inputs` (1224). RED: admitted [9,13,17], want [11,15,19] (t9-fr2-red-pg-G3.log). |
| G4 planner mappings follow the eight-index eviction | Closed | `Rejections::planned` returns the evicted index. `plan_entries` calls `view::drop_planner_slots` (merge.rs:876; view.rs:533). `PLANNER` is filled only by `put_verified`, which only the `Examiner` calls. `prune_slots_at` trims it. RED: 2 slots left, want 0. |
| G5 estimate covers what grows | Closed; E12 and channel/impurity rulings hold | Range boxes: `merge_column_bound` charges one `RangeValue` box per element (column.rs, `element`). RED: peak 12,339,677 vs estimate 6,482,844 (t9-fr2-red-eng-G5-1.log). Runner order: RED left 19,030,898, right 2,271,906. Chain reads: `chain::grow` (chain.rs:301) never grows past the chain's bytes; K_READ is 8. `Runs::combine` and `Runs::first` reserve exactly (alloc.rs; adjacent windows merge, so the output never has more than a+b runs). Planning collections are reserved at the entries' count and K_PLAN is now a const over `size_of`. See Rulings. |
| G6 examination charged before `prepare_bound` | Closed | `ex.charge(run.bytes)` now precedes `prepare_bound` (merge.rs:946). RED: examined 10,320, want 20,640. The strengthened test calls `view::forget` before attempt 2. The mutant with remembered refusals off fails "a remembered refusal is answered before any file is opened again" (t9-fr2-mutant-pg.log). |
| G7 stop polling | Closed | pg: `Examiner::tick` runs every 64 units across grouping, candidates, keys and runs (merge.rs:673; `candidates` takes a poll, VACUUM passes `\|\| false`). Engine: length-ordered copy chunked (prepared.rs:1047). Inline re-encode via `write_ticked`/`push_ticked`/`append_checked` (seg.rs:191, 1497, 3782). Analyzed positions counted across terms (analyzed.rs). Column sizing calls `t.call()` once per `COLUMN_TICK` (prepared.rs:432; `merge_column_bound` ticks only at `r % COLUMN_TICK`). All five REDs fail on the old tree. See Minor 4 for G7-1's RED. |
| G8 test helpers | Closed (I2 partly, see Minor 3) | `run_inputs` admits as planning does before opening or preparing (merge.rs:1200). It refuses exclusions unless `stale_exclusions`. `held_members` errors past 64 mappings (merge.rs:1144). `test_widen_paths` numbers after the highest `p<k>` and refuses a short widening (testing.rs). REDs: Ok("merged"), 2 probes vs 0, a panic at segment 131. |
| G9 minors | Closed | N7: file id comes from the open file (cache.rs:407); RED (0,0) vs (2,1824). N8: `counted_checksum` (cache.rs:372); RED (None,1257056) vs (None,0); the `publish` double count is gone. M1: realloc counts the new block when `q != p` (measure.rs:117), with a mutant for the rebasing test. Run command fixed (t9-fr2-red-eng-G9.log shows the old command refused). F16 mutants fail at the lines claimed (t9-fr2-mutant-f16-*.log). I6: see Rulings. |

## Part A

- W0's `Assembler::new` is byte-identical to 344dcb8's (checked with `git show 344dcb8:src/seg.rs`). `FieldEnc.dl`/`wid` and `Encoder.fields` have BASE's types (`Arc<[u32]>`, `Arc<[FieldEnc]>`).
- `new_exact` builds each array with `Arc::<[u32]>::new_uninit_slice` and writes the slots in place. The fields are collected from a slice iterator, which is exact-size, so there is one allocation. Nothing is copied from a fallible `Vec`.
- `field_copies_bytes` is `fields × (2 × (4·live+16).next_multiple_of(8) + size_of::<FieldEnc>()) + 16`. That is the layout of two `ArcInner<[u32]>` and an `ArcInner<[FieldEnc]>`.
- `bench/engine_ab/ab.sh` extracts with `tar -m` after `rm -rf` of the trees. It requires "Compiling bitbm25 v" in the build log and the binary newer than the `extracted` marker, then measures private copies. The refusal with a plain tar is shown (t9-fr2-harness-guard.log, "did not compile bitbm25 ... not measuring", exit=1). I found no way for it to measure a stale binary.

## Rulings (fr2)

- **G5 E12 (cannot be made to fail): holds.**
  - The position-stream table is 128 B a field. E12 charges the whole header placeholder at 160 B or more a field, so the table is always under the charge.
  - The probe shows 256,385 B spare at 4,001 fields (t9-fr2-red-eng-G5-2.log).
  - The cloned reservations are 8 B a field, at most 512 KiB at 65,535 fields, which is under `MERGE_FIXED` (1 MiB). `run`'s `sites[0] <= MERGE_FIXED` check watches them.
  - wide_plain_fields stays as the tripwire.
- **Channel messages and impurity vector: holds.** It cites fr1's ruling at progress.md:511, which is the one the brief names.
- **I6: holds.**
  - Scratch is the output file plus the spill plus the column files, each copied verbatim into the output, so scratch ≤ 2 × output.
  - Measured ratios were 1.000, 1.827 and 1.147.
  - With `.scratch_limit` removed, `scratch_limit_bounds_refused_run` fails at 1,395,032 B while `scratch_limit_by_id` still passes (t9-fr2-mutant-i6-no-scratch-limit.log).
- **F16 mutants:** both tests fail on their mutant at the lines claimed.
- **K numbers:** K_READ 8, K_PLAN 5, K_CLAIM 11 match the code. K_CLAIM = K_READ + 3 and the compile-time probe 80511 = 8·10000 + 5·100 + 11. `plan_entries` and `run_inputs` both charge `(K_READ + K_PLAN) × E`, which is 13 × E. `am_bytes` per byte is 8+5+11+24 = 48. Nothing contradicts the plan, the spec or the four controller rulings.
- **F20 (b) narrowing of the fallible set to E1–E4, E6:** consistent with owner option A.
- **Per-row tick in the prepared `merge_runs`:** ruled; see Minor 4.

## Findings

No Critical, no Important. The Minors go to the ledger as deferred.

**Minor 1. merge.rs:813 and 980. An examination-limit refusal in grouping sets no `limit`.**
- State: a partitioned index where the newest entries use up the 2×cap examination budget, and a later entry is refused with `Limit::Examined`.
- It is recorded as a miss and a barrier. `limit` stays `None`. If no run is admitted, the wrap at 980 clears the misses just recorded and returns `limit: None`.
- Wrong result: a reader of `Planned::Runs` sees "no run, wrapped", not "stopped at a limit". This contradicts the doc at merge.rs:848–852. The brief's wording ("remembered for the next attempt") holds only when a run is admitted.
- Task 10 should key its deferred-versus-no-run choice on this. Nothing is lost or unbounded: the next attempt starts again from slots already verified.

**Minor 2. merge.rs:946–960. After `limit` is set, later runs still pay for a bound read.**
- State: `INSERT_PREPARE_LIMIT` reached, more candidates behind it.
- Each later run is examined, charged `run.bytes`, and `prepare_bound` scans its lexicon heads, before `prepares == INSERT_PREPARE_LIMIT` skips it.
- Wrong result: wasted reads. They are bounded by the examination budget, probes and maps, so no hang or unbounded memory. It follows from G2's "a limit stops new work, not decisions already paid for". Checking `prepares` before the bound would avoid it.

**Minor 3. `wide_schema_over_budget` (merge_tests.rs) catches only a whole-engine undercharge.**
- The control drops the engine's whole estimate (`DROP_TERM = "engine"`). Dropping any single class still passes (the implementer's own measurement: the largest class leaves 102 MB against a 67 MB peak).
- State: an engine class undercharged by under about 67 MB on the wide case.
- Wrong result: this test passes. merge_memory's per-site fixtures are the finer check.
- Sonnet's I2 is closed in kind (a tight limit and a control that can fail), and the report discloses the residual.

**Minor 4. G7-1's RED and the per-row tick.**
- RED: `length_order_copy_polls` failed on the old tree at 4,194,364 ops (2^22 + 60) (t9-fr2-red-eng-G7-1.log). That figure was the old oracle's lump count in `positions_into`. The old copy at prepared.rs:1047 was never counted.
- The test now guards the copy: the copy loop counts per chunk and ticks per chunk, so a lump copy fails it. The RED shows an oracle artefact, not the unpolled copy itself.
- `merge_runs` now calls `t.tick(1)` per row. The part B engine A/B ran W0's unprepared merge (`unprepared_merge_is_w0`), so it does not measure that cost. It is one counter add a row, on prepared merges only, as ruled.

## Not re-litigated

- W0's build at +0.22% and +0.24% (ranges disjoint) is out of scope per the brief; the report leaves it open.
- For Task 10: the prepared merge's output `Held` is never released from the scratch meter (the report's open concern), and I8's pre-claim interval. Both are already carried.

## Evidence I relied on and did not rerun

- CHECK18: 883/883 pgrx, TAP 37 files and 1,169 tests PASS (t9-fr2-check18.log).
- CHECK17: 881/881 (t9-fr2-check17.log).
- Engine tests: 529 passed (t9-fr2-final-engine.log).
- merge_memory: 42/42 (t9-fr2-final-mm.log).
- merge_tests: 59/59 (t9-fr2-green-pg-1.log).
- Warnings: 0 in all six engine feature sets; pg at fr1's baseline.
- The five new merge_tests (barriers_kept_once, oversized_entry_barrier, planner_slots_follow_eviction, remembered_admission_matches_fresh, bound_read_charged) appear as `ok` in both check logs.
