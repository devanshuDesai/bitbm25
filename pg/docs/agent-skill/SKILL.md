---
name: pg-bitbm25
description: Search, rank, highlight and diagnose full-text queries in Postgres with the pg_bitbm25 extension (bitbm25 indexes, the ==> operator, TINQL query text, bitbm25.score). Use when writing or debugging queries against a bitbm25 index, choosing index options, or reading a bitbm25 error.
---

# pg_bitbm25 for agents

When results look wrong, run `explain_query`. When a query is slow, start with plain `EXPLAIN` and `index_info`. Run `EXPLAIN (ANALYZE)` only on a statement that is safe to run again: it executes the statement, writes included (an `UPDATE`, a `DELETE`, or a `SELECT` whose `WITH` writes), and psql commits it. To time a write without keeping its effect, run it between `BEGIN` and `ROLLBACK`, as Postgres's EXPLAIN page shows ([18](https://www.postgresql.org/docs/18/sql-explain.html), [17](https://www.postgresql.org/docs/17/sql-explain.html)).

## Querying

```sql
CREATE INDEX posts_body_idx ON posts USING bitbm25 (body) WITH (stemmer = 'en', positions = true);

SELECT id, bitbm25.score(ctid) AS s, bitbm25.highlight(body)
FROM posts WHERE body ==> 'apple pie' ORDER BY s DESC LIMIT 10;
```

- `column ==> 'tinql'` is answered only by a bitbm25 index scan; the right side is fixed for the execution (a constant, a `$n`, a stable expression).
- `bitbm25.score(ctid)` is the row's exact BM25 score for the `==>` on its table.
- `bitbm25.highlight(body)`, `bitbm25.snippet(body)` with no `query =>` bind the statement's `==>` on the same column; elsewhere pass `query => '...'`.
- `body ==> ANY (ARRAY['q1', 'q2'])` is one `==>` over the `OR` of its elements; `bitbm25.disjunction_max(ARRAY[title ==> 'q', body ==> 'q'], 0.3)` scores a row by its best element's score plus 0.3 times the other matching elements' scores; `bitbm25.alias(col, 'name')` indexes and searches one column under a second analysis; a join's `p.body ==> a.topics` works (scored in a nested loop or a `LATERAL` subquery).

## TINQL in one table

| Want | Write |
|---|---|
| both words | `apple pie`, `apple AND pie` |
| either | `apple OR pie`, `[apple pie]` |
| without | `apple AND NOT pie` |
| phrase, gap, slop | `"apple pie"`, `"apple _ pie"`, `"apple pie"~2` |
| near, in order | `a NEAR/3 b`, `a THEN/3 b` |
| relations | `a BEFORE b`, `a ENCLOSES b`, `a NOT OVERLAPPING b` |
| where in the field | `a IN FIRST 10 WORDS` |
| patterns (don't score) | `appl*`, `*tion`, `MATCHES colou?r`, `a TO c` |
| fuzzy | `colour~2`, `colour~0:2` |
| every row with a term | `*` |
| weigh a part more (or less) | `apple^2`, `"craft beer"^3`, `(a b)^-0.5` |
| one score for every match | `(shoes boots)^=1` (around the whole text only) |
| at least n of a list | `AT LEAST 2 OF [a b c]`, `AT LEAST 50% OF [a b c d]` |

Keywords are upper case. Phrases, spans and positional filters need `positions = true`. `bitbm25.maybe_quote(word)` makes any word safe to splice into TINQL.

### From tsquery (no converter: rewrite)

| tsquery | TINQL |
|---|---|
| `a & b` | `a b` |
| `a \| b` | `a OR b` |
| `!a` | `AND NOT a` (beside a positive term) |
| `a <-> b` | `"a b"` |
| `a <N> b` | `"a _ b"` with N−1 `_` |
| `a:*` | `a*` |
| weights A–D | one text field each, `==>` per field combined with `OR` |

## Switches

- Index options in `WITH (...)`, which a text column can override in `bitbm25_text_ops (...)`: the analysis options (`tokenizer`, `stemmer`, `stopwords`, `case_folding`, `accent_folding` and more), `search_<option>` for the query side, `positions`, `position_gaps`, `k1` and `b`. Only in `WITH (...)`: `max_mutable_segment_size`, `pending_analyzed` (inserts store analyzed terms, so queries and flushes don't analyze pending rows again), `merge_on_insert` (a statement that flushed merges once at its end, within `maintenance_work_mem`; read `bitbm25.backend_merges()` and `bitbm25.segment_count(index)`), `dead_percent_threshold`, `order_field`, `retired` (take an index out of planning without a rebuild). Rebuild when a change alters what the build recorded.
- Settings: `bitbm25.enable_matcher_scan` (off: a query needing a bitbm25 matcher scan is an error; Postgres can still test a `==>` per row as a filter), `bitbm25.planner_warnings` (on: NOTICEs saying what wasn't pushed down), `bitbm25.fuzzy_transposition_cost` (2, TIN's; 1, ParadeDB's), `bitbm25.debug_multi_index` (forces how `==>` on several indexes combine; tests and comparisons).

## Errors

The HINT of an error raised through the extension's diagnostic catalog ends with `See bitbm25 error <id>.`. `SELECT bitbm25.explain_error('<id>')` returns the page (Message, SQLSTATE, Causes, Diagnose, Fix, Example); `bitbm25.explain_error('')` lists every id. `\set VERBOSITY verbose` shows the SQLSTATE and DETAIL. The `highlight-truncated` NOTICE means a stacking analyzer (n-grams) read only the start of a long text.

## Inspection

- `bitbm25.explain_query(index, query, field)`: the analysis in force, the lowered query tree, each pattern's expansion, each term's `df` and weight, the field's statistics; a query that doesn't parse comes back as `{"error": ...}` instead of raising. `explain_query_text` prints it indented.
- `bitbm25.index_info(index)`: options as stored and built, fields, columns, jsonb paths, generation, segments, pending rows, merge debt, metapage claims, cache files. `index_info_text` prints it.
- `bitbm25.tokenize(text, index, field)`: the tokens a field makes of a text, with positions and byte ranges; `search => true` for the query side.
- `bitbm25.highlight_info(text, query => ...)`: what a highlight marks, as data.
- `EXPLAIN (VERBOSE)`: the scan's `Predicate`, `Sort Keys`, `Limit Hint`, `Not Pushed Down`; `bitbm25.highlight_bound(...)` where a highlight was bound.
- `bitbm25.verify(index)`: the current segments, exclusions, pending list, descriptor and this server's cache files; stops at the first problem and repairs nothing (granted like amcheck).

Under row-level security, functions that print or choose by whole-index statistics (`explain_query`'s `df`, `index_info`'s jsonb paths, snippets' fragment choice) hide them, as `pg_stats` does; `score()` still uses them.
