# SDD ledger — plan: /Volumes/ExternalData/repos/bitbm25-specs-w34/docs/superpowers/plans/2026-12-04-execution-scale.md

Plan at `specs-wave34` 9f89b33; spec `docs/superpowers/specs/2026-12-04-execution-scale-design.md` (revision 6, same worktree).
Executor: inline (superpowers:executing-plans), this session does A0–A3 only, then stops for the lead.

## Lead rulings applied

- Ruling (lead 1): no branch here touches `main`; "W3" is the head of `wave3`; `wave4` is cut from it, `piece-es-a` from `wave4`. Nothing is pushed.
- Ruling (lead 2): `/Volumes/ExternalData/bench.lock` is a directory (atomic `mkdir`, `rmdir`, `owner.txt` inside); judged runs wait while `/Volumes/ExternalData/quiet.lock` exists.
- Ruling (lead 10): the plan's pgrx-an clone is superseded by lead 11 (pgrx-an is in use by Functions).
- Ruling (lead 11): W3 = `wave3` at 3b47af0 (wave2 + Covering + Query shape + Functions A and B + cleanup-1 fixes). `wave4` and `piece-es-a` cut from 3b47af0 in the new worktree `/Volumes/ExternalData/repos/bitbm25-es` (`git -C /Volumes/ExternalData/repos/bitbm25 worktree add`). Part A's gate baseline = the `wave3` commit most recently merged into this branch: 3b47af0 now.
- Ruling (lead 12): `qs-pricing` (heap-order fetch of top-k batches in Covering's and 0b's ordered scans; their pricing in `scan/exec.rs`, `scan/cost.rs`) and `functions-b2` (score options evaluated at executor start; k1/b rescoring from postings) merge into `wave3` later; this branch takes the new `wave3` by merge (never rebase) when the lead says so, and the gate baseline moves to that commit.
- Ruling (lead 13): `PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-es`, an APFS clone (`/bin/cp -cR`) of `pgrx-w2` (no server running from it: no `postmaster.pid` in `data-17`/`data-18`, `pg_ctl status` "no server running" for both; the clone carried no stale pid). `config.toml`: `base_port = 29500`, `base_testing_port = 33500`.
- Ruling (lead 14): A0 Step 3's suites at W3 were run by the merger at 3b47af0 and are ledgered from their logs, not rerun: engine `cargo test` 470 passed / 1 ignored, `--features oracle` the same; pg18 pgrx 570/570, isolation 9/9, TAP 411 PASS; pg17 pgrx 569/569, isolation 9/9, TAP 411 PASS; t/030, t/032, t/033 skipped (no `LEAD_PORT`). Logs: `/Volumes/ExternalData/w3-logs/cl-check18.log`, `/Volumes/ExternalData/w3-logs/cl-check17.log`. One `cargo test` here confirms the build.
- Ruling (lead 15): A3 has the go: `bench/det/ab.py` with fixed seeds (`STDIN=` where relevant), `bench.lock` taken, `quiet.lock` respected; `bench/det/detalloc` separates malloc-layout noise from code cost when a ratio lands near the limit. Thresholds: queries ≤ 1.005, builds ≤ 1.03.
- Ruling (lead 16): stop after A3 with a report (A4–A10 touch `scan/exec.rs` and `cost.rs`, which `qs-pricing` is changing; A5's read streams build on its heap-order batches).

## Task A0: pre-flight

- Branches: `wave4` = `piece-es-a` = 3b47af0 at the start. W3 hash (gate baseline): 3b47af07dc9c959bd6ca663c549f764f3aa4d838.
- Ruling: the cloned `config.toml`'s `[configs]` pointed at `pgrx-w2/*/pgrx-install/bin/pg_config`; repointed to `pgrx-es/…` so installs and test clusters stay in the clone — sharing pgrx-w2's install would let two sessions overwrite each other's extension — cost if wrong: none.

### Interfaces assumed vs W3 (Step 2)

Checked by `grep` against 3b47af0. Unlisted names are as assumed.

- Ruling (refresh): Functions B's `Private.variants: Vec<Variant>` is `Private.scores: scan::variants::Scores` (binding key, policy, variants); the per-row variant store is `Inner.scoring: Option<Box<Scoring>>` (`Scoring.above: HashMap<u64, Vec<Option<f32>>>` beside `Inner.above`), `max_score`'s quals `Inner.max_qual`.
- Ruling (refresh): the six-argument `score(tid, dense_ratio, k1, b, term_add, term_replace)` is the Rust fn `score_options` (`name = "score"`), `tid: Option<..>` (not STRICT: a NULL tid returns NULL), `dense_ratio` has no default. Every Functions B call is `stable, parallel_unsafe` as assumed: `score_variant_bound(tid, int8, int4)`, `max_score(tid)`, `max_score_bound(tid, int8)`, `explain_score(tid)`, `explain_score_bound(tid, int8, int4)`; lookups `scan::mod::{score_variant_bound_function, max_score_function, max_score_bound_function}`.
- Ruling (refresh): `match_bound` (text and text[] overloads) is `stable, strict, parallel_safe`, as Query shape's plan said.
- Ruling (refresh): `cost::C_PROBE` does not exist; the probe cost is `cost::c_probe()` only.
- Ruling (refresh): `Batches::new(heap, estate, sources, contributions)` is `scan::matcher::Batches::new(heap, estate, sources: Vec<BatchSource>, tree: Option<Tree>)`.
- Ruling (refresh): exec.rs's `start` is `start(node, inner)` with `start_mode(search, ordered, score_used, _leaves)` and `start_multi(..)` beside it; `VIEW_OPENS` lives in `scan/exec.rs` (not `view.rs`); `Inner.view: Option<View>` and `view::current` as assumed.
- Ruling (refresh): `Private` also holds `sources: Vec<Oid>` (other indexes of a multi-source plan) beside `multi: Option<MultiPlan>`.
- Ruling (refresh): `cost::stats_visible` is `stats_visible(root, rel, relid: i32, left: *mut Node)`.
- Ruling (refresh): `bench/det/ab.py`'s `STDIN=` is commit 3461ab2 (not `1594cb9`). `bench/det/detalloc.c` is in bitbm25's own `bench/det` (built by `bench/det/build.sh`), not only in open-search-bench.
- Ruling (refresh): Covering's second merge did put `Value::WideNumeric` in covered columns: `column.rs` accepts it for `Numeric { scale }` and `NumericAny`; `scan/agg.rs`'s `datum_of`/`value_datum` already convert it through `Value::numeric_text`. A6's index-only output must take it (through `datum_of`).
- Ruling (refresh): engine `ColumnData::range()` / `ColumnData::value(row)` are `pub(crate)` (A2 reads them in-crate); `SharedThreshold` is a trait (`src/pred.rs`); `segment_keep(idx, filters, keep) -> Option<Option<&dyn Fn(u32, u64) -> u64>>` has the `Cmp` arm only; `search_tree` passes `keep: None`; the plain cursor starts `k = 0` → 10 and doubles, `by_tuple` starts at 10 and grows ×8 unbounded, ×2 bounded — all as assumed.
- Ruling (refresh): the plan's `Time` column in `values_equal_rows` is `ColumnKind::Timestamp`, whose values are `Value::Time` (there is no time-of-day kind).
- Interfaces as assumed (spot-checked): build.rs (`build`, `State`, `build_scan`, `prepass`, `merge_files`, `publish`, `scratch_dir`, `CUTS`/`FILES`/`SIZING_PASSES`/`TEST_PREPASS_ROWS`); am.rs (`amcanparallel = false`, `amcanbuildparallel`/`ambuildphasename` unset, `open_bitbm25_index`); vacuum.rs (`bulk_delete`, `cleanup`, `merge_all`, `merge`, `budget`); view.rs (`View` fields, `open_view`, `segment_parts`, `PENDING` keyed by `(head, tail)`, `PENDING_BUILDS`); pending.rs (`read_pending`, `flush_all`, `maybe_flush`); cache.rs (`ensure`, `seed`, `remove`, `index_dir`, `segment_path`, `sweep`); `inject::injection_point`; testing.rs (`open_named`, `manifest_of`, `meta_of`); descriptor.rs (`VERSION = 4`, `fingerprint`, `read_descriptor`, `engine_schema_of`, `fresh`, `extend`, `PUBLISHES`); options.rs (`IndexOptions` fields, `REFUSED` = 3 names with `score_stop_words` lifted, `retired`, `is_retired`, `flush_bytes`, `from_relation`); page/manifest.rs (`SegmentEntry`, `read_manifest`, `structure_lock`, `swap`, `Delta::AddSegment`); `Meta.generation`, `PendingRef`; plan.rs (`Mode { Row, Matcher, Multi = 2 }`, `set_rel_pathlist`, `filter_only_paths`, `add_path`, `is_score_of`, `supported_pathkeys`, `limit_hint`, `bind_scores`, `check_built_with`, `plan_custom_path`, `create_state`, `explain`, `NEXT_KEY`, `MULTI_PATH_METHODS`, `LAST_PATHS`, `param_info`); exec.rs (`EXEC_METHODS` with DSM/shutdown callbacks `None`, `ScanState`, `Mode { Ordered, Sorted, Matcher, Multi }`, `HostThreshold`, `Inner`, `nearest`, `next`, `exec`, `recheck`, `score_bound`, `leaf`, `engine_pred`, `plain`); cost.rs (`Estimate`, `c_segment`, `c_block`, `c_row`, `row_scan`, `count`, `matcher`); count.rs (`HeapVisibility`, `read_vm`); agg.rs (`datum_of`, `value_datum` private); scan/mod.rs (`cached`, `bitbm25_function`, `score_function`, `score_bound_function`); sql.rs markers (`==>` functions, `score`, `score_bound`, `leaf` `parallel_unsafe`; `cache_bytes` revoked from PUBLIC; `highlight_bound` `parallel_safe`); lib.rs (`_PG_init` then `MarkGUCPrefixReserved`); `pred::build(.., extra)`; Functions A (`require_select`, `index_info`, `cache_bytes`, `ERROR_PAGES`, `explain_error_pages`, `every_function_has_page`, `Diag::notice`); open-search-bench `es-bench` exists (`/Volumes/ExternalData/repos/open-search-bench-es`, 1f54a03) with `bench/gate.py`, `functions.py`, `qs_det.py`, `sql_oracle.py`, `wave.py`.

### Found for A4–A10 (for the lead)

- A6 / R8: `functions-b2` brings k1/b rescoring from postings. If variant scores no longer read the row's text, R8's "bound calls computed from the row fetch the heap" may relax for `score_variant_bound`; re-check at the merge. Until then R8 stands.
- A6: covered `Numeric` columns can hold `Value::WideNumeric`; `datum_of` handles it.
- A4: `Batches::new` takes `tree`, not `contributions` (multi-source counters hook there).
- B2: the six-argument `score` is not STRICT (`tid: Option`); its marker change is to `score_options`.
</content>
</invoke>

- A0 build check: `cargo test` at 3b47af0 in this worktree → 12 test binaries ok, 470 passed / 0 failed / 1 ignored (the merger's numbers). Its doc-test stage compiled A1's first edits mid-run and failed on them, so doc-tests are re-run green at A2's end.
- Task A0: complete (no code; ledger only; W3 3b47af0)

## Task A1: counters

- RED: `cargo test --test execution_scale` at W3's code (A1's `src/` stashed) → E0432 `ScanCounters`, E0599 `with_counters` ×6, `Cursor::counters`.
- Ruling: what a counter counts, per block (the plan names the fields, not every path's rules): a block is *scored* when matching rows of it reach the sink (ranked, counted or visited; `rows_scored` adds them), *skipped by bound* when it held a scoring term (or, for a tree with constants, could match) and a bound (window, block, row lanes, MaxScore's essential terms, a column-first sort limit) left no row to score, *skipped by filter* when the fused column filters emptied its candidate rows; a block with no match (absent term, AND failed, every row excluded) counts in none. In the ranked OR path, blocks of a window that held a term and were never visited are counted as bound-skipped from the window's accumulators (`held − visited`), so the hot loop adds only a counter per visited block. — the spec's list is EXPLAIN's names; these rules make each name mean one thing — cost if wrong: a diagnostic number off, never a row.
- Ruling: a count answered from a term's document frequency (one term, nothing excluded, no filter, a host that sees every row) reads no block, so its block and row counters stay 0 (test `counters_after_count_and_aggregate` pins `rows_scored == 0` there). Postgres's count mode asks about visibility and so reads blocks (A4's `count_and_aggregate_counters` sees rows). — counters count work done — cost if wrong: none.
- Ruling: a count that asks the host about visibility reads its blocks in two passes; both are counted (`segments` per pass, as the plan says "a pass reading 3 segments adds 3"). — cost if wrong: EXPLAIN shows about twice the blocks for such a count; A4 can halve it in the host if wanted.
- Ruling: `searches` adds 1 per cursor refill and per public `count`, `aggregate`/`aggregate_by`, `for_each`, `top_k`; `aggregate_by`'s internal count (for a score-ordered collect) goes through a private `count_rows` and adds none. — cost if wrong: none.
- Ruling: `counters_leave_answers` builds its schema with positions (the oracle's random queries hold phrases, refused without them) and asserts at least 40 of the 50 queries ran (all 50 do), so a refusal can't empty the test.
