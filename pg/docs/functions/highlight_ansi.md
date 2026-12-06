# bitbm25.highlight_ansi

## Signature

```sql
bitbm25.highlight_ansi(document text, wrap_to integer DEFAULT NULL, query text DEFAULT NULL, <analysis options>) RETURNS text
```

STABLE, PARALLEL SAFE.

## Arguments

- `document`, `query`: as `highlight`.
- `wrap_to`: with a value above 0, the text is rewrapped at whitespace to lines of at most that many characters first (a mark is never split).
- Analysis options (`tokenizer, case_folding, accent_folding, long_tokens, max_token_bytes, graphemes, position_gaps, stemmer, regex_pattern, ngram_min, ngram_max, ngram_prefix_only, token_chars, jieba_search_mode, chinese_convert, lindera_nfkc, lindera_reading_form, lindera_keep_whitespace, stopwords, stopword_list, min_token_bytes, alpha_num_only, trim`), all `DEFAULT NULL`: TIN's `tin.tokenize` options first, then the analysis piece's (the README's "Index options" lists each). NULL is TIN's default for a standalone call (`position_gaps` defaults to `preserve`, TIN's), or the field's own for a call on an indexed column, where options that differ raise `highlight-options-conflict`.

## Returns

`highlight` for a terminal: marks in bold (`ESC[1m` .. `ESC[22m`), TIN's `tin.highlight_ansi`.

## Example

```sql
SELECT bitbm25.highlight_ansi(body, 80) FROM posts WHERE body ==> 'apple';
```

## Errors

As `highlight`.
