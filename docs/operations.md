# Operating pg_bitbm25

This guide is for the people who run Postgres servers with bitbm25 indexes. It covers failover,
replicas, monitoring, capacity, backups and routine maintenance. The SQL reference is
[pg/README.md](../pg/README.md).

## Where an index keeps its data

Most of this guide follows from one split. An index keeps its data in two places, and only one of
them is replicated and backed up.

- **Index pages** hold the segments, their exclusions of deleted rows, the pending list of new
  rows, and the manifest that names them. Every page is WAL-logged, with Generic WAL and full-page
  images. Crash recovery, streaming replicas, base backups and point-in-time recovery treat the
  pages as they treat any index's.
- **Cache files** hold a copy of each segment's bytes, so that every backend can map the segment
  and the operating system's page cache holds the only copy in memory. They live under
  `$PGDATA/bitbm25_cache/<tablespace oid>/<database oid>/<relfilenumber>-<incarnation>/`, in the
  data directory even when the index is in another tablespace. Cache files are not WAL-logged, and
  each server has its own.

The first backend that needs a segment and finds no cache file builds one. It copies the
segment's pages into a temporary file, verifies the copy, syncs it and renames it into place. A
cache file whose bytes are damaged is rebuilt from the pages, and the server log gets a line that
starts `bitbm25: rebuilding damaged cache file`.

The cache directory holds a `STAMP` file with the cluster's system identifier and its current
timeline. When either one changes, the first backend that opens a cache file deletes the whole
cache and starts a new one. A promotion, a point-in-time recovery, a restored backup that moves to
a new timeline, and `pg_rewind` all change the timeline.

## Failover and promotion

### What a promotion does to the cache

A promotion starts a new timeline. The first query on the promoted server that opens a cache file
deletes every cache file, and from then on, each segment is rebuilt from the index's pages by the
first backend that needs it. A standby that was prewarmed before the promotion loses that work.
`pg/t/020_replica.pl` tests this.

A restart that keeps the timeline keeps the cache files. Only the operating system's page cache
may be cold afterwards.

> **Warning:** A cancelled cache build removes its temporary file, so a cancelled query keeps none
> of the copy it made. If `statement_timeout` is shorter than the time to copy one segment, every
> query that needs that segment is cancelled before the copy finishes, and the server never warms
> up. Run the prewarm below with `statement_timeout = 0` before you send traffic.

`bitbm25.index_info` also builds missing cache files, for up to 64 segments of an index. A
monitoring query that calls it on a server that was just promoted pays for those builds.

### Prewarm the cache

`bitbm25.prewarm(index regclass, mode text DEFAULT 'cache') RETURNS bigint` makes every segment's
cache file ready, building a missing one from the index's pages, and reads it through. It returns
the bytes it read.

- `mode => 'cache'` builds and reads the cache files.
- `mode => 'all'` also reads every block of the index into shared buffers, as `pg_prewarm` does.

`EXECUTE` on `bitbm25.prewarm` is revoked from `PUBLIC`, so run it as a superuser or grant it. The
role also needs `SELECT` on each index's table. The function works on one database's indexes, so
run it in each database that has bitbm25 indexes. For a partitioned index, prewarm each
partition's index. The statement in the script below selects those.

This script prewarms every bitbm25 index on one server. Save it as
`/usr/local/bin/bitbm25-prewarm.sh` and set `PGHOST`, `PGPORT` and `PGUSER` so that `psql` reaches
this server as a superuser:

```sh
#!/bin/sh
# Builds and reads the bitbm25 cache files of every database on this server.
set -eu
psql -XAt -d postgres -c "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate" |
while IFS= read -r db; do
	installed=$(psql -XAt -d "$db" -c "SELECT count(*) FROM pg_extension WHERE extname = 'pg_bitbm25'")
	[ "$installed" = 1 ] || continue
	psql -XAtq -d "$db" \
		-c "SET statement_timeout = 0" \
		-c "SELECT sum(bitbm25.prewarm(c.oid::regclass)) FROM pg_class c JOIN pg_am a ON a.oid = c.relam WHERE a.amname = 'bitbm25' AND c.relkind = 'i'"
done
```

To check that a server is warm, run `EXPLAIN (ANALYZE)` on a typical query. The scan shows
`Cache Files Built: 0` when it built no cache file.

### Promote a server by hand

1. Promote the standby with `pg_ctl promote -D "$PGDATA"`, or with `SELECT pg_promote();`, which
   waits for the promotion to finish.
2. Run `/usr/local/bin/bitbm25-prewarm.sh` on the promoted server.
3. Run `EXPLAIN (ANALYZE)` on a typical query, and check for `Cache Files Built: 0`.
4. Send traffic to the promoted server.

If traffic has to arrive before step 2 finishes, queries build the segments they need themselves.
Keep `statement_timeout` for those queries longer than the time to copy one segment.

Run the same script on an old primary that you rebuild with `pg_rewind`, since the new timeline
wipes its cache too. After a restart, the script reads the cache files back into the operating
system's page cache.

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

A query on a standby returns exact results, or it fails with SQLSTATE 40001 for the client to
retry. It never returns wrong results. Both failures have the error id `replica-page-reused`:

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
initial copy and the apply worker fill. `pg/t/041_logical_subscriber.pl` checks that its answers
equal the publisher's.

### Retry on SQLSTATE 40001

Retry the whole transaction, a few times, with a short backoff. For a single statement in
autocommit mode, that means running the statement again. A retry sees the newer index state.

This Python example uses psycopg 3:

```python
import random
import time

import psycopg
from psycopg import errors

SEARCH = """
	SELECT id, bitbm25.score(ctid) AS score
	FROM posts
	WHERE body ==> %s
	ORDER BY score DESC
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

In a transaction that runs several statements, roll back and run every statement again. The same
code handles SQLSTATE 40001 from `SERIALIZABLE` transactions on the primary.

## Monitoring

### `bitbm25.index_info`

`bitbm25.index_info(index regclass) RETURNS jsonb` describes one index. The caller needs `SELECT`
on the table or on every indexed column. Under row-level security, it hides what statistics would
reveal, as `pg_stats` does. These keys matter for operations:

| Key | What it tells you |
|---|---|
| `extension_version`, `formats` | The running extension's version, and the index's metapage layout, descriptor and segment format versions |
| `segments.count`, `segments.rows`, `segments.excluded`, `segments.bytes` | The segments, their rows, the rows excluded as deleted, and the segments' bytes |
| `pending.rows`, `pending.bytes` | Rows in the pending list, which every query searches and every backend analyzes again after each insert |
| `merge_debt.excluded_fraction`, `merge_debt.dead_percent_threshold` | The share of rows excluded but not yet merged away, and the share past which VACUUM rewrites a segment |
| `metapage.claims`, `metapage.bytes`, `metapage.capacity` | Page claims of writers in flight, and how full the metapage is |
| `cache.files`, `cache.bytes` | The index's cache files on this server |
| `generation` | A counter that changes when the index's structure changes |

This query collects those keys for every bitbm25 index in the current database:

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
CROSS JOIN LATERAL bitbm25.index_info(c.oid::regclass) AS i
WHERE c.relkind = 'i';
```

`index_info` builds missing cache files for the segments it lists. On a standby or a server that
was just promoted, run the query after the prewarm.

### Cache size

`bitbm25.cache_bytes(index regclass) RETURNS bigint` returns the bytes of the index's cache files,
which is what the index takes on disk beside `pg_relation_size`. It is 0 before any backend has
mapped the index. `EXECUTE` is revoked from `PUBLIC`, so grant it to a monitoring role, or read
`cache.bytes` from `index_info`, which needs only `SELECT`.

A cache file holds exactly its segment's bytes. When `cache.bytes` is below `segments.bytes`, some
segments have no cache file on this server yet, and the next query that needs one builds it. When
`cache.bytes` is above `segments.bytes`, files of merged-away segments are waiting for removal.
VACUUM deletes them on the primary when it recycles their pages. On standbys, a sweep that each
backend runs at most once a minute removes them.

A backend lets go of the cache files of merged-away segments when it next opens the index. Until
then, an idle pooled connection can hold the disk space of deleted files, which a directory listing
no longer shows.

### `EXPLAIN (ANALYZE)` counters

`EXPLAIN (ANALYZE)` of a bitbm25 scan shows what the search and the heap did. The counters exist
only under `ANALYZE`. A role that may not see the table's statistics sees
`Engine Counters: hidden (row-level security)` in place of the engine's counters.

| Counter | What it tells you |
|---|---|
| `Segments`, `Segments Pruned` | Segments searched, and segments a filter on the `partition_by` key skipped |
| `Blocks Scored`, `Blocks Skipped By Bound`, `Blocks Skipped By Filter` | How much of the index the search read, and how much it skipped |
| `Rows Scored`, `Searches` | Rows the engine scored, and the searches the scan ran |
| `Heap Fetches`, `Heap Pages` | Rows and pages read from the table |
| `Cache Files Mapped`, `Cache Files Built` | Cache files this backend mapped and built during the scan. Builds on a warm server mean a cold cache. |
| `Pending Rows Searched` | Pending rows the scan searched |

### Wait events

pg_bitbm25 registers no wait events of its own. Index page reads go through Postgres's buffer
manager and show its usual wait events. Cache-file copies and a build's scratch files use plain
file I/O, which reports no wait event.

For long builds, `pg_stat_progress_create_index` names the phases: scanning table, merging
segments, and publishing segments. A build that takes at least
`bitbm25.build_summary_min_duration`, one minute by default, ends with a NOTICE that gives its
rows, segments, bytes, workers and seconds.

### What to alert on

- **SQLSTATE XX001 or XX002, error id `index-corrupted`.** Run `bitbm25.verify(index)`, then
  `REINDEX`.
- **SQLSTATE 54000 with `bitbm25 metapage is full`.** Too many claims of writers that died are
  recorded. Run `VACUUM` on the table.
- **SQLSTATE 58030, 58P01, 42501 or 53100, error id `io-error`.** A cache file or a build scratch
  file couldn't be read or written. Check free space and permissions in the data directory.
- **SQLSTATE 55000, error id `reindex-required`.** The index was built by another version of
  pg_bitbm25, or its `k1`, `b` or analysis options changed since the build. See
  [docs/versioning.md](versioning.md).
- **A rising rate of SQLSTATE 40001 on standbys.** See [Replicas](#replicas).
- **The log line `bitbm25: rebuilding damaged cache file`.** A cache file's bytes were damaged.
  Check the storage under the data directory.
- **`excluded_fraction` above `dead_percent_threshold` after a VACUUM.** VACUUM left a segment
  past the threshold unmerged. See [`maintenance_work_mem`](#maintenance_work_mem).
- **`segments` growing from one VACUUM to the next.** Merges aren't running.
- **`metapage_bytes` above half of `metapage_capacity`.** Past half, a writer extends the index
  file instead of claiming scattered free pages. Run `VACUUM`, which frees the claims of writers
  that died.
- **`pending_rows` staying above 16,384, or `pending.bytes` above `max_mutable_segment_size`.** An
  insert flushes the list once it passes either limit and the index's structure lock is free. At
  four times either limit, inserters wait for the lock and flush.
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

The n-gram tokenizers emit up to `ngram_max - ngram_min + 1` grams per character, and an index
grows by up to that factor.

The best estimate comes from your own data. Build the index on a sample, then compare
`pg_relation_size(index)` and `bitbm25.cache_bytes(index)` after a prewarm with the sample's size.

Leave room for growth on top of the steady size:

- A merge writes its output before its inputs go. The inputs' pages return to the free list at a
  later VACUUM, once no snapshot in the cluster may read them. Long transactions in any database,
  and standby feedback, delay that.
- The index file never shrinks except through `REINDEX`. Freed pages are reused.
- A build writes its segments to the tablespace's `pgsql_tmp` first, merges them there, then copies
  the result into index pages and seeds each segment's cache file. The scratch files exist beside
  the new index until the build ends.

### Memory

Memory under load is not measured yet. These are the consumers and their bounds:

- A build gives the leader and each worker a share of `maintenance_work_mem`. A builder writes a
  segment file each time it fills its share.
- A VACUUM merge may use `maintenance_work_mem`, or `autovacuum_work_mem` in autovacuum when it is
  set.
- An aggregate computed in the index may use four times `work_mem`. Past that it fails with
  `agg-memory-exceeded`.
- Each backend builds a segment of the pending rows in memory, and builds it again after every
  insert by anyone. Under steady inserts, that costs up to `max_mutable_segment_size` of text
  analysis per backend per change.
- A parallel scan's leader passes the pending rows' segment to its workers through shared memory,
  up to `bitbm25.parallel_pending_bytes`, 64 MB by default.
- Cache files are mapped, so their pages sit in the operating system's page cache, shared by every
  backend.

### WAL

Each segment page goes to WAL as a full-page image, so a build, a flush of the pending list, or a
merge writes WAL in proportion to the segment bytes it produces. Large builds and merges therefore
send standbys a burst of WAL. Under `wal_level = minimal`, a build into a file that its own
transaction created skips WAL, as Postgres's own index builds do.

## Backup and restore

The index pages are WAL-logged, so base backups and point-in-time recovery restore them as they
restore any index. The tests build streaming standbys from base backups.

Cache files need no backup. A restored server rebuilds a missing file from the pages, and a
restore that moves to a new timeline deletes the copied files on first use. You can leave
`$PGDATA/bitbm25_cache` out of a file-level backup.

After a restore:

1. Run `/usr/local/bin/bitbm25-prewarm.sh`, so the first queries build no cache file.
2. Run `SELECT bitbm25.verify('<index>');` on each index if you want to check every page chain and
   checksum. `EXECUTE` on `bitbm25.verify` is revoked from `PUBLIC`. Use `deep => false` for a
   faster check that skips re-encoding every term.

A logical dump with `pg_dump` is not tested. Restoring one runs `CREATE EXTENSION` and each
`CREATE INDEX`, which builds the index again from its table.

After a crash, an unlogged table is empty, and its bitbm25 index is empty and valid.

## Maintenance

### VACUUM

VACUUM, and autovacuum, do the index's upkeep:

- The bulk-delete pass flushes the pending list and excludes the rows the table is removing.
- The cleanup pass flushes the pending list again, merges segments as the engine's merge plan
  says, moves retired pages that no snapshot can read to the free list, deletes their cache files,
  and frees the page claims of writers that died.

`VACUUM (INDEX_CLEANUP OFF)` skips this work. The next ordinary VACUUM catches up.

Deleted rows count toward BM25 statistics until VACUUM merges their segment away. VACUUM rewrites a
segment once more than `dead_percent_threshold` of its rows are excluded, 0.2 by default.

### `maintenance_work_mem`

- **Builds.** `CREATE INDEX` and `REINDEX` split `maintenance_work_mem` among the leader and its
  workers. Postgres plans the workers from `max_parallel_maintenance_workers` or the table's
  `parallel_workers`. `bitbm25.enable_parallel_build = off` builds serially.
- **VACUUM merges.** A merge that needs more than `maintenance_work_mem`, or `autovacuum_work_mem`
  in an autovacuum worker, is skipped without an error, and its deleted rows wait. If
  `excluded_fraction` stays above `dead_percent_threshold` after VACUUM, raise the setting for the
  session that runs VACUUM, or set `autovacuum_work_mem`, and run VACUUM again. On an index with
  `target_segment_count` or `max_merged_segment_size`, those options can also leave such a
  segment unmerged. `REINDEX` clears the deleted rows in every case.

### Rebuild without downtime

To rebuild an index with the same definition, run `REINDEX INDEX CONCURRENTLY <index>`. Postgres
builds a copy beside it while writes go on, then swaps the copy in.

To change the definition, such as the tokenizer, `positions`, or the columns, build the new index
beside the old one with `retired = true`, then flip both in one transaction:

```sql
CREATE INDEX CONCURRENTLY docs_new ON docs USING bitbm25 (title, body) WITH (positions = true, retired = true);
BEGIN;
ALTER INDEX docs_new SET (retired = false);
ALTER INDEX docs_idx SET (retired = true);
COMMIT;
DROP INDEX CONCURRENTLY docs_idx;
```

Two live indexes whose fields' settings differ make `==>` fail with `index-settings-conflict`.
That is why the new index starts retired. A concurrent build that fails leaves an invalid index.
Drop it with `DROP INDEX CONCURRENTLY` and run the build again. `pg/t/042_concurrently.pl` tests
both builds under concurrent inserts, updates and deletes, and then the switchover.

After `ALTER INDEX ... SET` changes `k1`, `b` or an analysis option, queries fail with
`reindex-required` until the index is rebuilt. Inserts and VACUUM go on with the options it was
built with.

### Useful settings

- `bitbm25.enable_matcher_scan = off` turns a query that would scan and test every row of the
  table into an error.
- `session_preload_libraries = 'pg_bitbm25'` loads the library at connection. Until the library
  loads, Postgres doesn't check `bitbm25.` settings, and at load it drops a misspelt one with a
  warning.

### Documented limits

[Limits this round](../pg/README.md#limits-this-round) lists every limit. These affect operations:

- Only heap tables can have a bitbm25 index.
- A table under steady inserts pays for pending-row analysis in every backend. Lower
  `max_mutable_segment_size` on such tables, or expect slower queries.
- Idle pooled connections can hold the disk space of deleted cache files.
- Very many crashed writers since the last VACUUM fill the metapage, and writes fail with
  `bitbm25 metapage is full` until VACUUM runs.
- Temporary tables, `pg_upgrade`, and databases created from a template that has an index are not
  tested.
- Write throughput under load and memory are not measured yet.
