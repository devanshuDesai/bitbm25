# bitbm25.backend_flushes

## Signature

```sql
bitbm25.backend_flushes() RETURNS bigint
```

VOLATILE, PARALLEL RESTRICTED.

## Arguments

None.

## Returns

The pending-list flushes this backend has published since it started, over all bitbm25 indexes:
an `INSERT` that took a pending list past `max_mutable_segment_size` (or its row threshold), and a
`VACUUM` run in this session that found rows pending. Read before and after a statement in the same
session, the difference is exactly the flushes that statement published. It reads one counter in
the backend's memory and no index, so a benchmark can attribute flushes to its own transactions
without slowing them.

## Example

```sql
SELECT bitbm25.backend_flushes();   -- 0
INSERT INTO posts (body) SELECT repeat('word ', 100000);
SELECT bitbm25.backend_flushes();   -- 1 if that insert flushed the pending list
```

## Errors

None.
