# column-type-not-yet-supported

## Message

bitbm25 indexes don't cover column "<column>" of type <type> yet (or: bitbm25 indexes on more than one column are not supported yet)

## SQLSTATE

0A000

## Causes

The index declares a column kind (keyword, typed, jsonb, an array) or several columns, which this build of pg_bitbm25 can't read yet. The check runs before any value is read, at CREATE INDEX, INSERT and scans.

## Diagnose

\d <index> shows the indexed columns and their types.

## Fix

Index one text column (text, varchar or citext), or an expression returning text.

## Example

```
ERROR:  bitbm25 indexes don't cover column "meta" of type jsonb yet
HINT:  Index a text column, or an expression that returns text.  See bitbm25 error column-type-not-yet-supported.
```
