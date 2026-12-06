# dismax-tie-breaker-out-of-range

## Message

a dis-max tie-breaker must be between 0 and 1, not <value>

## SQLSTATE

22023

## Causes

`bitbm25.disjunction_max(ARRAY[..], tie_breaker)` with a tie-breaker outside `[0, 1]`, NULL, or one that varies by row (a column, a volatile function). A constant is checked at planning; a parameter or a stable expression when the scan starts.

## Diagnose

The message gives the value.

## Fix

Give a value between 0 and 1: `bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'], 0.1)` scores a row `0.9 · best + 0.1 · sum` of its elements' scores; 0 (the default) is the best element's score alone, 1 the plain `OR`'s.

## Example

```
ERROR:  a dis-max tie-breaker must be between 0 and 1, not 1.5
HINT:  Give a value between 0 and 1.  See bitbm25 error dismax-tie-breaker-out-of-range.
```
