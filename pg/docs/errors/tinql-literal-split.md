# tinql-literal-split

## Message

the literal "..." is N bytes; the index cuts terms at M

## SQLSTATE

42601

## Causes

A wildcard, fuzzy or range literal is longer than the index's `max_token_bytes`, so no stored term can hold it whole (the index cut such words into pieces).

## Diagnose

Compare the literal's byte length (the message) with the index's `max_token_bytes` option.

## Fix

Shorten the literal below `max_token_bytes`, for example a shorter prefix.

## Example

```
ERROR:  the literal "abcdefg" is 7 bytes; the index cuts terms at 4: shorten it below that
HINT:  Shorten the pattern's literal below the index's max_token_bytes.  See bitbm25 error tinql-literal-split.
CONTEXT:  bitbm25 query text, character 1: abcdefg*
```
