# bitbm25.cache_bytes

## Signature

```sql
bitbm25.cache_bytes(index regclass) RETURNS bigint
```

VOLATILE, PARALLEL UNSAFE; EXECUTE revoked from PUBLIC.

## Arguments

- `index`: a bitbm25 index.

## Returns

Bytes of the regular files in the index's cache directory on this server: its cache files, plus temporary files of builds and files of merged-away segments not yet removed. Deleted files that a backend still maps don't count. 0 when the directory doesn't exist or can't be read. A build writes the cache files of the segments it publishes, so the value is not 0 just because no query has run.

## Example

```sql
SELECT pg_size_pretty(bitbm25.cache_bytes('posts_body_idx'));
```

## Errors

`not-a-bitbm25-index`, `permission-denied`.
