# query-array-form-unsupported

## Message

==> ALL (..) isn't a TIN form: not supported

==> ANY (..) whose array references a column: not supported

## SQLSTATE

0A000

## Causes

`col ==> ANY (array)` is one leaf whose query is the OR of the array's elements, evaluated once per execution (a constant, a parameter, a stable expression). Refused at planning:

- `==> ALL (<array>)`, which TIN doesn't have (`==> ALL (SELECT ..)` answers, each row of the subquery a query);
- an array that references a column (this row's, or another table's in a join): it can't be a scan-level leaf;
- `==> ANY (..)` in an outer join's `ON` clause or a `NOT EXISTS` subquery, which a join node would evaluate.

## Diagnose

The message names the form; EXPLAIN raises it.

## Fix

For `ANY`, `EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE col ==> q.t)` returns exactly `= ANY`'s TRUE rows. For `ALL`, `NOT EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE NOT (col ==> q.t))`: it differs from `= ALL` only when an element is NULL (`= ALL` is then NULL, never TRUE; the rewrite skips the NULL element). In a join's `ON`, write an `OR` of `==>`s, or move the `ANY` to `WHERE`.

## Example

```
ERROR:  ==> ALL (..) isn't a TIN form: not supported
HINT:  Rewrite with unnest: EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE col ==> q.t) for ANY; the docs page gives the ALL form and its NULL-element caveat.  See bitbm25 error query-array-form-unsupported.
```
