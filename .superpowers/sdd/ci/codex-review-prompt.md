You are reviewing branch piece-ci of pg_bitbm25 (a BM25 engine in Rust plus a Postgres extension built with pgrx 0.20.1). The repository is public on GitHub. The working directory is that branch's worktree. Review `git diff main..ae432a2` and `git log main..ae432a2`.

Goal of the branch: every pg_bitbm25 test suite runs on GitHub Actions for each pull request and each push to main, and passes. The suites are the engine's `cargo test` (plus `tests/merge_memory.rs` with features oracle,fail_reservation,negative_control when present), and for Postgres 17 and 18 the pgrx tests, the isolation tests and the TAP tests that `pg/check.sh` runs. The run at 807d39b passed all three jobs; ae432a2 only raises a timeout.

Check:
1. Coverage. Does CI run every suite that `pg/check.sh` runs locally, with the same features and the same Postgres build options (injection points, TAP)? Could a suite be skipped silently while the job reports success (a step that exits 0 when nothing ran, a `|| true`, a skipped step that should fail, a missing file treated as success)?
2. `pg/check.sh` portability changes. Do they change what runs locally for the existing invocations (`PGRX_HOME=... PGPORT=... BITBM25_PREV_INSTALL=... ./check.sh 18`, and `./check.sh 17`)? Could a default path silently point at the wrong Postgres or the wrong previous install?
3. Security for a public repository. Workflow permissions (least privilege), `pull_request` vs `pull_request_target`, untrusted input in `run:` lines, cache poisoning between fork PRs and main, actions pinned by version or SHA, secrets exposure.
4. Reliability. Caches keyed so a stale pgrx Postgres or toolchain can't be reused after a version change. Timeouts. Log upload on failure.
5. The README badge and Tests paragraph: accurate?

Grade each finding by its effect: Critical (CI passes while tests fail or don't run, or a security hole), Important (a real defect to fix before merge), Minor (polish). Give file:line for each. End with one line: ALIGNED or NOT ALIGNED, and counts per grade.
