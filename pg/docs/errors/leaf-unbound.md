# leaf-unbound

## Message

bitbm25.leaf can't find the scan it belongs to (or: bitbm25.leaf has no leaf N)

## SQLSTATE

0A000

## Causes

`bitbm25.leaf` was called outside the quals of the bitbm25 scan the planner wrote it into: directly from SQL, in a select list, or with a leaf number the scan doesn't have. The planner writes `bitbm25.leaf(S, i)` in place of a `==>` that the scan evaluates per row (ruling R1); it answers only while that scan's quals run on its own row.

## Diagnose

Look for `bitbm25.leaf` in the statement's own text; it should appear only in EXPLAIN VERBOSE output.

## Fix

Write `==>` instead of calling `bitbm25.leaf`.

## Example

```
ERROR:  bitbm25.leaf can't find the scan it belongs to
HINT:  bitbm25.leaf is written by the planner into a bitbm25 scan's quals; it isn't called directly.  See bitbm25 error leaf-unbound.
```
