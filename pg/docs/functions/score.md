# bitbm25.score

## Signature

```sql
bitbm25.score(tid) RETURNS real
bitbm25.score(tid, dense_ratio real, k1 real DEFAULT NULL, b real DEFAULT NULL,
              term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL) RETURNS real
```

Two functions: a plain `score(ctid)` is the first, and any option makes the call the second. `dense_ratio` has no default there, so the two never take the same arguments: a call with other options writes `dense_ratio => NULL` (TIN's `tin.full_score(ctid, k1, b)` is `score(ctid, dense_ratio => NULL, k1 => .., b => ..)`). Postgres expands a function's defaults while it parses and plans every call, which would cost a plain top 10 11% more planning.

STABLE, PARALLEL SAFE.

## Arguments

- `tid`: the row's `ctid`, of a table a `==>` searches.
- `dense_ratio` (finite, at least 0): a term is dense when its document frequency in its field is at least `dense_ratio` times the field's rows; a dense term contributes nothing unless the query pins it (an explicit `^`, `^1.0` included) or `term_add` names it. With `dense_ratio` given, the index's `score_stop_words` contribute nothing either. `dense_ratio > 1` elides nothing but the stop words. `bitbm25.score(ctid, dense_ratio => 0.1)` is TIN's default `tin.score`; NULL elides nothing, TIN's `tin.full_score`; Lead rounds that function's inputs, so its scores can differ from these, which are BM25's to a `real`'s precision, by several percent.
- `k1` (0 to 10000), `b` (0 to 1): BM25's parameters for this call, for every field it scores; NULL takes each field's own.
- `term_add`: texts analyzed with each scored field's index analyzer; a term a leaf already scores keeps its weight and is pinned, any other is added with weight 1, counted once per row where some leaf on that field holds.
- `term_replace`: the same texts in place of the field's own scored terms.

Options are constants, parameters or expressions of them and nonvolatile functions (`$1::real`, `least($1, 0.5)`), evaluated once per execution as an index scan's runtime keys are. Postgres can turn an outer query's column, or an uncorrelated subquery such as `(SELECT 2::real)`, into a parameter, and the option then works. An option that still reads a column after planning, calls a volatile function or holds a SubPlan is refused. `dense_ratio`, `term_add` and `term_replace` must be the same in every `score` call on one relation (they are its scoring policy); `k1` and `b` may differ per call. Matching never changes: only the score does.

## Returns

The row's exact BM25 score for the `==>` on its table. The ordinary leaves the row satisfies add their BM25 scores, each with its own field's statistics (the whole index's, rows hidden by row-level security included). Boosts, constant scores and `disjunction_max` change how the leaves combine, and negative boosts can make a score negative. NULL for a row rechecked after a concurrent update (READ COMMITTED). A row with no scored term left scores exactly 0, unless a constant score (`^=`) gives it one. A `==>` outside `WHERE` and `ON` (a select-list column, a `FILTER`) adds nothing to the score and restricts no row.

The planner drops options that are NULL constants, and `k1` or `b` constants that it can show equal every scored field's own value. It can't show that over a partitioned table, beside a join-bound `==>`, when the scored fields' values differ, or when the leaves are on several indexes. A parameter or other expression stays an option even when it evaluates to NULL, as `$1` does in a generic plan. A call left with no option, or with `dense_ratio` alone, is the scan's own score. An eligible ordered scan can stop early for `ORDER BY` it with a `LIMIT`, and other plans can examine every candidate. Other options can rescore each returned row and sort above the scan; if runtime `k1` and `b` leave no override (NULL, or the field's own value) and the scan already computes the requested policy, a row scan reuses the scan's score, and the plan can still contain the sort. A matcher scan always rescores a retained variant, from the heap row's text; a row scan that rescores reads the index.

A call left with any option keeps its table's scan on the one index's own plan: not a plan that combines indexes (an intersect or union with other indexes as sources, or another Postgres index as a bitmap source), which scores with the defaults. Over several bitbm25 indexes, such options and `explain_score` are refused (`query-unsupported`), even `k1` and `b` equal to the indexes' own, so use plain `score(ctid)` there.

## Example

```sql
SELECT id, bitbm25.score(ctid) AS s FROM posts WHERE body ==> 'apple pie' ORDER BY s DESC LIMIT 10;
SELECT id FROM posts WHERE body ==> 'the apple pie' ORDER BY bitbm25.score(ctid, dense_ratio => 0.1) DESC LIMIT 10;
SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2.0) FROM posts WHERE body ==> 'apple pie';
```

## Errors

`score-without-search` in a query with no `==>`, whatever plan scans the table (a bitbm25 scan that only filters doesn't count); `score-unbound` in an `ORDER BY` on a table with no `==>` (refused at planning, anywhere in the sort expression), where only other tables have a `==>`, and wherever the planner can't bind the call to its table's scan (a correlated subquery); `score-option-out-of-range`, `score-option-conflict` (`term_add` with `term_replace`, or either beside `bitbm25.disjunction_max`), `score-option-not-constant`, `score-options-differ`.
