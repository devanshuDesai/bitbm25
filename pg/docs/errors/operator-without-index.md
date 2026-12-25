# operator-without-index

## Message

==> on <table>.<column> needs a bitbm25 index on that column

==> can only be used with a bitbm25 index scan

## SQLSTATE

42704 / 0A000

## Causes

`==>` is only answered by a bitbm25 index: the column has no bitbm25 index, a partial index doesn't cover the query, or `==>` was used outside the clauses an index scan answers.

Over a partitioned table or an inheritance parent, each partition (or child) is searched through its own bitbm25 index, so every one the query doesn't prune needs one, as Postgres's partitioned indexes give it (`CREATE INDEX ON <parent> USING bitbm25 (..)`). The message names the partition without one: a partition attached after `CREATE INDEX ON ONLY <parent>` that never got its own, or an inheritance child (or the inheritance parent itself, whose own rows are searched through its own index).

An index answers a `==>` in a `WHERE` clause or a join's `ON` clause. These shapes call the operator itself and raise `==> can only be used with a bitbm25 index scan` (0A000):

- a select-list column: `SELECT p.body ==> a.topics FROM ..`;
- `ORDER BY`, `GROUP BY`, `HAVING` or a window expression holding `==>`;
- an aggregate's `FILTER`, unless the index computes the whole aggregate. It never does without a `WHERE`, nor under `SELECT DISTINCT` or grouping sets, over a join or over a partitioned table. Where the `WHERE` has no `==>` of its own, that depends on costs;
- `RETURNING` of `INSERT`, `UPDATE` or `DELETE`, and a `MERGE` action's condition;
- a `==>` in a correlated subquery that Postgres doesn't pull up, whose document column is the outer query's row (it reaches the subquery as a parameter, not a column an index covers);
- a `==>` over a `UNION ALL` whose arms Postgres flattens into the outer query, `SELECT .. FROM (SELECT id, body FROM t UNION ALL SELECT id, body FROM t) u WHERE u.body ==> ..` (one table can stand in two arms, and their scans couldn't be told apart);
- over an inheritance parent, a `==>` whose query text comes from another table, in a join clause the join itself evaluates (a hash or merge join, the parent outside a `LEFT JOIN`, a semi- or anti-join): the children's indexes belong to no index of the parent that could say how to analyze each row. A nested loop that passes the query text into each child's scan answers it, but which join Postgres picks depends on costs. Over a partitioned table the same join answers: the planner binds the clause to `bitbm25.match_bound_part`, which analyzes each row with its own partition's index.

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

For a join over an inheritance parent, search in a subquery that the query text reaches as a parameter (`OFFSET 0` keeps Postgres from flattening it), or partition the table declaratively:

```sql
SELECT d.id, x.t FROM docs d
LEFT JOIN (SELECT p.id, q.t FROM q CROSS JOIN LATERAL (SELECT id FROM docs WHERE body ==> q.t OFFSET 0) p) x ON x.id = d.id;
```

For a `UNION ALL`, put the `==>` in each arm's own `WHERE`: Postgres then plans each arm as a query of its own, searched through the index.

```sql
SELECT id FROM t WHERE body ==> 'w1' UNION ALL SELECT id FROM t WHERE body ==> 'w2';
```

For a partition without an index: `CREATE INDEX ON <partition> USING bitbm25 (<column>)` (with the parent index's definition), then `ALTER INDEX <parent index> ATTACH PARTITION <new index>`.

## Example

```
ERROR:  ==> on t.body needs a bitbm25 index on that column
HINT:  CREATE INDEX ON t USING bitbm25 (body)  See bitbm25 error operator-without-index.
```

```
ERROR:  ==> can only be used with a bitbm25 index scan
HINT:  Use ==> in a WHERE clause on a column a bitbm25 index covers: CREATE INDEX ON <table> USING bitbm25 (<column>). For a match outside WHERE (a select-list column, ORDER BY, HAVING, RETURNING), search in a subquery's WHERE instead: EXISTS (SELECT 1 FROM t t2 WHERE t2.id = t.id AND t2.col ==> <query>).  See bitbm25 error operator-without-index.
```
