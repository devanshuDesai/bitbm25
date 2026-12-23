# metapage-full

## Message

bitbm25 metapage is full

## SQLSTATE

54000

## Causes

Too many page claims of writers that died are still recorded on the metapage.

## Diagnose

SELECT count(*) FROM pg_stat_activity to see writers; the DETAIL gives the pages in flight.

## Fix

VACUUM <table>; it frees dead writers' claims before it claims pages of its own. If VACUUM itself fails with this error, writers that were running when it began hold the room: let them finish, then run VACUUM again.

## Example

```
ERROR:  bitbm25 metapage is full
DETAIL:  812 pages are claimed by writers in flight.
HINT:  Run VACUUM on the table: it frees the claims of writers that died.  See bitbm25 error metapage-full.
```
