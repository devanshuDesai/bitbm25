# query-too-deep

## Message

the engine's message

## SQLSTATE

54000

## Causes

The query nests parentheses deeper than the engine allows.

## Diagnose

Count the query's nesting.

## Fix

Flatten the nesting.

## Example

```
ERROR:  ...
HINT:  Flatten the query's nesting of parentheses.  See bitbm25 error query-too-deep.
```
