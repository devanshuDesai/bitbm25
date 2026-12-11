# partition-by-invalid

## Message

invalid value for index option "partition_by": "<value>"

## SQLSTATE

22023

## Causes

`partition_by` names the columns whose key ranges split the index's segments, so their values
must have an order the index keeps as Postgres orders them. It was given a name that is not one of
the index's columns, a column twice, or a column that can't be a key:

- a text field (a `text` column indexed for search) or a `jsonb` column;
- an array column (`text[]` under `bitbm25_keyword_ops`, `int4[]`, ...), whose rows hold several
  values;
- a range column (`numrange`, `tstzrange`, ...);
- a keyword column (`bitbm25_keyword_ops`) under a collation other than `C` or `POSIX`, the
  database's default included: ranges follow Postgres's order, which only those collations give
  bytewise.

The keys it takes are covered, single-valued columns of integer, float, numeric, boolean, date,
timestamp, timestamptz or uuid type, and keyword columns under `COLLATE "C"` or `"POSIX"`.

## Diagnose

The DETAIL names the column and what it is.

## Fix

Name a column the index covers as a key, add it to the index, or index a keyword column with
`COLLATE "C"`:

```
CREATE INDEX ON docs USING bitbm25 (body, tenant COLLATE "C" bitbm25_keyword_ops) WITH (partition_by = 'tenant');
```

## Example

```
ERROR:  invalid value for index option "partition_by": "tenant"
DETAIL:  Column "tenant" is a keyword under collation "default", whose order isn't bytewise.
HINT:  Index it with COLLATE "C" (or "POSIX"), as in (tenant COLLATE "C" bitbm25_keyword_ops): key ranges follow Postgres's order, which only those collations give bytewise.  See bitbm25 error partition-by-invalid.
```
