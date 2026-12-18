# index-corrupted

## Message

bitbm25 index page chain is corrupt (and similar)

## SQLSTATE

XX001 / XX002

## Causes

A page of the index does not hold what its reference says, or a cache file differs from its segment's pages: storage corruption, or a bug. Removing a damaged cache file doesn't stop a backend that has mapped it from reading it. A cache build that finds the pages don't match their recorded checksum raises [io-error](io-error.md) instead, with the DETAIL `the pages' bytes differ from what was written`. It has the same fix.

## Diagnose

SELECT bitbm25.verify('<index>'::regclass); the server log has the full page stamps.

## Fix

Stop the queries that use the index on every server that may have the damage, rebuild the index with REINDEX INDEX, and run bitbm25.verify on the rebuilt index on each of those servers before you resume them. [docs/operations.md](../../../docs/operations.md#recover-from-corruption) gives the steps.

## Example

```
ERROR:  bitbm25 index page chain is corrupt
DETAIL:  Block 12 holds a page of another chain or kind than the one being read.
HINT:  Run REINDEX INDEX on the index; bitbm25.verify(index) checks every chain.  See bitbm25 error index-corrupted.
```
