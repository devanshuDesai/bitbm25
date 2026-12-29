# score-unbound

## Message

winnow.score can't find the scan it belongs to

## SQLSTATE

0A000

## Causes

A winnow.score(t.ctid) call (with or without options; winnow.max_score and winnow.explain_score too) the planner couldn't bind to t's scan: in a correlated subquery, inside a function the planner doesn't see into, over a join whose ==> takes its query text from the other side under a plan that doesn't search t once per outer row (an outer join with t on the outer side), or in a query whose ==> are all on other tables. Or an `ORDER BY` that reads one of them on t, anywhere in the sort expression, in a query with no `==>` on t at all: refused at planning (no scan of t scores its rows), whatever plan would scan t. Planning knows only that t has no `==>`, not whether another table has one, so this is the id an order by a score of t raises; outside an `ORDER BY`, a query with no `==>` at all raises score-without-search.

## Diagnose

EXPLAIN VERBOSE shows winnow.score_bound(t.ctid, K) for bound calls.

## Fix

Call winnow.score(t.ctid) in the select list or ORDER BY of the query whose WHERE clause has the ==> on t. For a score per joined row, search inside a LATERAL subquery: `.. CROSS JOIN LATERAL (SELECT .., winnow.score(ctid) FROM t WHERE col ==> outer.text ..)`.

## Example

```
ERROR:  winnow.score can't find the scan it belongs to
HINT:  Call winnow.score in the select list of the query that has the ==>; for a score per joined row, search inside a LATERAL subquery: .. CROSS JOIN LATERAL (SELECT .., winnow.score(ctid) FROM t WHERE col ==> outer.text ..)  See winnow error score-unbound.
```
