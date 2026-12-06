# json-path-not-indexed

## Message

jsonb path {a,b} is past the index's discovery limits (depth 20, 1,000 paths)

## SQLSTATE

54000

## Causes

A `==>` searches a jsonb path the index never holds: deeper than 20 keys, or not discovered before the index held its 1,000 paths. Past either limit a path is never added, so there is nothing to search. The error comes at planning, or at execution for a plan made before the index filled up (a prepared statement's generic plan). A filter on such a path is not an error: Postgres evaluates it, and EXPLAIN shows it not pushed down (rule `JsonPathNotIndexed`).

## Diagnose

The message names the path. A path of more than 20 keys is past the depth limit; otherwise the index already held 1,000 paths when a row first brought it (paths are discovered in the order rows bring them).

## Fix

Index the expression as its own column, e.g. `CREATE INDEX ON t USING bitbm25 (((meta->>'k')))`, and search that.

## Example

```
ERROR:  jsonb path {a,b} is past the index's discovery limits (depth 20, 1,000 paths)
HINT:  Index the expression ((meta->>'k')) as its own column.  See bitbm25 error json-path-not-indexed.
```
