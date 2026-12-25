# agg-memory-exceeded

Not raised since aggregates write temporary files: an aggregate computed in the index that needs more
memory than four times `work_mem` writes its rows to Postgres's temporary files and finishes. Earlier
versions failed there with this error.

## Message (older versions)

bitbm25 aggregate needs more memory than its budget of N bytes (4 × work_mem)

## SQLSTATE

54000

## Causes

An aggregate computed in the index (`GROUP BY` groups, `count(DISTINCT)`, `sum(DISTINCT)`,
`avg(DISTINCT)`, percentiles, `array_agg`, `string_agg`, facets) needed more memory for its groups and
states than four times `work_mem`. The planner offers the aggregate scan only when Postgres's estimate
of the state fits `work_mem`, so the estimate was low by more than four times.

## Diagnose

`EXPLAIN (ANALYZE)` of an aggregate that wrote temporary files shows a line as HashAggregate's:
`Batches: 21  Memory Usage: 16384kB  Disk Usage: 24112kB`. An aggregate that fits in memory shows no
such line.

What an aggregate can still fail with is Postgres's own: [temp-file-limit](temp-file-limit.md) at
`temp_file_limit`, `could not write to file` (53100) on a full disk, and `out of memory` (53200) where the
operating system refuses memory. One output row has to fit in memory, as in Postgres, so an `array_agg`
of a very large group can end that way.

## Fix

Upgrade. In an older version, raise `work_mem` for the statement to at least the HINT's value, or let
Postgres aggregate: `SET bitbm25.enable_aggregate_scan = off`. With the setting off, a statement with
`==>` inside an aggregate's `FILTER` fails in a version that can't evaluate `==>` row by row.

An aggregate that writes temporary files is slower than one that fits. To keep one in memory, raise
`work_mem` for the statement, and run `ANALYZE` on the table if its statistics are stale.

## Example

```
ERROR:  bitbm25 aggregate needs more memory than its budget of 262144 bytes (4 × work_mem)
DETAIL:  1172168 bytes in use when the budget was passed
HINT:  SET work_mem = '287kB' or more, or SET bitbm25.enable_aggregate_scan = off.  See bitbm25 error agg-memory-exceeded.
```
