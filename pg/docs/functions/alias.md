# winnow.alias

## Signature

```sql
winnow.alias(value anyelement, name text) RETURNS anyelement
```

IMMUTABLE, PARALLEL SAFE, STRICT.

## Arguments

- `value`: the column (or expression) to index or search under another analysis.
- `name`: tells two analyses of one column apart; it changes nothing else.

## Returns

`value` itself. In an index definition and in a query alike, `winnow.alias(col, 'name')` is an index column of its own over `col`'s value, with its own analysis, statistics and positions: several analyses of one column (ParadeDB's `alias`).

## Example

```sql
CREATE INDEX posts_idx ON posts USING winnow
  (description, (winnow.alias(description, 'grams')) winnow_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3));
SELECT id FROM posts WHERE winnow.alias(description, 'grams') ==> 'sho';
```

## Errors

`operator-without-index` when no winnow index has that alias (same column, same name) as a key column.
