# query-unsupported

## Message

<construct> is not supported yet

## SQLSTATE

0A000

## Causes

A query shape pg_bitbm25 doesn't plan yet: `==>` with `TABLESAMPLE`, in `INSERT ... ON CONFLICT`, a matcher scan over an expression or partial index under row-level security, or `bitbm25.max_score` over a partitioned table or an inheritance parent (each partition's index scores against its own statistics, so one maximum over all of them would compare scores of different collections).

A score over a partitioned table or an inheritance parent also raises this id when the database's pg_bitbm25 objects lack the function it binds to (`bitbm25.score_bound_part` and its kin, created by this version's extension script): the message names the function, and the hint says to recreate the extension.

Under `bitbm25.partition_statistics = global`, a scored query raises this id where every partition's statistics can't be summed: over an inheritance parent (its children's indexes belong to no partitioned index); over a partitioned table with a partition outside the partitioned index the scan's index belongs to (a foreign-table partition, which Postgres's partitioned indexes skip, a partition left out after `CREATE INDEX ON ONLY`, or a partition searched through an index of its own never attached), pruned or not, since its rows would be missing from the sum; and with scoring options (`k1`, `b`, `dense_ratio`, `term_add`, `term_replace`) or `bitbm25.explain_score`, which rescore a row with its own partition's statistics. The message names the table and the partition; `SET bitbm25.partition_statistics = partition`, attach the partition's index (`ALTER INDEX <the partitioned index> ATTACH PARTITION <its index>`), or drop the scoring options.

Query text from another table (`p.body ==> a.topics`) is not raised since query shape (piece 3): the planner binds such a `==>` to its index (`bitbm25.match_bound`), and every join plans. Over a partitioned table, a join evaluating such a `==>` above the partitions (`bitbm25.match_bound_part`) analyzes each row with its partition's index under the partitioned index; a row of a partition with none there raises this id, naming the partition and the index: a foreign-table partition (partitioned indexes skip foreign tables) or a partition searched through an index of its own never attached. Attach the partition's index (`ALTER INDEX <the partitioned index> ATTACH PARTITION <its index>`), or keep the partition's rows out of the join (a `WHERE` on the partition key prunes it).

## Diagnose

The message names the construct.

## Fix

Rewrite the statement without it.

## Example

```
ERROR:  ==> with TABLESAMPLE is not supported yet
HINT:  Rewrite the statement without it; ...  See bitbm25 error query-unsupported.
```
