# operator-without-index

## Message

==> on <table>.<column> needs a bitbm25 index on that column

==> has no bitbm25 index to read its left side with

## SQLSTATE

42704 / 0A000

## Causes

`==>` reads its left side as a bitbm25 index of that column does, and there is no such index: the column has none, a partial index doesn't cover the query, or the planner can't tell which table's column the left side is. There is no default analyzer: the answer would change when someone creates the index.

Over a partitioned table or an inheritance parent, each partition (or child) is searched through its own bitbm25 index, so every one the query doesn't prune needs one, as Postgres's partitioned indexes give it (`CREATE INDEX ON <parent> USING bitbm25 (..)`). The message names the partition without one: a partition attached after `CREATE INDEX ON ONLY <parent>` that never got its own, or an inheritance child (or the inheritance parent itself, whose own rows are searched through its own index).

In a `WHERE` or `ON` clause a scan of the index answers the `==>` on a column of a table that the same query level reads. Anywhere else, in a correlated subquery whose document is a column of the outer query's row, on the row that an `INSERT` writes (`RETURNING`, `ON CONFLICT DO UPDATE`, `excluded`, a policy's or view's check), and on the output of a subquery or CTE that Postgres plans on its own, in `WHERE` too, the planner binds it to the index of its column as `bitbm25.match_bound`, which tests each row. These call the operator itself, and raise `==> has no bitbm25 index to read its left side with` (0A000) at the first row that reaches it:

- a left side that no index of its table holds: a column without one, a constant, a trigger's `WHEN`, a `CHECK` constraint, PL/pgSQL's `NEW.body`;
- outside `WHERE` and `ON`, a column whose only index is partial, with a predicate that `WHERE` doesn't imply, or retired;
- outside `WHERE` and `ON`, a column that two indexes read differently: with another analyzer, search analyzer or `position_gaps` (in a `WHERE` this is [index-settings-conflict](index-settings-conflict.md));
- outside `WHERE` and `ON`, a column of a partitioned table whose parent has no valid index: none, or one made `ON ONLY` it to which not every partition's index is attached. In a `WHERE` the partitions' own indexes are enough;
- `==> ALL (<array>)`, and `==> ANY (..)` on an outer query's row, the row an `INSERT` writes or a subquery's output;
- a `==>` in the select list of a subquery on the nullable side of an outer join that only the outer query's `WHERE` reads: `.. LEFT JOIN (SELECT id, coalesce(body ==> 'w1', false) AS m FROM t) s ON .. WHERE s.m IS NOT TRUE`. Name `s.m` in the outer select list too, and it answers;
- the output of a subquery or CTE that Postgres plans on its own (one with `LIMIT`, `DISTINCT` or `GROUP BY`, or `MATERIALIZED`), unless the output column is plainly a column of one table that is not partitioned, and that table's indexes read it as above (for a partial one, the subquery's own `WHERE` must imply the predicate). An expression, an aggregate, a set operation's output and a data-modifying statement's `RETURNING` aren't: write the `==>` inside;
- in a correlated subquery that Postgres doesn't pull up, a document of the outer query's row that the rules above leave without an index (for a partial one, the outer query's `WHERE` must imply the predicate), and further: of a partitioned table where the outer query groups or aggregates and the subquery is in its select list or `HAVING` (a group's text may be that of rows in several partitions); one in a subquery that also has an `EXISTS` comparing the result of a `==>` (`EXISTS (SELECT 1 FROM f WHERE f.flag = (d.body ==> 'w1'))`) or calling a function or operator written in SQL, of which Postgres makes a second plan where a column's query level can't be told; and one in a function in `FROM` of a further subquery that Postgres pulls up (`FROM (SELECT u FROM unnest(ARRAY[d.body ==> 'w1']) u) s`);
- the row an `INSERT` writes, where the table's only index is partial (an `INSERT` has no `WHERE` to imply its predicate) or two indexes read the column differently;
- a `==>` in or over a `UNION ALL` whose arms Postgres flattens into the outer query, unless it is in an arm's own `WHERE`: `SELECT .. FROM (SELECT id, body FROM t UNION ALL SELECT id, body FROM t) u WHERE u.body ==> ..` (one table can stand in two arms, and their scans couldn't be told apart);
- over an inheritance parent, a `==>` outside `WHERE` and `ON`, and one whose query text comes from another table, in a join clause the join itself evaluates (a hash or merge join, the parent outside a `LEFT JOIN`, a semi- or anti-join): the children's indexes belong to no index of the parent that could say how to analyze each row. A nested loop that passes the query text into each child's scan answers it, but which join Postgres picks depends on costs. Over a partitioned table the same join answers: the planner binds the clause to `bitbm25.match_bound_part`, which analyzes each row with its own partition's index.

## Diagnose

\d <table>; EXPLAIN the statement.

## Fix

CREATE INDEX ON <table> USING bitbm25 (<column>); or add the partial index's predicate to the query.

Of two indexes that read the column differently, drop one or take it out of planning: `ALTER INDEX <index> SET (retired = true)`.

Where the planner can't tell the index (an outer query's group), search in a subquery's `WHERE` over the searched table, joined back by its key:

```sql
SELECT d.id, (SELECT count(*) FROM alerts a WHERE EXISTS (SELECT 1 FROM docs d2 WHERE d2.id = d.id AND d2.body ==> a.query)) AS alerts
FROM docs d;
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
ERROR:  ==> has no bitbm25 index to read its left side with
HINT:  The left side must be a column or expression that a bitbm25 index of its own table holds: CREATE INDEX ON <table> USING bitbm25 (<column>). A partial index counts only if WHERE implies its predicate, and two indexes that read the column differently count only once one is dropped or retired. Over what a subquery computes, write the ==> inside it; in a UNION ALL, in each arm's WHERE.  See bitbm25 error operator-without-index.
```
