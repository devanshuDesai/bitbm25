# replica-page-reused

## Message

replay reused pages this query was reading; retry

## SQLSTATE

40001

## Causes

On a standby, replay recycled index pages a running query was reading.

## Diagnose

Happens under concurrent VACUUM on the primary.

## Fix

Run the statement again.

## Example

```
ERROR:  replay reused pages this query was reading; retry
HINT:  Run the statement again.  See bitbm25 error replica-page-reused.
```
