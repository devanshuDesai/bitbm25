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
ERROR:  empty [ ]: put a word inside, or remove it
HINT:  Remove it, or put a word inside.  See bitbm25 error tinql-empty.
```
