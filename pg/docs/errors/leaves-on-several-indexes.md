# leaves-on-several-indexes

Not raised since query shape (piece 3): a query whose `==>` predicates need different bitbm25 indexes plans
a matcher scan over each of them (`EXPLAIN` shows `Sources:`); with `bitbm25.enable_matcher_scan`
off it raises [matcher-scan-disabled](matcher-scan-disabled.md) instead.

## Message (older versions)

the ==> predicates on table <t> need different bitbm25 indexes, which is not supported yet

## SQLSTATE

0A000

## Fix (older versions)

Create one bitbm25 index over every column the query searches: CREATE INDEX ON <table> USING bitbm25 (<col1>, <col2>, ...).
