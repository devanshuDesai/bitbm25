# tinql-wildcard-in-range

## Message

a range's bounds are plain terms, not the pattern "ban*"

## SQLSTATE

42601

## Causes

A bound of `A TO B` holds `*` or `?` (a lone `*` is an open bound, which is fine).

## Diagnose

The caret shows the bound.

## Fix

Bounds are plain terms: `banana TO cat`, `* TO cat`. For a pattern, use the pattern itself or `MATCHES` with a regex over whole terms.

## Example

```
ERROR:  a range's bounds are plain terms, not the pattern "ban*"
HINT:  Bounds are plain terms.  See bitbm25 error tinql-wildcard-in-range.
```
