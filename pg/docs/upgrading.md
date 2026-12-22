# Upgrading pg_bitbm25

Follow these steps for every upgrade and every downgrade of pg_bitbm25.

1. On every server, install the new files: the library, the control file and the SQL scripts (`cargo pgrx install`, `make install`, or your package).
2. Restart Postgres. If you have physical standbys, restart each of them before the primary. A standby replays what the primary's new build writes, and an older build can refuse to read it.
3. On the primary, in each database that has the extension, run `ALTER EXTENSION pg_bitbm25 UPDATE`.

Before you go back to an earlier release, stop writes to each bitbm25 index and flush it with `VACUUM`. An earlier release refuses a pre-analyzed pending record.

## Why the restart is required

pg_bitbm25 is not in `shared_preload_libraries`. A backend loads the library the first time it uses a bitbm25 index, and keeps that copy until it exits. After you install new files, sessions that started earlier still run the old build, and new sessions load the new one. Two builds that write the same index at the same time can damage it. An old VACUUM can publish a merge of segments that a new inserter has already merged, and their rows are then listed twice until REINDEX. Two builds that claim pages can also lose pages between them. The restart ends every backend, so only the new build is left.

If you add pg_bitbm25 to `shared_preload_libraries`, every backend runs the build that the postmaster loaded, and new files take effect at the restart.

## If you skip the restart

A backend refuses to write a bitbm25 index while a live backend of another build may write one. The error is [`restart-required`](errors/restart-required.md) (SQLSTATE 55006). Its DETAIL names both builds and the PIDs of the other build's backends. Reads go on.

A backend becomes a writer at its first index write that no other build blocks, and stays one until it exits. A backend that only reads blocks no one. Until a backend becomes a writer, it checks again at each write, so writes resume once the other build's writers end. A restart ends them all.

The backend that checks second is refused. Usually that is a new session, refused while older sessions that wrote are still open. An older session that writes for the first time after a new session wrote is refused too.

A crash ends every backend through the postmaster's crash restart, so a crashed backend refuses nothing afterwards.

## What counts as a write

These operations check before they change a bitbm25 index:

- `CREATE INDEX`, `REINDEX`, and the commands that rebuild an index (`TRUNCATE`, `VACUUM FULL`, `CLUSTER`), with the workers of a parallel build.
- `INSERT`, `UPDATE`, `COPY` and `MERGE` into an indexed table, with the flush of the pending list and the merge that follow.
- `VACUUM` and autovacuum, and the validation pass of `CREATE INDEX CONCURRENTLY`.

`ANALYZE` alone writes nothing to the index, and neither does `bitbm25.prewarm`, which only reads the index into its cache files. Queries don't check. The index's formats carry versions, and a build refuses a format that it can't read (`reindex-required` or `index-corrupted`).

## Upgrading from a build without the check

Builds made before this check, such as 0.1.0, record nothing. The new build can't see backends that run one, so nothing refuses a write if you skip the restart. The restart is the only protection. `ALTER EXTENSION pg_bitbm25 UPDATE` from 0.1.0 says so in a WARNING.

## From 0.1.0 to 0.1.1

The update adds `bitbm25.backend_merges()` and `bitbm25.segment_count(index)`, and changes no index. The `merge_on_insert` option and the inserter's merge come with the library. The option is read from the index's definition and is written to no page, so no index is rebuilt. Turning it off (`ALTER INDEX ... SET (merge_on_insert = false)`) stops further merges and leaves published merges as they are.
