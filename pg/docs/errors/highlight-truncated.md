# highlight-truncated

## Message

a document was highlighted only in part

(a NOTICE, not an error; `tokenize` says "tokenized")

## SQLSTATE

01000 (NOTICE)

## Causes

The field's analyzer stacks tokens (`ngram`, `edge_ngram`, Jieba's search mode), and a highlight, snippet or `tokenize` call reads such a text only up to the first 2^20 tokens (about `1048576 / (ngram_max - ngram_min + 1)` bytes), so its time and memory stay bounded whatever the text. Nothing past that prefix is marked or returned. The NOTICE is raised once per top-level statement, however many rows truncate.

## Diagnose

`bitbm25.highlight_info(document, query => ...)` returns `truncated` and `read_bytes`, which says where marking stopped; the NOTICE's DETAIL gives the bytes read and the document's bytes.

## Fix

Highlight an expression column with a non-stacking analysis, for example an index field `bitbm25.alias(body, 'plain')` with `tokenizer = 'unicode'`, or highlight shorter texts.

## Example

```
NOTICE:  a document was highlighted only in part
DETAIL:  only the first 349525 of 400007 bytes of a document were highlighted (the field's analyzer stacks tokens)
HINT:  use bitbm25.highlight_info to see where; highlight an expression column with a non-stacking analysis, e.g. bitbm25.alias(body, 'plain').  See bitbm25 error highlight-truncated.
```
