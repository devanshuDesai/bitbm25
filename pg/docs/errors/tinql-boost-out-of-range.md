# tinql-boost-out-of-range

## Message

a boost must be finite and between -10000 and 10000, not <factor as written>

## SQLSTATE

42601

## Causes

A boost `^N` (or a constant score `^=c`) whose number, read as a 32-bit float, is above 10000 either way or not finite (`^10001`, `^1e5`, `^1e39`). TIN's range is 0 to 10000; pg_bitbm25 also takes negative factors down to -10000 (ParadeDB's negative boosts).

## Diagnose

The caret shows the `^`; DETAIL gives the factor as written (`factor = 10001`).

## Fix

Write a factor between -10000 and 10000: `title ==> 'shoes^2'`, `body ==> '(cheap)^-0.5'`.

## Example

```
ERROR:  a boost must be finite and between -10000 and 10000, not 10001
DETAIL:  factor = 10001
HINT:  TIN's range is 0 to 10000 (negative down to -10000 here); write a smaller factor.  See bitbm25 error tinql-boost-out-of-range.
CONTEXT:  bitbm25 query text, character 2: a^10001
```
