# bitbm25.max_score

## Signature

```sql
bitbm25.max_score(tid) RETURNS real
```

STABLE, PARALLEL UNSAFE.

## Arguments

- `tid`: the row's `ctid`, of a table a `==>` searches.

## Returns

The highest score of the relation's scoring policy (its `score` calls' `dense_ratio`, `term_add` and `term_replace`, with the fields' own `k1` and `b`) among the rows the snapshot sees that the scan's `==>` predicate matches (other quals aren't applied, as in TIN). The same value for every row of one execution; NULL when no row matches. `score(ctid) / max_score(ctid)` gives a score in [0, 1].

Computed once per execution, on the first call: best-first from the index when the scan computes the policy's score (the default policy, or `dense_ratio` alone), else by scoring every matching row.

## Example

```sql
SELECT id, bitbm25.score(ctid) / bitbm25.max_score(ctid) AS relative
FROM posts WHERE body ==> 'apple pie' ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

## Errors

`score-unbound` outside a bitbm25 scan of the row's table; `score-without-search` when the table has no `==>`.
