# agg-memory-exceeded

## Message

the aggregate's groups and states passed their budget of N bytes

## SQLSTATE

54000

## Causes

An aggregate computed in the index (`GROUP BY` groups, `count(DISTINCT)`, percentiles, `array_agg`, `string_agg`, facets) needs more memory for its groups and states than its budget, `work_mem`.

## Diagnose

The DETAIL gives the bytes used and the budget.

## Fix

Raise `work_mem` for the statement (`SET work_mem = '256MB'`), or let Postgres aggregate: `SET bitbm25.enable_aggregate_scan = off`.

## Example

```
ERROR:  the aggregate's groups and states passed their budget of 4194304 bytes
DETAIL:  used = 4194400, budget = 4194304
HINT:  SET bitbm25.enable_aggregate_scan = off, or raise work_mem.  See bitbm25 error agg-memory-exceeded.
```
