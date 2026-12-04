# reindex-required

## Message

the index was built by another version of pg_bitbm25; run REINDEX (or: run REINDEX after changing ...)

## SQLSTATE

55000

## Causes

The index's stored format or options differ from what this version or its current options need.

## Diagnose

SELECT reloptions FROM pg_class WHERE oid = '<index>'::regclass;

## Fix

REINDEX INDEX <index> (rebuilds every row; blocks writes while it runs; REINDEX CONCURRENTLY avoids the block).

## Example

```
ERROR:  run REINDEX after changing k1, b or analysis options
HINT:  REINDEX INDEX t_idx (rebuilds every row; blocks writes while it runs).  See bitbm25 error reindex-required.
```
