# permission-denied

## Message

permission denied for table <table>

## SQLSTATE

42501

## Causes

A bitbm25 function that reads an index (`tokenize` with an index, `explain_query`, `index_info`, `verify`, `cache_bytes`, a highlight bound to an index) was called by a role without `SELECT` on the index's table or on each column the call reads. Column privileges are enough, as Postgres's own: `GRANT SELECT (body) ON t` lets a role read the `body` field. An expression column needs `SELECT` on the table.

Also raised when row-level security restricts the caller and the call names a jsonb path (`path =>`): an index's paths come from every row, including rows the caller can't see, so they are hidden as `pg_stats` hides such a table's statistics. And when row-level security restricts the caller of `more_like_this`, which selects terms by their frequency over every row.

## Diagnose

`SELECT has_table_privilege('<table>', 'SELECT'), has_column_privilege('<table>', '<column>', 'SELECT');`

## Fix

`GRANT SELECT ON <table> TO <role>` (or on the columns the call reads), as the table's owner. Under row-level security, call it as a role the policies don't restrict, or name a field that is not a jsonb path.

## Example

```
ERROR:  permission denied for table t
DETAIL:  Reading index "i" needs SELECT on table "t", or on each column the call reads.
HINT:  GRANT SELECT ON t TO <role>, or SELECT on the columns the call reads, as the table's owner.  See bitbm25 error permission-denied.
```
