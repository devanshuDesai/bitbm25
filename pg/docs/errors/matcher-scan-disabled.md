# matcher-scan-disabled

## Message

the matcher scan is turned off, and the index can't narrow this query

## SQLSTATE

0A000

## Causes

bitbm25.enable_matcher_scan is off, and either a ==> sits under OR beside a restriction the index doesn't evaluate (or only inside such a restriction), so every row may match, or the query's ==> predicates need several bitbm25 indexes (no one index holds every column searched) in a tree that neither intersects nor unites them: such a query runs as a matcher scan.

## Diagnose

SHOW bitbm25.enable_matcher_scan; EXPLAIN shows Not Pushed Down.

## Fix

SET bitbm25.enable_matcher_scan = on (a heap scan testing each row), or rewrite the OR so each branch has a ==> or a covered column; for several indexes, create one bitbm25 index over every column the query searches.

## Example

```
ERROR:  the matcher scan is turned off, and the index can't narrow this query
HINT:  SET bitbm25.enable_matcher_scan = on ...  See bitbm25 error matcher-scan-disabled.
```
