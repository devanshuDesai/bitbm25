# bitbm25.score_inspect

## Signature

```sql
bitbm25.score_inspect(index regclass, query text, dense_ratio real DEFAULT NULL,
                      term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL,
                      field text DEFAULT NULL, path text[] DEFAULT NULL)
  RETURNS TABLE (term text, weight real, hidden text)
```

STABLE, PARALLEL SAFE.

## Arguments

- `index`: a bitbm25 index.
- `query`: TINQL, as a `==>` on the field would take it.
- `dense_ratio`, `term_add`, `term_replace`: as `bitbm25.score` takes them.
- `field`: the index field (a column name or `bitbm25.alias` name); required when the index has several text fields.
- `path`: a jsonb sub-field's path, for a jsonb column.

## Returns

The terms a `score` call with these options would score for `query` on that field, and their weights, in term order, without scanning: the query's scored terms and weights, minus `score_stop_words` and dense terms when `dense_ratio` is given (pinned terms stay), then `term_add`/`term_replace`, which never re-add a stop word. TIN's `tin.score_inspect` defaults `dense_ratio` to 0.10 because `tin.score` elides by default; here the default is NULL, as `bitbm25.score`'s is.

A pattern, range or `*` matches but scores nothing, so it lists no terms.

`hidden` is NULL unless row-level security applies to the caller. Then nothing derived from the table's rows is shown: when `dense_ratio` is given, whether a term is dense depends on rows the caller may not see, so each query term that density would decide (not a stop word, not pinned, not added) is listed with a NULL weight and `hidden` = `row-level security`. Scoring itself still elides by the statistics of every row, as the index keeps them. The stop words come from the index's options, not its rows, so they are still applied. TIN has no row-level security; this follows `explain_query`. A partitioned table's index holds no rows and is refused (`not-a-bitbm25-index`); a partition's index is checked as a query naming that partition is: `SELECT` on the partition, then the partition's own row-level security, not its parent's.

## Example

```sql
SELECT * FROM bitbm25.score_inspect('posts_idx', 'the apple pie', dense_ratio => 0.1);
```

## Errors

`field-ambiguous`, `field-unknown`, `permission-denied` (no SELECT on the field's column; a jsonb path under row-level security), `query-syntax`, `score-option-out-of-range`, `score-option-conflict`.
