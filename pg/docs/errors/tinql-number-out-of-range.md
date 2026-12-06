# tinql-number-out-of-range

## Message

N is past the largest number, 4294967295

## SQLSTATE

22003

## Causes

A number in the query (a distance, slop, window or fuzzy prefix) doesn't fit in 32 bits.

## Diagnose

The caret shows the number.

## Fix

Use a number of at most 4294967295. Any larger distance means the same as that one.

## Example

```
ERROR:  4294967296 is past the largest number, 4294967295
HINT:  Use a number at most 4294967295.  See bitbm25 error tinql-number-out-of-range.
CONTEXT:  bitbm25 query text, character 3: a~4294967296
```
