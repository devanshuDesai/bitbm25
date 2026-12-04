# query-too-many-patterns

## Message

the engine's message

## SQLSTATE

54000

## Causes

Too many wildcard or fuzzy patterns in one query.

## Diagnose

Count the query's patterns.

## Fix

Use fewer or more specific patterns.

## Example

```
ERROR:  ...
HINT:  Use fewer wildcard or fuzzy patterns, or make them more specific.  See bitbm25 error query-too-many-patterns.
```
