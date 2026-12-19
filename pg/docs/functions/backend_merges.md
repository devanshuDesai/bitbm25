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
    structure_waits bigint, structure_wait_ms double precision)
```

VOLATILE, PARALLEL RESTRICTED. Added in 0.1.1 (`ALTER EXTENSION pg_bitbm25 UPDATE`).

## Arguments

None.

## Returns

One row: this backend's inserter merges since it started, over all bitbm25 indexes. An index with
`merge_on_insert` makes one attempt at the end of each statement whose rows flushed its pending
list, and every attempt is counted once, however it ends:

- `attempts`: the sum of the nine outcomes that follow.
- `merges`: a run of segments was merged and published.
- `no_run`: no run was worth merging, or none fit the memory budget.
- `deferred_planning`: the attempt stopped at one of its bounds (the manifest's size, the
  `maintenance_work_mem` budget for planning, or a limit on the work one attempt does), leaving
  the merge to a later statement.
- `skipped_busy`: another backend (a `VACUUM`, or another inserter's merge) held the index's merge
  lock.
- `output_over_cap`: the merged segment would have passed the inserter's size cap.
- `interrupted`: a cancel or timeout arrived during the attempt, which left its merge; the
  statement then ends with that error.
- `publish_busy`: publishing waited for the structure lock and gave up.
- `refused`: a concurrent change (a `VACUUM`) changed an input before publication, so the merge was
  thrown away.
- `errored`: an error ended the attempt and its statement.

The `left_*` columns count the runs planning passed over, by reason (a member over the cap, a
member with deleted rows excluded, an entry whose bounds weren't read, the index's
`target_segment_count`, a single segment, an input with no cache file, a damaged cache file, over
the memory budget). `probes`, `maps`, `prepares` and `examined_bytes` count planning's work;
`extended_blocks` the blocks merges added to the index's file; `release_deferred` the cancelled
merges whose pages were left for `VACUUM` to free. `publish_wait_ms` and `plan_ms` are the time
spent; `merge_lock_wait_ms` is this backend's time waiting for merge locks it blocks on (a
`VACUUM`'s; an inserter never waits for one). `flushed_segments` and `flushed_bytes` are the
segments this backend's flushes published and their size; `structure_waits` and
`structure_wait_ms` its inserts' waits for an index's structure lock.

It reads counters in the backend's memory and no index: read before and after a statement in the
same session, the difference is exactly what that statement did.

## Example

```sql
ALTER INDEX posts_body_idx SET (merge_on_insert = true);
SELECT attempts, merges FROM bitbm25.backend_merges();   -- 0, 0
INSERT INTO posts (body) SELECT repeat('word ', 100000) FROM generate_series(1, 50);
SELECT attempts, merges FROM bitbm25.backend_merges();   -- 1, 1 if that insert flushed and merged
```

## Errors

None.
