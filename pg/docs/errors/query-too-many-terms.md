# query-too-many-terms

## Message

the engine's message

## SQLSTATE

54000

## Causes

The query expands to more terms than the engine allows.

## Diagnose

Look for broad prefixes or patterns.

## Fix

Split the query or narrow its patterns.

## Example

```
ERROR:  ...
HINT:  Split the query, or narrow its patterns.  See bitbm25 error query-too-many-terms.
```
