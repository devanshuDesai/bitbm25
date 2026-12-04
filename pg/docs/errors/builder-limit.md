# builder-limit

## Message

a build limit was reached: <what>

## SQLSTATE

54000

## Causes

A row or segment exceeds one of the engine's fixed limits (the detail names the limit and the value).

## Diagnose

Read the error's DETAIL for the limit and the value that exceeded it.

## Fix

Shorten the offending value (for example split a very long document) or report the case if the limit looks wrong.

## Example

```
ERROR:  a build limit was reached
DETAIL:  limit = ..., found = ...
HINT:  The detail names the limit and what exceeded it.  See bitbm25 error builder-limit.
```
