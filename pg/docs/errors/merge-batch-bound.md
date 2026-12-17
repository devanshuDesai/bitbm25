# merge-batch-bound

## Message

a merge batch's encoding passes the bound its sizing pass gave

## SQLSTATE

XX000

## Causes

A merge sizes every batch of terms before it encodes them, and reserves exactly that much memory for each. A batch whose encoding would need more than its bound stops the merge instead of growing past what was admitted. This means the sizing pass and the encoder disagree: a bug.

## Diagnose

The detail names the batch and its bound.

## Fix

Report it as a bug in pg_bitbm25 with the index's definition. Nothing was published; VACUUM's own merge is unaffected.

## Example

```
ERROR:  a merge batch's encoding passes the bound its sizing pass gave
HINT:  This is a bug in pg_bitbm25; please report it with the statement.  See bitbm25 error merge-batch-bound.
```
