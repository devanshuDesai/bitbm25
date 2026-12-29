# not-a-winnow-index

## Message

"<name>" is not a winnow index

## SQLSTATE

42809

## Causes

A winnow function was given a relation that is not a winnow index.

## Diagnose

SELECT relam::regam FROM pg_class WHERE oid = '<name>'::regclass;

## Fix

Pass a winnow index.

## Example

```
ERROR:  "t_pkey" is not a winnow index
HINT:  Pass a winnow index; ...  See winnow error not-a-winnow-index.
```
