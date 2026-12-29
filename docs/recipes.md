# Recipes

Each recipe solves one common search task with pg_bitbm25 and plain SQL. The SQL reference is
[pg/README.md](../pg/README.md), and each function has a page in
[pg/docs/functions/](../pg/docs/functions/).

## The example table

Every recipe uses this table and this one index. Run the statements in a new database on a server
with pg_bitbm25 installed, as a superuser, since only a superuser can create the extension:

```sql
CREATE EXTENSION pg_bitbm25;

CREATE TABLE products (
	id bigint PRIMARY KEY,
	name text NOT NULL,
	description text,
	category text,
	brand text,
	price numeric(10, 2)
);

CREATE INDEX products_search_idx ON products USING bitbm25 (
	id,
	name,
	(bitbm25.alias(name, 'prefix')) bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode'),
	description,
	category bitbm25_keyword_ops,
	brand bitbm25_keyword_ops,
	price
);
```

The index has three text fields: `name`, a second analysis of `name` for search-as-you-type, and
`description`. It also covers `id`, `price`, and `category` and `brand` as exact keywords, so the
index can evaluate filters, ordering and aggregates on those columns. Covering doesn't keep
Postgres from reading the table. A scan still fetches each result row from the heap, since
`bitbm25.enable_index_only` is off by default, and a count reads the heap to check the visibility
of rows on pages that aren't all-visible.

Put every field that a table searches in one bitbm25 index. One index over every searched column
is the fast plan. Two indexes that are not retired and can answer the same `==>` make it fail with
`index-settings-conflict` when the searched field's analyzer, search analyzer, `k1` or `b` differ.
A partial index counts only for a query that implies its predicate.

## Hybrid search with pgvector

Hybrid search combines a BM25 ranking with a vector-similarity ranking. The two scores are on
different scales, so this recipe combines ranks instead, with reciprocal rank fusion (RRF). Each
row scores the sum of `1 / (60 + rank)` over the lists it appears in. The constant 60 comes from
the paper that introduced RRF, by Cormack, Clarke and Büttcher at SIGIR 2009.

pgvector is not a dependency of pg_bitbm25. The two extensions meet only in SQL. Install a pgvector
release that supports your Postgres version, 0.8.1 or later for Postgres 18, and store embeddings
from your own model:

```sql
CREATE EXTENSION vector;
ALTER TABLE products ADD COLUMN embedding vector(384);
CREATE INDEX products_embedding_idx ON products USING hnsw (embedding vector_cosine_ops);
```

Store a nonzero, 384-dimensional embedding for each product, made by one model. A row whose
embedding is NULL takes part only in the BM25 list. The query takes the search text and the
query's embedding as parameters:

```sql
PREPARE hybrid_search(text, vector) AS
WITH lexical AS (
	SELECT id, bitbm25.score(ctid) AS score
	FROM products
	WHERE description ==> $1
	ORDER BY score DESC, id
	LIMIT 50
),
lexical_ranked AS (
	SELECT id, row_number() OVER (ORDER BY score DESC, id) AS rank
	FROM lexical
),
semantic_ranked AS (
	SELECT id, row_number() OVER (ORDER BY distance, id) AS rank
	FROM (
		SELECT id, embedding <=> $2 AS distance
		FROM products
		WHERE embedding IS NOT NULL
		ORDER BY embedding <=> $2
		LIMIT 50
	) nearest
)
SELECT id, sum(1.0 / (60 + rank)) AS rrf_score
FROM (
	SELECT id, rank FROM lexical_ranked
	UNION ALL
	SELECT id, rank FROM semantic_ranked
) both_lists
GROUP BY id
ORDER BY rrf_score DESC, id
LIMIT 10;
```

From an application, execute `hybrid_search` with the user's text and a nonzero embedding of that
text, made by the same model that made the stored embeddings.

- Each list contributes up to 50 candidates. A longer list finds more rows that rank well in only
  one list, and costs more.
- The HNSW index returns approximate nearest neighbors. It can miss some of the 50 nearest rows,
  and it can return fewer than 50. When you need exact, reproducible results, leave out the HNSW
  index and add `, id` after the distance in the `ORDER BY` of `nearest`. Postgres then orders
  every stored embedding by exact distance, and the `id` decides which rows the `LIMIT` keeps among
  rows at equal distance.
- The `id` after `score DESC` in `lexical` decides which rows the `LIMIT` keeps among rows with
  equal scores. Without it, the 50 rows kept can differ from run to run.
- To favour one list, multiply its term, for example `2.0 / (60 + rank)` for the BM25 list.
- `bitbm25.score(ctid)` gives the score of the `==>` on the table that `ctid` belongs to. Here it is
  in `lexical`, the query that holds the `==>`.
- A filter on a covered column, such as `AND category = 'audio'` in `lexical`, can be evaluated in
  the bitbm25 index. Add the same filter to the inner query of `semantic_ranked` so that both lists
  rank the same rows.

### An exact vector index: pg_calipers

[pg_calipers](https://github.com/devanshuDesai/pg_calipers), from the author of pg_bitbm25, is another index for
pgvector's columns. With its default settings it is meant to return the exact nearest rows, and its README reports
that it did on every query tested. Both lists of the recipe are then exact, though the fused order still depends
on the 50 rows taken from each. pg_calipers needs pgvector for its types and operators. It is a separate
extension with its own releases, for Postgres 17 and 18, and pg_bitbm25 doesn't depend on it.

Install one of its [packages](https://github.com/devanshuDesai/pg_calipers/releases), then create this index in
place of the HNSW one, as a superuser. The hybrid query above stays the same:

```sql
CREATE EXTENSION pg_calipers;
DROP INDEX products_embedding_idx;
CREATE INDEX products_embedding_idx ON products USING calipers (embedding vector_cosine_ops);
```

- For a faster, approximate vector list, set a target share of the true nearest rows, for example
  `SET calipers.recall = 0.95`. It's a target, not a guarantee.
- To filter the vector list inside its index, add the filter's columns to the index after `embedding`,
  if pg_calipers supports their types.
- pg_bitbm25's tests don't cover this pair. pg_calipers's own tests run a similar query over both indexes. Its
  [hybrid search guide](https://github.com/devanshuDesai/pg_calipers/blob/main/docs/hybrid.md) covers backups,
  standbys and updates of the two together, and its README lists its limits and where it's slower.

## Search-as-you-type

The `prefix` field of the example index uses the `edge_ngram` tokenizer. It splits text into runs
of letters and digits, and indexes the first 2 to 10 characters of each run, so `he`, `head` and
`headphone` are all terms of the word `headphones`. Its search analyzer is `unicode`, which doesn't
cut the words a user types into prefixes. So the partial word `head` matches the indexed prefix
`head`.

Search the words that the user has finished on the `name` field, and the word they are still typing
on the `prefix` field. For the input `international head`:

```sql
SELECT id, name, bitbm25.score(ctid) AS score
FROM products
WHERE name ==> 'international'
	AND bitbm25.alias(name, 'prefix') ==> 'head'
ORDER BY score DESC, id
LIMIT 10;
```

A finished word longer than 10 characters still matches through `name`. Searching every word on
`prefix` instead misses rows. `international` has 13 characters, and no indexed prefix is longer
than 10. When the input holds only an unfinished word, leave out the condition on `name`. Run the
query again as each character arrives.

The text after `==>` is TINQL. Characters such as `"`, `*`, `-` and `(` have meanings there, and a
word such as `wi-fi` splits into two terms, which TINQL reads as a phrase. On the `prefix` field,
which has no positions, a phrase fails with `phrase-needs-positions`. So split the user's input
into runs of letters and digits in the application, as `edge_ngram` does, and pass each word through
`bitbm25.maybe_quote`, which quotes a word that TINQL would read as syntax, such as `AND`.

This recipe assumes that the search analyzers of `name` and `prefix` turn each run into one term.
They don't always. Each one splits a run of CJK ideographs, such as `東京`, into one term per
ideograph. Each one also cuts a run longer than 256 bytes, measured after folding, into several
terms. TINQL reads the terms of one word as a phrase, and neither field has positions, so the query
fails with `phrase-needs-positions`. `maybe_quote` protects TINQL syntax, and it doesn't stop the
analyzer from splitting a word. Test the languages your users type, and choose the analyzers for
them.

To show the user which part of each name matched the unfinished word, highlight the `prefix` field.
A call with no query binds the statement's `==>` on that field, and it marks the matched prefix:

```sql
SELECT id, bitbm25.highlight(bitbm25.alias(name, 'prefix')) AS label
FROM products
WHERE name ==> 'international'
	AND bitbm25.alias(name, 'prefix') ==> 'head'
ORDER BY bitbm25.score(ctid) DESC, id
LIMIT 10;
-- for the name 'International Headphones': International <b>Head</b>phones
```

Choose `ngram_min` and `ngram_max` with these limits in mind:

- An unfinished word shorter than `ngram_min` matches nothing on `prefix`, because no word is
  indexed by a shorter prefix. Start querying once the user has typed `ngram_min` characters.
- An unfinished word longer than `ngram_max` matches nothing on `prefix`, because no prefix is that
  long. Raise `ngram_max` to cover the longest words users type before they finish them.
- The field stores up to `ngram_max - ngram_min + 1` terms for each run of letters and digits. On
  100,000 English Wikipedia documents, an `edge_ngram ngram=2,10` segment took 80.3 MB against
  24.4 MB with `standard` analysis, as the README's [Analysis speed](../README.md#analysis-speed)
  table records. Measure the cost on your own data. A short field such as a product name holds far
  fewer terms than whole articles.

An index without an n-gram field can match the unfinished word with a pattern, as in
`name ==> 'international head*'`. A pattern doesn't score. A query whose unscored patterns match
more than 65,536 terms in all is refused with `query-too-many-terms`.

## Faceted counts

`bitbm25.facet(value, top)` is an aggregate. It counts the values of a column among the matching
rows and returns the `top` most frequent as JSON. The rest are summed in `other`, and rows with a
NULL value in `null`:

```sql
SELECT bitbm25.facet(category, 10) AS categories,
	bitbm25.facet(brand, 10) AS brands
FROM products
WHERE description ==> 'wireless headphones';
-- categories: {"buckets": [{"key": "audio", "count": 412}, ...], "other": 37, "null": 2}
```

Buckets come by count, highest first, then by key. A keyword's buckets are keyed by its bytes,
whatever the column's collation.

A results page usually needs the top rows, the total, and the facet counts at once. Window
aggregates over the whole result give all three in one statement:

```sql
SELECT id, name,
	count(*) OVER () AS total,
	bitbm25.facet(category, 10) OVER () AS categories
FROM products
WHERE description ==> 'wireless headphones'
ORDER BY bitbm25.score(ctid) DESC, id
LIMIT 10;
```

The planner can compute these window aggregates in the index when every window is empty, with no
`PARTITION BY`, no `ORDER BY` and the default frame, when the bitbm25 scan gives the statement's
whole `ORDER BY`, and when `LIMIT` and `OFFSET` are constants. When it does, `EXPLAIN` shows
`Custom Scan (bitbm25 count)` and no `WindowAgg`. That node computes the aggregates over every
match once, when the first of the top rows arrives, and attaches them to each row. The rows are the
same either way.

When the user picks a facet, add it as a filter. Equality on a keyword column can be evaluated in
the index when the column's collation is deterministic:

```sql
SELECT brand, count(*), min(price), max(price)
FROM products
WHERE description ==> 'wireless headphones' AND category = 'audio'
GROUP BY brand
ORDER BY count(*) DESC;
```

The planner can compute `count`, `sum`, `avg`, `min` and `max` over covered columns in the index,
with `GROUP BY` on covered columns, when the index holds every restriction of the query and the
query meets the planner's other conditions. `EXPLAIN` then shows `Custom Scan (bitbm25 count)`.
Otherwise Postgres computes the aggregate, and `EXPLAIN` may show `Aggregate Not Pushed Down` with
the reason. For this example's `numeric(10, 2)` prices, both give the same result. Floating-point
aggregates and some aggregates of unconstrained `numeric` columns can differ from Postgres's
results, as [Documented differences](../pg/README.md#documented-differences) describes.

- `GROUP BY` on a keyword, and equality on one, need a deterministic collation for the index to
  evaluate them. Ordering by a keyword, and `min` and `max` of a keyword, need the `C` or `POSIX`
  collation, as in `min(brand COLLATE "C")`.
- The planner leaves an aggregate to Postgres when its estimated state exceeds `work_mem`. In the
  index, an aggregate may use up to four times `work_mem`. Past that it writes Postgres's temporary
  files and still finishes, and its groups come in no order: add an `ORDER BY` to rely on one.
- `SET bitbm25.enable_aggregate_scan = off` leaves every aggregate and facet to Postgres.

## Highlighting and snippets

`bitbm25.snippet` returns the best fragment of a text, with tags around the words that made the
row match. With no `query` argument, it binds the statement's `==>` on the same column:

```sql
SELECT id, name,
	bitbm25.snippet(description, '<mark>', '</mark>', 160) AS excerpt
FROM products
WHERE description ==> 'wireless headphones'
ORDER BY bitbm25.score(ctid) DESC, id
LIMIT 10;
```

- The fourth argument, `max_num_chars`, is the fragment's target size in bytes of UTF-8, counted
  before escaping and tags. A fragment can exceed it when one word is longer.
- `snippet` escapes the fragment's text for HTML, the characters `& < > " '`, and adds the tags
  as given.
- The result is NULL when nothing in the text matches.
- `bitbm25.snippets(description, max_num_chars => 80, "limit" => 3)` returns several fragments,
  best first. `sort_by => 'position'` returns them in document order.
- With a tokenizer that stacks several tokens at one place, such as `ngram`, highlighting reads only
  the start of a long text and raises a NOTICE when it stops early.
- A highlight or snippet of a very long text fails with `highlight-memory-limit` when it would need
  more memory than `bitbm25.highlight_memory_limit`, 1 GB by default. The
  [error's page](../pg/docs/errors/highlight-memory-limit.md) says how long a text each function
  serves.

`bitbm25.highlight` returns the whole text with tags around every match. To highlight a column
that the `WHERE` clause doesn't search, pass the query:

```sql
SELECT id,
	bitbm25.highlight(name, '<mark>', '</mark>', query => 'wireless headphones') AS title,
	bitbm25.snippet(description, '<mark>', '</mark>', 160) AS excerpt
FROM products
WHERE description ==> 'wireless headphones'
ORDER BY bitbm25.score(ctid) DESC, id
LIMIT 10;
```

On an indexed column, the call analyzes the text as that field does. `highlight` doesn't escape the
text, so don't show its result as HTML. For HTML, use `snippet`, or build the markup yourself from
`bitbm25.snippet_positions`. It returns the matches as byte ranges in document order, with
overlapping ranges merged, or NULL when nothing matches:

```sql
SELECT bitbm25.snippet_positions('Wireless headphones with a wireless case', query => 'wireless');
-- {{0,8},{27,35}}
```

Each pair is a half-open range of byte offsets into the text's UTF-8 bytes. In Python,
`text.encode()[start:end].decode()` is the matched word. Escape the text between and inside the
ranges, then add your own tags.
