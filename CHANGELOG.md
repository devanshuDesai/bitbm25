# Changelog

This file records the user-visible changes to the bitbm25 engine and to pg_bitbm25, its Postgres
extension. It follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Version numbers
follow [docs/versioning.md](docs/versioning.md).

<!-- owner to set: the version number of the first release. Cargo.toml, pg/Cargo.toml, META.json
and packaging/debian/changelog on main all still say 0.1.0. This file uses 0.1.0 for the engine
as it stood at commit 39367f4, so the first release needs a later number. -->

## Unreleased

Everything in this section is new since 0.1.0. The largest addition is pg_bitbm25, the Postgres
extension, whose reference is [pg/README.md](pg/README.md).

### Postgres extension

- An index access method named `bitbm25`, for Postgres 17 and 18. `CREATE EXTENSION pg_bitbm25`
  needs no `shared_preload_libraries` entry and no settings.
- The `==>` operator on `text` and `text[]`. Only a bitbm25 index answers it. With no index on the
  column, the query is an error, never a sequential scan.
- `bitbm25.score(ctid)`, the row's exact BM25 score, readable anywhere above the table's scan.
- `count(*)` answered in the index, exact under every isolation level.
- Index pages are WAL-logged with Generic WAL and full-page images, so crash recovery, streaming
  replicas and base backups work as they do for any index.
- Cache files. Each segment is copied once from its pages into `$PGDATA/bitbm25_cache`, and every
  backend maps that file.
- Inserts go to a pending list that queries search. The inserting backend flushes the list into a
  segment once it passes `max_mutable_segment_size` bytes or 16,384 rows.
- VACUUM excludes dead rows, flushes the pending list, merges segments within
  `maintenance_work_mem`, and recycles pages.
- Index options `k1`, `b`, `positions`, `max_mutable_segment_size`, `dead_percent_threshold`,
  `engine_tuning`, `order_field` and `retired`.
- `retired = true` takes an index out of planning, so a rebuilt index can replace an old one with
  no error window. `CREATE INDEX CONCURRENTLY` and `REINDEX INDEX CONCURRENTLY` are tested under
  concurrent inserts, updates and deletes.
- Works in `UPDATE`, `DELETE`, `SELECT ... FOR UPDATE`, cursors, prepared statements and generic
  plans, under row-level security, with expression and partial indexes, on unlogged tables, and on
  streaming replicas. A query on a replica returns exact results or fails with SQLSTATE 40001.
- `bitbm25.verify(index, deep)` checks every page chain, checksum and cache file.
  `bitbm25.cache_bytes(index)` returns the size of the index's cache files.
- Every error has a stable id, a SQLSTATE, a HINT that names the id, and a page in
  `pg/docs/errors/`. `bitbm25.explain_error(id)` returns that page.

### Query language

- Query text is TINQL, TIN's query language. That covers booleans, lists, `ALL OF`, phrases with
  `_` gaps, `[...]` slots and `~N` slop, `NEAR/N`, `THEN/N`, `WITHIN N`, span relations,
  positional filters, prefix, wildcard, fuzzy and regex patterns, term ranges, and `*`.
- `pg/t/030_lead_compat.pl` checks that the `same` queries in `pg/t/lead_queries.txt` return the
  rows PlanetScale's Lead returns.
- Phrases, spans and positional filters need `positions = true`, which defaults to `false`.
  Without positions, such a query fails with `phrase-needs-positions`, and its HINT gives the SQL
  that switches the field over.
- `bitbm25.fuzzy_transposition_cost = 1` counts a swap of neighbouring characters as one edit
  instead of two.
- In the engine, `Query::parse_tin_field` and `Query::parse_tin_leaf` read TINQL. Every query
  error carries a stable id and the span of the query text, read with `bitbm25::diagnostic`.

### Analysis

- Tokenizers `unicode` (the default), `whitespace`, `simple`, `literal`, `regex`, `ngram`,
  `edge_ngram`, `source_code`, `icu`, `chinese_compatible`, `jieba`, `lindera_zh`, `lindera_ja`
  and `lindera_ko`.
- Analysis options, as index options and as per-field operator class parameters: case folding,
  accent folding with Lucene's ASCII folding as one choice, stemmers for 20 languages, stopword
  lists, token length limits, grapheme handling, and Chinese script conversion. The full table is
  under [Analysis options](pg/README.md#analysis-options).
- A separate search analyzer per field through `search_<option>` options. One use is an
  `edge_ngram` field searched with `unicode`.
- Tokenizers with large data are cargo features, off in a source build: `icu`, `jieba`,
  `chinese-convert`, `lindera-ja`, `lindera-ko` and `lindera-zh`. An index that names a tokenizer
  the build lacks fails with `analyzer-not-built`.
- `bitbm25.expand_synonyms` rewrites the words a user typed with alternatives from Solr-format
  rules. `bitbm25.check_synonym_rule` checks one rule.
- The event trigger `bitbm25_check_create_index` checks analysis options before `CREATE INDEX`
  runs.
- In the engine, `ANALYSIS_VERSION` changes whenever any analyzer's output changes. The extension
  refuses an index built under another analysis version.

### Covering and facets

- Operator classes `bitbm25_text_ops`, `bitbm25_text_array_ops`, `bitbm25_json_ops`,
  `bitbm25_column_ops` and `bitbm25_keyword_ops`. One index covers several text fields, `jsonb`
  key paths discovered as rows arrive, and typed columns: integers, floats, `numeric` of any
  precision, `bool`, `uuid`, dates, timestamps, and their ranges and arrays.
- The index evaluates filters on covered columns with SQL's three-valued logic. Postgres rechecks
  what the index can't evaluate, and `EXPLAIN` lists it under `Not Pushed Down`.
- Aggregates over covered columns run in the index when it holds every restriction: `count`,
  `sum`, `avg`, `min`, `max`, `bool_and`, `bool_or`, the `DISTINCT` forms of `count`, `sum` and
  `avg`, `percentile_cont`, `percentile_disc`, `array_agg` and `string_agg`, with `GROUP BY` keys
  over covered columns. `EXPLAIN` then shows `Custom Scan (bitbm25 count)`.
- `bitbm25.facet(value, top)`, an aggregate that counts values into JSON buckets. Beside a top-k
  query, `count(*) OVER ()` and `bitbm25.facet(...) OVER ()` are computed in the same scan.
- `bitbm25.enable_aggregate_scan = off` leaves every aggregate and facet to Postgres.

### Query shape

- Boosts `^N`, negative ones included, constant scores `(q)^=c`, and `AT LEAST n OF [...]`.
- `col ==> ANY (ARRAY[...])` as one leaf, with SQL's three-valued `= ANY`.
- `bitbm25.disjunction_max(ARRAY[...], tie_breaker)`.
- Joins. A `LATERAL` subquery searches once per outer row and scores each search. A join clause
  such as `p.body ==> a.topics` plans a parameterized scan inside a nested loop, and
  `bitbm25.match_bound` evaluates it at a hash or merge join.
- Several bitbm25 indexes in one query plan one scan over them, which intersects or unites their
  rows before any heap fetch. `ORDER BY bitbm25.score(ctid) DESC LIMIT k` over several indexes
  stops once the k-th row is certain.
- A restriction that another Postgres index answers is read as that index's bitmap in the same
  scan. `bitbm25.enable_index_probe`, on by default, controls it.
- `bitbm25.alias(col, 'name')` indexes one column under a second analysis.
- The matcher scan, a heap scan that tests each row, answers trees no index narrows.
  `bitbm25.enable_matcher_scan = off` makes such a query an error instead.
- `bitbm25.planner_warnings = on` reports, as NOTICEs, what the planner didn't push down.

### Functions

- Highlighting with `bitbm25.highlight`, `highlight_ansi` and `highlight_info`. A call with no
  `query` argument binds the statement's `==>` on the same column.
- Snippets with `bitbm25.snippet`, `snippets` and `snippet_positions`.
- `bitbm25.tokenize` and `bitbm25.maybe_quote`.
- Inspection with `bitbm25.explain_query`, `bitbm25.index_info` and their `_text` forms.
- Scoring controls: `bitbm25.score(ctid, dense_ratio, k1, b, term_add, term_replace)`,
  `bitbm25.max_score`, `bitbm25.explain_score`, `bitbm25.score_inspect`, and the index option
  `score_stop_words`.
- `bitbm25.more_like_this(index, document)`, which returns TINQL for a `==>`.
- A page for each function in `pg/docs/functions/`, listed in `pg/docs/llms.txt`.

### Execution and scale

- `EXPLAIN (ANALYZE)` counters: `Segments`, `Segments Pruned`, `Blocks Scored`,
  `Blocks Skipped By Bound`, `Blocks Skipped By Filter`, `Rows Scored`, `Searches`,
  `Heap Fetches`, `Heap Pages`, `Cache Files Mapped`, `Cache Files Built` and
  `Pending Rows Searched`.
- Four switches, each off by default: `bitbm25.enable_read_stream`, `bitbm25.enable_index_only`,
  `bitbm25.enable_join_limit_hint` and `bitbm25.enable_pending_reuse`.
- Parallel `CREATE INDEX` and `REINDEX` with the workers Postgres plans for them, controlled by
  `bitbm25.enable_parallel_build`. A build that runs past `bitbm25.build_summary_min_duration`
  ends with a summary NOTICE, and `pg_stat_progress_create_index` names its phases.
- Parallel scans under Gather and Gather Merge, capped by `bitbm25.max_parallel_workers`, which is
  0 by default. A parallel answer equals the serial one, rows and scores alike.
- Index options `target_segment_count` and `max_merged_segment_size`.
- Partitioned tables and inheritance parents. Each partition has its own index, and
  `ORDER BY bitbm25.score(ctid) DESC LIMIT k` over the parent runs as a Merge Append.
  `bitbm25.partition_statistics = global` scores every partition with the statistics of all of
  them summed.
- Index option `partition_by`, which keeps each segment within one range of a key, so a filter on
  the key skips whole segments.
- `bitbm25.prewarm(index, mode)` makes every segment's cache file ready and reads it through.
- x86-64 builds target x86-64-v2, which has POPCNT and SSE4.2. The ranked scan uses SSE on x86-64.

### Packaging

- `packaging/build.sh <17|18>` builds a release package for one Postgres major version on x86-64
  or arm64. A package carries every large-data tokenizer but `lindera_zh`, and the script fails if
  CC-CEDICT reaches the package.
- Package definitions for Debian and Ubuntu, RHEL, Rocky and Fedora, Homebrew, and Docker, and a
  `META.json` for PGXN.
- `packaging/smoke.sh` creates a fresh cluster, an index for each release tokenizer, and a query.
- Each package installs the licences and notices of the code and data it embeds under
  `pg_config --docdir`, in `extension/pg_bitbm25/`.

### Engine and Python

- The engine contract. Hosts name rows by their own ids and store segment and exclusion bytes.
  `Search`, `Exclusion`, `Visibility`, `Merge` and `CollectionStats` make up the API, and
  `tests/contract.rs` checks every promise through it.
- Positions and phrase queries, and prefix, wildcard, fuzzy and regex patterns.
- Several text fields per segment, covered columns, filters, sort keys and aggregates.
- `bitbm25::highlight` and `bitbm25::snippet`, which work from a row's text alone.
- `Builder::write_to` writes a segment in bounded memory, and merges encode terms on several
  threads.
- In Python, `bitbm25.build` writes an index file in bounded memory. `bitbm25.highlight` and
  `bitbm25.snippet` are new. `Index` takes `positions`, and its `top_k` and `count` take
  `phrase=True`.

### Changed

- Segment format version 7. Opening a segment written by 0.1.0 fails with an `Incompatible`
  error, so rebuild such segments.
- The Rust API. `Index` is now `Segment`, `Builder::new` takes `BuildOptions`, and `Search` and
  `Merge` replace the free functions `top_k`, `top_k_exhaustive`, `count`, `for_each_match` and
  `merge`.
- The `whitespace` analyzer splits on Unicode whitespace, not ASCII whitespace alone.
- In `Query::parse` text, double quotes make a phrase, and `*`, `?`, `~` and enclosing `/` make a
  pattern.

## 0.1.0

The engine crate and its Python module as they stood at commit 39367f4. This version was never
tagged or published.

- Exact BM25 over 64-row bitmap blocks. Pruned top-k returns what scoring every match returns.
- `Query::parse` with words, `AND`, `OR`, `NOT` and parentheses.
- The `whitespace` and `standard` analyzers, with stopwords and stemming in 18 languages.
- `top_k`, `count`, `for_each_match`, `Cursor` and `merge` over segments, with rows left out by
  exclusion bitmaps.
- A segment file format with a CRC32 per array, opened by mapping the file.
- The Python module, with `Index` and `Collection`.
