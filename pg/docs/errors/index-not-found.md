# index-not-found

## Message

no index has oid <oid>

## SQLSTATE

42704

## Causes

`bitbm25.match_bound(document, query, index, column)` was called with an oid that names no relation. The planner writes `match_bound` calls itself (for a `==>` whose query text comes from another relation or the same row), with the oid of the bitbm25 index it bound the `==>` to; a hand-written call can pass any oid.

## Diagnose

`SELECT <oid>::regclass;` names the relation, if any.

## Fix

Write the `==>` itself and let the planner bind it; or pass the oid of a bitbm25 index (`'my_index'::regclass::oid`) and a key column of it.

## Example

```
ERROR:  no index has oid 0
HINT:  Pass the oid of a bitbm25 index; the planner writes this call itself.  See bitbm25 error index-not-found.
```
