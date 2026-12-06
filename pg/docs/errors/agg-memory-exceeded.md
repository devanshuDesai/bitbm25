# agg-memory-exceeded

## Message

bitbm25 aggregate needs more memory than its budget of N bytes (4 × work_mem)

## SQLSTATE

54000

## Causes

An aggregate computed in the index (`GROUP BY` groups, `count(DISTINCT)`, `sum(DISTINCT)`,
`avg(DISTINCT)`, percentiles, `array_agg`, `string_agg`, and later facets) needs more memory for
its groups and states than its budget: four times `work_mem`. The planner offers the aggregate scan
only when Postgres's own estimate of the state fits `work_mem` (otherwise the plan's EXPLAIN says
`Aggregate Not Pushed Down: estimated state of N bytes exceeds work_mem`), so this error means the
estimate was low by more than four times (stale statistics, a skewed column, a faked `n_distinct`,
or very many aggregates over many groups: the estimate counts 64 bytes an aggregate a group, the
engine's accumulators take about three times that).

## Diagnose

The DETAIL gives the bytes in use when the budget was passed; the HINT the `work_mem` that would
have covered them. `ANALYZE` the table if its statistics are stale.

## Fix

Raise `work_mem` for the statement (`SET work_mem = '...'`, at least the HINT's value), or let
Postgres aggregate (it spills to disk instead): `SET bitbm25.enable_aggregate_scan = off`. With the
setting off, a statement with `==>` inside an aggregate's `FILTER` fails, since Postgres can't
evaluate `==>` row by row.

## Example

```
ERROR:  bitbm25 aggregate needs more memory than its budget of 262144 bytes (4 × work_mem)
DETAIL:  1172168 bytes in use when the budget was passed
HINT:  SET work_mem = '287kB' or more, or SET bitbm25.enable_aggregate_scan = off.  See bitbm25 error agg-memory-exceeded.
```
