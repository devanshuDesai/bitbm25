# pushed-expression-error

## Message

Postgres's own message for the error, e.g. `division by zero`, `lower bound cannot equal upper bound`

## SQLSTATE

Postgres's own for the cause:

| Cause | SQLSTATE | Message |
|---|---|---|
| `division-by-zero` | 22012 | division by zero |
| `float-overflow` | 22003 | value out of range: overflow |
| `float-underflow` | 22003 | value out of range: underflow |
| `integer-out-of-range` | 22003 | smallint out of range (`int2` operators), integer out of range (`int4` operators, `width_bucket`), bigint out of range (`int8` operators) |
| `nan-operand` | 2201G | operand, lower bound, and upper bound cannot be NaN |
| `count-not-positive` | 2201G | count must be greater than zero |
| `bounds-equal` | 2201G | lower bound cannot equal upper bound |
| `bounds-infinite` | 2201G | lower and upper bounds must be finite |
| `timestamp-out-of-range` | 22008 | timestamp out of range |
| `stride-not-positive` | 22008 | stride must be greater than zero |
| `origin-infinite` | 22008 | origin out of range |
| `interval-out-of-range` | 22008 | interval out of range |
| `percentile-out-of-range` | 22003 | percentile value %g is not between 0 and 1 (C's `%g` of the fraction; `NaN`, `Infinity`) |

## Causes

A `GROUP BY` key expression computed in the index (`width_bucket`, `date_bin`, `date_trunc`,
`::date`, the `floor(...)` histogram forms, integer division) raised an error on a value stored in a
row the statement sees, as Postgres raises it evaluating the same expression on that row. Rows the
statement doesn't see (deleted, not yet committed) never reach the expression.

A `percentile_cont` or `percentile_disc` computed in the index has a fraction outside [0, 1] (or
NaN). As in Postgres, one fraction raises for every output row (even a group whose inputs are all
NULL, or the one row of a statement without `GROUP BY` that matches nothing); an array of fractions
raises only for a group with non-NULL inputs, at its first such fraction.

## Diagnose

The DETAIL names the cause and the Postgres function. Run the expression over the table to find the
row.

## Fix

Fix the data or the expression (`NULLIF(divisor, 0)`, bounds that differ, a `WHERE` that leaves the
row out).

## Example

```
ERROR:  lower bound cannot equal upper bound
DETAIL:  cause = bounds-equal, function = width_bucket
HINT:  The pushed GROUP BY expression or aggregate raised this on a stored value, as Postgres would on that row; check the data or the expression.  See bitbm25 error pushed-expression-error.
```
