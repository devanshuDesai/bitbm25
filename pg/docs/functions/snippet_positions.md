# bitbm25.snippet_positions

## Signature

```sql
bitbm25.snippet_positions(document text, "limit" int DEFAULT NULL, "offset" int DEFAULT NULL, query text DEFAULT NULL) RETURNS int[]
```

STABLE, PARALLEL SAFE.

## Arguments

- `document`, `query`: as `snippet`.
- `limit`, `offset`: applied to the marks in document order (NULL: all, none).

## Returns

Every mark as a two-dimensional array `{{start, end}, ..}` of document byte offsets (half-open), overlapping marks merged, after `offset` and `limit`; NULL with no mark. pg_search's `pdb.snippet_positions` returns only the best fragment's marks, relative to that fragment's start: the two agree on a text shorter than one fragment.

## Example

```sql
SELECT bitbm25.snippet_positions('I like apples and apple pie', query => 'apple');  -- {{18,23}}
```

## Errors

As `snippet`.
