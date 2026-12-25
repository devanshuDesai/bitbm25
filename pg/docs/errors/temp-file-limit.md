# temp-file-limit

Postgres raises this error, not pg_bitbm25, so its message names no page here.

## Message

temporary file size exceeds "temp_file_limit" (NkB)

Postgres 17 writes the setting's name without the quotes.

## SQLSTATE

53400

## Causes

The session's temporary files would take more disk than `temp_file_limit`. An aggregate computed in the
index writes temporary files when its groups and states need more memory than four times `work_mem`. They
count toward the limit like a sort's or a hash's.

For each matching row the aggregate writes 8 bytes, 4 more for each 32 different `FILTER`s, and 4 more
for an aggregate ordered by `bitbm25.score`. It splits the rows into parts, and splits a part that still
doesn't fit again. (A facet over an array splits its elements, 4 bytes more for each.)

- The parts of one split share a file, which is deleted when the last of them has been read. So the
  files on disk at once hold each row once, and once more the rows of a part that is being split again.
  As for a HashAggregate, Postgres sets blocks aside for each part while they are written, which leaves
  gaps: a file of 16 MB of rows in 33 parts took 30 MB.
- At the smallest settings of `work_mem` (64 kB) a split of a split's part writes into the file that is there,
  which then holds its rows once more for each such split until all its parts have been read.
- What is written in all is about the rows' size times the splits a row goes through: one for many
  small groups. A group too large by itself is read once for its counts, sums and extremes. The same
  pass writes the values of its `DISTINCT` aggregates and facets over integers, dates, timestamps and
  booleans, and of `count(DISTINCT)` over floats: 8 bytes a row for each, 16 for a facet, or nothing for
  one whose values fit in memory. It takes as many of them as the memory has buffers for, one at least.
  For each other `DISTINCT` aggregate and facet, and for each percentile and ordered aggregate, the
  group is read again, and its rows can be written again.
- `FILTER`s first write a second file, of 16 bytes and 8 more for each `FILTER` for each block of 64 rows
  that holds a match. Several `FILTER`s write it again one by one, so two such files are there at once.

## Diagnose

`EXPLAIN (ANALYZE)` of the aggregate with a higher limit shows `Disk Usage`, the most disk its files took
at once. `log_temp_files = 0` logs each file, and `pg_stat_database` counts them.

## Fix

Raise `work_mem` for the statement, so that the aggregate writes less or nothing, or raise
`temp_file_limit`, which only a superuser or a role granted `SET` on it can do. `SET
bitbm25.enable_aggregate_scan = off` leaves the aggregate to Postgres, whose HashAggregate and sorts have
the same limit.

## Example

```
ERROR:  temporary file size exceeds "temp_file_limit" (65536kB)
```
