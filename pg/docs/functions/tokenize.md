# bitbm25.tokenize

## Signature

```sql
bitbm25.tokenize(document text, index regclass DEFAULT NULL, field text DEFAULT NULL, path text[] DEFAULT NULL, search boolean DEFAULT false, <analysis options>) RETURNS TABLE (token text, position int4, start_byte int4, end_byte int4)
```

STABLE, PARALLEL SAFE.

## Arguments

- `document`: the text.
- `index`, `field`, `path`: a text field of a bitbm25 index (`field` names an index column, `expr` for an expression, or a jsonb column with `path` for a sub-field); with an index, its index analyzer, or its search analyzer with `search => true`.
- Analysis options (`tokenizer, case_folding, accent_folding, long_tokens, max_token_bytes, graphemes, position_gaps, stemmer, regex_pattern, ngram_min, ngram_max, ngram_prefix_only, token_chars, jieba_search_mode, chinese_convert, lindera_nfkc, lindera_reading_form, lindera_keep_whitespace, stopwords, stopword_list, min_token_bytes, alpha_num_only, trim`), all `DEFAULT NULL`: TIN's `tin.tokenize` options first, then the analysis piece's (the README's "Index options" lists each). NULL is TIN's default for a standalone call (`position_gaps` defaults to `preserve`, TIN's), or the field's own and refused beside `index` (`tokenize-options-with-index`).

## Returns

The analyzer's tokens in order with their positions as the index places them (0 increments for stacked tokens, kept gaps under `position_gaps = 'preserve'`) and their byte ranges. `SELECT token FROM ...` is TIN's `tin.tokenize`. A stacking analyzer (`ngram`, `edge_ngram`) reads at most 2^20 tokens' worth of text and raises the `highlight-truncated` NOTICE when it stopped early.

## Example

```sql
SELECT * FROM bitbm25.tokenize('Hello, World');
-- (hello,0,0,5), (world,1,7,12)
SELECT token FROM bitbm25.tokenize('running', 'posts_body_idx', 'body');
```

## Errors

`field-ambiguous`, `field-unknown`, `tokenize-options-with-index`, `not-a-bitbm25-index`, `permission-denied`, `option-invalid`.
