# bitbm25.expand_synonyms

## Signature

```sql
bitbm25.expand_synonyms(index regclass, field text, words text, rules text[], mode text DEFAULT 'all', max_alternatives int DEFAULT 32) RETURNS text
```

STABLE, PARALLEL SAFE.

## Arguments

- `index`, `field`: the text field whose search analyzer matches the words (`field` NULL with one text field).
- `words`: the query words.
- `rules`: Solr-format synonym rules.
- `mode`: `all` (every word) or `any`.
- `max_alternatives`: the most alternatives one run may expand to (1 to 4096).

## Returns

TINQL for `words` with each matched run replaced by `[alternative ...]`, for `field ==> ...`.

## Example

```sql
SELECT * FROM posts WHERE body ==> bitbm25.expand_synonyms('posts_body_idx', NULL, 'tv stand', ARRAY['tv, television']);
```

## Errors

`synonym-rule-invalid`, `synonym-argument-invalid`, `synonym-too-many-alternatives`.
