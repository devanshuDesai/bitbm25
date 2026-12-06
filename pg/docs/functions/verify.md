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

Nothing; raises `index-corrupted` naming the first bad chain. Every chain's stamps and CRCs, the cache files' bytes, and the engine's checks of each segment.

## Example

```sql
SELECT bitbm25.verify('posts_body_idx');
SELECT bitbm25.verify('posts_body_idx', deep => false);
```

## Errors

`index-corrupted`, `not-a-bitbm25-index`, `permission-denied` (needs SELECT on the table or the index's columns).
