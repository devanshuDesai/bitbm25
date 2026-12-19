# bitbm25.prewarm

## Signature

```sql
bitbm25.prewarm(index regclass, mode text DEFAULT 'cache') RETURNS bigint
```

VOLATILE, PARALLEL UNSAFE; EXECUTE revoked from PUBLIC.

## Arguments

- `index`: a bitbm25 index.
- `mode`: `'cache'` builds each current segment's missing cache file from the index's pages and reads the files through, so that the operating system's page cache can hold them (nothing pins them there); `'all'` also reads every block of the index into shared buffers, as `pg_prewarm` does.

## Returns

The bytes it read: the sizes of the cache files it read, plus `pg_relation_size(index)` with `'all'`. It covers the segments the index has when it runs, and skips a file that a concurrent VACUUM removes. Completion doesn't mean that every file stays in memory. A later flush, merge or VACUUM, or the operating system evicting a file, can leave a later query a file to build or read.

## Example

```sql
SELECT pg_size_pretty(bitbm25.prewarm('posts_body_idx'));
SELECT bitbm25.prewarm('posts_body_idx', 'all');
```

## Errors

`invalid-input` (a mode other than `'cache'` or `'all'`), `not-a-bitbm25-index` (also a partitioned index: prewarm each partition's), `permission-denied` (no `SELECT` on the table or the index's columns), `reindex-required` (an unsupported metapage layout, descriptor encoding, analysis version or segment version, in any segment; prewarm doesn't decode exclusions), `io-error` (a cache file that can't be written or read; one a concurrent `VACUUM` removed is skipped).
