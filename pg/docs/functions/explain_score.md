# bitbm25.explain_score

## Signature

```sql
bitbm25.explain_score(tid) RETURNS jsonb
```

STABLE, PARALLEL UNSAFE.

## Arguments

- `tid`: the row's `ctid`, of a table a `==>` searches.

## Returns

How the row's score (the relation's scoring policy, with the fields' own `k1` and `b`) adds up:

```
{"value": <the score>, "sum": <the f64 sum>, "arithmetic": "f64 reference",
 "leaves": [{"field", "query", "weighting", "truth", "terms": [{"term", "weight", "tf", "length",
             "avglen", "n", "df", "idf", "k1", "b", "contribution"}], "sum"}, ..]}
```

One entry per leaf of the scan's predicate, in its order: a constant-score leaf has `"constant"` and no terms; a `bitbm25.disjunction_max` child says `"taken"` (only the best child holding a TRUE leaf counts); `term_add`/`term_replace` terms are a leaf of their own (`"pseudo": true`). `query` is the leaf's text as written (an `ANY`'s elements joined by ` | `); `weighting` is `bm25` or `constant`; `truth` is true, false or null (UNKNOWN). `sum` is the sum of what is shown, computed in `f64`; `value` is the score the row gets, which can differ from `sum` rounded to `real` in the last place (the scan sums in `real`). Keys may be added, as ParadeDB says of its own.

Under row-level security, the statistics computed over every row (`df`, `n`, `avglen` and `idf`) are null, and the top level has `"hidden": "row-level security"`, as in `explain_query`. The row's own `tf` and `length`, the weights, `k1`, `b`, each `contribution`, the sums and the score stay. A term's `contribution` is shown because `bitbm25.score` of a query of that term alone returns the same number, so hiding it would protect nothing. Over a partitioned table or an inheritance parent, the parent's row-level security decides, as Postgres applies only the parent's policies to the rows a query reads through it; a partition or child queried by its own name is under its own.

It keeps its table's scan on the one index's own plan, off the plans that combine indexes (intersect, union, bitmap sources); with `==>` on several bitbm25 indexes it is refused (`query-unsupported`).

## Example

```sql
SELECT id, bitbm25.explain_score(ctid) FROM posts WHERE body ==> 'apple pie' ORDER BY bitbm25.score(ctid) DESC LIMIT 3;
```

## Errors

`score-without-search` in a query with no `==>`, whatever plan scans the table (a bitbm25 scan that only filters doesn't count); `score-unbound` in an `ORDER BY` on a table with no `==>` (refused at planning, anywhere in the sort expression), where only other tables have a `==>`, and wherever the planner can't bind the call to its table's scan (a correlated subquery); `query-unsupported` when its table's `==>` are on several bitbm25 indexes.
