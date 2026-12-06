# query-unsupported

## Message

<construct> is not supported yet

## SQLSTATE

0A000

## Causes

A query shape pg_bitbm25 doesn't plan yet: `==>` on a partitioned table or an inheritance parent, with `TABLESAMPLE`, in `INSERT ... ON CONFLICT`, or a matcher scan over an expression or partial index under row-level security.

Query text from another table (`p.body ==> a.topics`) is not raised since query shape (piece 3): the planner binds such a `==>` to its index (`bitbm25.match_bound`), and every join plans.

## Diagnose

The message names the construct.

## Fix

Rewrite the statement without it.

## Example

```
ERROR:  ==> with TABLESAMPLE is not supported yet
HINT:  Rewrite the statement without it; ...  See bitbm25 error query-unsupported.
```
