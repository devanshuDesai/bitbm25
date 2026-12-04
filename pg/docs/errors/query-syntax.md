# query-syntax

## Message

the engine's message for the query text

## SQLSTATE

42601

## Causes

The TINQL query text doesn't parse.

## Diagnose

The caret and the CONTEXT line show where; bitbm25's TINQL reference lists the syntax.

## Fix

Fix the query text at the position shown.

## Example

```
ERROR:  ...
LINE 1: SELECT * FROM t WHERE body ==> 'apple AND )'
                                       ^
HINT:  Fix the query text at the position shown; ...  See bitbm25 error query-syntax.
CONTEXT:  bitbm25 query text, character 11: apple AND )
```
