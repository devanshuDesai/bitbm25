# synonym-argument-invalid

## Message

The message names the argument: an unknown field, no field on an index with several, a `mode`
other than `all` or `any`, `max_alternatives` outside 1 to 4096, a field whose search analyzer
stacks tokens, a multi-word alternative on a field without positions, or an index with no text
field; or (42501) an index with jsonb columns on a table whose row-level security hides rows from
the caller (its jsonb fields are named after keys from every row).

## SQLSTATE

22023 / 42501

## Causes

`bitbm25.expand_synonyms` was called with arguments it can't use.

## Diagnose

For a field, the DETAIL lists the index's fields as the function takes them: index column names
(`body`, `expr` for an expression) and jsonb paths as `meta #>> '{a,b}'`.

## Fix

Pass one of the names the DETAIL lists, `mode => 'all'` or `'any'`, a `max_alternatives` from 1 to
4096; for a stacking field, recreate the index with a search analyzer that doesn't stack
(`search_tokenizer = 'unicode'` on an n-gram field, `search_jieba_search_mode = false` for Jieba);
for multi-word alternatives, index the field with positions.

## Example

```
ERROR:  field "titel" is not a text field of index "docs_idx"
DETAIL:  The index's fields are title, body, meta #>> '{color}'.
HINT:  Name one of the fields the detail lists: bitbm25.expand_synonyms('docs_idx', 'title', ...).  See bitbm25 error synonym-argument-invalid.
```
