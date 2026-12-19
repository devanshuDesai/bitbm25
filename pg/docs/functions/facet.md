# bitbm25.facet

## Signature

```sql
bitbm25.facet(value anyelement) RETURNS jsonb          -- an aggregate
bitbm25.facet(value anyelement, top int) RETURNS jsonb
```

An ordinary aggregate (it runs without the index too); a bitbm25 aggregate scan computes the same buckets in the index (`bitbm25.enable_aggregate_scan`). PARALLEL UNSAFE, an aggregate's default.

## Arguments

- `value`: the value counted: `text`, `varchar`, `smallint`, `integer`, `bigint`, `boolean`, `date`, `timestamp`, `timestamptz`, `uuid`, a domain over one, or an array of one (each distinct non-NULL element once per row).
- `top`: the most buckets listed (the rest summed in `other`); the same in every row, not negative.

## Returns

`{"buckets": [{"key": <text>, "count": n}, ...], "other": n, "null": n}`: buckets by count descending, then key ascending (text by bytes, whatever the collation), at most `top` of them, `null` the rows whose value is NULL. No row: no bucket.

## Example

```sql
SELECT bitbm25.facet(category, 10) FROM posts WHERE body ==> 'apple';
```

## Errors

`facet-type-unsupported`, `facet-top-invalid`.
