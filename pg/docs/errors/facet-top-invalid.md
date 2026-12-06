# facet-top-invalid

## Message

bitbm25.facet's top must be 0 or more, not N

bitbm25.facet's top must be the same for every row, not A and then B

## SQLSTATE

22023

## Causes

`bitbm25.facet(value, top)` keeps the `top` buckets with the highest counts and sums the rest into
`"other"`. A negative `top` has no meaning; `NULL` (or the one-argument form) means every bucket.
`top` is read from the first row the aggregate counts, so a `top` that changes from row to row (a
column, or an expression over one) has no single meaning either.

As for any aggregate argument, the check runs only on rows the aggregate counts: a group with no
rows (no match, or a `FILTER` that keeps none) raises nothing. The same holds when the facet is
computed in the index.

## Diagnose

The message shows the `top` given, or the two values that differed.

## Fix

Pass a constant `top` of 0 or more, or `NULL` for every bucket.

## Example

```
ERROR:  bitbm25.facet's top must be 0 or more, not -1
HINT:  Pass a top of 0 or more (the same for every row), or NULL for every bucket.  See bitbm25 error facet-top-invalid.
```
