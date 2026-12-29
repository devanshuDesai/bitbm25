# weight-out-of-range

## Message

the engine's message

## SQLSTATE

22003

## Causes

A query weight is not finite or out of range.

## Diagnose

The DETAIL gives the range.

## Fix

Use a finite weight within range.

## Example

```
ERROR:  ...
HINT:  Use a finite weight within the range the detail gives.  See winnow error weight-out-of-range.
```
