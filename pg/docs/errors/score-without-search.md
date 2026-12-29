# score-without-search

## Message

winnow.score requires a winnow index scan in the same query

## SQLSTATE

0A000

## Causes

winnow.score(ctid), with or without options, winnow.max_score or winnow.explain_score was called in a query with no `==>` at all, whatever plan scans the table: a winnow scan that only filters (a table with no `==>` whose conditions the index evaluates) scores nothing and doesn't count. An `ORDER BY` that reads one of them is refused at planning with score-unbound instead.

## Diagnose

EXPLAIN the statement.

## Fix

Call winnow.score(t.ctid) in a query whose WHERE has a ==> on t.

## Example

```
ERROR:  winnow.score requires a winnow index scan in the same query
HINT:  ...  See winnow error score-without-search.
```
