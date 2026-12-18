# index-corrupted

## Message

bitbm25 index page chain is corrupt (and similar)

## SQLSTATE

XX001 / XX002

## Causes

A page of the index does not hold what its reference says: storage corruption, or a bug.

## Diagnose

SELECT bitbm25.verify('<index>'::regclass); the server log has the full page stamps.

## Fix

REINDEX INDEX <index> (rebuilds every row; blocks writes while it runs).

## Example

```
ERROR:  bitbm25 index page chain is corrupt
DETAIL:  Block 12 holds a page of another chain or kind than the one being read.
HINT:  Run REINDEX INDEX on the index; bitbm25.verify(index) checks its current data.  See bitbm25 error index-corrupted.
```
