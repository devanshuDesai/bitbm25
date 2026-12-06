# bitbm25.explain_query_text

## Signature

```sql
bitbm25.explain_query_text(index regclass, query text, field text DEFAULT NULL, path text[] DEFAULT NULL) RETURNS text
```

STABLE, PARALLEL SAFE (LANGUAGE sql).

## Arguments

- As `explain_query`.

## Returns

`jsonb_pretty(bitbm25.explain_query(...))`: the same content as indented text, for people.

## Example

```sql
SELECT bitbm25.explain_query_text('posts_body_idx', 'apple', 'body');
```

## Errors

As `explain_query`.
