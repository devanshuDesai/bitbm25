# Internal functions

These functions of schema `bitbm25` are written by the planner or used by tests; calling them directly is not supported.

## Signature

- `bitbm25.score_bound(tid, bigint)`: `bitbm25.score(ctid)` bound to one scan (`EXPLAIN VERBOSE` shows it).
- `bitbm25.leaf(bigint, int)`: a `==>`'s value for the scan's current row, where it stays in the scan's quals.
- `bitbm25.highlight_bound`, `bitbm25.highlight_ansi_bound`, `bitbm25.highlight_info_bound`, `bitbm25.snippet_bound`, `bitbm25.snippets_bound`, `bitbm25.snippet_positions_bound`: a highlight or snippet call bound by the planner support function to the statement's `==>` texts (`queries text[]`), the index (`index oid`), its column (`attno int2`) and a jsonb path (`path text[]`).
- `bitbm25.test_*`: present only in test builds (`pg_test`, `injection_points`).

## Arguments

The planner fills them in; see the public function each one stands for.

## Returns

What the public function returns.

## Example

```sql
EXPLAIN (VERBOSE, COSTS OFF) SELECT bitbm25.highlight(body) FROM posts WHERE body ==> 'apple';
-- Output: bitbm25.highlight_bound(body, '<b>', '</b>', ARRAY['apple'], ...)
```

## Errors

`score-unbound`, `leaf-unbound` when called outside the plan the planner wrote them into.
