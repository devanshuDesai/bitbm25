# builder-limit

## Message

a build limit was reached: <what>

## SQLSTATE

54000

## Causes

A row or segment exceeds one of the engine's fixed limits (the detail names the limit and the value).

A build ends with one segment, and a segment holds at most 2^32 - 1 rows and 4 GiB of distinct terms. A table past either can't be built into one.

## Diagnose

Read the error's DETAIL for the limit and the value that exceeded it.

## Fix

Shorten the offending value (for example split a very long document) or report the case if the limit looks wrong.

Where a segment's rows or terms are too many, set the index option `target_segment_count`, so that the build ends with as many segments: `CREATE INDEX ... WITH (target_segment_count = 4)`, or `ALTER INDEX ... SET (target_segment_count = 4)` and `REINDEX`.

## Example

```
ERROR:  a build limit was reached
DETAIL:  limit = ..., found = ...
HINT:  The detail names the limit and what exceeded it.  See bitbm25 error builder-limit.
```
