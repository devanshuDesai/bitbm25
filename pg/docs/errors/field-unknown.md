# field-unknown

## Message

"<name>" is not a text field of index "<index>"

## SQLSTATE

42703

## Causes

`field` or `path` names no text field of the index: a column the index doesn't hold as text, a misspelling, a jsonb path no row has had yet (paths are discovered as rows arrive), or `field`/`path` given without an index.

## Diagnose

The HINT lists the index's text fields. `SELECT bitbm25.index_info('<index>')` lists its fields and discovered jsonb paths.

## Fix

Name one of the listed fields. For a jsonb sub-field, pass the jsonb column as `field` and the keys as `path => '{a,b}'`, for a path some row has.

## Example

```
ERROR:  "nope" is not a text field of index "docs_idx"
HINT:  Name one of the index's text fields: title, body.  See bitbm25 error field-unknown.
```
