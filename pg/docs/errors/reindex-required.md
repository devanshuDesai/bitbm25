# reindex-required

## Message

the index was built by another version of pg_bitbm25; run REINDEX (or: run REINDEX after changing ...)

## SQLSTATE

55000

## Causes

The index's stored format or options differ from what this version or its current options need. Every `==>` that the index would answer is refused then: in a `WHERE`, in a join, and wherever else the planner binds one to the index.

A covered column's type can change without a rebuild: Postgres keeps the index when a `numeric(10,2)` becomes `numeric`, and the index goes on holding two digits after the point. The DETAIL names the column and both types. Queries that filter without `==>` use the table's other plans until the rebuild. An `INSERT` or `UPDATE` of a number with more digits than the index holds is refused with this error.

## Diagnose

SELECT reloptions FROM pg_class WHERE oid = '<index>'::regclass;

SELECT pg_get_indexdef('<index>'::regclass); and, for a type, the error's DETAIL.

## Fix

REINDEX INDEX <index> (rebuilds every row; blocks writes while it runs; REINDEX CONCURRENTLY avoids the block).

## Example

```
ERROR:  run REINDEX after changing k1, b, analysis options or a column's type
DETAIL:  Index column 2 was built from numeric(10,2); the table's column is numeric now.
HINT:  REINDEX INDEX t_idx (rebuilds every row; blocks writes while it runs).  See bitbm25 error reindex-required.
```
