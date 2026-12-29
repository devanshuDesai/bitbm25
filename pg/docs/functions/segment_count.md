# winnow.segment_count

## Signature

```sql
winnow.segment_count(index regclass) RETURNS bigint
```

STABLE, PARALLEL SAFE. Added in 0.1.1 (`ALTER EXTENSION pg_winnow UPDATE`).

## Arguments

- `index`: a winnow index.

## Returns

The segments the index's manifest lists now, the count `index_info(index)->'segments'->'count'`
reports, without reading anything else. Rows still pending are in no segment.

It is the number to watch under `merge_on_insert`, which merges at most once a statement and
leaves a segment with deleted rows to `VACUUM`: a merge changes it when it publishes, a flush
raises it by one or more, and a merge in progress changes nothing until its swap.

## Example

```sql
SELECT winnow.segment_count('posts_body_idx');   -- 3
```

## Errors

- [not-a-winnow-index](../errors/not-a-winnow-index.md): `index` is not a winnow index.
- `permission denied`: as `index_info`, it needs SELECT on the index's table and the columns it
  covers.
- [replica-page-reused](../errors/replica-page-reused.md): on a standby, replay reused the pages of
  the list on each of three tries to read it. Run it again.
