# bitbm25.explain_query

## Signature

```sql
bitbm25.explain_query(index regclass, query text, field text DEFAULT NULL, path text[] DEFAULT NULL) RETURNS jsonb
```

STABLE, PARALLEL SAFE.

## Arguments

- `index`, `field`, `path`: one text field, as `tokenize` names it.
- `query`: TINQL.

## Returns

What the scan does with the query on that field: `analysis` (index and search analyzers, positions, gaps, k1, b), the lowered `tree` (each node's `kind`, its TINQL, its byte `span` in the query where the parser keeps one, its `kids`), each pattern, fuzzy term or range's `expansions` (the first 100 terms and the count), each scored term's `df`, `weight` and whether it is `pinned` (an explicit `^` above it, `^1.0` included: a dense term so marked still scores under `score`'s `dense_ratio`), and `stats` (`rows`, `avglen`). The query as written: `syntax`, its parse tree (each node's `kind`, its byte `span` in the query, a node the parser keeps no span for spanning its kids, its `kids`), and `words`, each written word's `text`, `span`, `tokens` under the search analyzer, and what it `became` with the `reason`: `term`, `phrase` (several positions, or inside a quoted phrase), `nothing` (no token: it matches nothing) or `dropped` (stopwords alone: it drops out). For a constant score `(q)^=c`, `constant` is `c`: every matching row scores it, whatever its terms. A query that fails to parse returns `{"error": {"id", "span", "message", "hint"}}` instead of raising. Under row-level security the expansions' terms, `df` and `stats` are null, with `"hidden": "row-level security"` (`pg_stats`' rule).

## Example

```sql
SELECT bitbm25.explain_query('posts_body_idx', 'apple OR appl*', 'body');
```

## Errors

`field-ambiguous`, `field-unknown`, `not-a-bitbm25-index`, `permission-denied`; expansion limits (`query-too-many-terms`).
