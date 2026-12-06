# query-syntax

## Message

the TINQL text doesn't follow the grammar: the message says what was expected and what was found

## SQLSTATE

42601

## Causes

The query text breaks TINQL's grammar: an unbalanced bracket or quote, NOT outside AND NOT and the NOT relations, THEN or NEAR without /N (`THEN /3` with a space), a fuzzy `~` with no number, a `%` not touching its number, two relations at one level, or a term starting with `:` with no operator before it.

## Diagnose

The caret and the CONTEXT line show the token; the message says what was expected there.

## Fix

Write the construct in its correct form: `a THEN/3 b`, `a NEAR/5 b`, `word~2` or `word~1:2`, `IN FIRST 10%`, `(a ENCLOSES b) BEFORE c`, `beer AND :tag`. To search for a keyword, quote it: `"AND"`. See the TINQL reference.

## Example

```
ERROR:  NOT is only allowed as AND NOT, or in NOT ENCLOSES, NOT ENCLOSED BY and NOT OVERLAPPING, found NOT
LINE 1: SELECT * FROM t WHERE body ==> 'NOT apple';
                                       ^
HINT:  Fix the query text at the position shown; the docs page lists TINQL's syntax.  See bitbm25 error query-syntax.
CONTEXT:  bitbm25 query text, character 1: NOT
```
