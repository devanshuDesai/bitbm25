# Brief: piece-fixes fix round 2

## Goal

pg_bitbm25 must ship with no silent failures, no way for one query to take the server down, and no performance regression. Fix round 1 (36812b9..98eb1cb) closed the crash, the reported correlated-query cases and the ANSI panic. A Codex re-check of it returned NOT ALIGNED: 2 Critical, 4 Important, 3 Minor. Close all nine.

## Inputs

- The re-check: `/Volumes/ExternalData/esd-logs/fixes-recheck.md` (findings 1–9, its closure table and performance notes). The first review it follows: `/Volumes/ExternalData/esd-logs/fixes-codex-review.md`.
- Fix round 1's brief, ledger and logs: `.superpowers/sdd/fixes/fr1-brief.md`, the `## Fix round 1` section of `.superpowers/sdd/fixes/progress.md`, `.superpowers/sdd/fixes/logs/`. Its rulings stand unless a finding below shows one wrong; say so in a new ruling when it does.

## What to do

Verify each finding against the code before fixing it; a finding you judge wrong gets a ruling with file:line evidence instead of a fix. Each fix is RED then GREEN: a test that fails on 98eb1cb for the finding's reason, then the fix.

1. **Finding 1, one binding rule.** One resolver that searches eligible text keys before eligible JSONB keys, used by scan targeting, planner settings, join binding, costing and highlighting, so the scan and the highlighter cannot pick different analyzers. Execute (not only decide) the three-key example from the re-check and the duplicate-column example, in both key orders, on PG17 and PG18.
2. **Finding 2, no backend abort from a large highlight.** Fallible reservations alone cannot protect the server: on Linux with overcommit a large allocation succeeds and the OOM killer ends the backend later, and any infallible allocation the reservations miss still aborts. Follow the project's convention for memory, which is Postgres's: a budget checked before the work starts, refusing with an ERROR. Concretely:
   - Derive a proven upper bound on a highlight call's heap from its inputs (document bytes, query terms and phrases; the analyzer's worst case, such as one-letter tokens) covering every path the re-check lists (span matching, phrase and span marking, stacked phrases, highlight_info's JSON, bound snippets, analysis buffers). Test it with adversarial inputs that measure the real peak against the bound.
   - Refuse a call whose bound exceeds a budget with an ERROR before allocating, naming the setting. Add the setting as a GUC. Its default must not refuse documents highlighted today: work_mem's 4 MB default would refuse documents of a few hundred KB, so a dedicated setting with a generous default is expected (Postgres's own ceiling for one allocation, MaxAllocSize, is 1 GB: a reasonable precedent). Rule on the name and default and record why.
   - Fix the refusal path: preserve the first error, stop the analysis on refusal and release partial storage; the engine's out-of-memory error must not allocate to report itself.
   - Keep round 1's fallible reservations; extend them only where the bound alone leaves a gap.
3. **Finding 3, standby readers.** Capture recovery state before reading the metapage on every standby-capable read path (planner costing, index_info, prewarm, and any other caller of read_manifest that passes `false`), and pass it through manifest, descriptor and segment reads. Extend the promotion-state tests to planning and inspection.
4. **Finding 4, linear engine merge.** Make the engine's touching-mark merge linear for distinct parts too (no sort of the accumulated list per mark), with an interrupt callback. Add the distinct-parts timing case and a cancellation test.
5. **Finding 5, PG18 grouped control.** Resolve a grouped outer document through its owning query's grouping expressions, keep rejecting the unavailable `a.bio`, and execute the control on both versions requiring the same highlighted result.
6. **Finding 6, A/B isolation.** Close the contamination the re-check describes, with a test that two concurrent runs cannot affect each other's measurements.
7. **Findings 7–9.** Fix ANSI wrapping width; compare Postgres A/B results with a framed format, round by round; and make the analysis and highlight A/Bs compare a digest of the actual output outside the timed section, adding the workloads the re-check names as missing.
8. **Measure.** Re-run the A/Bs against 36812b9 (the base before round 1) and against 98eb1cb, two runs each, including the new workloads. No path slower than +0.1% against 36812b9; the budget check must cost under that on every highlight case.
9. **Close checks** on your final commit, not an earlier one: engine `cargo test`, merge_memory with `--features oracle,fail_reservation,negative_control -- --test-threads=1`, the warnings matrix, CHECK18 and CHECK17 (commands as in fr1-brief.md). If you change only bench/ after the checks, rerun them anyway; round 1's skipped rerun is not a precedent.

## Rules

As in fr1-brief.md's Rules section, with these changes: logs are `fr2-<item>-red.log` and `fr2-<item>-green.log`; rulings are `fixes-fr2: Ruling: <what> — <why> — <cost if wrong>`; report under `## Fix round 2` in progress.md. Also:
- Every commit must compile (`cargo check` on it before committing).
- Another agent builds on piece-wp under the same build lock; benchmark rounds take the bench lock (`mkdir /Volumes/ExternalData/bench.lock` plus `owner.txt`; release with `/bin/rm owner.txt; rmdir`). Pause while `/Volumes/ExternalData/quiet.lock` exists. Start nothing new with under 8 GB free on `/`.
- Toolchain rustc 1.100.0 first in PATH (`/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin`); `BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"`.
- Use /bin/rm, /bin/mv, /bin/cp, /bin/ls; python for parsing. Stop only processes you started. No downloads or installs.
- The repository is public: no personal details, no TIN benchmark numbers.

## Report

The `## Fix round 2` ledger section with one line per finding (RED and GREEN logs, commits), the GUC ruling, the A/B tables, and the close-check results, committed with `git add -f`. Then hand back a summary of under 300 words.
