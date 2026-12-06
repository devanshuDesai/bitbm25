# bitbm25.cache_bytes

## Signature

```sql
bitbm25.cache_bytes(index regclass) RETURNS bigint
```

VOLATILE, PARALLEL UNSAFE; EXECUTE revoked from PUBLIC.

## Arguments

- `index`: a bitbm25 index.

## Returns

Bytes of the index's cache files in the data directory, what the index takes on disk beside `pg_relation_size`; 0 before any backend has mapped it.

## Example

```sql
SELECT pg_size_pretty(bitbm25.cache_bytes('posts_body_idx'));
```

## Errors

`not-a-bitbm25-index`, `permission-denied`.
