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
ERROR:  the literal "aaaa..." is 300 bytes; the index cuts terms at 256: shorten it below that
HINT:  Shorten the literal below max_token_bytes.  See bitbm25 error tinql-literal-split.
```
