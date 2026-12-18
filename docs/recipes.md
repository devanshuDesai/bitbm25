# Recipes

Each recipe solves one common search task with pg_bitbm25 and plain SQL. The SQL reference is
[pg/README.md](../pg/README.md), and each function has a page in
[pg/docs/functions/](../pg/docs/functions/).

## The example table

Every recipe uses this table and this one index:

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
`description`. It also covers `id`, `price`, and `category` and `brand` as exact keywords, so it
can filter, sort and count by them without reading the table.

Put every field that a table searches in one bitbm25 index. One index over every searched column
is the fast plan, and two live indexes that analyze the same field differently make `==>` fail with
`index-settings-conflict`.

## Hybrid search with pgvector

Hybrid search combines a BM25 ranking with a vector-similarity ranking. The two scores are on
different scales, so this recipe combines ranks instead, with reciprocal rank fusion (RRF). Each
row scores the sum of `1 / (60 + rank)` over the lists it appears in. The constant 60 comes from
the paper that introduced RRF, by Cormack, Clarke and Büttcher at SIGIR 2009.

pgvector is not a dependency of pg_bitbm25. The two extensions meet only in SQL. Install pgvector
separately and store embeddings from your own model:

```sql
CREATE EXTENSION vector;
ALTER TABLE products ADD COLUMN embedding vector(384);
CREATE INDEX products_embedding_idx ON products USING hnsw (embedding vector_cosine_ops);
```

The query takes the search text and the query's embedding as parameters:

```sql
PREPARE hybrid_search(text, vector) AS
WITH lexical AS (
	SELECT id, bitbm25.score(ctid) AS score
	FROM products
	WHERE description ==> $1
	ORDER BY score DESC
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

From an application, execute `hybrid_search` with the user's text and the embedding of that text,
made by the same model that made the stored embeddings.

- Each list keeps its best 50 rows. A longer list finds more rows that rank well in only one list,
  and costs more.
- To favour one list, multiply its term, for example `2.0 / (60 + rank)` for the BM25 list.
- `bitbm25.score(ctid)` is valid in the `lexical` query, the one that holds the `==>`. A statement
  may have one scored bitbm25 scan, and this one has exactly one.
- A filter on a covered column, such as `AND category = 'audio'` in `lexical`, is evaluated in the
  bitbm25 index. Add the same filter to the inner query of `semantic_ranked` so that both lists
  rank the same rows.

## Search-as-you-type

The `prefix` field of the example index uses the `edge_ngram` tokenizer. It indexes the first 2 to
10 characters of each word, so `head`, `headp` and `headphone` are all terms of the word
`headphones`. Its search analyzer is `unicode`, which keeps the words a user types whole. So the
partial word `head` matches the indexed prefix `head`.

```sql
SELECT id, name, bitbm25.score(ctid) AS score
FROM products
WHERE bitbm25.alias(name, 'prefix') ==> 'wireless head'
ORDER BY score DESC
LIMIT 10;
```

Words typed side by side must all match, as in any TINQL query. Run the query again as each
character arrives.

To show the user which part of each name matched, highlight the same field. A call with no query
binds the statement's `==>` on that field, and it marks the matched prefix of each word:

```sql
SELECT id, bitbm25.highlight(bitbm25.alias(name, 'prefix')) AS label
FROM products
WHERE bitbm25.alias(name, 'prefix') ==> 'wireless head'
ORDER BY bitbm25.score(ctid) DESC
LIMIT 10;
-- for the name 'Wireless Headphones': <b>Wireless</b> <b>Head</b>phones
```

Choose `ngram_min` and `ngram_max` with these limits in mind:

- A typed word shorter than `ngram_min` matches nothing, because no word is indexed by a shorter
  prefix. Start querying once the user has typed `ngram_min` characters.
- A typed word longer than `ngram_max` matches nothing, because no prefix is that long. Raise
  `ngram_max` to cover the longest words users type in full, or add `OR name ==> '...'` with the
  same text, so that whole words still match through the `name` field of the same index.
- The field stores up to `ngram_max - ngram_min + 1` terms per word. On 100,000 English Wikipedia
  documents, an `edge_ngram ngram=2,10` segment took 80.3 MB against 24.4 MB with `standard`
  analysis, as the README's [Analysis speed](../README.md#analysis-speed) table records. A short
  field such as a product name costs far less than whole articles.

An index without an n-gram field can match prefixes with a pattern, as in
`name ==> 'wireless head*'`. A pattern doesn't score, and a short prefix that matches more than
65,536 terms is refused with `query-too-many-terms`.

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

With a `LIMIT`, no `PARTITION BY`, and no filter that the index can't evaluate, the planner can
count every match in the index while the top 10 stream out. When it does, `EXPLAIN` shows
`Custom Scan (bitbm25 count)` and no `WindowAgg`. The rows are the same either way.

When the user picks a facet, add it as a filter. Equality on a keyword column is evaluated in the
index:

```sql
SELECT brand, count(*), min(price), max(price)
FROM products
WHERE description ==> 'wireless headphones' AND category = 'audio'
GROUP BY brand
ORDER BY count(*) DESC;
```

The index computes `count`, `sum`, `avg`, `min` and `max` over covered columns, with `GROUP BY` on
covered columns, when it holds every restriction of the query. `EXPLAIN` shows
`Custom Scan (bitbm25 count)` when it does, and `Aggregate Not Pushed Down` with the reason when it
doesn't. Postgres computes the aggregate itself in that case, so the result is the same either way.

- `GROUP BY` on a keyword needs a deterministic collation. `min` and `max` of a keyword need
  `COLLATE "C"`.
- The planner leaves an aggregate to Postgres when its estimated state exceeds `work_mem`. In the
  index, an aggregate may use up to four times `work_mem` before it fails with
  `agg-memory-exceeded`.
- `SET bitbm25.enable_aggregate_scan = off` leaves every aggregate and facet to Postgres.

## Highlighting and snippets

`bitbm25.snippet` returns the best fragment of a text, with tags around the words that made the
row match. With no `query` argument, it binds the statement's `==>` on the same column:

```sql
SELECT id, name,
	bitbm25.snippet(description, '<mark>', '</mark>', 160) AS excerpt
FROM products
WHERE description ==> 'wireless headphones'
ORDER BY bitbm25.score(ctid) DESC
LIMIT 10;
```

- The fourth argument, `max_num_chars`, is the fragment's length in bytes, not characters.
- `snippet` escapes the fragment's text for HTML, the characters `& < > " '`, and adds the tags
  as given.
- The result is NULL when nothing in the text matches.
- `bitbm25.snippets(description, max_num_chars => 80, "limit" => 3)` returns several fragments,
  best first. `sort_by => 'position'` returns them in document order.

`bitbm25.highlight` returns the whole text with tags around every match. To highlight a column
that the `WHERE` clause doesn't search, pass the query:

```sql
SELECT id,
	bitbm25.highlight(name, '<mark>', '</mark>', query => 'wireless headphones') AS title,
	bitbm25.snippet(description, '<mark>', '</mark>', 160) AS excerpt
FROM products
WHERE description ==> 'wireless headphones'
ORDER BY bitbm25.score(ctid) DESC
LIMIT 10;
```

On an indexed column, the call analyzes the text as that field does. `highlight` doesn't escape the
text, so don't show its result as HTML. For HTML, use `snippet`, or build the markup yourself from
`bitbm25.snippet_positions`, which returns every match as byte offsets:

```sql
SELECT bitbm25.snippet_positions('Wireless headphones with a wireless case', query => 'wireless');
-- {{0,8},{27,35}}
```

Each pair is a half-open range of byte offsets into the text's UTF-8 bytes. In Python,
`text.encode()[start:end].decode()` is the matched word. Escape the text between and inside the
ranges, then add your own tags.
