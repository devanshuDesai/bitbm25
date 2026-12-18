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

Nothing; raises `index-corrupted` naming the first problem. It checks the stamps and CRCs of the current manifest's segments, their exclusions, the pending list and the descriptor, the current segments' cache files on disk on this server, and the engine's checks of each segment. It can't check the maps of cache files that backends already hold. For a partitioned index, run it on each partition's index.

## Example

```sql
SELECT bitbm25.verify('posts_body_idx');
SELECT bitbm25.verify('posts_body_idx', deep => false);
```

## Errors

`index-corrupted`, `not-a-bitbm25-index`, `permission-denied` (needs SELECT on the table or the index's columns).
