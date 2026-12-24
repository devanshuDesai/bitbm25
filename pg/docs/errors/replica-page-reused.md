# replica-page-reused

## Message

replay reused pages this query was reading; retry

## SQLSTATE

40001

## Causes

On a standby, replay reused index pages that a running query was reading. The query reads the index again by itself, and raises this error only if it met a reused page on each of three tries. Planning, `bitbm25.index_info`, `bitbm25.segment_count` and `bitbm25.prewarm` do the same.

Two readers raise it at the first reused page:

- A process of a parallel query, once the leader has shared its view of the index. All of them must read the same segments and pending rows, so none can read the index again on its own. The leader itself can meet a reused page there when the pending rows pass `bitbm25.parallel_pending_bytes`, since each process then reads them from the pages.
- `bitbm25.verify`, since each try would read the whole index.

A standby can't tell a reused page from a damaged one, so a damaged page chain raises this error there.

A read of the index's pending rows counts as having met a reused page (`replay may have reused pages this query was reading; retry`) when, by the time it finished, the primary had published so many changes to the index that a page it read could have been reused (about 2^31 pages' worth of appends: in practice a query suspended across a very long run of flushes).

A read that began on a standby and finished after its promotion is treated the same way.

## Diagnose

Happens under concurrent VACUUM on the primary. If it goes on while nothing changes the index, treat it as damage: run bitbm25.verify on the primary too, which reports a damaged chain there as [index-corrupted](index-corrupted.md).

## Fix

Run the statement again. If a parallel query meets it often, `hot_standby_feedback = on` on the standby makes the primary keep the pages that its snapshots may read, and `max_parallel_workers_per_gather = 0` lets the query read the index again by itself.

## Example

```
ERROR:  replay reused pages this query was reading; retry
HINT:  Run the statement again.  See bitbm25 error replica-page-reused.
```
