# bitbm25.index_info_text

## Signature

```sql
bitbm25.index_info_text(index regclass) RETURNS text
```

STABLE, PARALLEL RESTRICTED (LANGUAGE sql).

## Arguments

- As `index_info`.

## Returns

`jsonb_pretty(bitbm25.index_info(index))`, for people.

## Example

```sql
SELECT bitbm25.index_info_text('posts_body_idx');
```

## Errors

As `index_info`.
