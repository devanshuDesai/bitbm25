# option-invalid

## Message

invalid value for index option "<name>": "<value>"

or: index option "<name>" doesn't apply to tokenizer "<tokenizer>"

or: tokenizer "<tokenizer>" needs index option "<name>"

or: stemmer needs case_folding = 'fold'

or: index options of one clause hold <n> bytes, more than 1536

## SQLSTATE

22023

## Causes

An index option or a text field's opclass parameter was given a value outside its set; an option
was given with a tokenizer that doesn't take it, at the tokenizer's own level or a narrower one
(a `WITH` default a field's own tokenizer doesn't take is skipped instead); a tokenizer misses an
option it needs (`regex` needs `regex_pattern`, `ngram` and `edge_ngram` need `ngram_min` and
`ngram_max`); options don't combine (a stemmer with `case_folding = 'preserve'`, `ngram_min`
above `ngram_max`); or the options of one clause take more than 1,536 bytes as Postgres stores
them (a long `stopword_list`), past what its catalog row can safely hold.

## Diagnose

The DETAIL lists the valid values, the tokenizers that take the option, or the engine's reason.

## Fix

The HINT gives the corrected clause, in `CREATE INDEX ... WITH (...)` or the column's opclass
parameters.

## Example

```
ERROR:  index option "graphemes" doesn't apply to tokenizer "whitespace"
DETAIL:  graphemes applies to tokenizer unicode.
HINT:  Drop graphemes, or name a tokenizer that takes it: body bitbm25_text_ops (tokenizer = 'unicode', graphemes = 'retain').  See bitbm25 error option-invalid.
```
