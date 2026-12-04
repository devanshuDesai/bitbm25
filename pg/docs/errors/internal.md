# internal

## Message

varies

## SQLSTATE

XX000

## Causes

A state the extension never expects: a bug in pg_bitbm25.

## Diagnose

The DETAIL names the engine error id when there is one; the server log has more.

## Fix

Report it with the statement, the index definition and the DETAIL.

## Example

```
ERROR:  ...
DETAIL:  engine error filter-type-mismatch: ...
HINT:  This is a bug in pg_bitbm25; please report it with the statement.  See bitbm25 error internal.
```
