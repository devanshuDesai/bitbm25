# tinql-match-all-in-span

## Message

* matches documents, not positions

## SQLSTATE

42601

## Causes

`*` stands inside a positional construct (a `NEAR`, `THEN` or `WITHIN` operand, a phrase slot, a positional filter's operand, or a relation's right side). It may only be a whole query term, or the left side of a relation (`* NOT ENCLOSES spam`).

## Diagnose

The caret shows the `*`.

## Fix

Put a term, phrase or list there; to exclude documents use `* AND NOT x`.

## Example

```
ERROR:  * matches documents, not positions: put a term, phrase or list here; to exclude documents use * AND NOT x
HINT:  Put a term, phrase or list where the * stands, or write * AND NOT x to exclude documents.  See bitbm25 error tinql-match-all-in-span.
CONTEXT:  bitbm25 query text, character 10: a NEAR/3 *
```
