# operator-without-index

## Message

==> on <table>.<column> needs a bitbm25 index on that column

## SQLSTATE

42704 / 0A000

## Causes

`==>` is only answered by a bitbm25 index scan: the column has no bitbm25 index, a partial index doesn't cover the query, or `==>` was used outside a WHERE clause.

## Diagnose

\d <table>; EXPLAIN the statement.

## Fix

CREATE INDEX ON <table> USING bitbm25 (<column>); or add the partial index's predicate to the query.

## Example

```
ERROR:  ==> on t.body needs a bitbm25 index on that column
HINT:  CREATE INDEX ON t USING bitbm25 (body)  See bitbm25 error operator-without-index.
```
