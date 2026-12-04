# column-type-unsupported

## Message

bitbm25 can't cover column "c" of type T

## SQLSTATE

22023

## Causes

A covered column's type is none of the kinds the index stores: integers, floats, numeric(p,s), bool, uuid, date, timestamp, timestamptz, their ranges and arrays, text, and jsonb; or bitbm25_keyword_ops was given a type other than text, varchar or text[].

## Diagnose

Look at the column's type with \d; the hint suggests an expression that the index can cover.

## Fix

Index an expression of a supported type, or leave the column out of the index.

## Example

```
ERROR:  bitbm25 can't cover column "c" of type point
HINT:  The supported kinds are integers, floats, numeric(p,s), bool, uuid, date, timestamp, timestamptz, their ranges and arrays, text, and jsonb.  See bitbm25 error column-type-unsupported.
```
