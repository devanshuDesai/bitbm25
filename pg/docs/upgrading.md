# Upgrading pg_winnow

Follow these steps for every upgrade of pg_winnow. To return to an earlier release, see [Going back to 0.1.0](#going-back-to-010).

1. On every server, install the new files: the library, the control file and the SQL scripts (`cargo pgrx install`, `make install`, or your package).
2. Restart Postgres. If you have physical standbys, restart each of them before the primary. A standby replays what the primary's new build writes, and an older build can refuse to read it.
3. On the primary, in each database that has the extension, run `ALTER EXTENSION pg_winnow UPDATE`.

Use PostgreSQL 17.8 or later, or 18.2 or later. Before those releases, if Postgres fails to create the shared memory that the check in [If you skip the restart](#if-you-skip-the-restart) uses, it does not try again, and every index write fails until the next restart.

## From a build named bitbm25

Builds of `main` from before the rename install an extension named `pg_bitbm25`, with an index method named bitbm25. To Postgres, pg_winnow is another extension, so `ALTER EXTENSION ... UPDATE` can't move one to the other. Both create the operator `==>`, so they can't share a schema. Move in a maintenance window, because searches fail until the new indexes are built:

1. Save the definitions of the old indexes, which are the rows of `pg_indexes` whose `indexdef` holds `USING bitbm25`, and of any view that calls the old functions.
2. Install pg_winnow's files, then run `DROP EXTENSION pg_bitbm25 CASCADE;` in each database. It drops the old indexes and those views. The tables stay.
3. Run `CREATE EXTENSION pg_winnow;`. Create the indexes and views again with `winnow` in place of each bitbm25: in `USING`, operator classes, functions and settings. Change the queries in the same way.
4. Optionally, stop Postgres and delete `bitbm25_cache` in the data directory. Nothing reads it now.

## Why the restart is required

pg_winnow is not in `shared_preload_libraries`. A backend loads the library the first time it uses a winnow index, and keeps that copy until it exits. After you install new files, sessions that started earlier still run the old build, and new sessions load the new one. Two builds that write the same index at the same time can damage it. An old VACUUM can publish a merge of segments that a new inserter has already merged, and their rows are then listed twice until REINDEX. Two builds that claim pages can also lose pages between them. The restart ends every backend, so only the new build is left.

If you add pg_winnow to `shared_preload_libraries`, every backend runs the build that the postmaster loaded, and new files take effect at the restart.

## If you skip the restart

A backend refuses to write a winnow index while a live backend of another build may write one. The error is [`restart-required`](errors/restart-required.md) (SQLSTATE 55006). Its DETAIL names both builds and at most ten PIDs for each other build, with the number left out. To find every older session, run this query:

```sql
SELECT pid, backend_start, application_name FROM pg_stat_activity WHERE backend_start < '<time of the install>';
```

Queries go on, except parallel winnow scans in an older session. (Once `ALTER EXTENSION pg_winnow UPDATE` has run, a session that still runs 0.1.0 can't plan a `==>` either: `could not find function "winnow_match_support"`.) A parallel worker loads the installed library when it starts, so an older session's workers run the new build. They refuse that session's parallel winnow scans and parallel winnow index builds with the same error. Its other parallel queries go on. Reconnect the session, or restart Postgres. If pg_winnow is in `shared_preload_libraries`, workers run the build that the postmaster loaded, as their session does, and refuse nothing.

A backend becomes a writer at its first index write that no other build blocks, and stays one until it exits. A backend that only reads blocks no one. Until a backend becomes a writer, it checks again at each write, so writes resume once the other build's writers end. A restart ends them all.

The backend that checks second is refused. Usually that is a new session, refused while older sessions that wrote are still open. An older session that writes for the first time after a new session wrote is refused too.

A crash ends every backend through the postmaster's crash restart, so a crashed backend refuses nothing afterwards.

## What counts as a write

These operations check before they change a winnow index:

- `CREATE INDEX`, `REINDEX`, and the commands that rebuild an index (`TRUNCATE`, `VACUUM FULL`, `CLUSTER`).
- `INSERT`, `UPDATE`, `COPY` and `MERGE` into an indexed table, with the flush of the pending list and the merge that follow.
- `VACUUM` and autovacuum, and the validation pass of `CREATE INDEX CONCURRENTLY`.

`ANALYZE` alone writes nothing to the index, and neither does `winnow.prewarm`, which only reads the index into its cache files. Queries don't check for other builds' writers. The index's formats carry versions, and a build refuses a format that it can't read (`reindex-required` or `index-corrupted`).

## Upgrading from a build without the check

Builds made before this check, such as 0.1.0, record nothing. The new build can't see backends that run one, so nothing refuses a write if you skip the restart. The restart is the only protection for writes. `ALTER EXTENSION pg_winnow UPDATE` from 0.1.0 says so in a WARNING.

## Going back to 0.1.0

pg_winnow has no update script from 0.1.1 to 0.1.0, so you drop the extension and build its indexes again. Tables keep their rows. Queries that use `==>` fail until the last step. Don't only put the 0.1.0 files back: with the updated extension, every `==>` then fails with `could not find function "winnow_match_support"`, until the newer files are back.

1. In each database, save the definitions of the winnow indexes:

   ```sql
   SELECT CASE c.relkind WHEN 'I' THEN regexp_replace(pg_get_indexdef(c.oid), ' ON ONLY ', ' ON ') ELSE pg_get_indexdef(c.oid) END || ';'
   FROM pg_class c JOIN pg_am a ON a.oid = c.relam
   WHERE a.amname = 'winnow' AND c.relkind IN ('i', 'I') AND NOT c.relispartition;
   ```

   For a partitioned table, the query returns only the index on the parent, because creating that index also builds and attaches the index of each partition.

   The definitions leave out the tablespace. If an index is in another tablespace than the default, add `TABLESPACE <name>` to its definition (`\di+` in psql shows it).

2. In each database, run `DROP EXTENSION pg_winnow CASCADE`. This drops the winnow indexes and every other object that depends on the extension, such as a view that uses `==>`. The NOTICE lists them.
3. On every server, install the 0.1.0 files.
4. Restart Postgres on every server.
5. In each database, run `CREATE EXTENSION pg_winnow`, and then create the indexes and the other objects again. Remove the `merge_on_insert` and `pending_analyzed` options from the definitions, because 0.1.0 doesn't have them.

## From 0.1.0 to 0.1.1

The update adds `winnow.backend_merges()`, `winnow.backend_flushes()` and `winnow.segment_count(index)`, and changes no index. It also gives `==>` a planner support function, `winnow.match_support`, and `winnow.match_bound` and `match_bound_part` overloads for arrays of queries. Until a database has the update, a `==>` on an outer query's row, an inserted one or a subquery's output, and a `==> ANY (..)` outside `WHERE`, raises [operator-without-index](errors/operator-without-index.md) there, as it did in 0.1.0. The update gives the calls that the planner makes of a highlight or snippet a planner support function. Until a database has the update, a highlight inside an `EXISTS` can be read there with another table's index, as in 0.1.0. The `merge_on_insert` option and the inserter's merge come with the library. The option is read from the index's definition and is written to no page, so no index is rebuilt. Turning it off (`ALTER INDEX ... SET (merge_on_insert = false)`) stops further merges and leaves published merges as they are.

The library also changes what a highlight or snippet call can refuse. A call that would need more memory than `winnow.highlight_memory_limit`, 1 GB by default, fails with [highlight-memory-limit](errors/highlight-memory-limit.md), where 0.1.0 had no limit. Two indexes that a call could take its settings from, and that differ only in `position_gaps`, make it fail with [index-settings-conflict](errors/index-settings-conflict.md), where 0.1.0 took one of them.
