# bitbm25.cache_bytes

## Signature

```sql
bitbm25.cache_bytes(index regclass) RETURNS bigint
```

VOLATILE, PARALLEL UNSAFE; EXECUTE revoked from PUBLIC.

## Arguments

- `index`: a bitbm25 index.

## Returns

The sum of the lengths of the regular files in the index's cache directory on this server: its cache files, plus temporary files of builds and files of merged-away segments not yet removed. Deleted files that a backend still maps, and entries that can't be read, don't count. 0 when the directory doesn't exist or can't be read. The disk space the files take can differ from their lengths. It doesn't tell which segments have a cache file.

## Example

```sql
SELECT pg_size_pretty(bitbm25.cache_bytes('posts_body_idx'));
```

## Errors

`not-a-bitbm25-index`, `permission-denied`.
