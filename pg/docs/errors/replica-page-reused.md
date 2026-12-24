# replica-page-reused

## Message

replay reused pages this query was reading; retry

## SQLSTATE

40001

## Causes

On a standby, replay recycled index pages a running query was reading. Planning, `bitbm25.verify`, `bitbm25.index_info`, `bitbm25.segment_count` and `bitbm25.prewarm` read those pages too, and raise it the same way. A standby can't tell a reused page from a damaged one, so a damaged page chain raises this error there. A query that read the index's pending rows also raises it (`replay may have reused pages this query was reading; retry`) when, by the time it finished reading them, the primary had published so many changes to the index since the query began that a page it read could have been reused (about 2^31 pages' worth of appends: in practice a query suspended across a very long run of flushes). A query that began on a standby and finished after its promotion is treated the same way.

## Diagnose

Happens under concurrent VACUUM on the primary. If it goes on while nothing changes the index, treat it as damage: run bitbm25.verify on the primary too, which reports a damaged chain there as [index-corrupted](index-corrupted.md).

## Fix

Run the statement again.

## Example

```
ERROR:  replay reused pages this query was reading; retry
HINT:  Run the statement again.  See bitbm25 error replica-page-reused.
```
