# tinql-bad-range-bound

## Message

a range bound must be one term after analysis; "wi-fi" became ["wi", "fi"]

## SQLSTATE

42601

## Causes

A bound of `A TO B` analyzes to no term (punctuation) or to several (the tokenizer splits it).

## Diagnose

The DETAIL lists the terms the bound became; `bitbm25.explain_query` shows the analysis.

## Fix

Pick one of those terms as the bound, or use `MATCHES` with a regex over whole terms.

## Example

```
ERROR:  a range bound must be one term after analysis; "wi-fi" became ["wi", "fi"]
HINT:  Pick one of those terms as the bound, or use MATCHES.  See bitbm25 error tinql-bad-range-bound.
```
