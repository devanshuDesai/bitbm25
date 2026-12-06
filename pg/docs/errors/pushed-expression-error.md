# pushed-expression-error

## Message

what raised the error on a stored value, e.g. `percentile value 1.5 is not between 0 and 1`

## SQLSTATE

Postgres's own for the cause (`22012` division by zero, `2201G` an invalid `width_bucket` argument, `22008` a date or time out of range, `22003` a numeric result out of range); `22000` when the cause has no closer one.

## Causes

A `GROUP BY` key expression or an aggregate argument computed in the index raised an error on a value stored in a row the statement sees, as Postgres raises it evaluating the same expression on that row.

## Diagnose

The DETAIL names the cause and the function. Run the expression over the table to find the row.

## Fix

Fix the data or the expression (`NULLIF(divisor, 0)`, a fraction between 0 and 1, a `WHERE` that leaves the row out).

## Example

```
ERROR:  percentile value 1.5 is not between 0 and 1
DETAIL:  cause = percentile-out-of-range, function = percentile_cont
HINT:  The pushed GROUP BY expression raised this on a stored value, as Postgres would on that row; check the data or the expression.  See bitbm25 error pushed-expression-error.
```
