# F6: a highlight's memory fails cleanly and shrinks

Goal: a highlight on a large document can't abort the backend, and it uses less memory than today without getting slower.

Base: piece-fixes at the ledger commit after 36812b9. Worktree `/Volumes/ExternalData/exp/bitbm25-fixes`. Ledger `.superpowers/sdd/fixes/progress.md`; logs in `.superpowers/sdd/fixes/logs/`.

## The controller's ruling on the proposal (progress.md, "Ruling (F6 ...)")

The model is Postgres's own `ts_headline`. Its memory also grows with the document and has no `work_mem` cap. It allocates through palloc, so running out of memory raises `ERROR: out of memory` (53200) and the backend lives. Ours allocates on the Rust heap with infallible growth. When an allocation fails, the backend aborts and the postmaster restarts every connection. Postgres's own docs recommend `vm.overcommit_memory=2` on Linux, and under it an allocation can fail like that.

- Build option (3): highlight calls that don't cut fragments don't build `Highlights::tokens`.
- Build the local rework the proposal costed: term ids instead of a heap string per token, u32 token indices, and a fresh `tokens` buffer instead of reusing the 48-byte-per-token one. Keep only the parts that don't slow the highlight A/B.
- Make every allocation that grows with the document fallible. Use `try_reserve`/`try_reserve_exact` sized from what is known, as `src/prepared.rs` does for merges. A failure returns an error that the extension raises as 53200 through `crate::diag::out_of_memory`, naming the highlight and the bytes, as `pg/src/merge.rs:1072` does.
- Don't build option (2). Refusing past a `work_mem` multiple turns today's successful highlights into errors, which `ts_headline` never does.
- Don't build option (1), the windowed matcher. It is a new design. Add one line to the ledger: `F6: follow-up (T8): windowed highlight matcher, heap O(window)`.

## Tests, each RED first

1. Lower the ceiling in `highlight_heap_per_document_byte` (tests/memory.rs) to the figure your change reaches, with the same slack the test uses today. Commit it failing, then make it pass.
2. A reservation that fails partway through a highlight returns an out-of-memory error, not a panic or abort. Extend the existing `fail_reservation` hook (`src/analyzed.rs:520–580`, `oracle::fail_reservation`) with highlight sites, so the engine test fails at each growing reservation in turn.
3. A pgrx or TAP test, whichever the hook can reach: a highlight whose reservation fails raises SQLSTATE 53200 and the session keeps working (the next statement succeeds).
4. Highlights, snippets and `highlight_ansi` output stay byte-identical. Run the existing highlight tests unchanged. If any expected output changes, stop and write a ruling.

## Checks

- Engine: `cargo test`, and `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`.
- CHECK18 and CHECK17 as in the fixes brief, on the final commit, with no source newer than the logs.
- A/B by instruction count, two runs each, head against 36812b9:
  - `bench/pg_ab` highlight: no row slower than +0.1%.
  - `bench/analysis_ab`: within ±0.1%.
  - Report the measured heap peak before and after.

## Rules

- Commit on piece-fixes; don't push. Never rebase, amend, squash or force. Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Every cargo, check.sh or build command runs under `/usr/bin/lockf -k /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock <cmd>`, with redirects inside.
- Write logs as `f6-red-*.log` and `f6-green-*.log`. Write rulings in progress.md as `F6: Ruling: <what> — <why> — <cost if wrong>`.
