# score-options-differ

## Message

bitbm25.score calls on "<table>" have different scoring options

## SQLSTATE

42601

## Causes

Two `bitbm25.score` calls on one relation of a statement differ in `dense_ratio`, `term_add` or `term_replace`. Those three make the relation's scoring policy, which `max_score` and `explain_score` follow and which can drive the scan, so they must be written identically in every call (TIN's rule). Only `k1` and `b` may differ between calls. Parameters are compared when the scan starts.

## Diagnose

The DETAIL shows the two calls' options.

## Fix

Write `dense_ratio`, `term_add` and `term_replace` the same in every call on the relation, or search the relation twice (a self-join or two subqueries) for two policies.

## Example

```
ERROR:  bitbm25.score calls on "posts" have different scoring options
DETAIL:  One call has dense_ratio => 0.1, another dense_ratio => NULL.
HINT:  Write dense_ratio, term_add and term_replace identically in every call (only k1 and b may differ).  See bitbm25 error score-options-differ.
```
