# score-option-not-constant

## Message

score option <name> is not fixed for the execution

## SQLSTATE

42601

## Causes

A `bitbm25.score` option (`dense_ratio`, `k1`, `b`, `term_add`, `term_replace`) is an expression that can vary by row: after planning it still reads a column, calls a volatile function (`random()`), or holds a SubPlan, an aggregate or a set-returning function. The options are evaluated once per execution (TIN: "statement-constant"), as Lead requires, the way Postgres evaluates an index scan's runtime keys: a literal, a `$n` parameter, or an expression of those and non-volatile functions (`$1::real`, `least($1, 0.5)`) is accepted, in a generic plan as in a custom one. So is an outer query's column or an uncorrelated subquery when Postgres turns it into a parameter. EXPLAIN shows such a subquery as an InitPlan.

## Diagnose

The message names the option.

## Fix

Pass a literal, a `$n` parameter of a prepared statement, or an expression of them; compute a per-row or random value outside the query.

## Example

```
ERROR:  score option k1 is not fixed for the execution
HINT:  Pass a literal, a $n parameter or an expression of them; no column, volatile function or subquery.  See bitbm25 error score-option-not-constant.
```
