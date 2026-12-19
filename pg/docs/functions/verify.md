# bitbm25.verify

## Signature

```sql
bitbm25.verify(index regclass, deep boolean DEFAULT true) RETURNS void
```

VOLATILE, PARALLEL UNSAFE; EXECUTE revoked from PUBLIC (grant it as for amcheck).

## Arguments

- `index`: a bitbm25 index.
- `deep`: true re-encodes every term of every segment (about a tenth of a build); false checks checksums and layout only.

## Returns

Nothing. It stops at the first problem and raises an error that names it. It checks the page stamps and CRCs of the current manifest's segments and their exclusions, the stamps and entry CRCs of the pending list, and the descriptor's page stamps and encoding. It compares each current segment's cache file on disk on this server with the segment's CRC, building the file first if there is none, and runs the engine's checks on each segment. It can't check the maps of cache files that backends already hold. For a partitioned index, run it on each partition's index.

## Example

```sql
SELECT bitbm25.verify('posts_body_idx');
SELECT bitbm25.verify('posts_body_idx', deep => false);
```

## Errors

`index-corrupted` for damage, `io-error` when a cache file can't be read or built, `reindex-required` for an index in a format this version can't read (it checks each segment's pages and existing cache file against their checksums first, so damage found there is reported as `index-corrupted` before the format), `not-a-bitbm25-index`, `permission-denied` (needs SELECT on the table or the index's columns).
