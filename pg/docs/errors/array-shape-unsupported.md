# array-shape-unsupported

## Message

array value of column 2 is not one-dimensional from 1

## SQLSTATE

22023

## Causes

A row being inserted, or indexed by CREATE INDEX or REINDEX, has a value of a covered array column (a typed array, or a `text[]` under `bitbm25_keyword_ops`) with more than one dimension (`'{{1,2},{3,4}}'`) or a lower bound other than 1 (`'[0:1]={1,2}'`). The index stores one-dimensional arrays from 1, so element order is the stored order. The column number is the index column's (1-based). An empty array `'{}'` is stored.

## Diagnose

Find the rows: `SELECT ctid, col FROM t WHERE array_ndims(col) > 1 OR array_lower(col, 1) <> 1`.

## Fix

Store one-dimensional arrays starting at 1 (`array_cat('{}', col)` renumbers one from 1; flatten a multi-dimensional one), or leave the column out of the index.

## Example

```
ERROR:  array value of column 2 is not one-dimensional from 1
HINT:  Store a one-dimensional array starting at 1 (array_cat('{}', col) normalizes), or don't index the column.  See bitbm25 error array-shape-unsupported.
```
