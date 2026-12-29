# Changelog

This file records the user-visible changes to the winnow engine and to pg_winnow, its Postgres
extension. It follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Version numbers
follow [docs/versioning.md](docs/versioning.md).

<!-- owner to set: the version number of the first release. On main, Cargo.toml says 0.1.0, and
pg/Cargo.toml, META.json and the definitions in packaging/ say 0.1.1. This file uses 0.1.0 for the
engine as it stood at commit 39367f4, so the engine's first release needs a later number. -->

## Unreleased

Everything in this section is new since 0.1.0. The largest addition is pg_winnow, the Postgres
extension, whose reference is [pg/README.md](pg/README.md). The extension is at 0.1.1. Earlier builds
of it from `main` called themselves 0.1.0, and
[pg/docs/upgrading.md](pg/docs/upgrading.md) says how to upgrade from one.

### Renamed

The project was named bitbm25 until December 2026. The extension is now `pg_winnow`, and its index method,
schema and settings are `winnow`. The engine's package is `winnow-core`, and its Rust library and Python
module are `winnow`. No release had the old name. An installation built from `main` under it can't be
upgraded in place: [pg/docs/upgrading.md](pg/docs/upgrading.md#from-a-build-named-bitbm25) says how to move.

### Postgres extension

- An index access method named `winnow`, for Postgres 17 and 18. `CREATE EXTENSION pg_winnow`
  needs no `shared_preload_libraries` entry and no settings.
- The `==>` operator on `text` and `text[]`. A winnow index says how both sides are read. With no
  index on the column, the query is an error, never a guessed analyzer. In `WHERE` and `ON` the
  index finds the rows. In a select list, `CASE`, `ORDER BY`, `GROUP BY`, `HAVING`, an aggregate's or
  a window's `FILTER`, `UPDATE .. SET`, `RETURNING`, a `MERGE` condition, `ON CONFLICT DO UPDATE` and a
  policy's `WITH CHECK`, the same `==>` gives the index's answer by testing each row. So it does in a correlated
  subquery on a row of the outer query: `(SELECT count(*) FROM alerts a WHERE d.body ==> a.query)`, and on
  the output of a subquery with `LIMIT`, `DISTINCT` or `GROUP BY`, in `WHERE` too, if the output column
  is plainly a table's column.
- `winnow.score(ctid)`, the row's exact BM25 score for the `==>` on its table, readable above that
  table's scan. A join can score each table separately. A call evaluated where no scan in the
  query searches raises `score-without-search`, and one that the planner can't bind to its table's
  searching scan raises `score-unbound`. An `ORDER BY` of the score of a table with no `==>` can
  raise `score-unbound` while planning, even in a query with no search. A row rechecked after a
  concurrent update has a NULL score.
- `count(*)` computed by the index scan, exact under every isolation level. The scan reads the heap
  to check the visibility of matching rows on pages that aren't all-visible.
- Index pages follow the WAL rules of Postgres's own indexes, so crash recovery, streaming
  replicas and base backups work for them as for any index.
- Cache files. Each server keeps a copy of each segment's bytes in `$PGDATA/winnow_cache`, and
  every backend maps that file. A build, a flush or a merge tries to write the cache files of the
  segments it publishes. In a transaction whose inserts flush more than once, only the first flush
  does, unless the index has `merge_on_insert`. One backend builds a missing file from the pages
  while the others that need it wait, except that a VACUUM builds its own. The files are synced as Postgres syncs its own, by
  the same settings. With `fsync = off`, each start of the server clears them.
- Inserts go to a pending list that queries search. When an insert leaves the list over
  `max_mutable_segment_size` bytes or 16,384 rows, the inserter flushes it if the index's structure
  lock is free. Over four times either threshold, the inserter waits for the lock. It polls for it,
  so its wait never makes the deadlock check cancel an autovacuum worker.
- An insert checks a row against the engine's limits before it stores it, so every pending row can be
  flushed. A row past them fails with `row-positions-over-limit`, `row-too-large`,
  `analyzed-row-invalid` or `pending-record-too-large`.
- Index option `pending_analyzed`, off by default. With it, an insert stores each row's analyzed
  terms, so queries and flushes don't analyze the row again.
- Index option `merge_on_insert`, off by default. With it, a statement that flushed the pending list
  merges segments once at its end, within `maintenance_work_mem`. `winnow.backend_merges()` counts
  this backend's attempts by outcome, `winnow.backend_flushes()` its flushes, and
  `winnow.segment_count(index)` returns the index's number of segments.
- VACUUM frees the page claims of writers that died, excludes dead rows, flushes the pending list,
  merges segments as the engine's merge plan and the merge options say, and recycles pages. It
  estimates each merge's memory against `maintenance_work_mem`, merges a run that needs more in parts
  that fit, and limits the work it spends on merges that turn out not to fit.
- VACUUM and merges check the checksum of what they read of a segment's cache file. A damaged file is
  removed, and the server log gets a line with `cache-file-mismatch`.
- A backend refuses to write a winnow index while a live backend of another build of the library may
  write one, and a parallel worker refuses a leader of another build. The error is `restart-required`,
  SQLSTATE 55006. An upgrade therefore needs a restart of Postgres, as
  [pg/docs/upgrading.md](pg/docs/upgrading.md) describes. Builds from before this check, such as
  0.1.0, are not detected.
- Wait events `WinnowCacheFileWrite`, `WinnowCacheFileSync` and `WinnowStructureLock`, of type
  `Extension`.
- Index options `k1`, `b`, `positions`, `max_mutable_segment_size`, `dead_percent_threshold`,
  `engine_tuning`, `order_field` and `retired`.
- `retired = true` takes an index out of planning, so a new index can be built beside an old one
  and switched in by flipping both indexes' `retired` settings in one transaction, as
  [docs/operations.md](docs/operations.md#rebuild-without-downtime) describes.
  `CREATE INDEX CONCURRENTLY` and `REINDEX INDEX CONCURRENTLY` are tested under concurrent
  inserts, updates and deletes.
- Works in `UPDATE`, `DELETE`, `SELECT ... FOR UPDATE`, cursors, prepared statements and generic
  plans, under row-level security, with expression and partial indexes, on unlogged tables, and on
  streaming replicas. On a replica, a query that meets an index page that replay has reused reads
  the index again, and answers exactly for its own snapshot. SQLSTATE 40001 is left for the client to
  retry when that happens on each of three tries, in a process of a parallel query once the leader
  has shared its view, or in `winnow.verify`.
- `pg_upgrade` carries an index to a new major version of Postgres, by `--copy`, `--link` or `--swap`,
  and every query answers as before. Dumps, and databases copied from a template or moved to another
  tablespace, are tested too. [docs/versioning.md](docs/versioning.md#major-upgrades-of-postgres) gives
  the steps.
- An hourly sweep removes the cache files of databases that were dropped or moved out of a tablespace,
  and those of dropped or moved indexes that no other index's queries would sweep.
- `winnow.verify(index, deep)` checks the segments of an index's current manifest, their
  exclusions, the pending list and those segments' cache files on the server where it runs. It
  reports the first problem and repairs nothing.
  `winnow.cache_bytes(index)` returns the sum of the lengths of the regular files in the index's
  cache directory.
- Errors raised through the extension's diagnostic catalog have a stable id, a SQLSTATE, a HINT
  that names the id, and a page in `pg/docs/errors/`. `winnow.explain_error(id)` returns that
  page. Some errors the extension raises directly, and Postgres's own errors such as a numeric
  overflow, have no id.

### Query language

- Query text is TINQL, TIN's query language. That covers booleans, lists, `ALL OF`, phrases with
  `_` gaps, `[...]` slots and `~N` slop, `NEAR/N`, `THEN/N`, `WITHIN N`, span relations,
  positional filters, prefix, wildcard, fuzzy and regex patterns, term ranges, and `*`.
- `pg/t/030_lead_compat.pl` checks that the `same` queries in `pg/t/lead_queries.txt` return the
  rows PlanetScale's Lead returns.
- Phrases, spans and positional filters need `positions = true`, which defaults to `false`.
  Without positions, such a query fails with `phrase-needs-positions`. Its HINT gives switchover
  SQL for that field, to run as one file on the writable primary with the `psql` line the HINT
  ends with, which names the target and clears `PGSERVICE` and `PGHOSTADDR`. The SQL refuses
  outside the HINT's database and cluster or when the old index is no longer valid and active, finds
  the old index by its OID and checks the new one before it swaps them. For an index attached to a
  partitioned index, the HINT names the partitioned index to build again.
- `winnow.fuzzy_transposition_cost = 1` counts a swap of neighbouring characters as one edit
  instead of two.
- In the engine, `Query::parse_tin`, `Query::parse_tin_field` and `Query::parse_tin_leaf` read
  TINQL. A TINQL error carries a stable id, read with `winnow::diagnostic`. A syntax error also
  carries the span of the query text, and some later errors carry none.

### Analysis

- Tokenizers `unicode` (the default), `whitespace`, `simple`, `literal`, `regex`, `ngram`,
  `edge_ngram`, `source_code`, `icu`, `chinese_compatible`, `jieba`, `lindera_zh`, `lindera_ja`
  and `lindera_ko`.
- Analysis options, as index options and as per-field operator class parameters: case folding,
  accent folding with Lucene's ASCII folding as one choice, stemmers for 20 languages, stopword
  lists for 35, token length limits, grapheme handling, and Chinese script conversion. The full
  table is under [Analysis options](pg/README.md#analysis-options).
- A separate search analyzer per field through `search_<option>` options. One use is an
  `edge_ngram` field searched with `unicode`.
- Tokenizers with large data are cargo features, off in a source build: `icu`, `jieba`,
  `chinese-convert`, `lindera-ja`, `lindera-ko` and `lindera-zh`. An index that names a tokenizer
  the build lacks fails with `analyzer-not-built`.
- `winnow.expand_synonyms` rewrites the words a user typed with alternatives from Solr-format
  rules. `winnow.check_synonym_rule` checks one rule.
- The event trigger `winnow_check_create_index` checks analysis options before `CREATE INDEX`
  runs.
- In the engine, `ANALYSIS_VERSION` changes whenever any analyzer's output changes. The extension
  refuses an index whose text fields were analyzed under another analysis version.

### Covering and facets

- Operator classes `winnow_text_ops`, `winnow_text_array_ops`, `winnow_json_ops`,
  `winnow_column_ops` and `winnow_keyword_ops`. One index covers several text fields, `jsonb`
  key paths discovered as rows arrive, and typed columns: integers, floats, `numeric` of any
  precision, `bool`, `uuid`, dates and timestamps; the ranges `int4range`, `int8range`,
  `numrange`, `daterange`, `tsrange` and `tstzrange`; and arrays of the scalar types. A covered
  array value must be one-dimensional and start at subscript 1, or be empty.
- The index evaluates filters on covered columns with SQL's three-valued logic. Postgres rechecks
  what the index can't evaluate, and `EXPLAIN` lists it under `Not Pushed Down`.
- The planner can compute aggregates over covered columns in the index for eligible queries in
  which the index holds every restriction: `count`, `sum`, `avg`, `min`, `max`, `bool_and`,
  `bool_or`, the `DISTINCT` forms of `count`, `sum` and `avg`, `percentile_cont`,
  `percentile_disc`, `array_agg`, `string_agg`, and the standard deviation and variance aggregates
  over integers and `numeric`, without `DISTINCT`. Aggregates may have `FILTER` clauses, and the
  query may group by one or more covered columns. `EXPLAIN` then shows
  `Custom Scan (winnow count)`, and otherwise may say why the planner declined. Float results and
  some results over unconstrained `numeric` can differ from Postgres's, as
  [Documented differences](pg/README.md#documented-differences) lists.
- An aggregate in the index that needs more memory than four times `work_mem` writes its rows to
  Postgres's temporary files and finishes, where earlier builds failed with `agg-memory-exceeded`.
  Its groups come out in no order. `EXPLAIN (ANALYZE)` shows `Batches`, `Memory Usage` and
  `Disk Usage` for it. What an aggregate holds is now charged in full, so some that ran in memory
  before write temporary files at the same `work_mem`. Groups by integer, date, timestamp,
  boolean and text columns take tens of bytes each where every aggregate is a `count`, `sum`, `avg`,
  `min` or `max`. The planner counts them so, and computes more of these in the index at the same
  `work_mem`. A statement with `==>` in its `WHERE` and
  in an aggregate's `FILTER` that the index can compute is computed there whatever its estimated
  memory and whatever Postgres's own plan would cost, under a `LIMIT` too: any other plan would
  test that `==>` on each row. Without a `WHERE`, an aggregate with a `==>` in a `FILTER` is computed
  from the whole index when that costs less than testing each row, and the index holds every row: it
  covers a column besides its texts, or a text column is `NOT NULL`. In the engine this is `Search::aggregate_spilling`, over files that the host
  gives it (`Tapes`).
- `winnow.facet(value, top)`, an aggregate that counts values into JSON buckets. Beside a top-k
  query whose order the scan gives, `count(*) OVER ()` and `winnow.facet(...) OVER ()` over empty
  windows can be computed once over every match in the index.
- `winnow.enable_aggregate_scan = off` leaves every aggregate and facet to Postgres.

### Query shape

- Boosts `^N`, negative ones included, constant scores `(q)^=c`, and `AT LEAST n OF [...]`.
- `col ==> ANY (ARRAY[...])` as one leaf, with SQL's three-valued `= ANY`. Outside `WHERE` and `ON` it
  tests each row, as `==>` does there.
- `winnow.disjunction_max(ARRAY[...], tie_breaker)`.
- Joins. A `LATERAL` subquery searches once per outer row and scores each search. A join clause
  such as `p.body ==> a.topics` plans a parameterized scan inside a nested loop, and
  `winnow.match_bound` evaluates it at a hash or merge join. There it now refuses an index whose
  options changed since it was built (`reindex-required`), as a search in `WHERE` does, where it
  answered by the old options before: run `REINDEX INDEX <index>`.
- The planner can combine several winnow indexes in one query into one scan, which intersects or
  unites their results. Some ordered plans of `ORDER BY winnow.score(ctid) DESC LIMIT k` over
  several indexes stop once the k-th row is certain. Others read every candidate, or read the heap
  row of each candidate to probe another index's leaves. A query that no such plan takes runs the
  matcher scan, which row-level security refuses over an index with expressions or a predicate.
- A restriction that another Postgres index answers can be read as that index's bitmap in the same
  scan. `winnow.enable_index_probe`, on by default, controls it.
- A winnow index that covers the filtered columns can compete with other plans for those filters,
  even in a query with no `==>`.
- `winnow.alias(col, 'name')` indexes one column under a second analysis.
- The matcher scan, a heap scan that tests each row, answers trees no index narrows.
  `winnow.enable_matcher_scan = off` makes such a query an error instead.
- `winnow.planner_warnings = on` reports, as NOTICEs, what the planner didn't push down.

### Functions

- Highlighting with `winnow.highlight`, `highlight_ansi` and `highlight_info`. A call with no
  `query` argument binds the statement's `==>` on the same column, on the same expression, or on the
  same `jsonb` sub-field. The call takes its analysis from the index key that answers that `==>`.
- `begin_tag` in `winnow.highlight` can hold `$QUERY_PART`, the parts of the query that matched, with `; `
  between them, and `$QUERY_LABEL`, the same as names for CSS classes: `"t1 t2"` is `t1-t2`, with no `-`
  at either end.
- Snippets with `winnow.snippet`, `snippets` and `snippet_positions`.
- `winnow.highlight_memory_limit`, 1 GB by default, limits the memory of one highlight or snippet
  call that grows with its document and its query. A call that would pass it fails with
  `highlight-memory-limit`, SQLSTATE 53400. Only a superuser can change the setting.
  [The error's page](pg/docs/errors/highlight-memory-limit.md) lists what the limit covers and how long
  a text each function serves by default.
- `highlight_ansi` wraps lines in one pass, and a cancel or `statement_timeout` ends it.
- `winnow.tokenize` and `winnow.maybe_quote`.
- Inspection with `winnow.explain_query`, `winnow.index_info` and their `_text` forms.
- Scoring controls: `winnow.score(ctid, dense_ratio, k1, b, term_add, term_replace)`,
  `winnow.max_score`, `winnow.explain_score`, `winnow.score_inspect`, and the index option
  `score_stop_words`.
- `winnow.more_like_this(index, document)`. For a `text` document it returns a TINQL string, and
  for a `jsonb` document a `jsonb` mapping of fields to queries. For `text` input on an index with
  several text fields, name the field with `field`.
- A page for each function in `pg/docs/functions/`, listed in `pg/docs/llms.txt`.

### Execution and scale

- `EXPLAIN (ANALYZE)` counters: `Segments`, `Segments Pruned`, `Blocks Scored`,
  `Blocks Skipped By Bound`, `Blocks Skipped By Filter`, `Rows Scored`, `Searches`,
  `Heap Fetches`, `Heap Pages`, `Cache Files Mapped`, `Cache Files Built` and
  `Pending Rows Searched`, and the pending rows' preparation in `Pending Prepared`,
  `Pending Built`, `Pending Claims`, `Pending Bytes`, `Pending Peak` and `Pending Rewritten`.
- Five switches, each off by default: `winnow.enable_read_stream`, `winnow.enable_index_only`,
  `winnow.enable_join_limit_hint`, `winnow.enable_pending_reuse` and
  `winnow.enable_generic_order_pushdown`.
- Planner costs calibrated against measured scans. The heap pages of a scan in score or column order
  are priced as Postgres prices an index scan's, and a `LIMIT` is priced by the rows it returns.
- Parallel `CREATE INDEX` and `REINDEX` with the workers Postgres plans for them, controlled by
  `winnow.enable_parallel_build`. A parallel build falls back to a serial one when no worker
  starts. A build that takes at least `winnow.build_summary_min_duration`, one minute by default,
  ends with a summary NOTICE, and `pg_stat_progress_create_index` names its phases.
- `CREATE INDEX` and `REINDEX` stay within `maintenance_work_mem`, whatever the table's size, down to
  the few hundred kilobytes that a build needs. The row being read isn't counted: one of 50 MB takes
  several times that much. Before, the scan of the table took up to twice the setting for text and six
  times as much for long keywords, and the memory of the merge after it grew with the table.
- Builds, flushes of inserted rows and searches over rows not yet flushed hold rows in less memory than
  before, down to a fifth, and do less work.
- The memory that VACUUM and an inserting statement reserve for a merge now covers the block headers it
  keeps of the segments' array columns: about 5 MB for 10 million rows, and as much again for each
  element that a row has on average. An array column that is NULL in every live row adds nothing.
- `CREATE INDEX` and `REINDEX` always end with one segment, unless `target_segment_count`,
  `partition_by` or `max_merged_segment_size` asks for more. A build a little larger than
  `maintenance_work_mem` could end with two before.
- The files of a build are Postgres's temporary files. They go to `temp_tablespaces`, or to the
  index's tablespace where that is empty, and `log_temp_files` and `pg_stat_database` count them. They
  count toward `temp_file_limit` too, so a build that passed under a low limit can now fail with
  SQLSTATE 53400: see [temp-file-limit](pg/docs/errors/temp-file-limit.md). A terminated backend no
  longer leaves its build's files behind until the server restarts.
- A build orders the rows of one length by their place in the table, and so all the rows of an index
  without text (`engine_tuning = 'order=added'` leaves both as they came). In an index of only
  `jsonb` columns, it orders a segment's rows by the path whose texts are longest on average over
  all of them, not over those one worker scanned. So the order of a segment's rows no longer depends
  on which worker scanned them, and neither does the speed of a query on it. Two builds of one table
  give the same segment. Only under `max_merged_segment_size`, or `target_segment_count` above 1 without
  `partition_by`, can they divide the table among their segments differently. Inserts and `VACUUM` leave the
  rows of one length in the order they came in, as before. Segments written before are still read, and keep
  their order until a `REINDEX`.
- `count(*)` over a table with some pages not all-visible asks the visibility map about single
  matching rows, each by its own page, and no longer sorts those on pages that are. It does so only
  while that pays: once fewer than about one in four of the rows it asked about were on such a page,
  the count asks about no more single rows, and sorts the rest as before.
- Parallel scans under Gather and Gather Merge, capped by `winnow.max_parallel_workers`, which is
  0 by default. A parallel scan returns the rows and scores a serial one returns. Under a `LIMIT`,
  it can keep other rows among those tied on every `ORDER BY` key, so add a unique key to the
  `ORDER BY` for reproducible results.
- Index options `target_segment_count` and `max_merged_segment_size`.
- Partitioned tables and inheritance parents. Each partition has its own index, and
  `ORDER BY winnow.score(ctid) DESC LIMIT k` over the parent runs as a Merge Append.
  `winnow.partition_statistics = global` scores the partitions of a declaratively partitioned
  table with all of their statistics summed, through compatible, valid indexes attached to one
  partitioned index. Inheritance parents, scoring options and `winnow.explain_score` can't use
  global statistics.
- Index option `partition_by`, with which a build or flush writes the rows of each range of a key
  to their own segments, so a filter on the key can skip searching whole segments.
- `winnow.prewarm(index, mode)` builds the missing cache files of the index's current segments and
  reads the files through.
- A keyword filter looks its constants up in a segment's dictionary once a segment, not once for each
  64 rows. Patterns that every term is tested against (such as `*foo*`) and filters with the empty
  string no longer compare empty strings, which glibc does slowly on processors such as Zen 4.
- Patterns no longer read the statistics of the terms they pass, and fuzzy ones no longer decode terms
  of ASCII. Where an integer or timestamp column (not an array) holds no NULL in a segment, comparing it
  with a constant is prepared once for the segment, and takes a subtraction and a comparison for each row.
- x86-64 builds target x86-64-v2, which has POPCNT and SSE4.2. The ranked scan uses SSE on x86-64.

### Packaging

- No package is published yet.
- `sh packaging/build.sh <17|18> [pg_config]` builds a release package for one Postgres major
  version on the machine's architecture, x86-64 or arm64, as a tree of `pg_config`'s install
  paths. A package carries every large-data
  tokenizer but `lindera_zh`, and the script fails if CC-CEDICT reaches the package.
- Package definitions for Debian and Ubuntu, RHEL, Rocky and Fedora, Homebrew, and Docker, and a
  `META.json` for PGXN.
- `sh packaging/smoke.sh <pg_config>` tests an installed package. Run it as a user other than
  root. It creates a fresh cluster, runs a ranked query and a search with each packaged analysis
  feature, and checks that `lindera_zh` is refused and that no function or setting named with the
  `test_` prefix is present.
- Each package installs the licences and notices of the code and data it embeds under
  `pg_config --docdir`, in `extension/pg_winnow/`. The Homebrew formula installs them in its own
  `doc` directory.

### Engine and Python

- The engine contract. Hosts name rows by their own ids and store segment and exclusion bytes.
  `Search`, `Exclusion`, `Visibility`, `Merge` and `CollectionStats` make up the API, and
  `tests/contract.rs` checks every promise through it.
- Positions and phrase queries, and prefix, wildcard, fuzzy and regex patterns.
- Several text fields per segment, covered columns, filters, sort keys and aggregates.
- `winnow::highlight` and `winnow::snippet`, which work from a row's text alone.
- `Highlighter` prepares a set of queries once for many rows. `Highlighter::bound` gives the most heap
  that a highlight of a value can use, and `Highlighter::highlights_within` holds a highlight to a
  `Budget`.
- Chinese conversion (`convert=`) starts no thread. The first conversion on a thread puts that thread in
  a rayon pool of its own, which matters to a host that uses rayon, as
  [Text and queries](README.md#text-and-queries) says.
- `Builder::write_to` writes a segment to any `io::Write`, after it assembles the segment in
  memory. Merges encode terms on several threads.
- `RowAnalyzer` analyzes one row into bytes that `decode_analyzed` reads and a `Builder` adds without
  analyzing the text again. `PreparedMerge` sizes a merge before it runs, so that a host can admit it
  against a memory budget. `Merge::finish` returns the merged segment instead of writing it.
  `Builder::as_one_build` and `Merge::as_one_build` give a build's rows one order, however its files
  split them. `BuildMerge` makes that merge's segment inside a memory budget, and `BuildMerge::tuning`
  takes the tuning that the build gave its builders.
- In Python, `winnow.build` writes an index file from batches of rows, several at once on its
  threads, through temporary segments. Its final merge holds arrays that grow with the number of
  rows. `winnow.highlight` and
  `winnow.snippet` are new. `Index` takes `positions`, and its `top_k` and `count` take
  `phrase=True`.

### Changed

- Segment format version 7. Opening a segment written by 0.1.0 fails with an `Incompatible`
  error, so rebuild such segments.
- Collection manifest version 2. `Collection::open` refuses a collection written by 0.1.0, whose
  manifest is version 1, with an `Incompatible` error. Rebuild such collections from their source
  documents.
- The Rust API. `Index` is now `Segment`, `Builder::new` takes `BuildOptions`, and `Search` and
  `Merge` replace the free functions `top_k`, `top_k_exhaustive`, `count`, `for_each_match` and
  `merge`. Exhaustive top-k stays available through `Collection::top_k_exhaustive` and the Python
  `exhaustive=True` option.
- The `whitespace` analyzer splits on Unicode whitespace, not ASCII whitespace alone.
- In `Query::parse` text, double quotes make a phrase, and `*`, `?`, `~` and enclosing `/` make a
  pattern.

### Fixed

- The Greek stemmer stems every word. On some, such as `ισαισα`, it panicked, so a text that held one
  couldn't be indexed. The engine now builds with a copy of `rust-stemmers` 1.2.0 in `vendor/` that has
  this one fix.
- A collection commit that fails before it renames the new `MANIFEST` changes nothing and keeps
  its pending adds and deletes for the next commit. One whose directory sync fails after the rename
  returns `commit-durability-unknown`: the commit is visible but may not survive a crash, and the
  collection refuses `add` and `commit` until it is reopened.
- `Collection::delete` of an id that no `add` has returned yet does nothing.
- Only a regular file named `MANIFEST` makes a directory a collection's, and a new collection writes
  an empty one on its first open. Without one, `Collection::open` refuses a directory that holds an
  entry of any kind named like a segment, deletion, `MANIFEST` or temporary file. It refuses before
  it creates `LOCK`, changes nothing, and names the entry in the error. With one, it syncs the
  directory, then tries to remove the unreferenced regular files with those names. A new file
  never replaces an existing entry.
- A query that starts while VACUUM publishes a flush or a merge no longer fails with
  `index-corrupted` when later writes reuse the pages it reads. VACUUM now keeps those pages until that
  query ends. The index itself was sound, so nothing needs a REINDEX.
- `Index::save` refuses while `<path>.tmp` exists, which a crash can leave, instead of following or
  replacing it.
- A covered column made wider in place (a longer `varchar`, more digits before a `numeric`'s point, a
  finer timestamp) keeps its index usable. Every query on it failed with `reindex-required` in a new
  session. And a change that does need a `REINDEX`, a `numeric` that loses its scale, is noticed
  everywhere: by sessions that had used the index before it, which went on with the old scale; by
  queries that filter without `==>`, which now use another plan until then; and by a write of a number
  with more digits, which failed with an error that called itself a bug.
- A highlight or snippet of a table inside an `EXISTS`, where Postgres can answer the `EXISTS` with a
  hashed subplan (as in `a OR EXISTS (...)`), is read with that table's index. The planner looked the
  table up among those of the query around it. With fewer tables there, it crashed the server, and
  otherwise the text could be read with another table's index, which could give a wrong result. A highlight
  in a function that PL/pgSQL uses as a cast no longer crashes the server either.
- `NOT (body ==> ANY (SELECT ..))`, and the same in an `OR`, answers. It failed with
  `plan should not reference subplan's variable`.
- An aggregate computed in the index that meets a heap page it can't read raises that page's error. It
  raised `buffer ... is not owned by resource owner`, and the session's later index builds failed.
- A `sum` or `avg` of `float8` whose sum is between about 4.5e-308 and 5e-293 in size, computed in the
  index, is what Postgres gives. It was 0 without `GROUP BY`, beside an aggregate such as
  `count(DISTINCT ...)` in any group, and in a group where larger values had cancelled.
- A word longer than `max_token_bytes`, which is indexed in pieces, is highlighted whole when any of its
  pieces matches, in snippets too. Only a match on its first piece was, so a row could be found and come
  back with nothing marked.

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
