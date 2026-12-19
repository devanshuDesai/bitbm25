# exclusions-refused

## Message

bitbm25 index NAME: the exclusions of this bulk delete were refused: a segment or its exclusion changed while they were written

## SQLSTATE

XX000

## Causes

A VACUUM's bulk delete writes each grown exclusion as a new chain, then publishes them all in one swap that names the exclusion each one replaces. The swap refuses the whole set when a segment it names has left the index or holds another exclusion than the one the bulk delete read. The merge lock and the structure lock, both held from the read to the swap, keep that from happening; this error means something changed the index outside them.

## Diagnose

Look in the server log for another session merging or bulk-deleting the same index at the time, and for test settings (bitbm25.test_skip_merge_lock, bitbm25.test_unlock_before_exclusion_swap) in test builds.

## Fix

Run VACUUM again: nothing was published, and the next bulk delete reads the index as it now is. If it happens without test settings, report it as a bug in pg_bitbm25.

## Example

```
ERROR:  bitbm25 index docs_idx: the exclusions of this bulk delete were refused: a segment or its exclusion changed while they were written
HINT:  Run VACUUM again; nothing was published.  See bitbm25 error exclusions-refused.
```
