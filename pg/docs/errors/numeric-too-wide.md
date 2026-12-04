# numeric-too-wide

## Message

column "price" is numeric(40,2), wider than 38 digits

## SQLSTATE

22023

## Causes

A covered numeric column has a precision above 38 digits, more than the index's decimals hold.

## Diagnose

Look at the column's declared precision with \d.

## Fix

Use numeric(38,s) or narrower, or index a narrower cast of the column.

## Example

```
ERROR:  column "price" is numeric(40,2), wider than 38 digits
HINT:  Use numeric(38,2) or narrower.  See bitbm25 error numeric-too-wide.
```
