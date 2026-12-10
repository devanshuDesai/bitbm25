# query-unsupported

## Message

<construct> is not supported yet

## SQLSTATE

0A000

## Causes

A query shape pg_bitbm25 doesn't plan yet: `==>` with `TABLESAMPLE`, in `INSERT ... ON CONFLICT`, a matcher scan over an expression or partial index under row-level security, or `bitbm25.max_score` over a partitioned table or an inheritance parent (each partition's index scores against its own statistics, so one maximum over all of them would compare scores of different collections).

A score over a partitioned table or an inheritance parent also raises this id when the database's pg_bitbm25 objects lack the function it binds to (`bitbm25.score_bound_part` and its kin, created by this version's extension script): the message names the function, and the hint says to recreate the extension.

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
