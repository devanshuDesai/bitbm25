# numeric-needs-typmod

## Message

column "price" is unconstrained numeric

## SQLSTATE

22023

## Causes

A covered column is numeric without a precision and scale; the index stores numeric values as fixed-scale decimals.

## Diagnose

Look at the column's declared type with \d.

## Fix

Declare the column numeric(p,s), or index an expression such as (price::numeric(20,4)).

## Example

```
ERROR:  column "price" is unconstrained numeric
HINT:  Declare it numeric(p,s), or index an expression such as (price::numeric(20,4)).  See bitbm25 error numeric-needs-typmod.
```
