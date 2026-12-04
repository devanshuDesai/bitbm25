# query-unsupported

## Message

<construct> is not supported yet

## SQLSTATE

0A000

## Causes

A query shape pg_bitbm25 doesn't plan yet (for example query text from another table).

## Diagnose

The message names the construct.

## Fix

Rewrite the statement without it.

## Example

```
ERROR:  query text from another table is not supported yet
HINT:  Rewrite the statement without it; ...  See bitbm25 error query-unsupported.
```
