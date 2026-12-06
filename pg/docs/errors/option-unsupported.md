# option-unsupported

## Message

<option or value> is not supported yet

## SQLSTATE

0A000

## Causes

A TIN index option or value that pg_bitbm25 doesn't support yet.

## Diagnose

The message names the option.

## Fix

Leave the option out.

## Example

```
ERROR:  index option initial_segment_count is not supported yet
HINT:  Leave the option out; ...  See bitbm25 error option-unsupported.
```
