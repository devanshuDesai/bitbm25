# leaf-unbound

## Message

winnow.leaf can't find the scan it belongs to (or: winnow.leaf has no leaf N)

## SQLSTATE

0A000

## Causes

`winnow.leaf` was called outside the quals of the winnow scan the planner wrote it into: directly from SQL, in a select list, or with a leaf number the scan doesn't have. The planner writes `winnow.leaf(S, i)` in place of a `==>` that the scan evaluates per row (ruling R1); it answers only while that scan's quals run on its own row.

## Diagnose

Look for `winnow.leaf` in the statement's own text; it should appear only in EXPLAIN VERBOSE output.

## Fix

Write `==>` instead of calling `winnow.leaf`.

## Example

```
ERROR:  winnow.leaf can't find the scan it belongs to
HINT:  winnow.leaf is written by the planner into a winnow scan's quals; it isn't called directly.  See winnow error leaf-unbound.
```
