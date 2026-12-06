# bitbm25.alias

## Signature

```sql
bitbm25.alias(value anyelement, name text) RETURNS anyelement
```

IMMUTABLE, PARALLEL SAFE, STRICT.

## Arguments

- `value`: the column (or expression) to index or search under another analysis.
- `name`: tells two analyses of one column apart; it changes nothing else.

## Returns

`value` itself. In an index definition and in a query alike, `bitbm25.alias(col, 'name')` is an index column of its own over `col`'s value, with its own analysis, statistics and positions: several analyses of one column (ParadeDB's `alias`).

## Example

```sql
CREATE INDEX posts_idx ON posts USING bitbm25
  (description, (bitbm25.alias(description, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3));
SELECT id FROM posts WHERE bitbm25.alias(description, 'grams') ==> 'sho';
```

## Errors

`operator-without-index` when no bitbm25 index has that alias (same column, same name) as a key column.
