# tinql-bad-range-bound

## Message

a range bound must be one term after analysis; "wi-fi" became ["wi", "fi"]

## SQLSTATE

42601

## Causes

A bound of `A TO B` analyzes to no term (punctuation) or to several (the tokenizer splits it).

## Diagnose

The message lists the terms the bound became; the caret shows the bound.

## Fix

Pick one of those terms as the bound, or use `MATCHES` with a regex over whole terms.

## Example

```
ERROR:  a range bound must be one term after analysis; "wi-fi" became ["wi", "fi"]: pick one of those, or use MATCHES with a regex over whole terms
HINT:  A range bound must be one term after analysis (the message lists what it became): pick one of those terms as the bound, or use MATCHES with a regex over whole terms.  See bitbm25 error tinql-bad-range-bound.
CONTEXT:  bitbm25 query text, character 1: wi-fi
```
