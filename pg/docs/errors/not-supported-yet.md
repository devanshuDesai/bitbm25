# not-supported-yet

## Message

the engine's message, naming the construct

## SQLSTATE

0A000

## Causes

The statement uses a construct that a later parity piece of pg_bitbm25 adds; the engine recognizes it but doesn't run it yet.

## Diagnose

The message names the construct.

## Fix

Rewrite the statement without the construct, or wait for the release that adds it.

## Example

```
ERROR:  ...
HINT:  Rewrite the statement without the construct the message names.  See bitbm25 error not-supported-yet.
```
