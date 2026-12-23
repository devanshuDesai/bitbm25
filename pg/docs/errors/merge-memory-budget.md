# merge-memory-budget

## Message

this merge needs N bytes of memory, M given

## SQLSTATE

53200

## Causes

The engine refuses a merge of segments that needs more memory than the budget it is given. No statement of this release raises the error itself: the page describes the engine's refusal. VACUUM estimates each merge against maintenance_work_mem (autovacuum_work_mem in an autovacuum worker, when that is set) before it runs, merges a run of segments that needs more in parts that fit, and limits the work it spends on merges that turn out not to fit. With `merge_on_insert`, an inserter's merge is estimated the same way and left to a later statement or VACUUM when it doesn't fit. Segments left unmerged stay as they are, and their deleted rows go on counting toward BM25 statistics, until a merge that fits takes them.

## Diagnose

After a VACUUM, the index keeps more segments (`bitbm25.index_info(index)->'segments'`) than `target_segment_count` or the engine's merge plan asks for. Compare SHOW maintenance_work_mem with the segments' sizes there.

## Fix

Raise maintenance_work_mem for the session that runs VACUUM (or autovacuum_work_mem for autovacuum), then run VACUUM again.

## Example

```
ERROR:  this merge needs 805306368 bytes of memory, 67108864 given
HINT:  Raise maintenance_work_mem (SET maintenance_work_mem = '1GB') and run the statement again.  See bitbm25 error merge-memory-budget.
```
