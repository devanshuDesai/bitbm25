# Two fixes after the landings

## 1. The horizon of a retired page is read before the swap that retires it is published

**The fault is real.** `t/003_recycle.pl` parks a VACUUM's first swap at `bitbm25-swap-before-meta`, lets three
transactions take ids, and starts a reader. The reader finds the old pages through the old metapage and parks
before one of them. VACUUM publishes and recycles, an insert takes the pages, and the reader fails with
`index-corrupted` on a primary. It happens to a segment that VACUUM's merge replaces and to the pending list's
pages that VACUUM's flush retires. Only VACUUM's swaps are exposed: a snapshot skips a VACUUM's transaction id
(`PROC_IN_VACUUM`). Any other swap's transaction, an inserter's flush included, has its id before the horizon is
read, so a snapshot taken while the swap is open has an `xmin` below that horizon (read from the code, not
tested).

**No reader takes wrong bytes silently.** `Walk::read` checks each page's kind, chain id and ordinal under the lock
it reads the page with. Chain ids are never reused in an index, and a chain is written once. So a page is
either the chain's own bytes or an error. A pending page has no chain id, only a 32-bit ordinal, so 2^32 pages
(32 TB) would have to be appended during one read. A cache file half built from reused pages is removed as the
error unwinds, and its CRC is checked before it is put in place.

**Design: the metapage carries the id, read under its exclusive lock.** This is what nbtree and GiST do: the id
is read while the lock that unlinks the page is held.

- The metapage gets one optional u64 after its last field, `retired_at`. The swap reads
  `ReadNextFullTransactionId()` inside the metapage update that publishes it. A reader of the old metapage held
  the share lock before that, so its `xmin` is at most this id.
- The manifest is written before the id is known, so it records the entries that this swap retires with
  `u64::MAX`: "the metapage has my id". The next swap, under the structure lock, gives them that id and writes it
  as today.
- **Format.** Layout 2 stays, with no REINDEX. 0.1.0 and main stop reading at the metapage's last field and take
  `u64::MAX` as never removable, so an old build would leak those pages but not damage them. An index without
  the field has horizons that can't be trusted: the first swap gives all its entries the id read then.
- **Room.** 8 bytes, once. A swap's own claim gives back at least as much, and 512 bytes are reserved.
- **When pages come free.** As today, later only by the ids taken while the swap was prepared. After an upgrade,
  one VACUUM later, once.
- **Crash.** The id and the manifest pointer are one WAL record: both are there or neither.
- **Standby.** Nothing new to replay. With `hot_standby_feedback` on, the unprotected window shrinks from the
  swap's preparation to the moment between reading the id and inserting the record, as in nbtree. Such a
  reader gets `replica-page-reused` (40001), as every reader does with feedback off.
- **Readers' cost.** One 8-byte read a metapage decode. It doesn't show: `bench/pg_ab/ab.sh`, each statement 1,000
  times (5,000 for the insert) in a loop, three loops a round, 9 rounds, d21e1916 against 061e7fb9, in
  instructions: a warm count -0.04%, EXPLAIN of a count -0.05%, EXPLAIN of a search +0.07%, a one-row INSERT
  +0.03%. Rounds of one side differ by as much.

**Not chosen: a later swap stamps the entries.** It needs no metapage field and closes the standby's last window.
But pages come free a swap later, and `Recycle` must publish a manifest only to stamp the last one, which
retires another: every VACUUM of an idle index would write a manifest for ever. Also not chosen: writing the
manifest again whenever ids moved on, which might never end on a busy server.

**Who reads a manifest, and what holds its pages.** The argument needs every reader to hold a snapshot that it
took before it read the metapage. Checked in the code, reader by reader:

| Reader | What holds the pages |
|---|---|
| Scan (index, custom, count, aggregate), its rescans | The query's snapshot, registered until the executor ends. A view kept across rescans opened all its parts under it. |
| Cursor | The portal's snapshot, until it is closed. A held cursor's rows are stored at commit. |
| Planning, EXPLAIN | The planner runs only under an active snapshot. Execution reads the metapage again under its own. |
| Parallel worker | It takes the leader's entries. The leader's snapshot is restored into it, with its `xmin`, and the leader keeps its own. |
| SQL functions: `prewarm`, `index_info`, `segment_count`, `verify`, `highlight` and the rest | The calling statement's snapshot. A fast-path call sets one too. |
| Kept segment list (`SegmentList`) | It is used only when the metapage that this statement just read names the same generation, so its chains are that metapage's. |
| Kept mappings, exclusions, pending parts | They are files or memory, not index pages. |
| Cache sweep | It reads the manifest under the structure lock, which every swap needs. |
| Allocation (`free_now`, `free_page`) | It reads the manifest that the metapage names while it holds the metapage's exclusive lock. |
| Insert, its flush and its merge | The transaction's own id, taken when the heap row was written. Unlike a VACUUM's, it holds the horizon back. |
| `CREATE INDEX CONCURRENTLY`'s validation | Its snapshot, and a table lock that excludes VACUUM. |
| VACUUM | Nothing: its `xmin` doesn't count. But only a VACUUM recycles, and one runs on a table at a time. |

**Checked against older builds.** `t/059` (j) moves an index from this build to an older one (search, insert, flush,
bulk delete, two VACUUMs, `verify`) and back. It passes with main (9df016a8) and with 0.1.0 in between. Neither
frees the chains whose horizon is only in the metapage, and this build frees them after its next swap and VACUUM.

## 2. Comparing no bytes at an unmapped address

`tests/empty_compares.rs` has its own `memcmp`, which counts the calls that compare no bytes at an unmapped address.
So it shows on any machine what only some are slow at. Before the fix: `*foo3*` 15,010 calls over 5,000 terms, and
a filter with '' 12 a block of 64 rows over 1,000 entries.

- **Patterns (group 1), done.** The walk of the lexicon starts at the pattern's lower bound and ends where the
  prefix does, so `Pattern::reach` doesn't compare them again. A walk without a prefix compares its first term only.
  A test for "no prefix" on every term made two ordinary patterns 2 to 4% slower in time on Zen 4 and on an
  M4, with fewer instructions. Now the lexicon's own shared lengths say that a term starts as the one before
  it did: a group's first term is compared, and one that shares less than the prefix, which ends the walk. In cycles on the M4 against 271eaf03: fuzzy with a prefix
  -6%, a regex with one -6%, `a12*999foo3` -32%; patterns without a prefix keep their gain. Dropping the test
  alone cured the fuzzy case and cost the regex `.*99999foo3` its gain.
- **Filters beside a search** went over the filters and their placed constants by index: two bounds checks a
  filter and block. They are taken from both lists at once.
- **Filters (group 2), done.** `ColumnData::place` finds a filter's constants among a column's codes once a
  segment, when the first block asks. A prefix is one range of codes and takes a comparison's path. A column kept
  as its values reads each row's keyword where it is, not as a copy.
- **What the first two left slower, done.** On Zen 4, 330841af was still slower than 271eaf03 in three places, with
  fewer instructions: a fuzzy pattern with a prefix (+2 to 3.5% in time), a regex with one (+1 to 4%), and a count
  beside `n = constant` on a number column (+1.1%, six rounds of six, an exact copy level). Whether other registers
  or another place in memory did it was not settled. Each of the three repeated work it had no use for, on main
  too, and that is gone:
  - A walk read each term's statistics, about 100 instructions on x86-64, and dropped them. `TermIter::next_name`
    steps over them (`Meta::skip`).
  - `Edits::within` checked each term as UTF-8 and counted its characters before the test for a dead start. That
    test now comes first, and a term of ASCII isn't decoded.
  - The loop over a PLAIN number column jumped by operator for each row. The orders that pass are three bits now,
    found before the rows.
  - A filter was set up again for each block it was asked about, 118 instructions beside its rows, and a ranked search
    asks about 1.6 rows at a time. A top 10 under `n < constant` stayed 1.6% slower than 271eaf03 (16 layouts of each,
    95% interval 0.3 to 3.0%), with no more instructions and no cause found. `ColumnData::ints` prepares a comparison
    with 8-byte integers without a NULL once a segment: where they lie, and the range that passes. On an M4 against
    271eaf03, in cycles: counts under such a filter -22 to -58%, top 10 up to -27%. On Zen 4: `count(*)` -12
    and -16%, that top 10 no longer slower (16 layouts of each). The pattern and count figures below are from before
    this step.

  Against 271eaf03 on Zen 4: the count -1.3% (six rounds of six), fuzzy with a prefix of two -27 and -35% (two
  binaries), patterns without a prefix -55 to -85%. `TermIter::next`, which merges use, went through a step shared
  with `next_name` at first: merges of two segments of a million terms took 0.02 to 0.09% more instructions, and a
  VACUUM of 100,000 new rows 0.22% more. The two now share what reads a term's name and field, each on its own way
  to the statistics. With that, `next` takes 1.7% fewer instructions there than 271eaf03's, and the whole VACUUM
  0.02% fewer. Builds, and merges of 200,000 short rows, took the same instructions before and after the step.
- **Rows and keys that are '' (group 3), not done.** What is left: 30 calls for each '' row of a build, 2 a row
  of `min()` once '' is the least, a few for each '' row of `bitbm25.facet`, and one for each comparison of a
  `partition_by` key with ''. Two ways were built and taken out:
  - One comparison function that tests for no bytes. It costs what isn't empty: an ordinary build +0.5 to 1.2%
    in instructions, a map of text keys +3.4%.
  - Empty keys kept at a mapped address, comparisons unchanged. It went out because merges of a column kept as
    codes had grown by 0.43%, but it wasn't the cause (below). Alone it left aggregates and merges of plain
    columns equal. Builds took 1.1 to 1.4% fewer instructions, as each row's keyword was then copied once and
    not twice. A map of text keys took 0.35% more. So it can come back for everything but `bitbm25.facet`.

**Cost of what isn't empty**, `bench/empty_compares.rs`, d21e1916 against this branch, instructions, the least of 6
processes: patterns -0.2 to -13.6%, filters -30 to -61%, builds +0.02 and +0.03%, merges -0.06 and -0.19%,
aggregates within 0.02%. Two traps on the way:
- `malloc` takes 66 instructions a row more in some processes than in others, on both sides. One process a side
  shows differences of 1 to 7% that aren't there.
- A filter that read rows through `value_ref` gave `element_ref` a second caller. It was then compiled out of the
  merge's loop: +43 instructions a row, in every process. The filter has its own reader now (`plain_ref`).

The figures above are of 81ef172f. The walk by shared lengths came after it and also changed `TermIter::next`,
which builds and merges use. Measured with `bench/empty_compares.rs rows` against 913adff6 on an M4 (three
processes a side), instructions: builds -0.2 to -1.5%, merges -1.2 to +0.0%, min, facet and group by within 0.03%.