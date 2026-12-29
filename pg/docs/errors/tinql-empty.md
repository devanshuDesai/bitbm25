# tinql-empty

## Message

empty phrase "" (or empty [ ])

## SQLSTATE

42601

## Causes

The query holds `""` or `[]` (also a phrase slot `"[]"`), which name nothing.

## Diagnose

The caret shows the empty construct.

## Fix

Remove it, or put a word inside.

## Example

```
ERROR:  empty phrase "": put a word inside, or remove it
LINE 1: SELECT * FROM t WHERE body ==> '""';
                                       ^
HINT:  Remove the empty phrase or list, or put a word inside it.  See winnow error tinql-empty.
CONTEXT:  winnow query text, character 1: ""
```
