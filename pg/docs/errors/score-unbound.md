# score-unbound

## Message

bitbm25.score can't find the scan it belongs to

## SQLSTATE

0A000

## Causes

A bitbm25.score(t.ctid) call the planner couldn't bind to t's scan: in a correlated subquery, or inside a function the planner doesn't see into.

## Diagnose

EXPLAIN VERBOSE shows bitbm25.score_bound(t.ctid, K) for bound calls.

## Fix

Call bitbm25.score(t.ctid) in the select list or ORDER BY of the query whose WHERE clause has the ==> on t.

## Example

```
ERROR:  bitbm25.score can't find the scan it belongs to
HINT:  Call bitbm25.score(t.ctid) in the select list or ORDER BY of the query ...  See bitbm25 error score-unbound.
```
