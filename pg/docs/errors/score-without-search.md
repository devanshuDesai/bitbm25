# score-without-search

## Message

bitbm25.score requires a bitbm25 index scan in the same query

## SQLSTATE

0A000

## Causes

bitbm25.score(ctid) was called in a query with no bitbm25 scan of that table.

## Diagnose

EXPLAIN the statement.

## Fix

Call bitbm25.score(t.ctid) in a query whose WHERE has a ==> on t.

## Example

```
ERROR:  bitbm25.score requires a bitbm25 index scan in the same query
HINT:  ...  See bitbm25 error score-without-search.
```
