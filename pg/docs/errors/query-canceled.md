# query-canceled

## Message

canceling statement

## SQLSTATE

57014

## Causes

The statement was canceled or timed out while the engine ran.

## Diagnose

Check statement_timeout.

## Fix

Run it again, or raise statement_timeout.

## Example

```
ERROR:  canceling statement
HINT:  The statement was canceled; run it again.  See bitbm25 error query-canceled.
```
