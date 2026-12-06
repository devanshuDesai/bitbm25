# bitbm25.disjunction_max

## Signature

```sql
bitbm25.disjunction_max(preds boolean[], tie_breaker real DEFAULT 0.0) RETURNS boolean
```

IMMUTABLE, PARALLEL SAFE.

## Arguments

- `preds`: `ARRAY[p1, p2, ..]` of conditions, usually `==>` matches on one table.
- `tie_breaker`: how much the other elements' scores count, in [0, 1]: 0 is pure dis-max, 1 the `OR`'s sum. A constant, a parameter or a stable expression.

## Returns

SQL's `OR` of `preds`: true where any element is, NULL where none is true and one is NULL (or the array is NULL), else false. Written as `ARRAY[..]` over `==>` matches, a row scores its best element's score plus `tie_breaker` times the others' (ParadeDB's `disjunction_max`). Over elements whose scores are all negative (negative boosts) it takes the largest, as SQL's `greatest`, where Tantivy scores such a row 0. At most one tie-breaking dis-max nests inside another.

## Example

```sql
SELECT id, bitbm25.score(ctid) FROM posts
WHERE bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'], 0.3)
ORDER BY 2 DESC LIMIT 10;
```

## Errors

`dismax-tie-breaker-out-of-range` for a tie-breaker outside [0, 1], NULL, or varying by row; `query-too-many-leaves` for a tie-breaking dis-max nested three deep.
