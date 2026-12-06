# numrange-too-wide

## Message

numrange bound 123456789012345678901234567890123456789 has 39 digits, more than the 38 a bitbm25 index stores

## SQLSTATE

22003

## Causes

A row being inserted, or indexed by CREATE INDEX or REINDEX, has a bound of a covered numrange column with more than 38 significant digits at its display scale (the digits of its text form, leading zeros not counted, trailing ones counted: `1.000` has 4). The index stores each bound exactly, at its own scale, in 38 digits. The bound's text in the message is cut at 40 characters.

## Diagnose

Find the rows: `SELECT ctid, col FROM t WHERE length(ltrim(regexp_replace(lower(col)::text, '\D', '', 'g'), '0')) > 38 OR length(ltrim(regexp_replace(upper(col)::text, '\D', '', 'g'), '0')) > 38`.

## Fix

Index an expression that rounds the bounds, e.g. `numrange(round(lower(col), 6), round(upper(col), 6), '[)')`, or leave the column out of the index.

## Example

```
ERROR:  numrange bound 123456789012345678901234567890123456789 has 39 digits, more than the 38 a bitbm25 index stores
HINT:  Index an expression that rounds the bounds, e.g. numrange(round(lower(col), 6), round(upper(col), 6), '[)'), or don't cover the column.  See bitbm25 error numrange-too-wide.
```
