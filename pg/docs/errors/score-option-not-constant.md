# score-option-not-constant

## Message

score option <name> is not a constant or a parameter

## SQLSTATE

42601

## Causes

A `bitbm25.score` option (`dense_ratio`, `k1`, `b`, `term_add`, `term_replace`) is an expression that can vary by row or that the planner can't reduce to a constant: a column, a subquery, a volatile function. The options are evaluated once per execution (TIN: "statement-constant"), as Lead requires.

## Diagnose

The message names the option.

## Fix

Pass a literal, an expression of literals and immutable functions (the planner folds it), or a `$n` parameter of a prepared statement.

## Example

```
ERROR:  score option k1 is not a constant or a parameter
HINT:  Pass a literal or a $n parameter.  See bitbm25 error score-option-not-constant.
```
