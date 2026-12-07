# bitbm25.more_like_this

## Signature

```sql
bitbm25.more_like_this(index regclass, document text, field text DEFAULT NULL,
                       path text[] DEFAULT NULL, min_term_frequency int DEFAULT 1,
                       min_doc_frequency int DEFAULT 1, max_doc_frequency int DEFAULT NULL,
                       max_query_terms int DEFAULT 25, min_word_length int DEFAULT 0,
                       max_word_length int DEFAULT NULL, boost_factor real DEFAULT 1.0,
                       stopwords text[] DEFAULT NULL) RETURNS text
bitbm25.more_like_this(index regclass, document jsonb, <the same options>) RETURNS jsonb
```

STABLE, PARALLEL SAFE.

## Arguments

- `index`, `field`, `path`: the field whose analysis and statistics select the terms (`field` is required when the index has several text fields).
- `document`: the text to find more like; in the jsonb form, `{"field": "text", ..}` over several fields, selected together.
- `min_term_frequency`: a term's least count in the document.
- `min_doc_frequency`, `max_doc_frequency`: the bounds of its document frequency in the index (a term the index doesn't hold is never kept).
- `max_query_terms`: how many terms to keep, best `tf × idf` first (ties: the term's bytes ascending).
- `min_word_length`, `max_word_length`: the bounds of the analyzed term's length in bytes.
- `boost_factor`: the best written term's boost, 0 to 10000 (TINQL's boost range); NULL writes no boosts.
- `stopwords`: analyzed terms never kept (NULL elements are skipped).

A NULL `document` returns NULL. In the jsonb form the document's keys name the fields, so `field` and `path` must be NULL; each value must be a string.

ParadeDB's defaults: no frequency or length exclusions, 25 terms.

## Returns

A TINQL list `[w1^b1 w2^b2 ..]` (any of the terms) for a `==>` on the field: each `w` the first word of the document that produced the term (quoted with `maybe_quote`), kept only if the field's search analyzer turns it back into that one term, each boost `score × boost_factor / best`. `''` (matches nothing) when no term is kept. The jsonb form returns `{"field": "<tinql>", ..}` for the fields that kept a term.

Scores differ from pg_search's, whose `MoreLikeThis` scores every matching row as if `tf = 1`; here each row's real `tf` counts. Rows are the same for the same terms.

## Example

```sql
SELECT id FROM items
WHERE description ==> bitbm25.more_like_this('items_idx', (SELECT description FROM items WHERE id = 3))
ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

## Errors

`field-ambiguous`, `field-unknown`, `mlt-option-invalid`, `permission-denied` (also when row-level security restricts the caller: the selection reads every row's frequencies); the NOTICE `mlt-terms-dropped` when a selected term no word of the document reproduces is dropped.
