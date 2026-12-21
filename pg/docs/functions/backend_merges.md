# bitbm25.backend_merges

## Signature

```sql
bitbm25.backend_merges() RETURNS TABLE (
    attempts bigint, merges bigint, no_run bigint, deferred_planning bigint, skipped_busy bigint,
    output_over_cap bigint, interrupted bigint, publish_busy bigint, refused bigint, errored bigint,
    left_over_cap bigint, left_excluded bigint, left_barrier bigint, left_under_target bigint,
    left_singleton bigint, left_not_cached bigint, left_damaged bigint, left_over_budget bigint,
    release_deferred bigint, probes bigint, maps bigint, prepares bigint, examined_bytes bigint,
    extended_blocks bigint, publish_wait_ms double precision, plan_ms double precision,
    merge_lock_wait_ms double precision, flushed_segments bigint, flushed_bytes bigint,
    structure_waits bigint, structure_wait_ms double precision, publication_waits bigint,
    publication_wait_ms double precision)
```

VOLATILE, PARALLEL RESTRICTED. Added in 0.1.1 (`ALTER EXTENSION pg_bitbm25 UPDATE`).

## Arguments

None.

## Returns

One row: this backend's inserter merges since it started, over all bitbm25 indexes. An index with
`merge_on_insert` makes one attempt at the end of each statement whose rows flushed its pending
list (see "How it stores and maintains the index" in the README), and every attempt is counted
once, however it ends:

- `attempts`: the sum of the nine outcomes that follow.
- `merges`: a run of segments was merged and published.
- `no_run`: no run was worth merging, or none fit the memory budget.
- `deferred_planning`: the attempt left its merge to a later statement without error: the
  manifest is over 4 MiB encoded, planning's own estimate or the metadata of the segments it must
  map doesn't fit `maintenance_work_mem`, the attempt reached its work limit (64 mapped segments,
  256 probes, 4 prepared runs, or twice the cap in bytes read), this backend doesn't hold the
  index's current descriptor in memory (another backend published a new jsonb path and none of
  this backend's rows has used it), the cache's stamp isn't this server's, or the manifest had
  grown by the time publication checked the merge's estimate again.
- `skipped_busy`: another backend (a `VACUUM`, or another inserter's merge) held the index's merge
  lock, which an inserter only tries.
- `output_over_cap`: the merged segment would have passed the inserter's cap, or its scratch files
  twice the cap. The cap is the smaller of four times `max_mutable_segment_size` and
  `max_merged_segment_size`.
- `interrupted`: a cancel, a termination or a timeout arrived during the attempt, which left its
  merge and gave its claimed pages back; the statement then ends with that error.
- `publish_busy`: publishing polled for the structure lock 16 times (about 135 ms) and gave up,
  discarding the merged segment.
- `refused`: an input or its exclusions had changed since planning (a `VACUUM`'s bulk delete), so
  the swap was refused and the merged segment discarded. The attempt also logs, at `LOG`, `a
  merge's swap was refused`.
- `errored`: an error ended the attempt and its statement.

The `left_*` columns count the runs planning passed over, by reason: `left_over_cap` (a member over
the cap), `left_excluded` (a member with deleted rows excluded), `left_barrier` (an entry whose
bounds weren't read, which no run crosses), `left_under_target` (the index's
`target_segment_count` would be undercut), `left_singleton` (one segment), `left_not_cached` (an
input with no cache file in this backend, which an inserter never builds), `left_damaged` (a
damaged cache file) and `left_over_budget` (the run's estimate over `maintenance_work_mem`).
`probes`, `maps`, `prepares` and `examined_bytes` count planning's work; `extended_blocks` the
blocks merges added to the index's file; `release_deferred` the attempts that ended with pages they
had claimed still recorded as in flight (an error ended them, or the metapage had no room to
record the release), which `VACUUM` frees later. `publish_wait_ms` is the time publication waited
for the structure lock and `plan_ms` the time spent planning; `merge_lock_wait_ms` is this
backend's time waiting for merge locks it blocks on (a `VACUUM`'s; an inserter never waits for
one). `flushed_segments` and `flushed_bytes` are the segments this backend's flushes published and
their encoded size; `structure_waits` and `structure_wait_ms` its waits for an index's structure
lock, which a flush past four times its threshold, an insert of a new jsonb path and a merge's
publication each make; `publication_waits` and `publication_wait_ms` the merges' waits alone. A
wait begins when the lock is busy at the first try: a lock taken at once is no wait (while
`publish_wait_ms` also counts the time of that first try), and a wait counts however it ends,
with the lock, given up, or cancelled.

It reads counters in the backend's memory and no index: read before and after a statement in the
same session, the difference is exactly what that statement did. They start at 0 with the backend,
and a transaction's abort doesn't take back a merge it published or an attempt it counted.

## Example

```sql
ALTER INDEX posts_body_idx SET (merge_on_insert = true);
SELECT attempts, merges FROM bitbm25.backend_merges();   -- 0, 0
INSERT INTO posts (body) SELECT repeat('word ', 100000) FROM generate_series(1, 50);
SELECT attempts, merges FROM bitbm25.backend_merges();   -- 1, 1 if that insert flushed and merged
```

## Errors

None.
