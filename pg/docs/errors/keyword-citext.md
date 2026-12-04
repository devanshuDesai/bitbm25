# keyword-citext

## Message

column "tag" is citext, whose equality is case-insensitive

## SQLSTATE

22023

## Causes

bitbm25_keyword_ops matches exact values; a citext column's equality ignores case, so the index would disagree with the column's own =.

## Diagnose

Look at the column's type with \d.

## Fix

Index (tag::text) bitbm25_keyword_ops for exact values, or lower(tag) for case-insensitive ones.

## Example

```
ERROR:  column "tag" is citext, whose equality is case-insensitive
HINT:  Index (tag::text) bitbm25_keyword_ops, or lower(tag) for case-insensitive values.  See bitbm25 error keyword-citext.
```
