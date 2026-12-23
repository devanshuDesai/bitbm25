# metapage-full

## Message

bitbm25 metapage is full

## SQLSTATE

54000

## Causes

The metapage has no room for another page claim. The claims of running writers, of the pending list and of writers that died all take room.

## Diagnose

SELECT count(*) FROM pg_stat_activity to see writers; the DETAIL gives the pages in flight.

## Fix

Look for long-running writers, which hold their claims until they finish. VACUUM <table> frees the claims of writers that died, before it claims pages of its own. If VACUUM itself fails with this error, writers that were running when it began hold the room: let them finish, then run VACUUM again.

## Example

```
ERROR:  bitbm25 metapage is full
DETAIL:  812 pages are claimed by writers in flight.
HINT:  Run VACUUM on the table: it frees the claims of writers that died.  See bitbm25 error metapage-full.
```
