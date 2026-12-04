# merge-memory-budget

## Message

this merge needs N bytes of memory, M given

## SQLSTATE

53200

## Causes

Merging the index's segments (in VACUUM, or a flush of the pending list) needs more memory than maintenance_work_mem allows.

## Diagnose

Compare the two numbers in the message with SHOW maintenance_work_mem.

## Fix

Raise maintenance_work_mem for the session that runs VACUUM or REINDEX, then run it again.

## Example

```
ERROR:  this merge needs 805306368 bytes of memory, 67108864 given
HINT:  Raise maintenance_work_mem (SET maintenance_work_mem = '1GB') and run the statement again.  See bitbm25 error merge-memory-budget.
```
