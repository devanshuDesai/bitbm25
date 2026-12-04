# tinql-unsupported-construct

## Message

<construct> are not supported yet

## SQLSTATE

0A000

## Causes

The query uses a TINQL construct this version doesn't support.

## Diagnose

The message names the construct; the caret shows where.

## Fix

Rewrite without it.

## Example

```
ERROR:  phrases ("...") are not supported yet
HINT:  Rewrite the query without this construct; ...  See bitbm25 error tinql-unsupported-construct.
```
