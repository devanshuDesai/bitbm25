# values-without-locations

## Message

a cursor's values need its search opened with_locations

## SQLSTATE

XX000 (reported as `internal`)

## Causes

The scan asked the engine for a hit's covered values from a search that keeps no row locations
(`Search::with_locations`), or before any row was yielded. The scan opens every search whose
values it reads with locations, so this is a bug in pg_bitbm25.

## Diagnose

The DETAIL reads `engine error values-without-locations: ...`; the server log has more.

## Fix

Report it with the statement, the index definition and the DETAIL.

## Example

```
ERROR:  ...
DETAIL:  engine error values-without-locations: a cursor's values need its search opened with_locations
HINT:  This is a bug in pg_bitbm25; please report it with the statement.  See bitbm25 error internal.
```
