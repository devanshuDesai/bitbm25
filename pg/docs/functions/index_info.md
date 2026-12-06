# bitbm25.index_info

## Signature

```sql
bitbm25.index_info(index regclass) RETURNS jsonb
```

STABLE, PARALLEL RESTRICTED.

## Arguments

- `index`: a bitbm25 index.

## Returns

What the index is and holds: `index`, `table`, `extension_version` (running), `formats` (`layout`, `descriptor`, `segment`), `retired`, `options` (`stored` as written, `built` from the descriptor), `fields` (name, column, analyzers, k1, b, positions, gaps), `columns` (kind, type, typmod, collation), `order_field`, `json_paths` (`count`, the first 1000; under row-level security `first` is null with `hidden`), `generation`, `segments` (count, rows, excluded, bytes, the first 64 with their schema identity), `pending` (rows, bytes, `max_mutable_segment_size`), `merge_debt` (excluded fraction, `dead_percent_threshold`), `metapage` (claims, bytes, capacity) and `cache` (files, bytes).

## Example

```sql
SELECT bitbm25.index_info('posts_body_idx') -> 'segments';
```

## Errors

`not-a-bitbm25-index`, `permission-denied` (needs SELECT on the table or every indexed column).
