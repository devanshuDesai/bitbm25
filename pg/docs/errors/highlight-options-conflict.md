# highlight-options-conflict

## Message

the analysis options given differ from those of the field of index "<index>" this call highlights

## SQLSTATE

22023

## Causes

A highlight call on an indexed document (bound to the statement's `==>`, or with `query =>` on an index field) was given analysis options (`stemmer`, `tokenizer`, ...) that, applied over the field's own settings, would analyze differently from the field. A bound call always analyzes with the field's analysis, as the scan does (TIN: "Supplied options must match the selected index").

## Diagnose

The DETAIL shows the field's analyzer and position gaps and what the options would make of them. `SELECT bitbm25.index_info('<index>')` lists every field's settings.

## Fix

Drop the options; the field's analysis applies. To highlight with other options, pass the text as a value the index doesn't hold, for example `bitbm25.highlight(body || '', query => '...', stemmer => 'fr')`.

## Example

```
ERROR:  the analysis options given differ from those of the field of index "docs_idx" this call highlights
DETAIL:  The field analyzes as "standard case=fold accents=fold stem=english maxtoken=256" with position_gaps Collapse; with the options it would be "standard case=fold accents=fold stem=french maxtoken=256" with Collapse.
HINT:  drop the options; the field's analysis applies.  See bitbm25 error highlight-options-conflict.
```
