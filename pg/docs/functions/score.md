# bitbm25.score

## Signature

```sql
bitbm25.score(tid) RETURNS real
```

STABLE, PARALLEL UNSAFE.

## Arguments

- `tid`: the row's `ctid`, of a table a `==>` searches.

## Returns

The row's exact BM25 score for the `==>` on its table: the sum of the BM25 scores of the leaves the row satisfies, each with its own field's statistics (the whole index's, rows hidden by row-level security included). NULL for a row rechecked after a concurrent update (READ COMMITTED).

## Example

```sql
SELECT id, bitbm25.score(ctid) AS s FROM posts WHERE body ==> 'apple pie' ORDER BY s DESC LIMIT 10;
```

## Errors

`score-unbound` outside a bitbm25 scan of the row's table; `score-without-search` when the table has no `==>`.
