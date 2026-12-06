# tinql-unsupported-construct

## Message

<construct> not supported in this version (piece 3, scoring controls, adds it)

## SQLSTATE

0A000

## Causes

The query uses a boost (`apple^2`, `"big bad"~2^1.5`) or `AT LEAST n OF [...]`, which arrive with the scoring-controls piece. Every other TINQL construct is supported.

## Diagnose

The message names the construct; the caret shows where.

## Fix

Remove `^N`. Write `AT LEAST n OF [...]` as an `OR` of the `ALL OF` combinations (`AT LEAST 2 OF [a b c]` is `ALL OF [a b] OR ALL OF [a c] OR ALL OF [b c]`), or drop it.

## Example

```
ERROR:  boosts (^N) are not supported in this version (piece 3, scoring controls, adds it)
HINT:  Not available in this version: remove ^N; write AT LEAST n OF [...] as an OR of the ALL OF combinations, or drop it.  See bitbm25 error tinql-unsupported-construct.
CONTEXT:  bitbm25 query text, character 6: apple^2
```
