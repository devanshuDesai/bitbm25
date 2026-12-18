# Operating pg_bitbm25

This guide is for the people who run Postgres servers with bitbm25 indexes. It covers failover,
replicas, monitoring, capacity, backups and routine maintenance. The SQL reference is
[pg/README.md](../pg/README.md).

## Where an index keeps its data

Most of this guide follows from one split. An index keeps its data in two places. The index pages
are the durable copy. The cache files are a copy that each server makes for itself from the pages.

- **Index pages** hold the segments, their exclusions of deleted rows, the pending list of new
  rows, and the manifest that names them. They follow Postgres's WAL rules for indexes. For an
  index on a permanent table, every page change is WAL-logged, with Generic WAL records and
  full-page images, so crash recovery, streaming replicas, base backups and point-in-time recovery
  treat the pages as they treat any index's. An index on an unlogged or temporary table writes no
  WAL, as any Postgres index on such a table does. At `wal_level = minimal`, an index whose file was
  created in the current transaction writes no page WAL, and Postgres syncs the file or logs it
  whole at commit.
- **Cache files** hold a copy of each segment's bytes, so that every backend can map the segment
  and the operating system's page cache holds the only copy in memory. They live under
  `$PGDATA/bitbm25_cache/<tablespace oid>/<database oid>/<relfilenumber>-<incarnation>/`, in the
  data directory even when the index is in another tablespace. Cache files are not WAL-logged, and
  each server builds its own. A physical backup such as `pg_basebackup` copies the directory with
  the rest of the data directory, but recovery doesn't need it.

### How a cache file is built and checked

A backend that needs a segment and finds no cache file builds one. It copies the segment's pages
into a temporary file, compares the copy with the checksum recorded for the segment, runs the
engine's checks on it, syncs it and renames it into place. `CREATE INDEX` and `REINDEX` also write
the cache files of the segments they publish, so the first query after a build builds nothing.

When a backend opens an existing cache file, it checks the file's header, the header's checksum,
and that the sections fit together. It doesn't read the sections. A file that fails these checks is
deleted and built again from the pages, and the server log gets a line that starts
`bitbm25: rebuilding damaged cache file`. A file whose sections are damaged passes these checks,
and queries that read it may return wrong results or fail with an error.

`bitbm25.verify(index)` compares the checksum of each cache file with the one recorded for its
segment. On a mismatch it raises `index-corrupted` with the message `a cache file is corrupt`, and
the server log names the file. If you suspect damage to the storage under the data directory, run
`bitbm25.verify` on each index. When it reports a damaged cache file, rebuild the index with
`REINDEX INDEX CONCURRENTLY`, which gives the index a new cache directory. Deleting the damaged file
is not enough. A backend that has mapped it keeps reading its map until the segment is merged away
or the backend exits.

### The cache stamp

The cache directory holds a `STAMP` file with the cluster's system identifier and its timeline. On
a standby, the timeline is that of the last WAL record replayed. When a backend is about to open or
build a cache file and the stamp differs, it deletes the whole cache directory and writes a new
stamp. The deletion is best effort. A promotion moves the server to a new timeline, and so does a
point-in-time recovery or a restore that ends in a promotion.

## Failover and promotion

### What a promotion does to the cache

A promotion starts a new timeline. After it, the first backend that opens or builds a cache file
deletes the cache directory, and each segment is then rebuilt from the index's pages by the first
backend that needs it. A standby that was prewarmed before the promotion loses that work.
`pg/t/020_replica.pl` tests this.

A restart that keeps the timeline keeps the cache files. Only the operating system's page cache
may be cold afterwards.

> **Warning:** A cancelled cache build removes its temporary file, so a cancelled query keeps none
> of the copy it made. If `statement_timeout` is shorter than the time to copy one segment, every
> query that needs that segment is cancelled before the copy finishes, and the server never warms
> up. Run the prewarm below with `statement_timeout = 0` before you send traffic.

`bitbm25.index_info` builds the missing cache files of the first 64 segments, which it lists one by
one. On an index with `partition_by` key ranges, it opens every segment to count the rows in each
range, so it builds every missing cache file. A monitoring query that calls it on a server that was
just promoted pays for those builds.

### Prewarm the cache

`bitbm25.prewarm(index regclass, mode text DEFAULT 'cache') RETURNS bigint` makes every segment's
cache file ready, building a missing one from the index's pages, and reads it through. It returns
the bytes it read.

- `mode => 'cache'` builds and reads the cache files.
- `mode => 'all'` also reads every block of the index into shared buffers, as `pg_prewarm` does.

`EXECUTE` on `bitbm25.prewarm` is revoked from `PUBLIC`, so run it as a superuser or grant
`EXECUTE` to the role that runs it. The role also needs `SELECT` on the index's table. `SELECT` on
every indexed column is enough when no index column is an expression. The function works on one
database's indexes, so run it in each database that has bitbm25 indexes. For a partitioned index,
prewarm each partition's index. The statement in the script below selects those.

This script prewarms every valid bitbm25 index on one server. It needs Bash and `psql`. It covers
every database that accepts connections and is not a template, and it skips invalid indexes, such
as one that a failed concurrent build left, and temporary indexes. Save it as
`/usr/local/bin/bitbm25-prewarm.sh`, and set `PGHOST`, `PGPORT`, `PGUSER` and a password source
such as `~/.pgpass`, so that `psql` reaches this server as a superuser:

```bash
#!/usr/bin/env bash
# Builds and reads the bitbm25 cache files of every database on this server.
# Exits with a nonzero status if any step fails.
set -euo pipefail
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
			WHERE c.relkind = 'i' AND i.indisvalid AND c.relpersistence <> 't'"
done
```

The database names come from `psql` separated by zero bytes, and each one reaches `psql` through
`PGDATABASE`, so a name with a newline, a space or an `=` is not misread.

The script exits with status 0 only when every call succeeded. Then every segment of every valid
index had a cache file when the call ran. The script doesn't keep the files in the operating
system's page cache, which can evict them later under memory pressure.

### Promote a server by hand

A promotion done in the wrong order can leave two servers that accept writes, or lose transactions
that the old primary committed and the standby never received. Postgres's
[failover documentation](https://www.postgresql.org/docs/18/warm-standby-failover.html) covers
the general procedure. These steps add the cache work:

1. Stop the old primary from accepting writes. Stop it with `pg_ctl stop -D "$PGDATA" -m fast`, or,
   if it doesn't respond, fence it so that it can't come back as a primary.
2. Check that the standby has replayed all of the old primary's WAL. When the old primary shut down
   cleanly, `pg_controldata "$PGDATA"` on it shows `Latest checkpoint location`. On the standby,
   `SELECT pg_last_wal_replay_lsn();` must return that location or a later one. When the old
   primary is lost, any transaction it committed that the standby hadn't received is lost too,
   unless you use synchronous replication. Decide whether to accept that before you go on.
3. Promote the standby with `SELECT pg_promote(wait => true, wait_seconds => 300);`. Continue only
   if it returns `true`. A `false` means the promotion didn't finish in time. Then check the
   standby's log, and don't send it traffic.
4. Check that `SELECT pg_is_in_recovery();` returns `false` on the promoted server.
5. Run `/usr/local/bin/bitbm25-prewarm.sh` on the promoted server, and check that it exits with
   status 0.
6. Send traffic to the promoted server.

If traffic has to arrive before step 5 finishes, queries build the segments they need themselves.
Keep `statement_timeout` for those queries longer than the time to copy one segment.

Before the old primary serves again, make it a standby of the new primary, with `pg_rewind` or a
new base backup. Once it replays from the new primary, run the prewarm script on it. After a
restart, the script also reads the cache files back into the operating system's page cache.

### Promote with Patroni

Patroni runs the `on_role_change` callback when it promotes or demotes Postgres, with three
arguments: the action, the new role, and the cluster name. On promotion, Patroni 4 passes the
role `primary`, Patroni 3.0.1 and later 3.x releases pass `master`, and Patroni 3.0.0 passed
`promoted`. This callback runs the prewarm script after a promotion and does nothing after a
demotion:

```sh
#!/bin/sh
# Patroni on_role_change callback: $1 is the action, $2 the new role, $3 the cluster name.
case "$2" in
	primary | master | promoted) exec /usr/local/bin/bitbm25-prewarm.sh ;;
esac
```

Save it as `/usr/local/bin/bitbm25-on-role-change.sh`, make both scripts executable, and name the
callback in the `postgresql` section of `patroni.yml`:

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
space for its own cache. `bitbm25.prewarm` works on a standby too. `pg/t/043_prewarm.pl` checks
that a standby prewarms the same bytes as its primary.

A query on a standby can meet two races with replay. The extension raises SQLSTATE 40001 for both,
with the error id `replica-page-reused`, and the client should retry. Other errors remain possible
on a standby, as on any server.

| Message | When it happens |
|---|---|
| `replay reused pages this query was reading; retry` | VACUUM on the primary recycled index pages, new writes reused them, and replay reached the standby while a query there was still reading them. |
| `replay changed the index while this query counted its rows; retry` | A `count(*)` or an aggregate computed in the index was running when replay published a flush of the pending list or a merge. A change that only excludes deleted rows stays exact. |

`hot_standby_feedback = on` stops the first case, except within feedback lag. With feedback on,
the primary keeps the pages that a standby snapshot may read. Feedback doesn't stop the second
case.

Feedback has a cost on the primary. A retired page returns to the free list only once no snapshot
anywhere in the cluster, in any database, may still read it. With feedback on, standby snapshots
count too, so the primary keeps retired pages longer and the index file grows to hold new ones.

`max_standby_streaming_delay` doesn't hold back this replay. The index's WAL records are Generic
WAL, which carries no conflict information, and `pg/t/020_replica.pl` sees the first error with the
delay set to 600 seconds.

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
row-level security, it hides the discovered `jsonb` path names and the `partition_by` range bounds,
as `pg_stats` hides a table's statistics, and still reports counts and the keys below. These keys
matter for operations:

| Key | What it tells you |
|---|---|
| `extension_version`, `formats` | The running extension's version, and the index's metapage layout, descriptor and segment format versions |
| `segments.count`, `segments.rows`, `segments.excluded`, `segments.bytes` | The segments, their rows, the rows excluded as deleted, and the segments' bytes |
| `pending.rows`, `pending.bytes` | Rows in the pending list, which every query searches, and which each backend analyzes again when it searches after the list has changed |
| `merge_debt.excluded_fraction`, `merge_debt.dead_percent_threshold` | The share of all segment rows that are excluded but not yet merged away, and the share of one segment's rows past which VACUUM rewrites that segment |
| `metapage.claims`, `metapage.bytes`, `metapage.capacity` | Page claims of writers in flight, and how full the metapage is |
| `cache.files`, `cache.bytes` | The regular files in the index's cache directory on this server |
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
WHERE c.relkind = 'i' AND c.relpersistence <> 't';
```

`index_info` builds the missing cache files of the segments it opens, as
[above](#what-a-promotion-does-to-the-cache) describes. On a standby or a server that was just
promoted, run the query after the prewarm.

### Cache size

`bitbm25.cache_bytes(index regclass) RETURNS bigint` returns the bytes of the regular files in the
index's cache directory on this server. `EXECUTE` is revoked from `PUBLIC`, so grant it to a
monitoring role, which also needs the `SELECT` privilege that `index_info` needs. Or read
`cache.bytes` from `index_info`, which needs no `EXECUTE` grant.

The value counts every regular file in the directory. That includes the temporary files of builds
in progress or of processes that died, and the files of merged-away segments that are not yet
removed. It doesn't count deleted files that a backend still has mapped. It is 0 when the directory
doesn't exist or can't be read. A build writes the cache files of the segments it publishes, so the
value is close to `segments.bytes` right after a build.

Treat a comparison of `cache.bytes` with `segments.bytes` as an estimate. Below it, some segments
have no cache file on this server yet, and the next query that needs one builds it. Above it, the
directory holds temporary or stale files. VACUUM deletes the cache files of segments whose pages it
recycles. On any server, primary or standby, a backend that opens the index also runs a sweep, at
most once a minute, that removes stale files.

A backend lets go of the cache files of merged-away segments when it next opens the index. Until
then, an idle pooled connection can hold the disk space of deleted files, which a directory listing
no longer shows.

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

A parallel scan's counters sum the leader's and the workers'. When a worker was still running as the
scan stopped, `EXPLAIN` shows `Worker Engine Counters: not collected`. None of the counters measure
what the operating system's page cache holds.

### Wait events

pg_bitbm25 registers no wait events of its own. Index page reads go through Postgres's buffer
manager and show its usual wait events. Cache-file copies and a build's scratch files use plain
file I/O, which reports no wait event.

For long builds, `pg_stat_progress_create_index` names the phases: scanning table, merging
segments, and publishing segments. A build that takes at least
`bitbm25.build_summary_min_duration`, one minute by default, ends with a NOTICE that gives its
rows, segments, bytes, workers and seconds.

### What to alert on

- **SQLSTATE XX001 or XX002, error id `index-corrupted`.** Run `bitbm25.verify(index)` to find the
  damaged part, then rebuild the index with `REINDEX INDEX CONCURRENTLY`.
- **SQLSTATE 54000 with `bitbm25 metapage is full`.** The metapage has no room to record another
  writer's page claims. Claims of writers still running count, as do claims of writers that died.
  Look for long-running writers, and run `VACUUM` on the table, which frees the claims of writers
  that died.
- **SQLSTATE 58030, 58P01, 42501 or 53100, error id `io-error`.** A cache file or a build scratch
  file couldn't be read or written. Check free space and permissions in the data directory.
- **SQLSTATE 55000, error id `reindex-required`.** The index uses a format that this version of
  pg_bitbm25 can't read, or an `ALTER INDEX ... SET` changed an option that the build recorded. See
  [Rebuild without downtime](#rebuild-without-downtime) and [docs/versioning.md](versioning.md).
- **A rising rate of SQLSTATE 40001 on standbys.** See [Replicas](#replicas).
- **The log line `bitbm25: rebuilding damaged cache file`.** A cache file failed the checks that a
  backend runs when it opens one, and was rebuilt. Those checks don't read the whole file. Check
  the storage under the data directory, and run `bitbm25.verify` on the index.
- **`excluded_fraction` above `dead_percent_threshold` after a VACUUM.** The fraction is over the
  whole index, while the threshold applies to each segment, so the fraction alone doesn't prove
  that a segment past the threshold was left unmerged. A skipped merge is one cause. See
  [`maintenance_work_mem`](#maintenance_work_mem).
- **`segments` growing from one VACUUM to the next.** Flushes of the pending list may add segments
  faster than merges remove them, or VACUUM may be skipping merges. See
  [`maintenance_work_mem`](#maintenance_work_mem).
- **`metapage_bytes` above half of `metapage_capacity`.** Past half, a writer extends the index
  file instead of claiming scattered free pages. Look for long-running writers, and run `VACUUM`,
  which frees the claims of writers that died.
- **`pending_rows` staying above 16,384, or `pending.bytes` above `max_mutable_segment_size`.**
  When an insert leaves the list over either threshold, the inserter flushes the list if it can
  take the index's structure lock at once. Over four times either threshold, the inserter waits for
  the lock, checks again, and flushes. Every query searches the list until then.
- **Free disk space.** Watch the data directory, which holds the cache files, and each
  tablespace's `pgsql_tmp`, which holds build scratch files.

## Capacity planning

### Disk

Each server holds the index pages and its own cache files. A cache file holds exactly its
segment's bytes. The pages hold the segment bytes too, plus page headers, exclusions, the pending
list, the manifest, and retired and free pages. Plan for at least twice the segment bytes on every
server, primary and standbys alike.

The README's measurements give these sizes:

| Measurement | Result | Source |
|---|---|---|
| ParadeDB's Wikipedia benchmark, 4,640,493 articles | 2,450 MB of index pages plus cache files | [pg/README.md, Benchmark](../pg/README.md#benchmark) |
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
- A build writes its segments to the tablespace's `pgsql_tmp` first, merges them there, then copies
  the result into index pages and writes each segment's cache file. The scratch files exist beside
  the new index until the build ends.

### Memory

Memory under load is not measured yet. These are the consumers:

- A build gives the leader and each worker a share of `maintenance_work_mem` for its builder. A
  builder writes a segment file each time it passes its share. The merge at the end of a build
  doesn't follow that budget. Its memory grows with the number of rows and the size of the largest
  term.
- A VACUUM merge runs only when it fits in `maintenance_work_mem`, or in `autovacuum_work_mem` in
  an autovacuum worker when that is set. VACUUM skips a merge that doesn't fit.
- An aggregate computed in the index may use four times `work_mem`. Past that it fails with
  `agg-memory-exceeded`.
- Each backend that searches the index builds a segment of the pending rows in memory, and builds
  it again when it searches after the list has changed. Under steady inserts, that costs up to
  `max_mutable_segment_size` of text analysis per backend per change. Neither
  `max_mutable_segment_size` nor the 16,384-row threshold bounds a backend's memory, since the list
  can grow past both before a flush runs.
- A parallel scan's leader passes the pending rows' segment to its workers through shared memory
  when it is at most `bitbm25.parallel_pending_bytes`, 64 MB by default. Otherwise the participant
  that claims it builds it. The setting limits the transfer, not the leader's memory, since the
  leader builds the segment's bytes before it checks their size.
- Cache files are mapped, so their pages sit in the operating system's page cache, shared by every
  backend.

### WAL

For an index on a permanent table, each segment page goes to WAL as a full-page image, so a build,
a flush of the pending list, or a merge writes WAL in proportion to the segment bytes it produces.
Large builds and merges therefore send standbys a burst of WAL. At `wal_level = minimal`, a build
into a file that its own transaction created writes no page WAL, and Postgres syncs the file or
logs it whole at commit, as it does for its own indexes. Indexes on unlogged and temporary tables
write no WAL.

## Backup and restore

Base backups and point-in-time recovery restore the pages of an index on a permanent table as they
restore any index. The tests build streaming standbys from base backups.

Cache files need no backup, and recovery doesn't read them. A physical backup copies
`$PGDATA/bitbm25_cache` unless you leave it out. A cache file's name holds the checksum of its
segment's bytes, so a copied file is used only for the segment it was made from. A restored server
rebuilds any missing cache file from the pages. When the restored server runs on a new timeline,
the first backend that opens or builds a cache file deletes the copied ones. You can leave
`$PGDATA/bitbm25_cache` out of a file-level backup.

After a restore:

1. Run `/usr/local/bin/bitbm25-prewarm.sh`, so the first queries build no cache file, and check that
   it exits with status 0.
2. To check every page chain, every checksum and every cache file, run
   `SELECT bitbm25.verify('<index>');` on each index. The role needs `EXECUTE` on `bitbm25.verify`,
   which is revoked from `PUBLIC`, and the `SELECT` privilege that `index_info` needs. Use
   `deep => false` for a faster check that skips re-encoding every term.

A logical dump with `pg_dump` is not tested. Restoring one runs `CREATE EXTENSION` and each
`CREATE INDEX`, which builds the index again from its table.

After a crash, an unlogged table is empty, and its bitbm25 index is empty and valid.

## Maintenance

### VACUUM

VACUUM, and autovacuum, do the index's upkeep:

- The bulk-delete pass flushes the pending list and excludes the rows the table is removing.
- The cleanup pass flushes the pending list again, merges segments as the engine's merge plan says
  and the merge budget allows, moves retired pages that no snapshot can read to the free list,
  deletes their cache files, and frees the page claims of writers that died.

`VACUUM (INDEX_CLEANUP OFF)` skips both passes. Under the default `INDEX_CLEANUP AUTO`, Postgres
skips the bulk-delete pass when few heap pages have dead rows, and still runs the cleanup pass. A
later VACUUM that runs the bulk-delete pass excludes the rows that were left.

Deleted rows count toward BM25 statistics until VACUUM merges their segment away. VACUUM rewrites a
segment once more than `dead_percent_threshold` of its rows are excluded, 0.2 by default, when the
merge fits its budget.

### `maintenance_work_mem`

- **Builds.** `CREATE INDEX` and `REINDEX` split `maintenance_work_mem` among the leader's and the
  workers' builders. The final merge of a build doesn't follow it. Postgres plans the workers from
  `max_parallel_maintenance_workers` or the table's `parallel_workers`.
  `bitbm25.enable_parallel_build = off` builds serially.
- **VACUUM merges.** A merge that needs more than `maintenance_work_mem`, or `autovacuum_work_mem`
  in an autovacuum worker, is skipped without an error, and its deleted rows wait. If
  `excluded_fraction` stays above `dead_percent_threshold` after VACUUM, raise the setting for the
  session that runs VACUUM, or set `autovacuum_work_mem`, and run VACUUM again.
- **Merge options.** Without `partition_by`, `target_segment_count` stops a VACUUM merge that would
  leave fewer segments than the target. With `partition_by`, it sets the number of key ranges at
  the next build, and VACUUM doesn't use it. `max_merged_segment_size` limits which segments a
  merge combines. Both options can leave a segment past the threshold unmerged. `REINDEX` clears
  the deleted rows in every case.

### Rebuild without downtime

To rebuild an index with the same definition, run `REINDEX INDEX CONCURRENTLY <index>`. Postgres
builds a copy beside it while writes go on, then swaps the copy in. If the rebuild fails, the old
index keeps serving, and Postgres can leave an invalid copy whose name ends in `_ccnew`. Drop that
copy with `DROP INDEX CONCURRENTLY` before you try again.

To change the definition of a standalone index, such as its tokenizer, `positions` or columns,
build the new index beside the old one with `retired = true`, check it, then switch the two in one
transaction. A guarded script does all three. For `positions` on one field, the HINT of
[`phrase-needs-positions`](../pg/docs/errors/phrase-needs-positions.md) is this script, written
from the catalog for that index. For other changes, adapt this one with your schema, table and
index names and the new definition:

```sql
CREATE INDEX CONCURRENTLY docs_new ON public.docs USING bitbm25 (title, body)
	WITH (positions = true, retired = true);

DO $swap$
BEGIN
	IF NOT EXISTS (
		SELECT FROM pg_catalog.pg_index i
		JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid
		WHERE i.indexrelid = pg_catalog.to_regclass('public.docs_new')
			AND i.indrelid = 'public.docs'::regclass
			AND i.indisvalid
			AND 'retired=true' = ANY (c.reloptions)
	) THEN
		RAISE EXCEPTION 'public.docs_new is missing, not valid or not retired';
	END IF;
	ALTER INDEX public.docs_new SET (retired = false);
	ALTER INDEX public.docs_idx SET (retired = true);
	ALTER INDEX public.docs_idx RENAME TO docs_idx_retired;
END
$swap$;

DROP INDEX CONCURRENTLY public.docs_idx_retired;
```

Save it as `swap.sql` and run it with `psql -v ON_ERROR_STOP=1 -f swap.sql`. Don't add
`--single-transaction`, because `CREATE INDEX CONCURRENTLY` and `DROP INDEX CONCURRENTLY` can't run
inside a transaction block. Each step fails without harm to the serving index:

- If the build fails, `ON_ERROR_STOP` ends the script and the old index keeps serving. The failed
  build may have left an invalid `docs_new`, or nothing. Check with
  `SELECT indexrelid::regclass, indisvalid FROM pg_index WHERE indexrelid = to_regclass('public.docs_new');`.
  If that returns an invalid index, drop it with `DROP INDEX CONCURRENTLY public.docs_new`, then run
  the script again.
- The `DO` block is one transaction. It changes nothing unless `docs_new` is an index on
  `public.docs`, valid and retired. Otherwise both `retired` settings change and the old index is
  renamed, together.
- The drop names the old index by its new name, which exists only if the `DO` block committed. Run
  without `ON_ERROR_STOP`, the drop finds no such index and fails, and the serving index stays.

Two live indexes on the searched column make `==>` fail with `index-settings-conflict` when their
fields disagree on the analyzer, the search analyzer, `k1` or `b`. That is why the new index starts
retired. `pg/t/042_concurrently.pl` tests both concurrent builds under concurrent inserts, updates
and deletes, and then the switch.

This switchover is for a standalone index. An index on a partition can't be switched alone, and
Postgres can't build an index on a partitioned table concurrently. Build the partitioned index
again instead, or follow Postgres's procedure for building each partition's index and attaching it
in [`CREATE INDEX`](https://www.postgresql.org/docs/18/sql-createindex.html#SQL-CREATEINDEX-CONCURRENTLY).

An `ALTER INDEX ... SET` that changes what the build recorded makes queries fail with
`reindex-required` until the index is rebuilt. The build records each text field's analysis
options, `k1`, `b`, `positions` and `position_gaps`, the covered columns, `engine_tuning`,
`order_field` and `partition_by`. Inserts and VACUUM go on with the options the index was built
with. A change that leaves the effective value the same, such as an index-level option that a
column's own option overrides, needs no rebuild. To change a recorded option without failing
queries, use the switchover above, not `ALTER INDEX ... SET` followed by `REINDEX`.

### Useful settings

- `bitbm25.enable_matcher_scan = off` turns a query that would scan and test every row of the
  table into an error.
- `session_preload_libraries = 'pg_bitbm25'` loads the library at connection. Until the library
  loads, Postgres doesn't check `bitbm25.` settings, and at load it drops a misspelt one with a
  warning.

### Documented limits

[Limits this round](../pg/README.md#limits-this-round) lists every limit. These affect operations:

- Only heap tables can have a bitbm25 index.
- A table under steady inserts pays for pending-row analysis in every backend that searches it.
  Lower `max_mutable_segment_size` on such tables, or expect slower queries.
- Idle pooled connections can hold the disk space of deleted cache files.
- Many writers in flight, or many writers that crashed since the last VACUUM, can fill the
  metapage, and writes then fail with `bitbm25 metapage is full`.
- Temporary tables, `pg_upgrade`, and databases created from a template that has an index are not
  tested.
- Write throughput under load and memory are not measured yet.
