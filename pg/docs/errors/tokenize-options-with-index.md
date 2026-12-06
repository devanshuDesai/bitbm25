# tokenize-options-with-index

## Message

analysis options (<names>) given with an index

## SQLSTATE

22023

## Causes

`bitbm25.tokenize` was given an index and analysis options (`tokenizer`, `stemmer`, ...). With an index the named field's own analysis applies, so the options would be ignored.

## Diagnose

The message names the options given.

## Fix

Drop the options to see the field's tokens, or drop the index to tokenize with the options (TIN's defaults where unset).

## Example

```
ERROR:  analysis options (stemmer) given with an index
DETAIL:  With an index, the field's own analysis applies.
HINT:  Drop the options, or the index.  See bitbm25 error tokenize-options-with-index.
```
