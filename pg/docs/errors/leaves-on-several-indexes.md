# leaves-on-several-indexes

## Message

the ==> predicates on table <t> need different bitbm25 indexes, which is not supported yet

## SQLSTATE

0A000

## Causes

The query searches columns that no single bitbm25 index covers together.

## Diagnose

\d <table> lists the indexes and their columns.

## Fix

Create one bitbm25 index over every column the query searches: CREATE INDEX ON <table> USING bitbm25 (<col1>, <col2>, ...).

## Example

```
ERROR:  the ==> predicates on table d need different bitbm25 indexes, which is not supported yet
HINT:  Create one bitbm25 index over every column ...  See bitbm25 error leaves-on-several-indexes.
```
