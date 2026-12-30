# Roadmap

This page lists what comes next for pg_bitbm25, in order, and the rules that keep existing installations working
while it is built. Nothing here has a date, and nothing here is built yet unless it says so.

## Rules for every item

1. **Off by default.** A new feature starts behind an index option or a setting that is off. With it off, plans,
   rows, scores and the bytes written stay as they were.
2. **No server-wide setup.** Nothing may need `shared_preload_libraries`. `CREATE EXTENSION` stays the whole
   install.
3. **Same answers.** Rows and scores are equal with the feature on and off, and a test compares them.
4. **Old indexes keep working.** A new format version is read beside the old ones, so an upgrade needs no
   `REINDEX`. [versioning.md](versioning.md) says what counts as breaking.
5. **Failure costs speed, never correctness.** If a feature can't run, searches and writes go on as if it were
   off, and a counter shows it.
6. **Numbers decide defaults.** A feature is turned on by default only after a benchmark shows the gain, and shows
   that nothing else got slower.

The tests that already guard these rules are `tests/golden.rs` (segment bytes), `default_score_unchanged` (scores),
`pg/t/010_crash.pl`, `pg/t/020_replica.pl`, `pg/t/059_upgrade.pl` and `pg/t/065_pg_upgrade.pl`. They cover their own
fixtures only, so each item below adds its own.

## 1. Measure searches during steady writes

New rows go to a pending list. Each backend that searches builds that list in its own memory, and after more inserts
builds only the new rows (`bitbm25.enable_pending_reuse`, on by default). Merging happens in VACUUM, or at the end of an insert with `merge_on_insert`. This is the likeliest weak spot under heavy
writes. [Searches during writes](../pg/README.md#searches-during-writes) compares it with pg_search.
`merge_on_insert` hasn't been measured there.

**Done when:** a published benchmark shows searches and inserts running together, with `pending_analyzed`,
`bitbm25.enable_pending_reuse` and `merge_on_insert` each off and on. Those three exist today. Only `enable_pending_reuse` is on by default.
If they close the gap, item 2 waits.

## 2. Optional background maintenance

A short-lived worker that flushes the pending list and merges segments, so that neither inserts nor searches pay for
it. Postgres lets a backend start such a worker at run time without `shared_preload_libraries`.

An earlier design rejected a worker, because Postgres's own index types leave this work to inserts and VACUUM. That
stays the default. The worker is an extra for tables that write all the time.

The design to start from:

- **An index option, off by default.** Setting it needs no rebuild, as with `merge_on_insert`.
- **The insert that fills the pending list asks for the worker** once it commits, instead of merging itself. If no
  worker slot is free, nothing fails, and the work waits for a later insert or VACUUM.
- **No new write path.** The worker uses the flush and merge that inserts and VACUUM use now, under the same locks and
  with the same atomic publish. So crash recovery, replicas and the index format don't change.
- **It exits when there is nothing left to do.** An open worker counts as a connection to its database, which would
  block `DROP DATABASE`.

Known work before that:

- The insert's merge (`insert_merge::attempt`) gives up if its backend hasn't loaded the index's description. A new
  worker never has, so it must load it first.
- The worker must skip temporary tables, whose pages only their own backend can read, and leave quietly if the index
  is gone.
- It needs a limit on memory and on how many run at once.

**Done when:** tests cover a crash at each step, a full worker pool, `DROP INDEX`, `DROP DATABASE`, a standby and an
upgrade while it runs, and the benchmark of item 1 shows the gain.

## 3. Sharding with Citus

pg_bitbm25 is an ordinary index type, so it may work on Citus's shards already. Nobody has tested it. Questions to
answer first:

- Does `CREATE INDEX ... USING bitbm25` reach every shard with its options?
- Do `==>`, `bitbm25.score(ctid)` and `ORDER BY ... LIMIT` run on the shards, or does the coordinator fetch every
  match?
- Each shard scores with its own word statistics. How far is the merged top 10 from that of one table, and can shared
  statistics fix it?

**Done when:** a test runs the documented queries on a small cluster, and the documentation says what works and what
doesn't.

## 4. One score to beat across shards

A search for the best 10 skips every block that can't beat the tenth best score found so far. On one server that
score rises quickly, and most blocks are skipped. When an index is split over shards, each shard starts without a
score and finds its own best 10, so the shards together do more work than one index would.

Measured on one PC with 4,640,493 Wikipedia articles and 302 queries with `OR`, against one index:

| Shards | Rows scored, each shard alone | Rows scored, one score shared | Processor time, each shard alone | Processor time, one score shared |
|---|---|---|---|---|
| 8 | 4.5 times | 0.9 times | 2.1 times | 1.1 times |
| 32 | 15 times | 1.0 times | 4.1 times | 1.4 times |
| 128 | 54 times | 1.2 times | 10 times | 2.5 times |

With `AND`, shards searched alone scored 5, 13 and 29 times as many rows, and 1.6 to 2.1 times with one score.

The work is spread over the shards, so one search can still be fast: the slowest shard took 0.04 to 0.10 ms, before any
network, against 0.33 ms for one index. The cost is in how many searches a cluster can run at once. The columns with one
score are a best case: one server searched its parts in turn, and each part knew the best scores of the parts before it.
Shards that all start at the same moment would save less. The shards here were also small. On a real cluster each would
hold more rows.

Shards that use only their own word statistics also rank a little differently: they returned 96%, 94% and 89% of the one
index's top 10 at 8, 32 and 128 shards. For partitions on one server, `bitbm25.partition_statistics = global` returned all of it.

The engine can already start from a given score, and parallel workers on one server share theirs. A way to pass that
score between servers is missing.

The design to start from:

- **Ask a few shards first,** then send the tenth best score so far to the others.
- **Keep ties.** A shard may skip only the rows that score below the one it was given. Which of two equal rows comes
  first is decided where the results are merged.
- **Without a score, search as today.** A shard that gets none, or gets it late, does more work and gives the same
  rows.

Asking in two steps adds a wait for the first shards. So measure both the time of one search and the number of
searches a second.

**Done when:** a benchmark on a small cluster shows less work and more searches a second than shards searched alone,
no search takes noticeably longer, and a test shows the same rows and scores with it on and off.

## 5. More processors for one query

Parallel search exists and is off by default. Aggregates inside the index run in one process. After items 1 to 3:
measure parallel search and choose its default, then split aggregates over workers.
