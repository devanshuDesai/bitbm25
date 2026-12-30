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
writes. [Searches during writes](../pg/README.md#searches-during-writes) has a first comparison with pg_search.
`merge_on_insert`, and the present default beside pg_search, haven't been measured there.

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

## 4. More processors for one query

Parallel search exists and is off by default. Aggregates inside the index run in one process. After items 1 to 3:
measure parallel search and choose its default, then split aggregates over workers.
