# Landing the analyzer and highlighting fixes: how the merge was resolved

"landing" is 11c0cfd9 (main, the write path, the VACUUM redesign and the upgrade rule). "fixes" is
66395373 (piece-fixes). They part at 09b7d472. Each entry says what each side wanted, what was kept, and
why. "Chose" marks a place where one side's text or code went in instead of both.

## Conflicts git reported

- **bench/engine_ab/ab.sh.** Both sides gave each run its own directory and refused a side whose build
  resolved a version that its commit's Cargo.lock doesn't pin. fixes also builds a side with its vendored
  rust-stemmers, holds one lock around the whole run, names base and head on each median line, and keeps
  the end of a refused build's log. landing also sets each side's `CARGO_TARGET_DIR`, writes the full
  commit id beside the binary and names the side from there, and keeps each side's whole build output.
  Kept fixes' script with landing's three points in it. Chose fixes' run ids (from `mktemp`) over
  landing's (time and pid), and its median lines. The build outputs end in `.txt`, since fixes' tests
  take every `ab-LABEL-*.log` for a run's log.
- **src/lib.rs, exports.** Both lists: `MergeSearch`, `RunMember` and `Tried`, and `Budget`,
  `Downstream`, `table_heap` and `FieldHighlighter`.
- **src/oracle.rs.** landing added the hook that writes a merged row under another id, and fixes the
  count of conversions and the heap bounds its tests read. Both thread-locals and all the functions are in.
- **pg/src/mutations.rs, the inventory.** Every name of both sides.
- **pg/src/page/manifest.rs.** landing: `check_runs` gives the free pages, and `read_manifest_with` reads
  the manifest for the inserter's planning with stops. fixes: a chain read under a metapage read in
  recovery is replay's reuse (40001), not corruption. Kept both. `read_manifest_with`, which fixes never
  saw, follows fixes' rule too, since `Meta::read_in_recovery` says that every chain read does. An
  inserter's metapage read is never in recovery, so nothing changes there today.
- **pg/src/verify.rs, two places.** landing: another segment or exclusion format is `reindex-required`,
  before any checksum. fixes: `verify` is split into `verify_captured`, under a metapage already read, and
  a chain that doesn't read on a standby is 40001. Kept both: the format check is in `verify_captured`,
  right after the manifest.
- **pg/t/020_replica.pl.** landing changed `paused` to return the session and a mark, and `reuse_pages` to
  take that mark, and added the inserter merge's cases. fixes added a case for `verify` on a standby.
  Kept both. The new case stands before landing's, where fixes had it, and passes the mark. As it was
  written it would have taken the mark for the session.
- **pg/README.md, five places.**
  - Scores, counts, `verify`: landing's text, which main had corrected, with fixes' statement that a
    `GROUP BY` can have any number of keys and which expressions they can be.
  - Functions: landing's `more_like_this`, fixes' `facet`, landing's counters. "computes the same
    buckets" is "can compute", as the planner can decline.
  - Several indexes in one query: chose landing's text, which says the same and more (which plans stop
    early, the error when the matcher is off, row-level security), with fixes' example of a tree that no
    streamed form takes.
  - The full metapage: chose landing's text, which describes its new VACUUM. What is untested: chose
    fixes' text, since t/058 tests temporary tables.
  - What is planned next: chose landing's line, from which the first landing merge took out cost
    calibration. It is done (`pg/src/scan/cost.rs`).

## Conflicts git did not report

- **pg/build.rs.** landing's build ID must change whenever a file compiled into the library changes. It
  watched the engine's sources and both lock files. fixes compiles a crate from `vendor/`, whose sources
  no lock file tells of, so two different libraries could have shared an ID. It watches `vendor/` now.
- **bench/engine_ab/test_ab.sh** (landing's test of the script above). It copies `bench/ab_lib.sh` into its
  repository, asks for the lock scope that lets its two runs overlap (under the new default the second
  waits for the first, and the test would have tested nothing), and finds logs by the new names.
- **pg/docs/errors/merge-memory-budget.md** (fixes'). It said that VACUUM skips a merge that needs too much
  memory. It now says what landing's VACUUM does, and the inserter's merge.
- **docs/operations.md** (landing's). `verify` on a standby and its 40001; planning, `index_info` and
  `prewarm` among what meets replay's reuse; `bitbm25.highlight_memory_limit` under memory and settings;
  temporary tables are no longer listed as untested.
- **pg/docs/errors/replica-page-reused.md, pg/docs/functions/verify.md**: the same rule for `verify`,
  planning, `index_info` and `prewarm`, and that a standby can't tell a reused page from a damaged one.
- **pg/docs/errors/index-settings-conflict.md**: `positions` and `position_gaps` count for a highlight.
- **pg/docs/upgrading.md, docs/versioning.md, docs/recipes.md**: the highlight limit, which only a superuser
  sets, and what a highlight can refuse after an upgrade.
- **CHANGELOG.md** had no entry for this branch. Added: the limit and its error, binding, `highlight_ansi`,
  40001 on a standby, `Highlighter`'s bound, Chinese conversion and rayon, and the Greek stemmer.
- **CONTRIBUTING.md**: the A/B scripts and their tests, `vendor/`, and where its licence is.

## Looked at and left alone

- **The update script.** fixes adds one setting, which comes with the library, and one SQL function, in
  test builds only. A comparison of every `#[pg_extern]` signature between 09b7d472, 66395373 and the
  merge shows no other change, so `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql` is whole. The version stays 0.1.1.
- **`engine_schema_bytes`.** It charges each field and column, and says that what the parsed analyzers hold
  is not in it. fixes adds no field to `Analyzer`, `Filters` or `Pattern`: its regular expression's search
  state is behind the `Arc` that landing's jsonb paths share, and its dictionaries are per backend. The
  charge uses `size_of::<FieldSpec>()`, so it follows any change of size.
- **landing's readers of the metapage.** Each calls `read_meta`, which carries the recovery state now.
  `aminsert` alone reads it with `read_meta_writing`. landing's append repairs a short file with
  `read_meta`, but only when the file is short, so an ordinary insert still checks no recovery state.
  VACUUM's reads keep the primary's report (`stamp_mismatch_error`), since VACUUM can't run in recovery.
- **pg/check.sh, pg/src/cache.rs and d9775302** (the lib test binary links with no Postgres): landing's,
  whole. fixes didn't change these files, and adds no plain `#[test]` in the extension.
- **Error ids.** Every page in `pg/docs/errors/` has one row in its README, one line in `llms.txt` and one
  entry in `ERROR_PAGES`.
- A comparison line by line of what each side added against the merge shows no other line missing than
  those named above.

## What ran here, on the merge of 66395373

- `cargo check --all-targets` of the engine with `oracle fail_reservation negative_control measure`: passes,
  no warning.
- pg/test-check.sh (20 cases) and pg/test-check-target.sh (16 cases): pass.
- bench/engine_ab/test_ab.sh, bench/ab_tests/patched.sh, and the engine's part of labels, isolation, lock,
  diag and exit in bench/ab_tests, all with their stand-in cargo: pass.
- `perl -c` of t/007 and t/020. No conflict marker is left, and every relative link in the changed docs
  resolves.

Not run, since the build slot was taken: `cargo check` of the engine with the packaged tokenizers, and any
compile of the extension. No test of the engine or the extension ran. They go to another machine.

## The first landing's speed fixes (3bbdc3c7), merged into 796530a4 and edbd5fb5

git reported no conflict. Read for hidden ones:
- The query's kept segment list (`view::SegmentList`) is in `open_captured`, where fixes had split `open_parts`: its capture comes from the metapage read, as fixes' rule for a standby has it. A warm query on a standby reads no manifest page, so it can't meet replay's reuse there.
- `open_held` opens through `open`, so it takes the kept list too, and reads the pending parts' cache without changing it, as before.
- No name that the first landing removed (`flush_wal`, `WalFlushed`, `DirSync`, `unlisted_now`) is left.

`cargo check` passes for the extension on 18 and 17, plain, with `pg_test injection_points` and with `measure`, and for the engine with its four test features. No test has run on this merge. The first landing gets a few more commits, merged after this one.

## The first landing's final commit (9df016a8), merged after 3bbdc3c7

No conflict. `cargo check` passes again for the extension on 18 and 17, plain, with
`pg_test injection_points` and with `measure`, and for the engine with its four test features. No test
has run on this merge yet.
