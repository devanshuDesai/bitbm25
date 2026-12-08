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

Leave the option out. For TIN's `initial_segment_count`, use `target_segment_count`: it sets the
segments a build makes, and merges never leave fewer (one name per setting, as Postgres does).

## Example

```
ERROR:  index option initial_segment_count is not supported yet
HINT:  Use target_segment_count instead: it sets the segments a build makes, and merges never leave fewer.  See bitbm25 error option-unsupported.
```
