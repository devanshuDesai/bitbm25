# score-option-out-of-range

## Message

score option k1 is <value>, out of range (or b, or dense_ratio)

## SQLSTATE

22023

## Causes

A `bitbm25.score` call's `k1` is outside [0, 10000], its `b` outside [0, 1], or its `dense_ratio` negative, infinite or NaN (TIN's domains). A parameter's value is checked when the scan starts.

## Diagnose

The DETAIL gives the option's domain.

## Fix

Pass a value inside the domain. `dense_ratio > 1` keeps every term (and still applies `score_stop_words`); NULL, the default, leaves the option out.

## Example

```
ERROR:  score option k1 is 20000, out of range
DETAIL:  k1 is between 0 and 10000.
HINT:  Pass a value within the domain the detail gives.  See bitbm25 error score-option-out-of-range.
```
