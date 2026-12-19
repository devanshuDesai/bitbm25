# bitbm25.index_info

## Signature

```sql
bitbm25.index_info(index regclass) RETURNS jsonb
```

STABLE, PARALLEL RESTRICTED.

## Arguments

- `index`: a bitbm25 index.

## Returns

What the index is and holds: `index`, `table`, `extension_version` (running), `formats` (`layout`, `descriptor`, `segment`), `retired`, `options` (`stored` as written, `built` from the descriptor), `fields` (name, column, analyzers, k1, b, positions, gaps), `columns` (kind, type, typmod, collation), `order_field`, `partition_by` (null without the option; else its `columns`, the range `count`, `ranges` with each one's `lower` and `upper` key, as arrays of the key columns' values (the first range has no lower, the last no upper; both null under row-level security, with `hidden`) and the `rows` of the segments placed in it, `null_rows`, the range of keys with a NULL, and `unplaced_rows`, the rows of segments whose stored key bounds don't name a single range: none for a one-column key, whose builds, flushes and merges keep each segment in one range; a key of several columns can leave some where a cut falls inside a segment's first-column bounds, even when all its rows lie in one range; pending rows are in none of them), `json_paths` (`count`, the first 1000; under row-level security `first` is null with `hidden`), `generation`, `segments` (count, rows, excluded, bytes, the first 64 with their schema identity), `pending` (rows, bytes, `max_mutable_segment_size`), `merge_debt` (excluded fraction, `dead_percent_threshold`), `metapage` (claims, bytes, capacity) and `cache` (files, bytes).

## Example

```sql
SELECT bitbm25.index_info('posts_body_idx') -> 'segments';
```

## Errors

`not-a-bitbm25-index`, `permission-denied` (needs SELECT on the table or every indexed column), `reindex-required` (an unsupported metapage layout, descriptor encoding or analysis version, or a segment version in a segment it opens: the first 64 it lists, or every one with `partition_by` ranges; it doesn't decode exclusions).
