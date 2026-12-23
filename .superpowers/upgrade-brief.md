# Item D: the upgrade rule, with a check that fails loudly

Goal: an upgrade of pg_bitbm25 can never leave two builds of its code writing the same index. The documented procedure is: install the new files, restart Postgres, then `ALTER EXTENSION pg_bitbm25 UPDATE` in each database. If someone skips the restart, the new build refuses to write any bitbm25 index, with an error that says to restart Postgres to finish the upgrade. It must never guess and go ahead. The owner chose this on 2026-12-21, over live upgrades.

## Why
- pg_bitbm25 is not in `shared_preload_libraries`, and a backend loads the library once at first use. After an install without a restart, backends that loaded the old build keep running it, and new backends load the new one.
- Codex found two races between an old and a new build writing one index (/Volumes/ExternalData/esd-logs/write-path-t10-codex-full.md, findings C1 and I1; also "Pre-existing issues", the W0 bullet):
  - C1: an old VACUUM publishes rows a new inserter already merged. The rows are then listed twice until REINDEX.
  - I1: an old allocator and a new one lose blocks between them.
  Codex's fix for both: "enforce an offline library replacement", meaning no new writer runs while any old writer can. Read both findings in full.
- Competitors: ParadeDB, Citus and VectorChord require a restart. TimescaleDB loads versioned .so files through a loader.

## The design to build (refine it, but record any change as a ruling)
1. **A build ID.** Each compiled library carries an ID. Two different binaries must never share one; same code and flags under two IDs is acceptable, since that only errs toward refusing. A build.rs-generated 128-bit value is one way.
2. **A registry for the postmaster's lifetime.** Use Postgres 17+'s DSM registry (`GetNamedDSMSegment`). It needs no `shared_preload_libraries`, and pg_bitbm25 supports only 17 and 18. Each backend that loads the library records its build ID there, with its ProcNumber and PID, and removes the record when it exits (a before_shmem_exit callback). Check whether a recorded backend is still alive against the proc array, so a backend that crashed doesn't block forever.
3. **The rule.** Before its first index write, a backend checks whether any live backend of another build is recorded. If none is, it caches "compatible" for the rest of its life. This is exact: once a new file is installed, every later load reads the new file, so the set of old-build backends can only shrink. If one is, it refuses with a new SQLSTATE and an error code (for example `restart-required`), naming the other build and saying to restart Postgres, or to end the connections that loaded the older build. It checks again at its next write, so turnover alone ends the refusal.
4. **What counts as a write:** ambuild, ambuildempty, aminsert (and the flush and merges under it), ambulkdelete and amvacuumcleanup, and any SQL function that changes an index, such as prewarm if it writes. Reads stay allowed: segment and record formats are versioned and already refuse what they can't read. Say so in the docs.
5. **Builds before this one carry no ID**, such as W0 on main. A new build can't see them. Don't add a guess, such as comparing the .so file's time with the postmaster's start: it would refuse a first install made without a restart. Instead, document that an upgrade from a build without the check needs a restart. Keep or tighten the existing WARNING in the update script (pg/sql/pg_bitbm25--0.1.0--0.1.1.sql) so it states that rule.

## Constraints
- **Performance.** The steady-state cost on aminsert and the other writes is one branch on a cached per-backend flag, with no shared-memory access after the first successful check. The query path gets no change at all. Show both with the diff, and report the first check's cost (one DSM attach and a scan of a small table) once per backend.
- **Files.**
  - Write-path fix 6 is running in /Volumes/ExternalData/exp/bitbm25-wp on piece-wp. It edits vacuum.rs, merge.rs, merge_tests.rs, src/prepared.rs, src/lib.rs, src/oracle.rs, tests/merge_memory.rs, t/057 and the README's VACUUM paragraphs. Don't edit any of those.
  - Put the check in am.rs's entry points, which call into vacuum.rs, and in a new module.
  - Put the procedure in a new pg/docs/upgrading.md, with an errors page at pg/docs/errors/<code>.md in the style of the others and its row in pg/docs/errors/README.md. In the README, replace the "Upgrading from the release before merge_on_insert" paragraph (~line 481) with a short pointer to upgrading.md, and change nothing else there.
- **Where.**
  - Worktree /Volumes/ExternalData/exp/bitbm25-upgrade, branch piece-wp-upgrade (from piece-wp at 27dda1c; exp folder bitbm25-upgrade). Commit there, staging files by explicit path only. Don't push; the controller pushes and later merges this into piece-wp.
  - Keep a ledger at .superpowers/upgrade-progress.md: one line per step, plus a `Ruling:` line per deviation saying what you decided, why, and what it costs if wrong. Commit the ledger and this brief on their own at the end, as the write path does with its progress.md.
- **Builds and tests.** Same environment and rules as /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/t10-fix5-brief.md and t10-fix4-brief.md ("Constraints"):
  - every cargo, pgrx, check.sh and TAP command under `/usr/bin/lockf -k /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock`, with redirects inside;
  - the same toolchain and env vars; CHECK18 with PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp on 29718, and CHECK17 on 29717;
  - two other agents share that lock and machine: wait for the lock and never break it;
  - at most one helper that runs code; no downloads, installs or benchmarks; nothing new with under 8 GB free on `/`;
  - test first, with RED and GREEN recorded;
  - commits end with "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"; no personal emails or home paths in commits;
  - no rebase, amend or force; use /bin/rm, /bin/mv, /bin/cp, /bin/ls.
  - This worktree has its own target directory, so the first build is cold. The pgrx-wp servers were restarted at 17:45 today after the earlier ones lost disk access; check.sh starts them when needed.
- **The two-build test must not swap files in the shared pgrx-wp install**, which other agents' check.sh runs use. Give the test a private copy of the install (for example under this exp folder), or a library path of its own.

## Done means
- **Tests, each watched failing first:**
  - In the regular suite: a TAP test where session 1 loads build A and stays open, then build B loads in session 2. B's insert, CREATE INDEX and VACUUM each fail with the new error while A's insert still works. After session 1 closes, B's insert works. After a restart, B works. Simulate build B with a test-build override of the build ID if a second binary is too slow for the regular suite.
  - Also once: the same with two real binaries (two builds that differ only in their build ID), swapped in the private install. Record its log.
  - A test that a crashed old-build backend, killed with SIGKILL and followed by Postgres's crash restart, doesn't leave B refusing.
- **A full close** on the committed tree: engine cargo test, merge_memory, warnings equal to the write path's Task 10 close (see t10-fix5-close.sh in the write-path workspace and copy it), the link check, CHECK18 and CHECK17, with no tracked changes at the end.
- `git diff 27dda1c..HEAD` shows the query path untouched, and only the cached-flag branch added on the write entry points.
- **Report:** the commits; RED and GREEN per test; the close's results; the first-check cost; your rulings; and which gates must rerun.
