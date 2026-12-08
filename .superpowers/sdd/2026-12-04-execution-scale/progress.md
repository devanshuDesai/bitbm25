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
