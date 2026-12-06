# tinql-unsupported-construct

## Message

<construct> not supported in this version

## SQLSTATE

0A000

## Causes

No TINQL construct raises this in this version: boosts (`^N`) and `AT LEAST n OF [..]`, the last ones refused, are supported since query shape (piece 3). The id is kept for a construct a later TIN adds before pg_bitbm25 does.

## Diagnose

The message names the construct; the caret shows where.

## Fix

Rewrite the query without the construct the message names.

## Example

```
ERROR:  <construct> not supported in this version
HINT:  Rewrite the query without this construct; the error's detail names it and the docs page lists TINQL alternatives.  See bitbm25 error tinql-unsupported-construct.
```
