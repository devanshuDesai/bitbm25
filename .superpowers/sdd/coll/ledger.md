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
