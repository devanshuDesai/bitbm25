# bitbm25.highlight

## Signature

```sql
bitbm25.highlight(document text, begin_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>', query text DEFAULT NULL, <analysis options>) RETURNS text
bitbm25.highlight(document text[], ...same...) RETURNS text[]
```

STABLE, PARALLEL SAFE.

## Arguments

- `document`: the text (or an array, each element highlighted, placed as the index places an array).
- `begin_tag`, `end_tag`: put around each mark. `begin_tag` may hold `$QUERY_PART`, the query part that matched as TINQL writes it, HTML-escaped, and `$QUERY_LABEL`, the same as a name for a page's CSS: lower-cased, each run outside `[a-z0-9]` as one `-`, none at either end (`"t1 t2"` gives `t1-t2`), and empty for a part without any `[a-z0-9]`. A mark of several parts has all of them, the parts with `; ` between them and the labels with a space, so each label is a class of its own. Lead fills both with its internal notation of the part instead.
- `query`: TINQL; NULL binds the statement's `==>` on the same document (see below).
- Analysis options (`tokenizer, case_folding, accent_folding, long_tokens, max_token_bytes, graphemes, position_gaps, stemmer, regex_pattern, ngram_min, ngram_max, ngram_prefix_only, token_chars, jieba_search_mode, chinese_convert, lindera_nfkc, lindera_reading_form, lindera_keep_whitespace, stopwords, stopword_list, min_token_bytes, alpha_num_only, trim`), all `DEFAULT NULL`: TIN's `tin.tokenize` options first, then the analysis piece's (the README's "Index options" lists each). NULL is TIN's default for a standalone call (`position_gaps` defaults to `preserve`, TIN's), or the field's own for a call on an indexed column, where options that differ raise `highlight-options-conflict`.

## Returns

The document with tags around the text that produced the match (TIN's `tin.highlight`): a term's occurrences (stemmed words wrapped whole, and so is a word cut by `max_token_bytes` whichever of its pieces matched), a pattern's or fuzzy term's expansions, every part of `AND`/`OR` whether or not it matched alone, a phrase or span's whole intervals, a relation's satisfying side (`a BEFORE b` marks only the `b`s after an `a`); nothing under `NOT`. Overlapping or touching marks merge into one. The text itself is not escaped: escape it before showing it as HTML. NULL for a NULL document or tag.

With `query` NULL, a planner support function binds the call to every `==>` of the statement on the same document (its column of the same table alias, or the same indexed expression) in `WHERE`, `HAVING`, inner `JOIN .. ON`, the nullable side of an outer join, pulled-up `EXISTS`/`IN`, subqueries and CTEs reached through the document's own row source, `MERGE` actions and `ON CONFLICT .. WHERE`; `EXPLAIN VERBOSE` shows `highlight_bound`. A call on an index field analyzes as the field does. A stacking analyzer reads at most 2^20 tokens' worth of text; past that nothing is marked and the `highlight-truncated` NOTICE says so once per statement. A call whose memory bound (from the document's bytes, its analyzer and its query) passes `bitbm25.highlight_memory_limit` (default 1GB, SUSET) is held to it as it reads the document, and refused when its tokens or marks would pass it, or before it reads it where its bound for a single token passes it (its analyzer's buffers, its query's largest pattern, and one token and its mark, the mark's tags included) (`highlight-memory-limit`, which lists the memory the limit doesn't cover). With the default limit and the default field analyzer, that serves English documents of about 15 MB in `highlight` and in `highlight_ansi` without `wrap_to`, 9 MB in `highlight_ansi` wrapped (`wrap_to` above 0), and 8 MB in `highlight_info`, for a query that marks a few words in a hundred or one in four.

## Example

```sql
SELECT bitbm25.highlight(body) FROM posts WHERE body ==> 'apple pie';
SELECT bitbm25.highlight('b a b', query => 'a BEFORE b');  -- b <b>a</b> <b>b</b>
```

## Errors

`highlight-no-query`, `highlight-options-conflict`, `highlight-memory-limit`, `query-syntax` and the other query errors, `option-invalid`; the `highlight-truncated` NOTICE.
