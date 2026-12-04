# value-out-of-range

## Message

the engine's message

## SQLSTATE

22003

## Causes

A value is outside the range its kind holds.

## Diagnose

The DETAIL gives the range.

## Fix

Use a value within the range.

## Example

```
ERROR:  ...
HINT:  Use a value within the range the detail gives.  See bitbm25 error value-out-of-range.
```
