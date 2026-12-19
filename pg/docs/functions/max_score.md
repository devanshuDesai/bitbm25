# bitbm25.max_score

## Signature

```sql
bitbm25.max_score(tid) RETURNS real
```

STABLE, PARALLEL SAFE. The planner runs the scan that supplies `max_score` in one process.

## Arguments

- `tid`: the row's `ctid`, of a table a `==>` searches.

## Returns

The highest score of the relation's scoring policy (its `score` calls' `dense_ratio`, `term_add` and `term_replace`, with the fields' own `k1` and `b`) among the rows the scan could return to you: the rows the snapshot sees that pass every condition on the table, row-level security's policies first, as `count(*)` counts them. A condition that reads `max_score` itself (`score(ctid) >= 0.5 * max_score(ctid)`) is the one it doesn't apply, since it can't decide its own rows. The same value for every row of one execution; NULL when no row qualifies. `max_score` evaluates those conditions again in a search of its own. When they give the same result on each evaluation, scores are nonnegative and `max_score` is positive, `score(ctid) / max_score(ctid)` is in [0, 1]. A volatile condition such as `random() < 0.5` can reject the scan's best row in the second evaluation, and the ratio can then pass 1. For a random sample, select the rows and their scores once in a `MATERIALIZED` CTE, then divide by `max` over that result.

This differs from TIN, whose `tin.max_score` reads every row the `==>` matches: here a row a policy hides, or another condition rejects, never counts, and no expression of the index is evaluated on a row before its security policies pass.

Computed once per execution, on the first call: best-first from the index when the scan computes the policy's score (the default policy, or `dense_ratio` alone), the first row that qualifies; else by scoring every row that qualifies.

It keeps its table's scan off the plans that combine indexes (intersect, union, bitmap sources): beside one bitbm25 index the index's own plan runs; with `==>` on several, a matcher scan over them, which scores every candidate.

## Example

```sql
SELECT id, bitbm25.score(ctid) / bitbm25.max_score(ctid) AS relative
FROM posts WHERE body ==> 'apple pie' ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

## Errors

`score-without-search` in a query with no `==>`, whatever plan scans the table (a bitbm25 scan that only filters doesn't count); `score-unbound` in an `ORDER BY` on a table with no `==>` (refused at planning, anywhere in the sort expression), where only other tables have a `==>`, and wherever the planner can't bind the call to its table's scan (a correlated subquery); `query-unsupported` when its table's `==>` are on several bitbm25 indexes and a filter sits beside them.
