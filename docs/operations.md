# Operating pg_bitbm25

This guide is for the people who run Postgres servers with bitbm25 indexes. It covers failover,
replicas, monitoring, capacity, backups and routine maintenance. The SQL reference is
[pg/README.md](../pg/README.md).

Where a procedure is Postgres's own, such as a promotion or a `REINDEX`, this guide links to
Postgres's documentation and says only what pg_bitbm25 adds. The links point to version 18. The
version 17 pages have the same paths under `/docs/17/`.

## Where an index keeps its data

Most of this guide follows from one split. An index keeps its data in two places. The index pages
are the durable copy. The cache files are a copy that each server makes for itself from the pages.

- **Index pages** hold the segments, their exclusions of deleted rows, the pending list of new
  rows, and the manifest that names them. They follow the WAL rules of Postgres's own indexes,
  including the exceptions for
  [unlogged and temporary tables](https://www.postgresql.org/docs/18/sql-createtable.html) and
  for [`wal_level = minimal`](https://www.postgresql.org/docs/18/runtime-config-wal.html). Crash
  recovery, streaming replicas, base backups and point-in-time recovery treat the pages of an index
  on a permanent table as they treat any index's.
- **Cache files** hold a copy of each segment's bytes, so that every backend can map the segment
  and the operating system's page cache holds the only copy in memory. They live under
  `$PGDATA/bitbm25_cache/<tablespace oid>/<database oid>/<relfilenumber>-<incarnation>/`, in the
  data directory even when the index is in another tablespace. Cache files are not WAL-logged, and
  each server builds its own. A physical backup such as `pg_basebackup` copies the directory with
  the rest of the data directory, but recovery doesn't need it.

### How a cache file is built and checked

A backend that needs a segment and finds no cache file builds one. It copies the segment's pages
into a temporary file, compares the copy with the checksum recorded for the segment, runs the
engine's checks on it, syncs it and puts it in place. Whatever publishes a segment (a build, a flush
of the pending list, or a merge) first tries to write the segment's cache file. If it can't, it logs
that and publishes anyway, and the first query that needs the file builds it. A transaction whose
inserts flush several times, such as a bulk load, writes the files of its first flush only. The first
query that needs the others builds them. With `merge_on_insert`, every flush writes its files, since
the merge at the end of the statement reads them.

Just before it publishes a segment, the publisher removes any file that a crash left at the path of
that segment's cache file, and logs a line that starts `bitbm25: removed the cache file`. If a file is
there and can't be removed, the statement fails with `io-error` and nothing is published.

One backend builds a missing file, and the others that need it wait for its lock, a page lock on the
index that `pg_locks` shows. `lock_timeout`, `statement_timeout` or a cancel ends the wait. A VACUUM
never takes that lock. It builds the file itself, so no query waits on an autovacuum worker, and the
two can build the same file at the same moment.

Files are synced through the calls that Postgres uses for its own, so they follow Postgres's
settings. With `fsync = on`, a file is whole or absent after a crash whenever Postgres's own files
survive it. On macOS, power loss needs `wal_sync_method = fsync_writethrough`, as it does for
Postgres's files. With `fsync = off`, nothing is synced, and every start of the server clears the
cache. The files of unlogged and temporary indexes are never synced, and an unlogged index starts a
new cache directory at each start of the server.

Searches don't check a cache file's section checksums when they open the file. The backend checks
only the header, with its own checksum, and the layout. A file that fails these checks is built again
and replaced, and the server log gets a line that starts `bitbm25: rebuilding damaged cache file`
before the rebuild starts. A file whose sections are damaged can pass these checks, and queries that
read it can return wrong results or fail with an error.

VACUUM and merges check more. Before they use a segment, they compare the checksum of what they read
of its cache file with the one recorded, unless their backend already has. A merge reads the whole
file, and VACUUM's bulk-delete pass reads the header and the row ids. A damaged file is deleted, and
the server log gets a line that ends `(cache-file-mismatch)`. VACUUM then builds the file again. An
inserter's merge leaves that segment to VACUUM.

### Check an index with `bitbm25.verify`

`bitbm25.verify(index)` checks one index on the server where it runs. For each segment in the
index's current manifest, it compares the pages with the checksum recorded for the segment, compares
the cache file on disk with the same checksum, building the file first if there is none, and runs
the engine's checks on the segment. It also reads each segment's exclusion, the pending list and
the schema descriptor. It stops at the first problem and raises an error that names it. It repairs
nothing. It can't check the maps of cache files that backends already hold, the files of segments
that have left the manifest, or temporary files. For a partitioned index, run it on each
partition's index. `EXECUTE` on it is revoked from `PUBLIC`, and the role also needs the `SELECT`
privilege that `index_info` needs.

On a standby, replay can reuse pages that `verify` is reading. It then raises SQLSTATE 40001 with
the error id `replica-page-reused`, not `index-corrupted`, so run it again. A query reads the index
again by itself, but `verify` doesn't, since each try would read the whole index. A standby can't
tell a reused page from a damaged one. If the error goes on while nothing changes the index, treat it
as damage, and run `verify` on the primary too.

### Recover from corruption

Damage in a cache file is on one server, and a backend that has mapped the file keeps reading its
map after the file is deleted or rebuilt. Damage in the pages can be on the primary and every
standby. These signs show corruption:

- A query, `verify`, `prewarm` or `index_info` raises `index-corrupted`. That includes a cache
  build that copied the pages and found the copy's checksum wrong, or its header, section, layout
  or padding corrupt by the engine's checks.
- The server log shows `bitbm25: rebuilding damaged cache file` or `(cache-file-mismatch)`.

When you see one, do these steps:

1. Stop the queries that use the index on every server that may have the damage.
2. Rebuild the index on the primary with `REINDEX INDEX` or `REINDEX INDEX CONCURRENTLY`. The old
   index stays in use during a concurrent rebuild. The rebuilt index has new pages and a new cache
   directory on every server.
3. Wait until each standby among those servers has replayed the rebuild.
4. Run `verify` on the rebuilt index on each of those servers. Resume the queries on a server once
   `verify` passes there.

If the rebuild or `verify` fails, keep the queries stopped.

### The cache stamp

The cache directory holds a `STAMP` file with the cluster's system identifier, its timeline and
whether `fsync` is on. With `fsync = off` it also holds the time the server started. On a standby,
the timeline is that of the last WAL record replayed. Before a backend opens or builds a
cache file, it compares the stamp with the server's. When the stamp is missing, unreadable or
different, the backend tries to delete the whole `$PGDATA/bitbm25_cache` directory and write a new
stamp, and it goes on if either step fails. Files that survive a failed delete, and files that
backends have already mapped, stay in use. A promotion moves the server to a new timeline, and so
does a point-in-time recovery or a restore that ends in a promotion. Turning `fsync` on or off
changes the stamp too, and with `fsync = off` so does every start of the server.

A standby made from a file-system snapshot of a running primary, or by `pg_rewind` from one, has the
primary's stamp and cache files. In rare cases one of them can belong to a segment that the primary
lost in a later crash. Delete `$PGDATA/bitbm25_cache` before the first start of such a standby. A
standby made with `pg_basebackup` doesn't need this.

Keep `bitbm25_cache` a plain directory in the data directory. If it is a symbolic link or a mount of
its own, the sync that Postgres runs when it starts after a crash may not reach it, and a file removed
before the crash can come back later. In that case, delete its contents after a crash, before you
start the server.

## Failover and promotion

### What a promotion does to the cache

A promotion starts a new timeline, so the next backend that opens or builds a cache file tries to
delete the cache, as [the cache stamp](#the-cache-stamp) describes. Queries then build the files
again from the index's pages. When the delete succeeds, a standby that was prewarmed before the
promotion loses that work. `pg/t/020_replica.pl` tests this.

With `fsync = on`, a restart on the same timeline keeps the cache files of permanent indexes. Only the
operating system's page cache may be cold afterwards. With `fsync = off`, every start of the server
clears the cache, and an unlogged index's cache starts over at each start whatever the setting.

> **Warning:** A cancelled cache build removes its temporary file, so a cancelled query keeps none
> of the copy it made. If `statement_timeout` is shorter than the time to copy one segment, every
> query that needs that segment is cancelled before the copy finishes, and the server never warms
> up. Run the prewarm below with `statement_timeout = 0` before you send traffic.

`bitbm25.index_info` builds the missing cache files of the first 64 segments, which it lists one by
one. On an index with `partition_by` key ranges, it opens every segment to place its rows in a
range, so it builds every missing cache file. A monitoring query that calls it on a server that was
just promoted pays for those builds.

### Prewarm the cache

`bitbm25.prewarm(index regclass, mode text DEFAULT 'cache') RETURNS bigint` walks the index's
current manifest. It builds each missing cache file from the index's pages and reads each file
through, skipping a file that a concurrent VACUUM removes meanwhile. It returns the bytes it read.

- `mode => 'cache'` builds and reads the cache files.
- `mode => 'all'` also reads every block of the index into shared buffers, as `pg_prewarm` does.

`EXECUTE` on `bitbm25.prewarm` is revoked from `PUBLIC`, so run it as a superuser or grant
`EXECUTE` to the role that runs it. The role also needs `SELECT` on the index's table. `SELECT` on
every indexed column is enough when no index column is an expression. The function works on one
database's indexes, so run it in each database that has bitbm25 indexes. For a partitioned index,
prewarm each partition's index. The statement in the script below selects those.

This script prewarms the valid bitbm25 indexes on one server. It needs Bash and `psql`. It covers
every database that accepts connections and is not a template. It skips invalid indexes, such as
one that a failed concurrent build left, temporary indexes, and on a standby, unlogged indexes,
which a standby can't read. Save it as
`/usr/local/bin/bitbm25-prewarm.sh`, make it executable with `chmod +x`, and set `PGHOST`,
`PGPORT`, `PGUSER` and a password source such as `~/.pgpass`, so that `psql` reaches this server as
a superuser:

```bash
#!/usr/bin/env bash
# Builds and reads the bitbm25 cache files of every database on this server.
# Exits with a nonzero status if any step fails.
set -euo pipefail
unset PGSERVICE PGHOSTADDR
psql -X -v ON_ERROR_STOP=1 -At0 -d postgres \
	-c "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate" |
while IFS= read -r -d '' db; do
	installed=$(PGDATABASE="$db" psql -X -v ON_ERROR_STOP=1 -At \
		-c "SELECT count(*) FROM pg_extension WHERE extname = 'pg_bitbm25'")
	[ "$installed" = 1 ] || continue
	PGDATABASE="$db" psql -X -v ON_ERROR_STOP=1 -Atq \
		-c "SET statement_timeout = 0" \
		-c "SELECT coalesce(sum(bitbm25.prewarm(c.oid::regclass)), 0)
			FROM pg_class c
			JOIN pg_am a ON a.oid = c.relam AND a.amname = 'bitbm25'
			JOIN pg_index i ON i.indexrelid = c.oid
			WHERE c.relkind = 'i' AND i.indisvalid
				AND (c.relpersistence = 'p' OR (c.relpersistence = 'u' AND NOT pg_is_in_recovery()))"
done
```

The database names come from `psql` separated by zero bytes, and each one reaches `psql` through
`PGDATABASE`, so a name with a newline, a space or an `=` is not misread. The script clears
`PGSERVICE` and `PGHOSTADDR`. A service could set `dbname`, which overrides `PGDATABASE`, and
`PGHOSTADDR` overrides the address that `PGHOST` names. The script lists the databases from the
`postgres` database. If this server has no such database, or the role can't connect to it, change
`-d postgres` to a database that the role can connect to.

The script exits with status 0 only when every call succeeded. Success doesn't show that every cache
file is still present or in memory. A later flush, merge or VACUUM changes the segments, and the
operating system can evict the files from its page cache, so later queries can still build or read
cache files.

### Promote a server

Promote a standby as Postgres's
[failover documentation](https://www.postgresql.org/docs/18/warm-standby-failover.html) describes.
pg_bitbm25 adds one step. Once the promotion has finished, run
`/usr/local/bin/bitbm25-prewarm.sh` on the promoted server and check that it exits with status 0.
Until it finishes, queries build the cache files they need themselves, and the warning about
`statement_timeout` above applies to them.

When the old primary rejoins as a standby of the new primary, it builds its own cache files. Run
the prewarm script on it once it replays from the new primary.

### Promote with Patroni

Patroni runs the `on_role_change` callback when it promotes or demotes Postgres, with three
arguments: the action, the new role, and the cluster name. On promotion, Patroni 4 passes the role
`primary`, Patroni 3.0.1 and later 3.x releases pass `master`, and Patroni 3.0.0 passed `promoted`.
Patroni can start the callback before the promotion finishes. [Patroni 4.0.6's
`promote`](https://github.com/patroni/patroni/blob/v4.0.6/patroni/postgresql/__init__.py) starts it
right after it asks Postgres to promote, then waits for the promotion. A prewarm that runs before
the promotion finishes can skip unlogged indexes and fill a cache that the new timeline deletes.
After a promotion, this callback asks the server once a second whether recovery has ended, up to 300
times. Once the server answers that it has, the callback runs the prewarm script. A `psql` call that
fails counts as a try, and `psql` writes its error to standard error. After 300 tries, the callback
writes whether the last try failed or found the server in recovery, and exits with status 1. It does
nothing after a demotion:

```sh
#!/bin/sh
# Patroni on_role_change callback: $1 is the action, $2 the new role, $3 the cluster name.
case "$2" in
	primary | master | promoted) ;;
	*) exit 0 ;;
esac
unset PGSERVICE PGHOSTADDR
i=0
while :; do
	if state=$(psql -X -At -d postgres -c 'SELECT pg_is_in_recovery()'); then
		[ "$state" = f ] && exec /usr/local/bin/bitbm25-prewarm.sh
		last="the last check found the server in recovery"
	else
		last="the last check failed"
	fi
	i=$((i + 1))
	if [ "$i" -ge 300 ]; then
		echo "bitbm25-on-role-change: promotion not confirmed after 300 checks; $last" >&2
		exit 1
	fi
	sleep 1
done
```

Patroni must run it with the `PGHOST`, `PGPORT`, `PGUSER` and password source that the prewarm
script needs, set to reach the local server. If you changed `-d postgres` in the prewarm script,
make the same change here. Save it as `/usr/local/bin/bitbm25-on-role-change.sh`,
make it executable, and name the callback in the `postgresql` section of `patroni.yml`:

```yaml
postgresql:
  callbacks:
    on_role_change: /usr/local/bin/bitbm25-on-role-change.sh
```

Patroni's documentation describes `before_stop` as running synchronously, as opposed to a
callback. So the promotion doesn't wait for the prewarm to finish, and the warning about
`statement_timeout` above applies until it does.

## Replicas

A streaming standby replays the index's pages and builds its own cache files, so it needs disk
space for its own cache. `bitbm25.prewarm` works on a standby too, except on an index of an
unlogged table, which a standby can't read. `pg/t/043_prewarm.pl` checks that a standby prewarms
the same bytes as its primary.

Replay can reuse an index page that a query on a standby is still reading: VACUUM on the primary
recycled the page, and a new write took it. The query then reads the index again, as replay has it by
then, and answers exactly for its own snapshot. The newer index still holds every row that the
snapshot sees, because replay stops at the heap's own record of a row's removal while a query that
sees the row runs. Scores come from the statistics of the index that the query read last. `count(*)`
and aggregates computed in the index count again in the same way when replay publishes a flush or a
merge under them. Planning, `index_info`, `segment_count` and `prewarm` read again too.

In these cases the extension still raises SQLSTATE 40001, with the error id `replica-page-reused`, and
the client should retry:

- The query met a reused page on each of three tries.
- A process of a parallel query met one after the leader shared its view of the index. All of them
  must read the same segments and pending rows, so none can read the index again on its own. The
  leader itself can meet one there when the pending rows pass `bitbm25.parallel_pending_bytes`, since
  each process then reads them from the pages.
- `verify` met one. It raises the error at the first.

The message is `replay reused pages this query was reading; retry`. It is
`replay may have reused pages this query was reading; retry` for a query that read the pending list
and finished after the primary had published so many changes that a page it read could have been
reused. In practice, that is a query suspended across a very long run of flushes. Other errors remain
possible on a standby, as on any server, Postgres's own recovery conflicts among them.

`hot_standby_feedback = on` keeps the pages that a standby snapshot may read, except within feedback
lag, and except for a snapshot taken just as a merge, a flush or a VACUUM replays, which is rare. So
it saves queries the second read, and it keeps most parallel queries and `verify` runs from the error.

Feedback has a cost on the primary. A retired page returns to the free list only once no snapshot
anywhere in the cluster, in any database, may still read it. With feedback on, standby snapshots
count too, so the primary keeps retired pages longer and the index file grows to hold new ones.

`max_standby_streaming_delay` doesn't hold back the reuse of index pages. The index's WAL records
carry no recovery-conflict information, and `pg/t/020_replica.pl` sees pages reused under its queries
with the delay set to 600 seconds.

A logical replication subscriber's copy of a table can have its own bitbm25 index, which the
initial copy and the apply worker fill. `pg/t/041_logical_subscriber.pl` runs 50 queries on each of
two tables after replay catches up, and checks that the subscriber returns the same counts and the
same matching row ids as the publisher. It doesn't compare scores.

### Retry on SQLSTATE 40001

Retry the whole transaction, including its `COMMIT`, a few times, with a short backoff. A retry
sees the newer index state.

This Python example uses psycopg 3. It runs one statement in autocommit mode, so a retry runs that
statement again:

```python
import random
import time

import psycopg
from psycopg import errors

SEARCH = """
	SELECT id, bitbm25.score(ctid) AS score
	FROM posts
	WHERE body ==> %s
	ORDER BY score DESC, id
	LIMIT 10
"""


def search(conn, query, attempts=5):
	for attempt in range(attempts):
		try:
			return conn.execute(SEARCH, (query,)).fetchall()
		except errors.SerializationFailure:  # SQLSTATE 40001
			if attempt == attempts - 1:
				raise
			time.sleep(0.01 * 2**attempt * (1 + random.random()))


with psycopg.connect("host=replica1 dbname=app", autocommit=True) as conn:
	rows = search(conn, "apple AND NOT grape")
```

In a transaction that runs several statements, roll back and run every statement again, up to and
including the `COMMIT`. The same code handles SQLSTATE 40001 from `SERIALIZABLE` transactions on
the primary.

## Monitoring

### `bitbm25.index_info`

`bitbm25.index_info(index regclass) RETURNS jsonb` describes one index. The caller needs `SELECT` on
the table. `SELECT` on every indexed column is enough when no index column is an expression. Under
row-level security, it hides the discovered `jsonb` path names and the bounds and row counts of the
`partition_by` ranges, as `pg_stats` hides a table's statistics, and still reports the keys below.
These keys matter for operations:

| Key | What it tells you |
|---|---|
| `extension_version`, `formats` | The running extension's version, and the index's metapage layout, descriptor and segment format versions |
| `segments.count`, `segments.rows`, `segments.excluded`, `segments.bytes` | The segments, their rows, the rows excluded as deleted, and the segments' bytes |
| `pending.rows`, `pending.bytes` | Rows in the pending list, which every query searches. Each backend builds segments of them in memory. When it searches after more inserts, it builds only the rows appended since, and analyzes the text of those whose terms `pending_analyzed` didn't store |
| `merge_debt.excluded_fraction`, `merge_debt.dead_percent_threshold` | The share of all segment rows that are excluded but not yet merged away, and the share of one segment's rows past which VACUUM plans to rewrite that segment |
| `metapage.claims`, `metapage.bytes`, `metapage.capacity` | The page claims the metapage records, which are those of running writers, of the pending list and of writers that died, and how full the metapage is |
| `metapage.claims_by_owner` | The same claims by owner: `pending` (the pending list's), `released` (given back by a cancelled writer), `live` (a running writer's) and `ended` (a writer that ended without publishing, whose pages VACUUM frees) |
| `metapage.blocks`, `metapage.free_runs` | The index's length in blocks as the metapage counts it, and the number of runs of consecutive free blocks, which shows how fragmented the free space is |
| `cache.files`, `cache.bytes` | The regular files in the index's cache directory on this server, and the sum of their lengths, read before the call opens the segments of `partition_by` ranges |
| `generation` | A counter that changes when the index's structure changes |

This query collects those keys for every valid bitbm25 index in the current database:

```sql
SELECT c.oid::regclass AS index,
	pg_relation_size(c.oid) AS page_bytes,
	(i -> 'segments' ->> 'count')::int AS segments,
	(i -> 'segments' ->> 'bytes')::bigint AS segment_bytes,
	(i -> 'pending' ->> 'rows')::bigint AS pending_rows,
	(i -> 'merge_debt' ->> 'excluded_fraction')::float8 AS excluded_fraction,
	(i -> 'merge_debt' ->> 'dead_percent_threshold')::float8 AS dead_percent_threshold,
	(i -> 'metapage' ->> 'bytes')::int AS metapage_bytes,
	(i -> 'metapage' ->> 'capacity')::int AS metapage_capacity,
	(i -> 'cache' ->> 'bytes')::bigint AS cache_bytes
FROM pg_class c
JOIN pg_am a ON a.oid = c.relam AND a.amname = 'bitbm25'
JOIN pg_index x ON x.indexrelid = c.oid AND x.indisvalid
CROSS JOIN LATERAL bitbm25.index_info(c.oid::regclass) AS i
WHERE c.relkind = 'i'
	AND (c.relpersistence = 'p' OR (c.relpersistence = 'u' AND NOT pg_is_in_recovery()));
```

`index_info` builds the missing cache files of the segments it opens, as
[above](#what-a-promotion-does-to-the-cache) describes. On a standby or a server that was just
promoted, run the query after the prewarm.

### Cache size

`bitbm25.cache_bytes(index regclass) RETURNS bigint` returns the sum of the lengths of the regular
files in the index's cache directory on this server. `EXECUTE` is revoked from `PUBLIC`, so grant it
to a monitoring role, which also needs the `SELECT` privilege that `index_info` needs. Or read
`cache.bytes` from `index_info`, which needs no `EXECUTE` grant.

The value counts the temporary files of builds and the files of merged-away segments that are not
yet removed. It leaves out deleted files that a backend still has mapped and directory entries it
can't read, and it is 0 when the directory doesn't exist or can't be read. The disk space the files
take can differ from their lengths. The value doesn't tell which segments have a cache file. To
build the missing files, run `bitbm25.prewarm`.

VACUUM tries to delete the cache files of segments whose pages it recycles. On any server, a backend
that opens the index also runs a sweep, at most once a minute, that removes stale files. Once an hour
one of them removes the files of databases that were dropped or moved out of a tablespace. The same
sweep removes the files of an index that was dropped or moved to another tablespace, where its database
has no other bitbm25 index in the old tablespace whose queries would remove them. On a primary, it
finds such an index only after the next checkpoint, which deletes the index's own file.

A backend lets go of the cache files of merged-away segments when it next opens the index. Until
then, an idle pooled connection can hold the disk space of deleted files, which a directory listing
no longer shows. What it holds of a dropped index, or of one from before a `REINDEX`, goes when it uses
an index for the first time, or next searches one whose segments have changed since its last search. A
connection that does neither holds it until it closes.

### `EXPLAIN (ANALYZE)` counters

`EXPLAIN (ANALYZE)` of a bitbm25 scan shows what the search and the heap did. The counters exist
only under `ANALYZE`. A role that may not see the table's statistics sees
`Engine Counters: hidden (row-level security)` in place of the engine's counters.

| Counter | What it tells you |
|---|---|
| `Segments`, `Segments Pruned` | Segments searched, and segments skipped because no row in them can pass the scan's filters, such as a filter on the `partition_by` key |
| `Blocks Scored`, `Blocks Skipped By Bound`, `Blocks Skipped By Filter` | How much of the index the search read, and how much it skipped |
| `Rows Scored`, `Searches` | Rows the engine scored, and the searches the scan ran |
| `Heap Fetches`, `Heap Pages` | Rows and pages read from the table |
| `Cache Files Mapped`, `Cache Files Built` | Cache files this backend mapped and built while the scan ran. Planning maps segments too, and the files it builds don't count here, so `Cache Files Built: 0` doesn't show that the server was warm before the query. |
| `Pending Rows Searched` | Pending rows the scan searched |
| `Pending Prepared`, `Pending Built`, `Pending Claims`, `Pending Bytes`, `Pending Peak`, `Pending Rewritten` | The work of turning the pending rows into segments: parts built from the list as the scan's views opened, segments that parallel participants built, parts they searched, the parts' bytes, the most bytes one compaction held, and rows that compactions copied |

A parallel scan's counters sum the leader's and the workers', except `Pending Peak`, which is the
largest of theirs. When a worker was still running as the scan stopped, `EXPLAIN` shows
`Worker Engine Counters: not collected` and `Pending Accounting: incomplete`. None of the counters measure
what the operating system's page cache holds.

### Wait events

pg_bitbm25 registers three wait events, which `pg_stat_activity` shows with the type `Extension`:

| Wait event | What the backend is doing |
|---|---|
| `Bitbm25CacheFileWrite` | Writing a cache file |
| `Bitbm25CacheFileSync` | Making a cache file durable: a sync, or putting it in place |
| `Bitbm25StructureLock` | An insert, or the merge at its end, waiting for the index's structure lock, which another backend holds |

If the cluster has no room for another custom wait event, these waits show as the generic `Extension`
event. An inserter tries the structure lock, sleeps for up to 10 ms and tries again, so that wait isn't
in `pg_locks`, and `lock_timeout` doesn't apply to it. A cancel, `statement_timeout` or
`transaction_timeout` ends it. A backend that waits for another's cache-file build, and a VACUUM that
waits for an inserter's merge to finish, show `Lock:page`. Index page reads go through Postgres's
buffer manager and show its usual wait events. A build that writes its temporary files shows
`BuffileWrite`, as a sort does. The scratch files of VACUUM's and inserters' merges use plain file I/O,
which reports no wait event. A backend's first write to a bitbm25 index takes a short lock to
check that no other build of the library is writing, which shows as the `LWLock` event
`pg_bitbm25 builds`.

For long builds, `pg_stat_progress_create_index` names the phases: scanning table, merging
segments, and publishing segments. A build that takes at least
`bitbm25.build_summary_min_duration`, one minute by default, ends with a NOTICE that gives its
rows, segments, bytes, workers and seconds.

### What to alert on

- **SQLSTATE XX001 or XX002, error id `index-corrupted`.** Follow
  [Recover from corruption](#recover-from-corruption).
- **SQLSTATE 54000 with `bitbm25 metapage is full`.** The metapage has no room to record another
  writer's page claims. The claims of running writers, of the pending list and of writers that died
  all take room. Look for long-running writers, and run `VACUUM` on the table, which frees the
  claims of writers that died.
- **SQLSTATE 58030, 58P01, 42501 or 53100, error id `io-error`.** A file operation on a cache file or
  build scratch file failed, and the DETAIL names the step and its error. Check the path in the
  server log for free space, permissions and removal on that filesystem. If the HINT says that a
  file's bytes changed after they were written, check that disk before retrying. For a DETAIL that
  starts `map:`, the system refused to open or map a cache file: also check the process's memory and
  address-space limits. This is not corruption. Cache files are in the data directory. A build's scratch files are
  in `temp_tablespaces`, or in the index's tablespace where that is empty. Those of other merges are in
  the index's tablespace.
- **SQLSTATE 53400, `temporary file size exceeds "temp_file_limit"`.** A build or an aggregate needs
  more temporary files than a process may have: see its
  [page](../pg/docs/errors/temp-file-limit.md).
- **SQLSTATE 55000, error id `reindex-required`.** The index uses a format that this version of
  pg_bitbm25 can't read, which `verify`, `prewarm` and `index_info` report for the formats each reads
([docs/versioning.md](versioning.md#the-on-disk-format)), or an
  `ALTER INDEX ... SET` changed an option that the build recorded. See
  [Rebuild without downtime](#rebuild-without-downtime) and [docs/versioning.md](versioning.md).
- **SQLSTATE 55006, error id `restart-required`.** New pg_bitbm25 files were installed, and Postgres was
  not restarted. A write is refused while a session of another build may write a bitbm25 index, and so
  is a parallel scan or build whose workers load another build than their session's. Restart Postgres,
  as [pg/docs/upgrading.md](../pg/docs/upgrading.md) describes.
- **A rising rate of SQLSTATE 40001 on standbys.** See [Replicas](#replicas).
- **The log line `bitbm25: rebuilding damaged cache file`.** A cache file failed the checks that a
  backend runs when it opens one, and the backend started to rebuild it. Those checks don't read
  the whole file, and other backends can still map the damaged file. Check the storage under the
  data directory, and follow [Recover from corruption](#recover-from-corruption).
- **A log line that ends `(cache-file-mismatch)`.** VACUUM, a merge or a cache build found a cache
  file whose bytes differ from its segment's, and removed or replaced it. Do the same.
- **`excluded_fraction` above `dead_percent_threshold` after a VACUUM.** At least one segment is
  past the threshold and wasn't rewritten. Check whether that VACUUM ran the index's cleanup pass,
  and see [VACUUM](#vacuum) and [`maintenance_work_mem`](#maintenance_work_mem) for what can leave a
  merge out.
- **`segments` growing from one VACUUM to the next.** Flushes of the pending list may add segments
  faster than merges remove them, or VACUUM may be leaving merges out. See
  [`maintenance_work_mem`](#maintenance_work_mem). The index option `merge_on_insert` merges between
  VACUUMs, and `bitbm25.backend_merges()` says how a session's attempts ended.
- **`metapage_bytes` above half of `metapage_capacity`.** Past half, a writer extends the index
  file instead of claiming scattered free pages. Look for long-running writers, and run `VACUUM`,
  which frees the claims of writers that died.
- **`pending_rows` staying above 16,384, or `pending.bytes` above `max_mutable_segment_size`.**
  When an insert leaves the list over either threshold, the inserter tries to flush it, and gives
  up if another backend holds the index's structure lock. Over four times either threshold, the
  inserter waits for the lock (wait event `Bitbm25StructureLock`), then flushes if the list is still
  over a threshold. Every query
  searches the list until it is flushed.
- **Free disk space.** Watch the data directory, which holds the cache files, and each
  tablespace's `pgsql_tmp`, which holds the scratch files of merges and the temporary files of builds,
  sorts, hashes and aggregates.

## Capacity planning

### Disk

Each server holds the index pages and its own cache files. A cache file holds exactly its
segment's bytes. The pages hold the segment bytes too, plus page headers, exclusions, the pending
list, the manifest, and retired and free pages. Plan for at least twice the segment bytes on every
server, primary and standbys alike.

The README's measurements give these sizes:

| Measurement | Result | Source |
|---|---|---|
| ParadeDB's Wikipedia benchmark, 4,640,493 articles | 2,450 MB of index pages plus cache files, or 5,867 MB with `positions`, 140% more: their cost depends on the text | [pg/README.md, Benchmark](../pg/README.md#benchmark) |
| 500,000 synthetic rows, with and without `positions` | 92.4 MB against 59.2 MB, 56% more | [pg/README.md, Feature cost and switches](../pg/README.md#feature-cost-and-switches) |
| Segment bytes for 100,000 English Wikipedia documents, without positions | `standard` 24.4 MB, `standard stem=english stop=english` 19.7 MB, `ngram ngram=3,3` 52.7 MB, `edge_ngram ngram=2,10` 80.3 MB | [README.md, Analysis speed](../README.md#analysis-speed) |
| Positions in the engine | About 10 bits a token on Wikipedia, 7.5 on MS MARCO | [README.md, How it works](../README.md#how-it-works) |

The `ngram` tokenizer emits up to `ngram_max - ngram_min + 1` grams at each character position,
and `edge_ngram` emits that many at the start of each word. That count doesn't bound the index's
size, which depends on how many distinct terms, postings and positions the grams make. In the table
above, `ngram=3,3` emits one gram a position and still takes 52.7 MB against 24.4 MB for
`standard`. Measure n-gram fields on representative data.

The best estimate comes from your own data. Build the index on a sample, then compare
`pg_relation_size(index)` and `bitbm25.cache_bytes(index)` after a prewarm with the sample's size.

Leave room for growth on top of the steady size:

- A merge writes its output before its inputs go. The inputs' pages return to the free list at a
  later VACUUM, once no snapshot in the cluster may read them. Long transactions in any database,
  and standby feedback, delay that.
- The index file never shrinks except through `REINDEX`. Freed pages are reused.
- A build writes sorted runs to temporary files first, in `temp_tablespaces` or, where that is empty,
  in the index's tablespace. It merges them into another such file, then copies that into index pages
  and tries to write its cache file. While it merges, the runs, the merged segment and the merge's
  working files are on disk at once: about twice the index's size, and more where the merge needs more
  memory than it has. The runs go when they are merged, the rest when the segment is in the index.

### Memory

Memory under load is not measured yet. These are the consumers:

- A build gives the leader and each worker an equal share of `maintenance_work_mem`. Each holds the rows
  it has read in its share, and writes them to a temporary file, as a run, before they would pass it.
  The share covers what writing the run takes too, and what the memory allocator adds. The merge at the
  end of a build has all of `maintenance_work_mem`, stays within it whatever the table's size, and
  writes what doesn't fit to temporary files.
- Some memory a build needs whatever the setting is. Even at `maintenance_work_mem = '64kB'`, the least
  that Postgres allows, the leader and each worker take 256 kB for their rows, and the merge takes
  256 kB, or 512 kB with keyword columns. Each column and jsonb path takes a little more.
- Not counted are the row being read and its words, also while it is copied and split, and Postgres's own
  scan. One row of 50 MB of text takes about 350 MB, whatever the setting is. Nor is what the system's
  allocator keeps of the memory given back to it: a process can show a few megabytes more than the
  setting while it scans, and two or three times the setting while it merges. macOS can also give a
  freed block of more than 32 kB, whole, to a request for half its size.
- A VACUUM merge runs only when its estimated memory fits in `maintenance_work_mem`, or in
  `autovacuum_work_mem` in an autovacuum worker when that is set. VACUUM merges a run of segments that
  doesn't fit in parts that do. It limits the work it spends on merges that turn out not to fit, so it
  can leave segments unmerged, some of which would have fit.
- With `merge_on_insert`, the merge at the end of a statement is admitted by the same kind of estimate
  against the session's `maintenance_work_mem`. So each inserting session can use that much for the
  length of its merge, and only one merges an index at a time.
- An aggregate computed in the index may use four times `work_mem`, and one output row beside that.
  Past it the aggregate writes temporary files, as Postgres's HashAggregate does past
  `hash_mem_multiplier` times `work_mem`. `temp_tablespaces`, `temp_file_limit` and `log_temp_files`
  apply to them. For each row it writes 8 to 20 bytes with up to 32 `FILTER`s. The
  [temp-file-limit page](../pg/docs/errors/temp-file-limit.md) says how much that comes to.
- A `count(*)` computed in the index holds 16 to 32 bytes for each block of 64 rows that has a match, and
  up to 48 for a moment, beside about half a megabyte. On 100 million rows that is at most about 75 MB. A
  segment that lies on all-visible pages alone can take none of it. This memory isn't held to `work_mem`.
- A highlight or a snippet holds the document's tokens and marks. `bitbm25.highlight_memory_limit`,
  1 GB by default, limits the memory of one call that grows with its document and its query. A call
  that would pass it fails with `highlight-memory-limit`. Sessions that highlight at once each have
  the limit to themselves. State that is built once in a backend, such as a dictionary, is outside
  it. The [error's page](../pg/docs/errors/highlight-memory-limit.md#what-the-limit-covers) lists
  what is inside and outside, with sizes.
- Each backend that searches the index builds segments of the pending rows in memory and keeps them.
  When it searches after more inserts, it builds only the rows appended since. With
  `bitbm25.enable_pending_reuse = off` it builds the whole list again. Either way each backend that
  searches analyzes the text of the pending rows. `pending_analyzed = true` moves that analysis to the
  insert. Neither `max_mutable_segment_size` nor the
  16,384-row threshold bounds that analysis or a backend's memory, since the list can grow past
  both before a flush runs.
- A parallel scan that searches the index's parts passes the pending rows' segments from the leader
  to its workers through shared memory, if they fit in `bitbm25.parallel_pending_bytes`, 64 MB by
  default. A matcher scan searches them only to rescore, and otherwise passes none. When they don't
  fit, as at 0, the participant that claims the pending rows builds a segment of them. A scan with `score`
  options or `bitbm25.explain_score` is the exception. Each of its participants opens every part
  before it claims any, so without a transfer each participant builds its own copy. The setting
  limits the transfer. It doesn't limit the memory of the leader or of a participant that builds a
  copy.
- Cache files are mapped, so their pages sit in the operating system's page cache, shared by every
  backend.

### WAL

When the index's changes are WAL-logged, as
[Where an index keeps its data](#where-an-index-keeps-its-data) describes, each segment page goes
to WAL as a full-page image. So a build, a flush of the pending list, or a merge writes WAL in
proportion to the segment bytes it produces, and large builds and merges send standbys a burst of
WAL.

## Backup and restore

Base backups and point-in-time recovery restore the pages of an index on a permanent table as they
restore any index. The tests build streaming standbys from base backups.

Cache files need no backup, and recovery doesn't read them. You can leave `$PGDATA/bitbm25_cache`
out of a file-level backup. A restored server builds any missing cache file from the pages, and it
treats copied files as [the cache stamp](#the-cache-stamp) describes.

After a restore, run `/usr/local/bin/bitbm25-prewarm.sh` and check that it exits with status 0. To
check an index, run `bitbm25.verify` on it, as
[Check an index with `bitbm25.verify`](#check-an-index-with-bitbm25verify) describes.
`deep => false` gives a faster check that skips re-encoding every term.

A logical dump with `pg_dump` holds each index's definition, not its pages. Restoring it builds the
index again from its table, as [Move with a dump](versioning.md#move-with-a-dump) describes.

After a crash, an unlogged table is empty, and its bitbm25 index is empty and valid.

## Copy, move or drop a database

`CREATE DATABASE ... TEMPLATE` copies a database's bitbm25 indexes with their pages, by either
strategy. The copy answers as its template does and builds cache files of its own. Afterwards, writes
and VACUUM in one database neither change nor block the other's index.

`ALTER DATABASE ... SET TABLESPACE` moves the pages. Cache files are kept by tablespace, so the next
queries build them again. Run the prewarm script after the move.

`DROP DATABASE` and `DROP INDEX` leave the cache files, and `SET TABLESPACE` those of the old place.
A [sweep](#cache-size) in any database of the server removes them within an hour of queries, for an
index counted from the next checkpoint. To have the space at once, run `CHECKPOINT`, delete
`$PGDATA/bitbm25_cache/SWEPT` and, in a new session, run a query that uses a bitbm25 index. If no
database has such an index left, no backend runs a sweep, and you can delete
`$PGDATA/bitbm25_cache`.

`pg/t/066_copies.pl` tests all of this.

## Maintenance

### Upgrade the extension

Install the new files on every server, restart Postgres, standbys before the primary, and then run
`ALTER EXTENSION pg_bitbm25 UPDATE` in each database.
[pg/docs/upgrading.md](../pg/docs/upgrading.md) gives the steps and the way back.

### VACUUM

VACUUM, and autovacuum, do the index's upkeep:

- The bulk-delete pass frees the page claims of writers that died, flushes the pending list and
  excludes the rows the table is removing.
- The cleanup pass frees those claims and flushes the pending list again, drops segments with no live
  row, merges segments as the engine's merge plan says and the merge budget allows, moves retired
  pages that no snapshot can read to the free list, and tries to delete their cache files.

Postgres decides which passes run. Its `INDEX_CLEANUP` option and its wraparound failsafe can skip
one pass or both, as Postgres's [`VACUUM`](https://www.postgresql.org/docs/18/sql-vacuum.html)
documentation describes. A later VACUUM that runs the bulk-delete pass excludes the rows that were
left.

With the index option `merge_on_insert`, a statement that flushed the pending list also merges
segments, at most once, at its end. It never takes a segment with deleted rows and frees no pages, so
VACUUM still does the rest. VACUUM's merges and bulk delete wait for such a merge to finish.
[pg/README.md](../pg/README.md#how-it-stores-and-maintains-the-index) says what it merges.

Deleted rows count toward BM25 statistics until VACUUM merges their segment away. VACUUM plans to
rewrite a segment once more than `dead_percent_threshold` of its rows are excluded, 0.2 by default.
The merge budget and the merge options below can leave it unmerged.

### `maintenance_work_mem`

- **Builds.** `CREATE INDEX` and `REINDEX` split `maintenance_work_mem` among the leader and the
  workers for their scan of the table, and then merge what they wrote within all of it. Both stay within
  it, down to a few hundred kilobytes ([Memory](#memory) says what isn't counted). A low setting makes a build
  slower, with more runs to merge and more temporary files. A build ends with one segment, unless
  `target_segment_count`, `partition_by` or `max_merged_segment_size` asks for more. Postgres plans the
  workers from
  `max_parallel_maintenance_workers` or the table's `parallel_workers`.
  `bitbm25.enable_parallel_build = off` builds serially.
- **VACUUM merges.** VACUUM estimates each merge's memory against `maintenance_work_mem`, or
  `autovacuum_work_mem` in an autovacuum worker. It merges a run that needs more in parts that fit,
  the newest segments first, and limits the work it spends on merges that turn out not to fit. What it
  leaves unmerged raises no error. A segment with many deleted rows is rewritten alone if that fits;
  otherwise its deleted rows wait. Compare `bitbm25.segment_count(index)` before and after a VACUUM: if
  it stays high, or if `excluded_fraction` stays above `dead_percent_threshold` after VACUUM and the merge options below
  don't account for it, raise the setting for the session that runs VACUUM, or set
  `autovacuum_work_mem`, and run VACUUM again.
- **Merges on insert.** A statement on an index with `merge_on_insert` reads the session's
  `maintenance_work_mem` when it ends. A merge that needs more is left to a later statement or VACUUM,
  and `bitbm25.backend_merges()` counts it in `left_over_budget`.
- **Merge options.** Without `partition_by`, `target_segment_count` shortens a VACUUM merge that
  would leave fewer segments than the target, though VACUUM still drops a run of segments that have
  no live row. With `partition_by`, it sets how many key ranges a build asks for, and VACUUM merges
  only within a group of ranges and doesn't use it. `max_merged_segment_size` limits the bytes that
  a merge of several segments combines, in builds and in VACUUM. It doesn't limit a planned
  VACUUM rewrite of one segment, though the merge budget above still applies to that rewrite. When
  the cap splits a planned merge, a segment that the split leaves alone isn't rewritten. Both
  options can leave a segment past the threshold unmerged. `REINDEX` builds the index again without
  the rows that no transaction can still see.

### Rebuild without downtime

To rebuild an index with the same definition, run `REINDEX INDEX CONCURRENTLY <index>`, which
blocks no writes. If it fails, read the catalog before you retry. Postgres's
[`REINDEX`](https://www.postgresql.org/docs/18/sql-reindex.html) documentation says which invalid
indexes a failed run can leave, how to tell them apart, and which one to drop.

To change the definition of an index, such as its tokenizer, `positions` or columns, build the new
index beside the old one with `retired = true`. Then switch the `retired` settings of the two in
one transaction, and drop the old index. A retired index takes no part in planning. For `positions`
on one field, the HINT of [`phrase-needs-positions`](../pg/docs/errors/phrase-needs-positions.md)
writes this switchover from the catalog. No other change has generated SQL.

The generated SQL names the new index `<name>_positions_<oid>` and the old one, once retired,
`<name>_retired_<oid>`, where `<name>` is the index's name cut to 40 bytes and `<oid>` is its OID.
It runs four statements:

1. A `DO` block that checks that it runs in the database and the cluster (by system identifier)
   where the HINT was made, and that the old index, found by its OID, is valid and not retired.
   It builds nothing. A streaming standby and any physical copy share the primary's system
   identifier, so the check can't tell them apart. A standby can raise the HINT but can't run the
   SQL, which is DDL. Run the query again on the writable primary, in the database that holds the
   index, to get a HINT from there, and run the SQL on that primary.
2. `CREATE INDEX CONCURRENTLY` of the new index, retired.
3. A `DO` block that checks the old index again. It checks that the new index is valid, retired
   and stores positions on the field, and that the rest of its definition matches the old index as
   it is when the block runs: the table, access method, key columns and expressions, predicate,
   operator classes, collations, column orderings, column and index options other than
   `positions` and `retired`, and tablespace. A refusal names every check that failed and says to
   run the query again for a fresh HINT. Otherwise the block switches the two `retired` settings
   and renames the old index to `<name>_retired_<oid>`. If a check fails or the name is taken, the
   block changes nothing.
4. `DROP INDEX CONCURRENTLY IF EXISTS` of the index named `<name>_retired_<oid>`, found by name
   alone.

Both blocks read `retired` as Postgres does, so any spelling that Postgres accepts as true, such as
`on` or `1`, counts as retired, for the old index and for the new one.

If a block refuses, drop the new index if the refusal comes after the `CREATE`, then run the
failing query again for a fresh HINT. A change to the old index that commits between the second
block's checks and its swap is not compared. Until the `DROP` finishes, keep other sessions from
changing either index, their table's definition and the generated names.

Save the SQL to a file and run it on that primary, outside a transaction block. The HINT's own
line reads `env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of
the writable primary>' -f <file>`: replace the placeholder with the primary's connection string,
with its host, port and database, and `<file>` with the saved file. Clear `PGSERVICE` and
`PGHOSTADDR` first, because libpq fills any setting the string leaves out from them
([environment variables](https://www.postgresql.org/docs/18/libpq-envars.html)), and a
`hostaddr` can send the connection to another server, such as a writable copy, that passes the
first block's checks. With `CONNINFO` set to the writable primary's connection string, this runs
it, and stops if `CONNINFO` is unset, because an empty `-d` falls back to the same defaults:

```sh
(
	set -eu
	: "${CONNINFO:?set CONNINFO to the writable primary's connection string}"
	env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d "$CONNINFO" -f <file>
)
```

A failed `DO` block or `CREATE` then stops the script before the swap. Once the
second `DO` block commits, the new index serves queries, even if the `DROP` then fails. Don't paste
the SQL into `psql` without `ON_ERROR_STOP`. If the second `DO` block fails because another index
already has the retired name, the `DROP` then removes that index.

After an error or a lost connection, read the catalog before you drop anything or run the SQL
again. Check both indexes' definitions, validity and `retired` settings, because the old index can
already be retired or gone, and another replacement may have taken over. A failed `CREATE` can
leave an invalid index under the new name. Postgres's
[`CREATE INDEX`](https://www.postgresql.org/docs/18/sql-createindex.html#SQL-CREATEINDEX-CONCURRENTLY)
documentation says how to recover from that. The swap committed, and only the `DROP` is left, when
the index with OID `<oid>` is named `<name>_retired_<oid>` and is retired, and the index named
`<name>_positions_<oid>` is valid and not retired. Drop the retired index only after you have
confirmed that.

Two indexes that are not retired and can answer the same `==>` make it fail with
`index-settings-conflict` when the searched field's analyzer, search analyzer, `k1` or `b` differ.
A partial index counts only for a query that implies its predicate. That is why the new index
starts retired. `pg/t/042_concurrently.pl` tests both concurrent builds under concurrent inserts,
updates and deletes, and then the switch.

An index attached to a partitioned index can't be switched alone. For one, the HINT names the
partitioned index to build again. Postgres can't build an index on a partitioned table
concurrently, and its
[`CREATE INDEX`](https://www.postgresql.org/docs/18/sql-createindex.html#SQL-CREATEINDEX-CONCURRENTLY)
documentation describes how to build each partition's index and attach it. An index on a partition
that is not attached to a partitioned index can use the switchover.

An `ALTER INDEX ... SET` that changes what the build recorded makes queries that use the index fail
with `reindex-required` until the index is rebuilt. The build records each text field's analysis
options, `k1`, `b`, `positions` and `position_gaps`, the covered columns, `engine_tuning`,
`order_field` and `partition_by`. Inserts and VACUUM go on with the options the index was built
with. A change that leaves the effective value the same, such as an index-level option that a
column's own option overrides, needs no rebuild. To change a recorded option without failing
queries, use the switchover above, not `ALTER INDEX ... SET` followed by `REINDEX`.

### Useful settings

- `bitbm25.enable_matcher_scan = off` makes a query that needs a bitbm25 matcher scan an error.
  Postgres can still test a `==>` row by row as a filter, for example when its query text is
  another column of the same row (`body ==> q`), so check `EXPLAIN`.
- `bitbm25.highlight_memory_limit` limits the memory of one highlight or snippet call, as
  [Memory](#memory) describes. Only a superuser can change it.
- `session_preload_libraries = 'pg_bitbm25'` loads the library at connection. Until the library
  loads, Postgres doesn't check `bitbm25.` settings, and at load it drops a misspelt one with a
  warning.

### Documented limits

[Limits this round](../pg/README.md#limits-this-round) lists every limit. These affect operations:

- Only heap tables can have a bitbm25 index.
- Under steady inserts, every backend that searches a table analyzes each new row, normally once, and a new
  connection's first search analyzes all the pending rows. `pending_analyzed` moves that work to the
  insert, which makes bulk loads slower.
- Idle pooled connections can hold the disk space of deleted cache files.
- Many writers in flight, or many writers that crashed since the last VACUUM, can fill the
  metapage, and writes then fail with `bitbm25 metapage is full`.
- [What isn't tested](versioning.md#what-isnt-tested) lists the ways to a new major version of Postgres
  that no test covers.
- The highest write rate the index sustains isn't measured yet, nor is the memory of a whole server under load.
  [Searches during writes](../pg/README.md#searches-during-writes) has figures at 1,600 rows a second.
