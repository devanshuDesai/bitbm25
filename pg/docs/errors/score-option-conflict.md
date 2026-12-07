# score-option-conflict

## Message

term_add and term_replace can't be given together (or: term edits can't be combined with a dis-max)

## SQLSTATE

22023

## Causes

A `bitbm25.score` call gives both `term_add` and `term_replace`, or gives either while the scan's predicate holds a `bitbm25.disjunction_max`: adding a term after the maximum and adding it inside a child would pick different winners, so neither is chosen silently.

## Diagnose

The message names which of the two applies.

## Fix

Keep one of `term_add` and `term_replace`. Beside `bitbm25.disjunction_max`, leave the term edits out (`dense_ratio`, `k1` and `b` still apply).

## Example

```
ERROR:  term edits can't be combined with a dis-max
HINT:  Keep one of term_add and term_replace; term edits can't be combined with bitbm25.disjunction_max.  See bitbm25 error score-option-conflict.
```
