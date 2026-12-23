# Task 9 fix round 3: four Important findings, nothing else

Goal: close Task 9 on piece-wp. Its final re-checks are in:
- Sonnet (`W/task-9-fr2-recheck.md`): Ready, with 4 Minor findings.
- Codex (`/Volumes/ExternalData/esd-logs/write-path-t9-codex-fr2-recheck.md`): 4 Important, 4 Minor.

The controller graded each finding by its effect. Four are Important. Fix exactly those, each RED first. No re-review follows: each fix is verified by its own test failing and then passing, plus a green suite. All Minor findings are deferred to the ledger, and the controller writes those lines. Don't fix them.

Base: piece-wp at 09b7d47 (code identical to 04a4519). Worktree `/Volumes/ExternalData/exp/bitbm25-wp`. W = its `.superpowers/sdd/2026-12-14-write-path/`.

## H1: chain reads grow capacity on every page (Codex R1)
`pg/src/page/chain.rs:251–252,264–269,301–308,315–320,333–340`; `pg/src/page/manifest.rs:242–248`.
`grow` compares `need` with `words.len()`, not with the capacity, so it doubles the capacity on every page. Take a corrupt reference that declares 1 GiB: after ten valid pages it has reserved 1 GiB, before it reaches the bad link. The allocation can abort the backend before the corrupt link is reported.
- Fix: grow only when the capacity is exhausted. Keep the exact reservation G5 introduced, and keep K_READ's charge truthful.
- RED: a test whose reference declares far more than its valid pages hold, with a bad link after a few pages. It must assert that the capacity reserved before the error stays within the pages actually read, plus the existing slack. The `merge_tests.rs:190–205` test passes with the defect, so strengthen it or add a new test.

## H2: grouping loses the examination limit (Codex R2 = Sonnet Minor 1)
`pg/src/merge.rs:592–611,731–733,791–820,980–984`.
Setup: cap 4 MiB, cold start, three newest 2.5 MiB segments in separate partition ranges, and two eligible 1 MiB segments behind them in a fourth range. Grouping spends 7.5 MiB of its 8 MiB allowance and can't examine the older pair. Lines 813–815 record misses but leave `limit` unset, and 980–984 clear the misses and return `admitted: None, limit: None`. Task 10 would then report no_run where the plan requires deferred_planning.
- Fix: an examination-limit stop during grouping must set `limit` and keep its misses, as the unpartitioned path does.
- RED: that exact partitioned scenario, asserting the deferred outcome and that the misses are kept.

## H3: repeated REINDEX of one index grows planner state without bound (Codex N4)
`pg/src/merge.rs:507–516,875–879`; `pg/src/view.rs:525–550`.
A plain REINDEX keeps the index's OID but changes its relfilenode. Pruning compares only the current locator, so old mappings stay in SEGMENTS, and PLANNER keeps their keys because those mappings still exist. A backend that keeps planning one index across repeated REINDEXes accumulates mappings and headers.
- Fix: when an index's locator changes, its mappings and planner entries from the old locator are released.
- RED: one OID, several REINDEXes, a plan after each. Assert that the backend's mappings and planner entries stay bounded, and are equal to those of a single generation. The existing test uses nine distinct OIDs.

## H4: concurrent A/B runs can measure the wrong commit (Codex R3)
`bench/engine_ab/ab.sh:39–46,63–81,84–96`.
Two runs that share `AB_DIR` and a side name share the extracted tree, the marker, the build log and the binary. A run can compile the other run's commit, pass both freshness checks, and label it as its own.
- Fix: each run extracts and builds in a directory private to the run (for example `$AB_DIR/<label>-<pid>/NAME`), and records the commit it extracted beside the binary it measures. Keeping each side's target directory warm across runs is fine, as long as the source tree and binary a run measures can't be replaced by another run. A per-side lock held from extraction to copy is acceptable too.
- RED: a script test that starts two runs on one AB_DIR with different commits for the same side name. It shows the mislabel before the fix and correct labels after. Keep it cheap: a stub build is fine if the harness lets you inject one. If it doesn't, give the harness a test mode.
- Note: the W0 build bisect runs ab.sh right now from its own worktree (`piece-wp-build`) with its own AB_DIR. Don't touch that worktree or its AB_DIR.

## Run rules
- The same as fix round 2. RED logs go to `W/t9-fr3-red-*.log` and GREEN logs to `W/t9-fr3-green-*.log`.
- One CHECK18 and one CHECK17 on the final committed tree:
  - `cd pg && BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18`
  - CHECK17 is the same with PGPORT=29717 and `17`, and without BITBM25_PREV_INSTALL.
- Engine `cargo test` and merge_memory with `oracle,fail_reservation,negative_control`.
- Warnings equal to fr2's.
- Everything runs under the build lock: `/usr/bin/lockf -k W/build.lock <cmd>`, with redirects inside.
- These fixes are off W0's path. If one touches code W0 runs (chain reads do run under W0's VACUUM), add a pg A/B of the affected statement, built fresh on both sides, under bench.lock.
- Commit on piece-wp. Never push.
- Append a "## Fix round 3" section to `W/task-9-report.md`, with H1–H4, commits, RED and GREEN log paths, and the suites. Put rulings in `W/progress.md` as "Task 9: Ruling (fr3): ...".
- Report in under 200 words.
