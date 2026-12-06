# field-ambiguous

## Message

index "<index>" has several text fields: name one

## SQLSTATE

42702

## Causes

A function that reads one text field of an index (`bitbm25.tokenize`, `bitbm25.explain_query`) was given an index with several text fields and no `field`. The fields are the index's text columns (an expression column is named `expr`) and each jsonb path the index has discovered (`meta #>> '{k}'`). Under row-level security a jsonb column is listed as one hidden entry: its paths come from every row.

## Diagnose

The DETAIL lists the fields. `SELECT bitbm25.index_info('<index>')` lists them too.

## Fix

Pass `field => '<name>'` with one of the listed names; for a jsonb sub-field pass the jsonb column as `field` and the key path as `path => '{a,b}'`.

## Example

```
ERROR:  index "docs_idx" has several text fields: name one
DETAIL:  The index's text fields are title, body.
HINT:  Pass field => '<name>' (and path => '{<key>}' for a jsonb field), one of the fields the detail lists.  See bitbm25 error field-ambiguous.
```
