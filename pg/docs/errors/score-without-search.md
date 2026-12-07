# score-without-search

## Message

bitbm25.score requires a bitbm25 index scan in the same query

## SQLSTATE

0A000

## Causes

bitbm25.score(ctid), with or without options, bitbm25.max_score or bitbm25.explain_score was called in a query with no `==>` at all, whatever plan scans the table: a bitbm25 scan that only filters (a table with no `==>` whose conditions the index evaluates) scores nothing and doesn't count. An `ORDER BY` that reads one of them is refused at planning with score-unbound instead.

## Diagnose

EXPLAIN the statement.

## Fix

Call bitbm25.score(t.ctid) in a query whose WHERE has a ==> on t.

## Example

```
ERROR:  bitbm25.score requires a bitbm25 index scan in the same query
HINT:  ...  See bitbm25 error score-without-search.
```
