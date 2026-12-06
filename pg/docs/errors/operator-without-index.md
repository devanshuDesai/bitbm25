# operator-without-index

## Message

==> on <table>.<column> needs a bitbm25 index on that column

==> can only be used with a bitbm25 index scan

## SQLSTATE

42704 / 0A000

## Causes

`==>` is only answered by a bitbm25 index: the column has no bitbm25 index, a partial index doesn't cover the query, or `==>` was used outside the clauses an index scan answers.

An index answers a `==>` in a `WHERE` clause or a join's `ON` clause. These shapes call the operator itself and raise `==> can only be used with a bitbm25 index scan` (0A000):

- a select-list column: `SELECT p.body ==> a.topics FROM ..`;
- `ORDER BY`, `GROUP BY`, `HAVING` or a window expression holding `==>`;
- `RETURNING` of `INSERT`, `UPDATE` or `DELETE`, and a `MERGE` action's condition;
- a `==>` in a correlated subquery that Postgres doesn't pull up, whose document column is the outer query's row (it reaches the subquery as a parameter, not a column an index covers).

## Diagnose

\d <table>; EXPLAIN the statement.

## Fix

CREATE INDEX ON <table> USING bitbm25 (<column>); or add the partial index's predicate to the query.

For a match outside `WHERE`, search in a subquery's `WHERE` over the searched table, joined back by its key:

```sql
SELECT a.id, p.id,
       EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics) AS matches
FROM authors a, posts p;
```

## Example

```
ERROR:  ==> on t.body needs a bitbm25 index on that column
HINT:  CREATE INDEX ON t USING bitbm25 (body)  See bitbm25 error operator-without-index.
```

```
ERROR:  ==> can only be used with a bitbm25 index scan
HINT:  Use ==> in a WHERE clause on a column a bitbm25 index covers: CREATE INDEX ON <table> USING bitbm25 (<column>). For a match outside WHERE (a select-list column, ORDER BY, HAVING, RETURNING), search in a subquery's WHERE instead: EXISTS (SELECT 1 FROM t t2 WHERE t2.id = t.id AND t2.col ==> <query>).  See bitbm25 error operator-without-index.
```
