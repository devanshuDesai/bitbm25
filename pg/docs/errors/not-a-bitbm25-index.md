# not-a-bitbm25-index

## Message

"<name>" is not a bitbm25 index

## SQLSTATE

42809

## Causes

A bitbm25 function was given a relation that is not a bitbm25 index.

## Diagnose

SELECT relam::regam FROM pg_class WHERE oid = '<name>'::regclass;

## Fix

Pass a bitbm25 index.

## Example

```
ERROR:  "t_pkey" is not a bitbm25 index
HINT:  Pass a bitbm25 index; ...  See bitbm25 error not-a-bitbm25-index.
```
