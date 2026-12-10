# partition-statistics-mismatch

## Message

the partitions of "<table>" score <field> with different settings, so they can't share statistics

## SQLSTATE

22023

## Causes

`bitbm25.partition_statistics = global` scores each partition's rows with every partition's statistics summed, as one index over the whole table would. That holds only when every partition's index analyzes and scores the searched fields alike: the same analyzer and search analyzer (and analysis version), the same `k1` and the same `b`. A partitioned index lets a partition's own index, made alone and attached with `ALTER INDEX .. ATTACH PARTITION`, carry other options (`WITH (k1 = 1.5)`), and then the partitions' statistics can't be summed. Pruned partitions count too: the statistics don't depend on the `WHERE` clause.

## Diagnose

The DETAIL names two of the partitions' indexes (the first partition's and the one that differs), the setting and both values. `bitbm25.index_info(index)` shows each index's `fields`.

## Fix

`SET bitbm25.partition_statistics = partition` (each partition scores with its own index's statistics, TIN's rule), or rebuild the differing partition's index with the others' settings (`DROP INDEX` it, `CREATE INDEX` it with the same options, then `ALTER INDEX <the partitioned index> ATTACH PARTITION` it).

## Example

```
ERROR:  the partitions of "docs" score body with different settings, so they can't share statistics
DETAIL:  Index "docs_2024_body_idx" has k1 = 1.2 on body; index "docs_2025_body_idx" has k1 = 1.5.
HINT:  SET bitbm25.partition_statistics = partition, or rebuild one partition's index with the others' settings.  See bitbm25 error partition-statistics-mismatch.
```
