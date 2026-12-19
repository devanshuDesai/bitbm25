# SDD ledger: collection never deletes a file it did not create (review finding C4)

Branch piece-collection from origin/main 918b23c. Worktree /Volumes/ExternalData/exp/bitbm25-coll.
Goal: `Collection::open` must never remove a file it did not create.
Bug: the host-file check runs only when both LOCK and MANIFEST are absent, so LOCK + a foreign `0.seg`
and no MANIFEST opens as an empty collection and `remove_unreferenced` deletes `0.seg`.

## Playbook (Bug fix), steps verbatim
1. Reproduce it yourself on the matching surface via the driver skill. -> the RED test below is the repro (library API is the surface).
2. Binary-search the cause. -> skip: the cause is read off the code (collection.rs:91 guards the check with `!LOCK && !MANIFEST`; line 122 treats a missing MANIFEST as empty; line 125 cleans up) and the RED test confirms the mechanism.
3. Plan the fix. If it crosses a function boundary, `architect` first. Delegate implementation to a subagent. -> skip delegation: I am the delegate; no interface or signature changes (open's signature and error kinds keep their shape). Plan in Rulings.
4. Verify on the same surface. -> the RED tests turn GREEN; full `cargo test`.
5. Stage the commits so the failing repro lands before the fix in git history. -> RED commit, then GREEN commit.
6. Run **Opening a PR**. -> skip: the controller pushes and opens PRs.

## Environment
- target/ seeded by APFS clone of /Volumes/ExternalData/exp/bitbm25-ci/target (no download).
- TMPDIR for tests: /Volumes/ExternalData/exp/bitbm25-coll/target/tmp (keeps test files off the system disk).
- Every cargo command under `/usr/bin/lockf -k /Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock`.

## Rulings
- R1 Identity: a valid MANIFEST is the only proof that a directory is a collection's. LOCK proves nothing
  (it is an flock'd file a host may also have, or an operator may remove as stale). `open` runs the
  host-file check whenever MANIFEST is missing, whatever else exists, and refuses (InvalidData) rather
  than deletes. `remove_unreferenced` is reached only after a MANIFEST parsed.
- R2 Order, against the brief's "MANIFEST before LOCK": the empty MANIFEST is written after LOCK is
  taken. `replace_file` renames over an existing MANIFEST (src/lib.rs:181-196), so an opener writing it
  without the lock can replace a MANIFEST that the lock holder committed after the opener looked; the
  next open would then delete those committed segments as unreferenced. Under the lock, no other
  collection can commit between the look and the write. The host-file check still runs before LOCK is
  created, so a refused directory gains no file (the existing test asserts no LOCK appears).
- R3 The empty MANIFEST is written by the commit's own writer (`write_manifest`, replace_file: tmp,
  fsync, rename, fsync dir), so it is durable before `open` returns.
- R4 Older-version directories: one with LOCK, no MANIFEST and leftover `<n>.seg`/`<n>.del`/`.tmp`
  files is refused with an error naming one file; nothing is removed or created. Such a directory never
  committed (no MANIFEST), so its leftovers hold no committed rows; the operator removes them or uses a
  new directory. One with LOCK and no such files opens and becomes a collection (gets its MANIFEST).
- R5 The brief's second scenario (opened, never committed, then a host adds collection-named files): with
  this version an opened directory has a MANIFEST from its first open, so it is a collection's directory
  and such files are taken as its leftovers, as in any committed collection. From an older version
  (LOCK only) the directory is refused (R4).
- R6 Known narrow refusals, no deletion: a crash inside the very first open, after LOCK and before the
  MANIFEST rename, leaves MANIFEST.tmp and no MANIFEST; the next open refuses naming MANIFEST.tmp. A second
  opener racing the first open of a fresh directory can see that MANIFEST.tmp and be refused with
  InvalidData instead of collection-locked. Left as is: both refuse, neither deletes.

## Evidence
- RED at 918b23c + tests (red.log): `cargo test --lib collection::` -> 7 passed; 3 failed.
  - a_directory_without_a_manifest_is_refused_whatever_else_it_holds: panicked "refused" (open returned Ok on LOCK + 0.seg + 1.del + 2.seg.tmp, no MANIFEST: the C4 bug).
  - a_fresh_directory_is_a_collection_from_its_first_open: "a MANIFEST from the first open: [\"LOCK\"]".
  - a_crash_before_the_first_commit_keeps_the_directory_a_collection: "lock_survives false: ... holds 0.seg, a name a collection writes, but is not one (index-corrupt)" (base keys identity on LOCK: it refuses its own directory once LOCK is gone, the mirror image of C4).
  - the 7 existing collection tests pass.
- GREEN (green.log): `cargo test --lib collection::` -> 10 passed; 0 failed; no warnings.
- Full engine suite at ed90792 (full.log): `cargo test` exit 0, 497 passed, 0 failed, 1 ignored
  (merge_peak_is_bounded: release only, as on base). Lib unit tests 206 passed.
- Python: skip, the repo has no Python test suite or offline test command (no tests/*.py, no pytest
  config; pyproject only builds with maturin). The binding calls `Collection::open(path)`, whose
  signature is unchanged.
- Logs (red/green/full) stay untracked: `.superpowers/sdd` is not git-ignored in this repo, only the
  ledger is committed.

## Docs that should now say otherwise
- README.md:329-331 says a directory "that was never a collection but holds such a name is refused".
  Now: a collection writes its MANIFEST on its first open; a directory without a MANIFEST that holds
  `<n>.seg`, `<n>.del`, `MANIFEST.tmp` or their `.tmp` forms is refused whatever else it holds, LOCK
  included, and left untouched; in a directory with a MANIFEST those names are the collection's and
  unused ones are removed, so only use a directory that belongs to the collection.
- piece-docs CHANGELOG.md:229-230: same correction; add that a directory an older version opened and
  never committed, with leftover segment files, is now refused (remove the files to open it).
- Do not apply the review's C4 "corrected text" ("the initial name-conflict check runs only when
  neither LOCK nor MANIFEST exists"): it describes the old code.

## Round 2 (coll-r2): review findings C3 and C4 of /Volumes/ExternalData/esd-logs/docs-recheck2.md

Playbook steps as in round 1: the RED tests are the repro (library API); causes read off the code; I am the delegate; no push.

- coll-r2: Ruling: C3 holds at 70c501e — collection.rs:306-316 `names()` keeps `is_file()` entries only, so the no-MANIFEST check (:93-94) never sees a link or directory; lib.rs:184 `File::create(path.tmp)` follows a link and truncates its target; collection.rs:321-328 drops every remove and read_dir error — cost if wrong: none, each is shown by a RED test.
- coll-r2: Ruling: C4 holds at 70c501e — lib.rs:190-197 renames, then syncs the directory; collection.rs:207-209 sets the snapshot only after `write_manifest(..)?`, so a failed sync returns Err with the new MANIFEST on disk and the old snapshot live — cost if wrong: none, the RED test shows queries (1, 0) against a disk holding (0, 1).
- coll-r2: Ruling: only a regular file named MANIFEST (symlink_metadata) proves a collection; without one, an entry of any kind with a reserved name refuses the open, a link named MANIFEST included — a link can point at another collection's MANIFEST, whose names this directory's cleanup would trust — cost if wrong: someone who links MANIFEST on purpose is refused and must copy the file.
- coll-r2: Ruling: `replace_file` creates `path.tmp` with create_new (O_EXCL: no link, dangling or not, is followed; nothing is truncated) and removes only the tmp it created, when it fails before the rename. Leftover regular temporaries are removed only by open's cleanup, after the MANIFEST parsed and was synced: that is the brief's "removed only when a regular file next to a valid MANIFEST", without a second removal path in commit — cost if wrong: a regular MANIFEST.tmp that open could not remove fails every commit, naming it, until someone removes it.
- coll-r2: Ruling: a new `<n>.seg`/`<n>.del` takes the next number that no entry of any kind has (`new_file`), so a rename never replaces a link, directory or leftover; MANIFEST's names are fixed, so a foreign MANIFEST.tmp fails the commit with nothing changed — the existing test that blocks `2.seg.tmp` with a directory still sees its commit fail (only the final name is skipped) — cost if wrong: skipped file numbers.
- coll-r2: Ruling: cleanup stays best effort and removes only regular files with reserved names; failures are ignored — an unremoved file is unreferenced, no new file takes its name, and a stuck temporary fails a commit by name, so a failure costs disk space or a loud commit error, never a wrong result; there is no logger in the engine to report it to — cost if wrong: disk held until a later open removes it.
- coll-r2: Ruling: after a rename whose directory sync fails (Postgres: an fsync failure leaves the state unknown, do not carry on) the commit clears its staged rows and pending deletes, sets the snapshot to the published MANIFEST, removes nothing (a crash may bring back the previous MANIFEST and its files), and returns stable id `commit-durability-unknown`; `add` and `commit` then return the same id until a reopen. `delete` keeps its infallible signature: what it queues can never be committed — cost if wrong: a caller that ignores the error and keeps the handle sees every later write refused.
- coll-r2: Ruling: open syncs the MANIFEST's directory before removing unreferenced files, and fails without removing anything if the sync fails — after an unsynced commit, reopen's cleanup would otherwise delete files the previous MANIFEST names before the new one is durable (Postgres syncs its data directory at startup after a crash for the same reason) — cost if wrong: one directory fsync per open. Limit: if the kernel already dropped the earlier write-back error (Linux "fsyncgate"), a later sync can succeed without the rename being durable; no userspace check can tell.
- coll-r2: Ruling: `Index::save` shares `replace_file`, so it now fails with AlreadyExists, naming `path.tmp`, when that exists (a crash can leave one), instead of truncating it — cost if wrong: a user removes a crash leftover before saving again.
- coll-r2: Ruling: `commit-durability-unknown` is mapped in pg/src/diag.rs ENGINE_IDS as internal, beside collection-locked (the extension keeps no Collection); pg's id-scan test was not run here (needs pgrx and Postgres) — cost if wrong: pg_test fails on an unmapped id.
- coll-r2: Ruling: left as is, outside the collection: seg.rs:2641 `Assembler::to_file` creates `<path>.tmp` with File::create when `build_batched` merges into a caller's path (lib.rs merge_to); the base has the same behaviour; the collection's merges write inside a fresh TempDir — cost if wrong: a link at a build_batched output's `.tmp` name is followed.

### coll-r2 evidence
- RED a5e0d86 (red2.log): `cargo test --lib collection::` -> 10 passed; 6 failed, each for the predicted reason:
  - entry kinds: "0.seg: refused" (a link named 0.seg, no MANIFEST, opened);
  - link at MANIFEST.tmp: target now "bitbm25-collection 2\nnext_id 2\nnext_file 3\n2.seg -\n", not "a host's file";
  - taken names: 1.seg, a link, became a segment file;
  - sync fails: queries (alpha, beta) = (1, 0), disk MANIFEST holds (0, 1);
  - rename fails: MANIFEST and snapshot already stayed on the base; MANIFEST.tmp was left behind (under create_new it would fail every retry);
  - open sync: the open succeeded without syncing and removed 7.seg.
- GREEN 22cb6be (green2.log): `cargo test --lib collection::` -> 16 passed; 0 failed; no warnings.
- Full engine suite at 22cb6be (full2.log): `cargo test` exit 0, 503 passed, 0 failed, 1 ignored (merge_peak_is_bounded: release only, as on base); no warnings.
- Not run: pg suite (pgrx); Python (no offline test suite, as in round 1).

### What the README should now say
- Opening: a directory is a collection's only if it holds a regular file named MANIFEST. Without one, open refuses (nothing created or removed) if any entry, of any kind (file, symbolic link or directory), is named `<n>.seg`, `<n>.del`, `MANIFEST` or one of these with `.tmp`; otherwise its first open writes an empty MANIFEST. With a valid MANIFEST, open syncs the directory, then tries to remove the regular files with those names that the MANIFEST does not name; links and directories are left alone, as is a file it cannot remove. New files never replace an existing entry.
- Failed commit: a commit that fails before its MANIFEST rename leaves the previous MANIFEST and snapshot and keeps its adds and deletes for the next commit. If the rename succeeds and the directory sync fails, commit returns `commit-durability-unknown`: the new rows are visible and a reopen reads them, but they may not survive a crash; add and commit are refused until the collection is reopened. `Ok` means durable.

- collection-r3: Ruling: `Assembler::to_file` creates `<path>.tmp` with create_new (refuses a file or link there, with save's message) and removes it if the build fails before the rename (a `Created` guard), so a failed build does not block the next. Left as is: `to_file`'s spill `post` file and `merge_column`'s section files (src/column.rs:2186), both inside a TempDir the engine just made; pg's own `File::create` in pg/src/build.rs and cache.rs (unique names in pg's own directories, not the engine). RED 4a72844 (red3.log): build over an existing tmp returned Ok. GREEN e2fccbb (green3.log). Close: `cargo test --release` all ok (full3.log); CHECK18 PASS, 581 tests (check18-r3.log).
- collection-r3 CI fix: Linux CI run 50437868135 failed a_build_in_batches_is_the_build_in_one ("temporary segments are removed after a failure too", left 1): round 3's a_build_never_writes_through_a_file_it_did_not_create runs build_batched in the same process at the same time, and the older test counts every .bitbm25-build-<pid>- directory. The two tests now take a shared test-only lock (BATCHED). Both tests ten times at --test-threads 8: 10/10 ok (race-fix.log); cargo test --release 505 passed, 0 failed (full3b.log). The race did not reproduce locally before the fix; the CI failure is the RED.
