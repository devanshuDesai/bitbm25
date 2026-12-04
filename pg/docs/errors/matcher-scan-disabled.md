# matcher-scan-disabled

## Message

the matcher scan is turned off, and the index can't narrow this query

## SQLSTATE

0A000

## Causes

A ==> sits under OR beside a restriction the index doesn't evaluate (or only inside such a restriction), so every row may match, and bitbm25.enable_matcher_scan is off.

## Diagnose

SHOW bitbm25.enable_matcher_scan; EXPLAIN shows Not Pushed Down.

## Fix

SET bitbm25.enable_matcher_scan = on (a heap scan testing each row), or rewrite the OR so each branch has a ==> or a covered column.

## Example

```
ERROR:  the matcher scan is turned off, and the index can't narrow this query
HINT:  SET bitbm25.enable_matcher_scan = on ...  See bitbm25 error matcher-scan-disabled.
```
