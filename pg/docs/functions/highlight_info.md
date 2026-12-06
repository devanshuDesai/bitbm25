# bitbm25.highlight_info

## Signature

```sql
bitbm25.highlight_info(document text, query text DEFAULT NULL, <analysis options>) RETURNS jsonb
```

STABLE, PARALLEL SAFE.

## Arguments

- As `highlight`.

## Returns

What `highlight` marks, as data: `{"marks": [[start, end, [part, ..]], ..], "parts": [..], "truncated": bool, "read_bytes": n, "document_bytes": n}`; byte offsets, half-open; the marks merged as `highlight` wraps them. `truncated` and `read_bytes` say where a stacking analyzer stopped.

## Example

```sql
SELECT bitbm25.highlight_info('fuji apple', query => 'apple OR "fuji apple"');
```

## Errors

As `highlight`, without the NOTICE (the data says it).
