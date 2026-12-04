# phrase-needs-positions

## Message

the engine's message

## SQLSTATE

55000

## Causes

A phrase or proximity query on an index built without positions.

## Diagnose

SELECT reloptions FROM pg_class WHERE oid = '<index>'::regclass;

## Fix

ALTER INDEX <index> SET (positions = true); REINDEX INDEX <index> (rebuilds every row).

## Example

```
ERROR:  phrases need positions ...
HINT:  Rebuild the index with positions: ...  See bitbm25 error phrase-needs-positions.
```
