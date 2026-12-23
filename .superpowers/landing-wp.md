# Landing the write path: how the merges were resolved

`main` was 6901bd8. Merge 1 brings 236d0a0 (the write path), merge 2 brings 9677943 (the build
check for upgrades). "main" and "branch" below name the two sides of the merge in question. Each
entry says what each side wanted, what was kept, and why. "Chose" marks a place where one side's
text or code went in instead of both.

## Merge 1: conflicts git reported

- **pg/src/cache.rs, `ensure`.** main: a segment of another format is `reindex-required` before
  anything of it is read (6b2e100's sibling fixes, 62878fb). Branch: `ensure` takes the capture's
  `blocks` and recovery state and a `Build` mode, and became `ensure_built`. Kept both: the check is
  the first line of `ensure_built`, which every path that opens or builds a cache file goes through.
- **pg/src/cache.rs, `build`.** main: pages whose CRC is wrong, and a copy that fails the engine's
  own checks (InvalidData), raise `index-corrupted`; an OS error stays `io-error` (fa08450, 312ad4a).
  Branch: rewrote the function (exclusive temporary file, wait events, `pg_fsync`, link into place,
  the mapping kept) and moved it below, with the old `io-error` for a bad CRC. Kept the branch's
  function with main's two corruption reports in it. Chose the branch's `Temp`, `create_temp` and
  `rename_into`, and its removal of `seed` and `copy_in`: `Draft` replaces them.
- **pg/src/testing.rs, `publish`.** main: takes the bytes and the segment format, for its format and
  content tests. Branch: made it `pub(crate)`. Kept both.
- **pg/src/verify.rs.** main: every format check comes before any checksum. Branch: the pending list
  is read after the descriptor, under the capture, each analyzed section checked. Kept both: segment
  formats, then the descriptor (which refuses another encoding or analysis version), then the pending
  list, then the segments. main's comment named `read_pending`, which no longer runs first, so it now
  names `read_descriptor`.
- **pg/src/view.rs, two places.** main: one function, `require_current_format`, says an index is old.
  Branch: new openers for maintenance, and `open_entries` takes a `Capture`. Kept both; the branch's
  copy of the format check in `open_entries` became a call of main's function.
- **src/seg.rs, `to_file_held` and `finish_file_checked`.** main: the output's temporary file is made
  with `create_new`, never opened over, and removed if the build fails (e2fccbb). Branch: files count
  against scratch limits (`Held`), sections are written under a stop, allocations are fallible. Kept
  both. The output file is opened by the caller with `create_new` and then counted; the spill file is
  in a directory the call just made, so `scratch_file` still opens it by name. Two small differences
  from main: the file is owned by `Created` before its first write, so a refusal while the header's
  place is written leaves no file either, and its path is no longer cloned, so the merge makes no
  allocation its estimate doesn't know.
- **pg/check.sh.** main: the suites reach only the server pgrx started. Branch: TAP files run four at
  a time. Kept both on the one command line. The link check merged by itself, after main's refusals.
- **pg/README.md, eight places.** Functions, options, limits: both texts. Cache files: the branch's
  rules (who writes, who waits, durability) with main's statement of what opening a file checks, and
  what VACUUM and merges check added. Chose main's "follow the WAL rules of Postgres's own indexes"
  over the branch's "WAL-logged with Generic WAL and full page images", which main had corrected.
  Inserts: main's "flushes it when the lock is free", then the branch's rule for waits. VACUUM: the
  branch's order and parts, with main's "and the merge options". Chose the branch's description of
  `enable_pending_reuse`, since its code replaced what main described. Parallel scans: the branch's
  parts and range, with main's cases (0, `score` options, a matcher), each checked in
  `scan/exec/parallel.rs`.
- **pg/docs/agent-skill/SKILL.md.** main's text, with the branch's `merge_on_insert`, and
  `pending_analyzed`, which the branch had left out.
- **pg/docs/errors/README.md, pg/docs/llms.txt.** Every row of both. For ids in both, main's text.
- **pg/docs/errors/metapage-full.md.** Both fixes: look for running writers; VACUUM frees dead
  writers' claims before it claims pages; what to do when VACUUM itself is refused.
- **pg/docs/functions/index_info.md.** main's sentence on `unplaced_rows`. Chose the branch's rule for
  row-level security over main's: the branch also hides the ranges' row counts (1ae6522).

## Merge 1: conflicts git did not report

- **pg/src/testing.rs, `test_replace_exclusion_format`** (main) called `ensure` and
  `ReplaceExclusions` with their old arguments. It now passes the capture's `blocks` and an
  `ExclusionUpdate`, and checks that the swap was not refused.
- **docs/operations.md** (main's) described the old write path. Changed: who writes, builds and waits
  for a cache file; how files are synced; that a damaged file is replaced, not deleted first; the
  checksums VACUUM and merges check, and the `cache-file-mismatch` lines; what the stamp holds; what a
  restart keeps under `fsync = off` and for unlogged indexes; the three wait events (it said there were
  none); the new counters and metapage keys; what row-level security hides; VACUUM's order and its
  merges in parts; merges on insert; pending rows in parallel scans; the third 40001 message.
- **docs/versioning.md** said every manifest is at 0.1.0 and that no update script exists. It now names
  0.1.1, the script and what a 0.1.0 build does with an analyzed pending row, and lists the two new
  options as needing no rebuild.
- **CHANGELOG.md** had no entry for the branch. Added under Unreleased, and corrected the entries on
  cache files, VACUUM and the switches.
- **CONTRIBUTING.md**: check.sh's link check and its four TAP files at a time, the merge memory tests,
  and the cases that need `BITBM25_PREV_INSTALL`.
- **Version numbers.** The branch raised `pg/Cargo.toml` to 0.1.1 alone. `META.json`, the Debian and
  RPM definitions, the Homebrew URL and the README's install table said 0.1.0, so a package would have
  carried another version than the extension in it. All say 0.1.1 now. The engine stays at 0.1.0.
- **pg/README.md, other sentences**: `target_segment_count` and `partition_by` bind an inserter's merge
  as they bind VACUUM's; a rewrite that doesn't fit is skipped, but "as any merge" is no longer true;
  `index_info` hides the ranges' row counts too.
- **pg/test-check-target.sh** now also checks that check.sh passes `-j4` unless `PROVE_FLAGS` is set,
  and that on macOS the link check is cargo's first call, with an empty `RUSTFLAGS`.
- **pg/specs/flush.spec** and its expected file are gone, as the branch intends (8f366b2).
- Looked at and left alone: the inserter's planning takes a segment of another format for one with no
  cache file and leaves it unmerged, which claims no damage and raises nothing.

## Merge 2: the conflict git reported

- **pg/docs/errors/README.md.** The branch added a row for `restart-required` beside a row main had
  reworded. Kept the new row and main's text.

## Merge 2: conflicts git did not report

- **pg/check.sh.** The branch stops the server before it starts it, and main reads the port after the
  start. Both are in, in that order. `cargo pgrx stop` does nothing when the server isn't running or
  has no data directory, as on CI. pg/test-check-target.sh checks the order.
- **docs/versioning.md** (main's) told people to reconnect sessions after an upgrade. It now says to
  restart, as pg/docs/upgrading.md does, that no script goes back, and which minor releases of Postgres
  to use.
- **docs/operations.md**: an upgrade section that points to pg/docs/upgrading.md, `restart-required` among
  the alerts, and the build check's lock among the wait events.
- **CHANGELOG.md, CONTRIBUTING.md**: the build check, the restart in check.sh, and the cases of
  pg/t/059_upgrade.pl that skip themselves.
- **pg/README.md.** Chose pg/docs/upgrading.md's way back (drop the extension and build the indexes again,
  which t/059 runs) over the older sentence that told people to VACUUM and downgrade, which no script
  supports.

## Merge 3: da1b7a8

One test case in pg/t/057_verified_maintenance.pl, ledger notes and a timing script. No conflict, and
no product code.

## Merge 4: 560da49 (VACUUM looks for merges within a fixed allowance)

- **pg/src/cache.rs, `build`** (the one conflict). The branch split it into `copy_out`, which both
  `build` and the new `map_or_build` use. main's corruption reports sat in the part that was split:
  the CRC report is in `copy_out` now, and the engine's own checks in `build`, as before.
- **pg/src/cache.rs, `map_or_build`** (not reported by git). A new way to a segment's cache file, so it
  begins with main's `require_current_format`, as `ensure_built` does.

## Merge 5: 666c943 (a prepared merge's walk and postings order)

No conflict.

## Merges 6 and 7: 4d0a3c0 and 06a86e24 (the redesign's ledger, and the round after its reviews)

No conflict. docs/operations.md and CHANGELOG.md said that VACUUM leaves out only what doesn't fit; they
now say, as pg/README.md does, that it limits the work it spends looking and can leave a merge that fits.

## Merge 8: 3e213709 (the merge walk's and the encoder's changes after their reviews)

One conflict, in the write path's ledger, where both branches had added a block at the end. Both are kept,
the redesign's first.

## After the first full suites on 86d63aa

Two tests failed on 17 and 18, neither for a fault in the code; tests only changed.

- **pg/specs/count_stale.spec** expected VACUUM to keep a flushed segment whose rows were all dead. VACUUM
  drops such a segment now. The count was right and ran again, as it should. The permutation keeps that
  case with its new state, and a new one, whose flushed segment has a live half, keeps the case it was for.
- **vacuum_admits_each_claim** needs an output past one claim's 64 pages; its two segments were too small.

## What ran here

On merge 1: `cargo check` of the engine (plain, and all targets with the test features), of the
extension on 18 (plain, and with `pg_test injection_points`), and the engine's 225 lib tests, all
passing. pg/test-check.sh and pg/test-check-target.sh pass on merges 1 and 2, and the new cases of the
latter fail on main's check.sh. The pgrx tests, the specs, the TAP files, Postgres 17 and the other
feature sets were left to the full suites on another machine.
