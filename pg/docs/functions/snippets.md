# bitbm25.snippets

## Signature

```sql
bitbm25.snippets(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>', max_num_chars int DEFAULT 150, "limit" int DEFAULT 5, "offset" int DEFAULT 0, sort_by text DEFAULT 'score', query text DEFAULT NULL) RETURNS text[]
```

STABLE, PARALLEL SAFE.

## Arguments

- As `snippet`, and:
- `limit`: the most fragments; `0` returns every fragment after `offset` (Tantivy's `select_top_fragments`).
- `offset`: fragments skipped first.
- `sort_by`: `score` (best first, ties to the earlier) or `position` (document order).

## Returns

`snippet`'s fragments, rendered as `snippet` renders the best; blank ones dropped; `{}` when none.

## Example

```sql
SELECT bitbm25.snippets(body, max_num_chars => 50, "limit" => 3) FROM posts WHERE body ==> 'apple';
```

## Errors

As `snippet`.
