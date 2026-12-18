# piece-fixes fix round 1: Codex's Critical and Important findings, then F6

Goal: no known crash, false corruption report or wrong result in pg_bitbm25. That includes the ones the first pass of fixes introduced. Nothing measured gets slower.

The review is `/Volumes/ExternalData/esd-logs/fixes-codex-review.md`. It covers 09b7d47..36812b9 and is NOT ALIGNED, with 4 Critical, 6 Important and 5 Minor findings. It includes SQL reproductions. Read it in full first. Base: piece-fixes at 576fec2. Worktree `/Volumes/ExternalData/exp/bitbm25-fixes`. Ledger `.superpowers/sdd/fixes/progress.md`; logs in `.superpowers/sdd/fixes/logs/`.

Each fix starts with a test that reproduces the finding and fails for the right reason. Commit it failing, then commit the fix. Use Codex's reproduction as the test's input where it gives one, and widen it to the class of inputs the finding names. A test that passes before the fix is a finding about the test.

## Order (by effect)

1. **C1, crash.** F3's expression match accepts `bitbm25_keyword_ops`, and `field_options` reads its 4-byte options as a `FieldRaw`, which is SIGBUS. Restrict column and expression candidates to searchable text opclasses before reading field options, as `pg/src/descriptor.rs:329` does. The test runs the crash SQL as a TAP or pgrx test and asserts the base result (`<b>running</b> fast`) and that the backend survives.
2. **C2, wrong result.** F1's availability check drops correlated outer references that are available at the call, so `apple pie` highlights as `apple <b>pie</b>`. Tell a reference moved across query levels (the F1 shape) from a correlated reference available at the call. Add execution tests for both, plus the `GROUP BY` and outer `LEFT JOIN` shapes Codex used, and the variant that raised `highlight-no-query`. Keep F1's original RED test passing.
3. **C3, wrong result.** With both a jsonb key and an expression key on the same sub-field in one index, the highlighter takes the first key, while the scan prefers the exact expression match (`pg/src/scan/pred.rs:382–385`). Make the highlighter apply the scan's precedence, sharing the code if you can. Test both key orders: each highlights `<b>running</b> fast` for `run`.
4. **I1, false corruption report.** After promotion, the manifest read (`pg/src/page/manifest.rs:248,251`) and the descriptor cache-miss read (`pg/src/descriptor.rs:918`) still pass `false` for `began_in_recovery`. Pass the captured flag through both. Write the test at the level that can reach those paths. If a TAP test with promotion mid-verify is the only way, use injection points as the existing B1 test does.
5. **I3, error on valid input** (pre-existing). `highlight_ansi` fails with "byte range starts at 4 but ends at 2" when a mark ends inside a whitespace run its break consumed. Codex's SQL reproduces it, and so do n-grams. Test both.
6. **I2, cancellation.** `merge_touching` rebuilds a frequency map per touching mark, which is quadratic on adjacent distinct regex tokens, and it runs before the first interrupt check. ANSI rendering needs only merged ranges: merge them in one pass and check interrupts in it. Tests:
   - Codex's case of 8,000 adjacent five-digit tokens, `MATCHES .*`, with wrapping: cancelled within a bound, say 200 ms with a 50 ms timeout.
   - A timing test on adjacent marks.
7. **C4 = F6.** Follow `f6-brief.md` in full (the controller's ruling): fallible growing allocations that fail as ERROR 53200, the per-token memory rework, and no `tokens` where nothing cuts fragments. Codex adds that short, frequent tokens use more memory per byte than the 1 MiB English sample. Add such a document to the ceiling test, so the ceiling holds across distributions.
8. **I4, I5, I6: A/B harness integrity.** These numbers back the "no compromises in performance" claim, so they must be right.
   - I4: each run of `bench/analysis_ab/ab.sh` and `bench/pg_ab/ab.sh` gets a unique directory for sources, packages and clusters, and stops only the servers it started.
   - I5: each analysis A/B side builds against its commit's `Cargo.lock`. Branch piece-wp-build commit 8faf1e5 does this for `bench/engine_ab`; take its approach. Each side prints its resolved versions.
   - I6: emit labelled counter records and reject missing, duplicate or invalid readings.
   - Test each with a script that fails today: two concurrent runs, a lockfile mismatch, a multi-row statement.

## Minors (don't fix; the controller ledgers them)

M1–M5 go to the ledger as `fixes-fr1: minor (deferred): ...`. One exception: correct the ledger's own claim that M4 names. The raw medians were +0.101% and −0.102%, so say that and not "within ±0.1%".

## Checks

- Engine: `cargo test`, and `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`.
- CHECK18: `cd pg && BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18`
- CHECK17: the same with `PGPORT=29717`, `17`, and BITBM25_PREV_INSTALL unset.
- Run them on the final commit, with no source newer than the logs. Warnings must match the baseline (`warnings.sh`).
- A/Bs by instruction count, two runs each, head against 36812b9, with the fixed harnesses:
  - highlight (pg_ab) and analysis: no row slower than +0.1%;
  - engine build and merge: ±0.1%.
- Measure the highlight binding cost Codex says the A/B doesn't cover: a pg_ab statement that plans and runs one highlight per row on an index with several keys.

## Rules

- Commit on piece-fixes; don't push. Never rebase, amend, squash or force. Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Every cargo, check.sh or build command runs under `/usr/bin/lockf -k /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock <cmd>`, with redirects inside.
- Logs are `fr1-<item>-red.log` and `fr1-<item>-green.log`. Rulings go in progress.md as `fixes-fr1: Ruling: <what> — <why> — <cost if wrong>`. Report under `## Fix round 1` in progress.md.
- Postgres: test ports 33717/33718 and pgrx-wp 29717/29718. Leave :5432, :28900, :28818 and 29317/29318 alone. Stop every cluster you start.
