# piece-ci fix round 1: CI can't pass on a suite that didn't run

Goal: every pg_bitbm25 test suite runs on GitHub Actions for each pull request and each push to main, and CI fails when any suite is absent, empty or skipped.

The original brief is `/Volumes/ExternalData/repos/open-search-bench/research/fts/briefs/ci-brief.md`. The first agent's report is summarised below. The review is `/Volumes/ExternalData/esd-logs/ci-codex-review.md`: NOT ALIGNED, with 1 Critical, 4 Important and 2 Minor findings. Read the brief and the review in full. Base: piece-ci at ae432a2. Worktree `/Volumes/ExternalData/exp/bitbm25-ci`. Draft PR 11 (piece-ci into main).

Prior report, in short:
- Run 50299080980 at 807d39b passed the engine, pg17 and pg18 jobs: 494 cargo tests; 695/697 pgrx tests; 10 isolation specs; 581 TAP assertions in 29 files.
- ae432a2 raises the check.sh step timeout to 60 minutes, because pg18 took 43.
- Warnings stay non-fatal: x86-64 shows two warnings the aarch64 Mac doesn't (`src/scan.rs:456`, `src/seg.rs:313`).

## Fix all seven

1. **Critical: a suite that ran nothing fails the job.** Before the suites run, assert that the Postgres under test was configured with `--enable-injection-points` and `--enable-tap-tests` (read `pg_config --configure`). After they run, assert from their output that each one ran at least one test:
   - pgrx: "test result: ok. N passed" with N > 0;
   - isolation: at least one spec, and the spec count equals the number of `specs/*.spec` files;
   - TAP: "Files=N" with N equal to the number of `t/*.pl` files.

   Put the checks in `pg/check.sh`, so a local run gets them too, and keep the workflow's step trusting its exit status. Prove each check fails when its suite is empty: a script in the branch, run locally, that points each check at an empty input and expects a failure.
2. **Concurrency.** Pull requests cancel superseded runs. Pushes to main never cancel each other: use a group per commit for pushes.
3. **Cache.** Cache only the Postgres installation and the pgrx config, never data directories, PID files or logs. Bump the cache key.
4. **Postgres minor version.** Pin the exact minor versions in the workflow: 17.12 and 18.7, the ones this laptop tests (`/Volumes/ExternalData/XDG/pgrx-wp/17.12`, `18.7`). Put each in its cache key, and have each job print the version it tested. If cargo-pgrx 0.20.1 can't download a pinned minor, build Postgres from the release tarball with the configure flags, install it to a prefix, and point `cargo pgrx init --pgNN=<prefix>/bin/pg_config` at it. That also covers the `make install` of injection_points, isolation and perl that the workflow does today. Fetch the tarball from ftp.postgresql.org and verify its published SHA-256.
5. **Failure logs.** The upload on failure must contain the Postgres server logs and the regression and TAP output. Copy them into a visible staging directory, and use `if-no-files-found: warn`.
6. **README** (re-graded to Important: adopters read the README as the evidence). Say what CI doesn't run:
   - the Lead comparisons, which need `LEAD_PORT`;
   - the release-only test in `tests/covering_memory.rs:72`.

   Use `(cd pg && ./check.sh 18)` as the local example.
7. **Supply chain** (re-graded to Important: OpenSSF Scorecard and enterprise scanners flag it).
   - Pin every action to a reviewed commit SHA, with its version in a comment. Resolve SHAs with `gh api repos/<owner>/<action>/git/ref/tags/<tag>`.
   - Set `persist-credentials: false` on checkout.
   - Move off the Node 20 deprecation if a pinned release on Node 24 exists.

## Checks

- Locally, under the build lock, run `cd pg && PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18` once on the final check.sh, plus the empty-suite script. Both runs must pass, with the counts printed.
- On GitHub: push piece-ci (fast-forward only) and watch with one `gh run watch <id> -i 120 --exit-status`. A green run on the final commit must show engine, pg17 and pg18 passing, the printed Postgres versions, and the discovery counts. Stop after 6 red iterations and report.
- Then prove the guard on GitHub once. Push a commit that makes one suite empty, for example by renaming `pg/specs` in the workflow's checkout step. Watch it fail on the discovery check, then push its revert. Both commits stay in history; never force-push.

## Rules

- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never rebase, amend, squash or force-push. Push piece-ci only.
- Every cargo or check.sh command runs under `/usr/bin/lockf -k /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock <cmd>`, with redirects inside. Other agents share the lock.
- Write rulings in `.superpowers/sdd/ci/progress.md` as `ci-fr1: Ruling: <what> — <why> — <cost if wrong>`.
- Watch CI with one `gh run watch` at a time. The API rate limit is shared with other sessions.
