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

## F6: the landing must be no slower than main

Measured on another machine (Zen 4, a million rows, release builds): the landing lost 2 to 7 us on warm
counts, 0.04 to 0.11 ms on a phrase count, and 7 ms on an INSERT that flushes, 8 on a VACUUM that writes
two segments. Part B is the disk syncs, part A the segment list, part C the phrase count.

### Part B: the disk syncs

- **No directory sync after a flush, a merge or a query's build of a file.** The bytes are synced before
  the rename, so a lost entry is an absent file, which the first query builds again. main never synced
  directories. CREATE INDEX and REINDEX keep one, at their end (`cache::sync_index_dir`): a lost entry there
  costs a copy of the whole index. `DirSync`, `sync_list` and the ordering they needed are gone, and
  `Installed` has one way to say the segments were published.
- (This point and the next three were replaced on the same day: see "B2 and B6" below.) **The WAL flush
  waits for the chain ids alone.** `flush_wal` takes the LSN of the metapage update that
  took them (`IdsTaken`, which only `page::meta` makes), not this backend's last record. A flush that finds
  it passed returns at once. `XLogFlush` still writes everything inserted so far when it does flush, so a
  publisher that isn't passed waits for one sync, as before.
- **One update takes all the ids of a publication** (`new_chain_ids`): a `partition_by` flush's ranges, and a
  build's segments, which had flushed WAL once for each segment under the structure lock. A build asks once
  now, before the lock. An id that ends up unused costs nothing: a gap in a 64-bit counter.
- **VACUUM's merges still take one id each**, so a VACUUM asks for one WAL flush for each segment it writes.
  They run one after another, each published before the next is planned, so ids taken together would have to
  be kept in the merger for merges that may never run. Its pending flush runs in another callback. The gain
  is one sync for each merge after the first, in a VACUUM that has several. Not worth the state.
- **VACUUM asked for a WAL flush when it dropped segments with no row left.** It writes no file then and
  takes no id. It no longer asks.
- **A merge's scratch file was made durable** (the engine's `finish_file`: a sync of the whole output, then
  of its directory), and so were the merges inside CREATE INDEX, which go through the same
  `Merge::write_to`. `finish_scratch_file` renames and syncs nothing. `finish_durable_file` is for a path of
  the caller's, and `merge_to` is its one caller (a segment built in batches straight to a file).
  `Collection` never used it: its merges go through `Merge::write_to` into `replace_file`, which syncs.
- **pg/t/047** compared the flushed LSN with every page of the index. That holds no more, and needn't: a
  segment's own pages may be flushed later. The WAL flush is counted in `cache_file_sync_requests`, what it
  covers is in `wal_flush_covers_the_chain_ids_alone`, and t/047 (c) crashes a merge as well as a flush and
  checks that the orphan's chain id isn't handed out again. (d) is new: a crash that loses a file's entry, or
  the whole directory.

### Part A: the segment list a query keeps

`view::open_parts` walked, decoded and checked the whole manifest for every query (20,376 instructions
against main's 4,249, `check_runs` 15,283 of them), then pruned the backend's slots (3,613).

- **A backend keeps the segments it last read for a query** (`view::SegmentList`), one list for an index,
  with the locator, incarnation and generation they were read at. `manifest::swap_then` is the only place
  that points the metapage at a manifest, and it raises the generation in the same update, so the pair names
  one manifest. The kept entries hold no pages, neither the free and retired runs nor their own.
- **Only queries take it.** VACUUM (`open_for_maintenance`), every swap, an inserter's planning, `verify`,
  `index_info` and `segment_count` read the pages, and `check_runs` runs at each of those reads, unchanged.
- **Pruning goes with the reading.** Only another manifest or incarnation makes a slot obsolete.
- **It goes with the slots**: `prune_slots_at` (which a VACUUM's merge calls before it charges anything),
  the planning's `prune_slots_with`, `forget` and `make_obsolete` drop it. So neither charge needs a term.
- **The sweep** gets the entries and builds their paths once a minute, not at every query.
- **A manifest page damaged after a backend read it** is seen at that backend's next read of it, as with a
  mapped cache file. The comment says so. No page of the docs promised otherwise.
- Not changed: the planner's own count of segments (`cost::segments`, `estimate`) reads the manifest when
  its cache for a generation is empty, as on main.

### Part C: the phrase count

- `pos_bits_between` is `#[inline(always)]` again (outside `prof`).
- The same thing elsewhere: a script listed every function of the engine's read path (seg, bits, column,
  query, scan, value, exclusion, pred, lib) that had one or two call sites at 6901bd8 and has more here.
  None but `pos_bits_between` is on a posting's or a row's path of a query:
  - `Value::decode_ref` (1 to 3): a wrapper of one line over `decode_at`, which is never inlined.
  - `FieldData::extent` (2 to 4): a row's extent, a binary search; it had two callers already.
  - `Index::groups_upto` (2 to 3): once for a term looked up.
  - `has_nulls`, `terms_count`, `section_count`, `encoder`, `tuning_text`, `parts`, `cuts`, `impure`: once for
    a merge or a segment.
  - `varint_len`, `bound_byte`, `Packer::resume`, `assemble`: the write path.
- `HeapVisibility::new` (+1,057 instructions): its source, `read_vm`'s and everything after them in
  count.rs are byte for byte main's. So it is the compiler's layout of the same code, or another number of
  heap or map blocks in the two clusters. Left alone.

### B2 and B6: no WAL flush, and one file for a transaction that flushes often

Counted on a release build of Postgres 18.7 on this Mac (fdatasync, a private server): with the flush to the
chain ids alone (60beb11f), an INSERT of 100,000 rows with 6 flushes still waited for 7 WAL syncs, its
commit's among them, and INSERTs of 20,000 rows with one flush for 1 or 2. The WAL writer passes an id in
time only by chance. So the flush had to go, not shrink.

- **No publisher flushes WAL.** `flush_wal`, `IdsTaken`, `new_chain_ids` and the counters of 60beb11f are
  gone. What the flush prevented is excluded at the path: `cache::install` clears each segment's cache path
  under the structure lock just before the swap, and syncs the directory only if something was there. The
  whole argument, and what is left, is a dated note in d3.md ("Crash points").
- **`Publishable`**: `Delta::AddSegments` and `ReplaceSegments` take only what `install` returns, with a
  draft or without one. The tests' own swaps use `unchecked`, which release builds don't have.
- **The sweep** leaves a file whose chain id is at or past `next_chain_id`. A stray stays on disk until the
  index takes its id.
- **An unlink that fails, or the sync after a stray, raises `io-error`** before the swap. The directory's
  sync no longer takes a directory it can't open for synced.
- **A mapping is refused when its length or row count isn't the entry's**, as damage: one comparison for each
  mapping. The engine has `Segment::rows` for it.
- **The stamp's wipe is synced** before the new stamp is written (`restamp`).
- **B6: a flush writes its files only as the first of its top-level transaction**, over all indexes, by the
  backend's local transaction id. A flush that fails doesn't count as the first.
- **`merge_on_insert` is an exception to B6, which the brief didn't have.** Such an index gets its files from
  every flush. The merge at the end of the statement maps its inputs' files and builds none, so without them
  a bulk INSERT that flushes several times would merge nothing. The option is off by default, and main has
  no such merge.

### The INSERT that doesn't flush

- `In::count`'s error is out of line (`#[cold]`) and its check inlined into `decode` again.
- `append` writes a raw record in one pass, bounded by the record's limit. Only a row that is refused is
  measured, for the message. A row that has to be analyzed to know its positions, and still stays raw, is
  encoded twice, where it was measured once and encoded once.
- A varint goes into a `BoundedBuf` a byte at a time, which is a store where it was a call to copy.
- Not measured here: 1,000 instructions in 570,000 (the kernel's share counted) are within this Mac's noise.

### After the review of 3265cebe

- **The sweep unlinks and syncs under the structure lock** (`remove_unlisted`). My rule on `next_chain_id`
  missed that a merge takes its id before that lock. The rule stays beside the sync, and d3.md's correction
  says what each is for.
- **A damaged file's removal is synced** (`remove_damaged`, and `build` after a rename over one). With no hard
  links `link_into` renames without asking what was there; that needs no sync, because a file damaged past
  its header reaches a build only through `remove_damaged`.
- **A VACUUM's flushes always write their files** (`flush_all`). Only an inserter's follow B6
  (`maybe_flush`), and only an inserter's flush counts as a transaction's first.
- **`clear` raises only where something is there and can't be removed, or nobody can tell.** A missing
  directory, before the unlink or at the sync after it, is a clear path.
- The tests' helpers no longer pretend that a VACUUM's flush begins a transaction. Two fixtures still say it
  of an INSERT that stands for its own.

### After the release timings of 3bbdc3c7

Both sums held, but four lines were slower than main: the first search after VACUUM (3.162 to 3.503 ms), the
99th percentile of single INSERTs (44 to 52 us, 43 to 48 us) and 80,000 of them (2280 to 2342 ms).
Counted on Fedora, the INSERTs' share is the appends that open a page, one in 42 with its rows: 42.4 us on
main and 49.7 here, 17,664 and 19,574 instructions more, in `check_runs`. The others are level (23.5 and
23.6 us, +0.27% instructions).

- **The sweep syncs only for a stray.** What a VACUUM retired is named in the manifest the sweep has just
  read (`Retired.cache`), and such an id is spent. d3.md has the argument.
- **An append keeps the free list it last read** (`alloc::FreeList`), by locator, incarnation and generation,
  and takes from it the lowest page that no claim in the metapage holds. It read, decoded and checked the
  whole manifest under the metapage's exclusive lock for each new page. main reads it too.
  - *Can it hand out a page in use?* A page taken from the list stays listed as free while the generation
    stands. What says it is taken is its in-flight record, written in the same metapage update that hands it
    out, whoever does (`claim`, `link_once`). A record leaves the metapage only in `take_done`, inside a
    swap, which raises the generation in that update; `release` and `hold_for_pending` only move pages to
    another owner. The append reads the records and the generation under the one exclusive lock. So the list
    less the records is what reading the manifest again gives. A crash ends every backend with its list, and
    the metapage's records are WAL-logged with the generation. REINDEX changes the locator, TRUNCATE the
    locator or the incarnation.
  - *Checks.* `check_runs` runs whenever the pages are read. The in-flight runs, which are the metapage's
    own, are checked at every new page (`check_claims`, a part of `check_runs`): a damaged one could end
    before it starts, and the search would go round for ever under the exclusive lock. The page taken is
    checked against the metapage as it is now: inside `blocks`, and neither the head nor the tail of the
    pending list. Not checked again at every page: that no two claims hold one page.
  - *Only the append.* Claims, swaps and the tests' own allocation read the pages.
  - *Memory.* The list goes where the segment list goes (`view::drop_list`), so an inserter's merge has
    dropped it before it estimates anything.
  - A test that rewrites a manifest without raising the generation has to call `view::forget`.
- **An append copies the metapage's claims only when it takes a free page.** `check_endpoints` and
  `check_tail` take the endpoints and `blocks`. The endpoints are checked once, before anything is decided
  from them, instead of twice.
- **From the review's second look:** the sweep notes whole directories while it reads the catalogue, then
  removes them all and syncs once, where nothing can raise (a sync for each would cost a query 1,000 syncs
  after a table of 1,000 partitions is dropped); a raw row whose texts and values pass 256 kB is measured
  before it is copied; io-error.md; a comment.
- **`specs/insert_merge.spec`** loads its segments in one transaction and turned `merge_on_insert` on
  afterwards. Since B6 only the first of them had a cache file. The fixture prewarms now, and the README
  says what a user sees.
