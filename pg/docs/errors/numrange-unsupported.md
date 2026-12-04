# numrange-unsupported

## Message

column "r" is a numrange, which bitbm25 indexes don't cover yet

## SQLSTATE

22023

## Causes

A covered column is a numrange. Ranges of numeric arrive with the Covering piece.

## Diagnose

Look at the column's type with \d.

## Fix

Until then, index lower(r) and upper(r) as numeric(p,s) expressions.

## Example

```
ERROR:  column "r" is a numrange, which bitbm25 indexes don't cover yet
HINT:  Range-of-numeric support arrives with the Covering piece; until then index lower(r) and upper(r) as numeric(p,s) expressions.  See bitbm25 error numrange-unsupported.
```
