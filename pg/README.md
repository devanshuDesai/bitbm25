# pg_bitbm25

Exact BM25 full-text search for Postgres 17 and 18: the bitbm25 engine as an index access method.
Queries are written in TINQL, TIN's query language, the one PlanetScale's Lead speaks. Answers
differ from Lead's in the cases this page documents. `t/030_lead_compat.pl` checks that the queries
marked `same` in `t/lead_queries.txt` return the rows Lead returns.

```sql
CREATE EXTENSION pg_bitbm25;

CREATE INDEX posts_body_idx ON posts USING bitbm25 (body)
  WITH (tokenizer = 'unicode', stemmer = 'en');

-- ranked
SELECT id, bitbm25.score(ctid) AS score
FROM posts
WHERE body ==> 'apple AND NOT grape'
ORDER BY score DESC
LIMIT 10;

-- counted
SELECT count(*) FROM posts WHERE body ==> 'apple OR grape';
```

The design is in `docs/superpowers/specs/2026-11-20-postgres-extension-design.md`.

## Installing

`CREATE EXTENSION pg_bitbm25` needs nothing else: no `shared_preload_libraries` entry and no
settings. The library loads when a backend first opens a bitbm25 index.

No release package has been published yet. `packaging/` holds the package definitions, and the
table below gives the intended install commands. Release packages, for Postgres 17 and 18 on
x86-64 and arm64, carry every tokenizer but `lindera_zh` (its CC-CEDICT dictionary is CC BY-SA 4.0;
see "Tokenizers with large data" under [Index options](#index-options)). `packaging/build.sh`
stages the files and fails if CC-CEDICT reaches them. `.github/workflows/package.yml` smoke-tests
the staged files and the Docker image with `packaging/smoke.sh` (a fresh cluster, a ranked query, a
search with each packaged analysis feature, `lindera_zh` refused, no `test_` function or setting),
builds the Debian package, and checks the syntax of the RPM spec and the Homebrew formula.

| Artifact | Built from | Install |
|---|---|---|
| Debian and Ubuntu (PGDG layout) | `packaging/debian/` | `apt install ./postgresql-18-pg-bitbm25_0.1.1-1_amd64.deb` |
| RHEL, Rocky, Fedora (PGDG layout) | `packaging/rpm/pg_bitbm25.spec` | `dnf install ./pg_bitbm25_18-0.1.1-1PGDG.<dist>.<arch>.rpm` |
| Homebrew, for `postgresql@17` and `postgresql@18` | `packaging/homebrew/pg_bitbm25.rb` (a tap's formula) | `brew install <tap>/pg_bitbm25` |
| Docker | `packaging/docker/Dockerfile` (`postgres:17` or `postgres:18`, the files added) | `docker run -e POSTGRES_PASSWORD=.. <image>` |
| PGXN (a source distribution) | `META.json` | build from source, below |
| Files | `sh packaging/build.sh <17\|18> [pg_config]`, from the repository root, → `packaging/out/<pg>-<arch>/`, a tree of `pg_config`'s install paths | copy the tree onto `/` |

Each package installs the licences and notices of the code and data it embeds (see [Analysis
data licences](../README.md#analysis-data-licences)) under `pg_config --docdir`, in
`extension/pg_bitbm25/`. The Homebrew formula installs them in its own `doc` directory instead.

From source, with Rust and [cargo-pgrx](https://github.com/pgcentralfoundation/pgrx) 0.20.1, from
the repository root (the commands stop at the first error). Run it in a shell whose `PGRX_HOME`
is not the one [CONTRIBUTING.md](../CONTRIBUTING.md) gives the tests: `cargo pgrx init` rewrites
the installation that `$PGRX_HOME/config.toml` registers for Postgres 18, and the tests' commands
then refuse to start.

```bash
(
	set -eu
	PG_CONFIG=$(command -v pg_config)
	cargo install cargo-pgrx --version 0.20.1 --locked
	cd pg
	cargo pgrx init --pg18 "$PG_CONFIG"
	cargo pgrx install --release --pg-config "$PG_CONFIG"
)
```

That builds none of the large-data tokenizers. `sh packaging/build.sh 18 /path/to/pg_config`, from
the repository root, builds the release set.

## SQL

- `text ==> text`: whether the row's text matches the query. The left side is the indexed column
  or expression; the right side is query text: fixed for the execution (a constant, a parameter, a
  stable expression), or from another relation (`p.body ==> a.topics` in a join's `WHERE` or `ON`)
  or the same row (`body ==> q_col`). It needs a bitbm25 index that holds the left side: with none
  the query is an error, never a guessed analyzer. The planner
  binds a `==>` whose text comes from a relation to its index as `bitbm25.match_bound(document,
  query, index, column)`, which a join node or a filter evaluates with the index's analysis, so
  every join method plans; such a row has no score. A `FULL JOIN` whose only condition is a `==>`
  is Postgres's own refusal (no merge- or hash-joinable condition): write it as a `LEFT JOIN ..
  UNION ALL` of the unmatched rows.
- A `==>` outside `WHERE` and `ON` gives the index's answer too: in a select list, `CASE`, `ORDER
  BY`, `GROUP BY`, `HAVING`, an aggregate's or a window's `FILTER`, `UPDATE .. SET`, `RETURNING`, a
  `MERGE` condition, `ON CONFLICT DO UPDATE`, a policy's `WITH CHECK`. **`WHERE` is the fast place.** There the
  index finds the matching rows; elsewhere each row that reaches the expression is analyzed and
  tested (`bitbm25.match_bound` in `EXPLAIN`), several microseconds a row and more for long texts,
  except in a `FILTER` whose aggregate the index computes (see the aggregates below). It adds
  nothing to a score. The left side is NULL-strict: a NULL text gives NULL. A
  partial index counts only if `WHERE` implies its predicate. Where several indexes hold the column,
  they must have the same analyzers and `position_gaps`; the oldest of those with `positions = true`
  answers, or the oldest if none has it. [operator-without-index](docs/errors/operator-without-index.md) lists
  what stays an error, such as a `==>` on a subquery's aggregate or over a `UNION ALL`.
- In a correlated subquery that Postgres plans on its own, a `==>` on the outer query's row is tested in the
  same way, by the index of the outer table. So stored queries find the documents they match:
  `SELECT d.id, (SELECT count(*) FROM alerts a WHERE d.body ==> a.query) FROM docs d`.
- A `==>` on the output of a subquery or CTE that Postgres plans on its own (`LIMIT`, `DISTINCT`, `GROUP BY`,
  `MATERIALIZED`) is tested on each output row, in `WHERE` too, if the output column is plainly a column of
  one table that isn't partitioned. Where Postgres can push the `WHERE` clause down into the subquery, the
  index still finds the rows. A search belongs inside the subquery where that means the same.
- `col ==> ANY (ARRAY[q1, q2, ..])`: one leaf whose query is the `OR` of the elements (each
  parsed alone), with SQL's `= ANY` three values: a NULL array is UNKNOWN; an empty one FALSE; a
  NULL element makes a non-match UNKNOWN. The array is fixed for the execution (`ANY ($1)` plans
  once for every array). Outside `WHERE` and `ON` each row is tested, as a `==>` is, and the array may
  read the row's own columns. `ALL`, or in `WHERE` an array built from the row's own columns, is refused
  (`query-array-form-unsupported`).
- `bitbm25.disjunction_max(ARRAY[p1, p2, ..], tie_breaker)`: true where any element is; a row
  scores its best element's score plus `tie_breaker` times the others' (ParadeDB's
  `disjunction_max`; 0 is pure dis-max, 1 the `OR`'s sum). The tie-breaker is a constant, a
  parameter or a stable expression, checked to be in [0, 1] (`dismax-tie-breaker-out-of-range`);
  at most one tie-breaking dis-max nests inside another.
- Joins: a `LATERAL` subquery searches once per outer row with that row's text and scores it
  (`CROSS JOIN LATERAL (SELECT .., bitbm25.score(ctid) FROM posts p WHERE p.body ==> a.topics
  ORDER BY 2 DESC LIMIT 3)`); a join clause `p.body ==> a.topics` plans a parameterized bitbm25
  scan inside a nested loop (scored per outer row) beside Postgres's own join methods; one
  `bitbm25.score` per table side (`score(p.ctid) + score(a.ctid)`). A table's score holds every
  `==>` on it, the join's too: under a plan that leaves a join `==>` to the join node (a hash or
  merge join), or with the join `==>` on another index than the table's own, `bitbm25.score`
  raises `score-unbound` rather than a score without it.
- Several bitbm25 indexes in one query: `==>` on columns no one index holds together can plan one
  scan over those indexes (see below); `bitbm25.debug_multi_index` (`auto`, `intersect`, `union`,
  `matcher`) names a form to force, and a form that doesn't apply is ignored with a NOTICE.
- `bitbm25.alias(col, 'name')`: an index column of its own over `col` (its own analysis,
  statistics and positions), for several analyses of one column:
  `CREATE INDEX .. USING bitbm25 (description, (bitbm25.alias(description, 'grams'))
  bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3))`, then
  `WHERE bitbm25.alias(description, 'grams') ==> 'sho'` (ParadeDB's `alias`).
- `bitbm25.score(ctid)`: the row's exact BM25 score for the `==>` on its table, anywhere above
  that table's scan (select list, `ORDER BY`, joins, subqueries, `RETURNING`). A join scores each
  table's side with its own call (see Joins above). A call evaluated where no scan in the query
  searches raises [score-without-search](docs/errors/score-without-search.md), and one the planner
  can't bind to its table's searching scan raises [score-unbound](docs/errors/score-unbound.md). An
  `ORDER BY` of the score of a table with no `==>` can raise `score-unbound` while planning, even in
  a query with no search.
  A row rechecked after a concurrent update (READ COMMITTED) has a NULL score.
- Several `==>` on one index combine with `AND`, `OR`, `NOT` and covered-column filters; the
  index evaluates the whole tree with SQL's three-valued logic, and Postgres rechecks whatever the
  index can't evaluate (EXPLAIN lists it under `Not Pushed Down`). `==>` on columns no one index
  holds together (several bitbm25 indexes in one query) can run as one scan over those indexes
  (EXPLAIN: `Custom Scan (bitbm25 multi)`, `Source: ix_t (leaves 0)`, `Source: ix_b (leaves
  1)`): an `AND` intersects the indexes that own a top-level conjunct (`Combine: intersect`,
  `Driving:`; another index's leaves are probed per candidate, `Probed:`, which reads each
  candidate's heap row), an `OR` unites every index's rows (`Combine: union`); every leaf is
  answered under its own index's analysis and statistics, the score the sum over the whole tree as
  one index would give it.
  A restriction another Postgres index answers (a btree's `author_id = 42`, an `IN`
  list, `IS NULL`, an `OR` of such) can be read as that index's bitmap in the same scan (`Source:
  author_idx (bitmap: author_id = 42)`) when the query allows it and the planner prices it
  cheaper, so check `EXPLAIN`; under row-level security only a leakproof one, as
  Postgres's own index scans (`bitbm25.enable_index_probe`, on by default; off, the restriction
  is a filter on the scan's rows). The bitmap is priced against the heap it saves: its rows cost
  their merge into the scan's ids, an unordered scan's heap is priced in heap order as Postgres
  prices a bitmap heap scan, and a bitmap whose lower bound already loses to the plans in hand is
  not priced at all. On 100,000 Wikipedia rows (instructions per statement, on against off),
  `body ==> 'x' AND author_id = 42` (0.01%) costs 0.12x for the top 10 and 0.14x for a count,
  and `author_id < 5000` (50%) 1.006x and 1.00x (0b's plan, the bitmap never priced). Some
  ordered plans of `ORDER BY bitbm25.score(ctid) DESC LIMIT k` over several indexes read each index
  best first and stop once the k-th row is certain (NRA for an intersect, TA for a union), exact to
  the tie. Others read every candidate or probe heap rows. Column keys all held by one driving
  index stream in its order (Postgres sorts each group by score). A tree neither form takes (a
  `==>` under `OR` beside a column no index answers) runs the matcher scan: a heap scan that tests
  each row, exact and slow (`bitbm25.enable_matcher_scan = off` makes it an error instead; a `==>` Postgres evaluates as a filter still tests each row). Under
  row-level security, a matcher scan over an index with expressions or a predicate is refused.
- In `bitbm25.score(ctid)`, the ordinary leaves a row satisfies add their BM25 scores, each with
  its own field's statistics. Boosts, constant scores and `disjunction_max` change how the leaves
  combine. A row that matches only a filter scores 0.
- `count(*)`, and aggregates over covered columns, with or without a `GROUP BY`, can be computed
  in the index for eligible queries in which the index holds every restriction: from the
  visibility map where it can, from the heap where it must, exact under every isolation level. A
  `GROUP BY` can have any number of keys: covered columns, or `date_trunc`, `date_bin`,
  `width_bucket`, integer division, `floor` and `coalesce` over them (`GROUP BY cat,
  date_trunc('day', ts)`). The planner can decline. When it computes them, `EXPLAIN` shows
  `Custom Scan (bitbm25 count)`. Groups that need more memory than four times `work_mem` go through
  Postgres's temporary files. They come out in no order then, so a query that needs one says so
  with `ORDER BY`.
- An aggregate with a `==>` in a `FILTER` can be computed in the index without a `WHERE` too:
  `SELECT count(*), count(*) FILTER (WHERE body ==> 'apple') FROM posts`. The index must hold every
  row that the aggregates read. One that covers any column besides its texts does. An index of
  texts alone leaves out the rows whose texts are all NULL, so declare the text column `NOT NULL`, or
  index another column with it. Otherwise each row is tested, which on a large table takes thousands
  of times as long; `SET bitbm25.planner_warnings = on` says so.
- `bitbm25.verify(index, deep => true)` checks the segments of the index's current manifest, their
  exclusions, the pending list, the descriptor, and the segments' cache files on this server
  (`deep => false` skips re-encoding every term). It can't check the maps that backends already
  hold. [docs/operations.md](../docs/operations.md#recover-from-corruption) gives the recovery.
  `bitbm25.cache_bytes(index)` sums the lengths of the files in the index's cache directory.
- Works in `UPDATE`, `DELETE`, `SELECT ... FOR UPDATE`, cursors, prepared statements and generic
  plans, under row-level security, with expression indexes and partial indexes, on unlogged
  tables, and on streaming replicas.

### Query text

Query text is TINQL, TIN's query language. Where answers differ from Lead's, this section and
[Documented differences](#documented-differences) say so. The engine's README ("Text and queries")
has the whole language; in short:

| Syntax | Meaning |
|---|---|
| `apple`, `CONTAINS apple` | a term, analyzed like the index (with the field's search analyzer) |
| `apple grape`, `apple AND grape` | both |
| `apple OR grape` | either |
| `apple AND NOT grape` | the first without the second |
| `( ... )` | grouping |
| `[mango plum pear]`, `[mango, plum]` | any of the terms |
| `ALL OF [a b c]` | all of the terms |
| `"big bad wolf"`, `"big _ wolf"`, `"big wolf"~2`, `"big [bad mean] wolf"` | a phrase; `_` a word's gap; `~N` slop; `[...]` alternatives in one place |
| `"big bad [wol*]"`, `"[MATCHES b.g] wolf"` | a pattern in one place: a phrase prefix (ParadeDB's `phrase_prefix`), a regex phrase (`regex_phrase`) |
| `wi-fi` | a word the tokenizer splits: the phrase `"wi fi"` |
| `a NEAR/5 b`, `a THEN/3 b`, `(a NEAR/5 b) WITHIN 8` | within N words in any order, in order; a span at most N words wide |
| `a ENCLOSES b`, `ENCLOSED BY`, `OVERLAPPING`, their `NOT` forms, `BEFORE`, `AFTER` | span relations; `* NOT ENCLOSES spam` is `* AND NOT spam` |
| `a IN FIRST 10 WORDS`, `IN LAST 20%`, `IN MIDDLE 50%`, `IN WORDS 2 TO 5` | where in the field (words count from 1, as `tsvector` positions) |
| `appl*`, `*tion`, `t?st`, `MATCHES colou?r` | patterns over the field's terms (`MATCHES`: a regex matched whole, unfolded) |
| `colour~2`, `colour~0:2` | fuzzy: N edits, the first P characters locked (`~N` locks one) |
| `apple TO apricot`, `* TO b` | the terms in a range |
| `*` | every row with a term in the field |
| `apple^2`, `"craft beer"^3`, `(a b)^-0.5`, `ipa^3 NEAR/5 hoppy` | a boost: each scoring term below it weighs N more (negative down to -10000 here; TIN's range is 0 to 10000) |
| `(shoes boots)^=1`, `*^=0.5` | around the whole text only: every matching row scores the constant (ParadeDB's `pdb.const`) |
| `AT LEAST 2 OF [a b c]`, `AT LEAST 50% OF [a b c d]` | at least n (or ceil(n% of the items)) of the items; repeats count; `AT LEAST 0` is every row with a term |

Keywords are upper case; lower-case `and` is a term. Phrases, spans, relations and positional
filters need the field's positions (`positions = true`); without them the query fails with
`phrase-needs-positions`, whose HINT is the switchover SQL for that field. Patterns, ranges and
`*` never score; a fuzzy term scores its own literal only. A swap of neighbouring characters costs
two edits, as in TIN; `SET bitbm25.fuzzy_transposition_cost = 1` makes it one (ParadeDB's
`transposition_cost_one`).

A term's weight is TIN's additive rule: the sum, over its scoring occurrences, of the product of
the boosts above each, so `apple apple` weighs apple 2 and `"craft beer"^3 OR (craft NEAR/5
beer)` weighs craft 4. An `AT LEAST` item with no token (a run of commas, punctuation, stopwords)
drops out before counting, as in every TINQL list (Lead counts it as an item matching nothing:
`AT LEAST 100% OF [, t1]` matches `t1` rows here, none in Lead). Inside a span (`NEAR`, `THEN`,
`WITHIN`, a phrase slot, a relation) an `AT LEAST` is the `OR` of its combinations, at most 64
(`tinql-at-least-too-wide`); one that can match nothing there weighs nothing (Lead still weighs
its items).

## Functions

Each has a page in `docs/functions/`, which gives its volatility and parallel safety;
`docs/llms.txt` lists them.

- `bitbm25.highlight(body)`, `highlight_ansi`, `highlight_info`: the text that produced the match,
  tagged (TIN's rules: stemmed words whole, every part of `AND`/`OR`, phrases and spans as whole
  intervals, a relation's satisfying side, nothing under `NOT`). With no `query =>`, a call binds
  the statement's `==>` on the same column. A call whose memory bound passes
  `bitbm25.highlight_memory_limit` (default 1GB, SUSET) is held to it as it reads the document,
  and refused when its tokens or marks would pass it, or before it reads it where its bound for
  a single token passes it (its analyzer's buffers, its query's largest pattern, and one token and
  its mark);
  `docs/errors/highlight-memory-limit.md` lists the memory the limit doesn't cover. With the
  default limit and field analyzer, that serves English documents of about 15 MB in `highlight`
  and unwrapped `highlight_ansi`, 9 MB in wrapped `highlight_ansi`, and 8 MB in `highlight_info`,
  for a query that marks a few words in a hundred or one in four.
- `bitbm25.snippet(body)`, `snippets`, `snippet_positions`: pg_search's fragments (Tantivy's rule,
  windows in bytes, HTML-escaped). Under the same limit, a snippet serves English documents of
  about 11 MB for a query that marks a few words in a hundred, and 8 MB for one that marks one
  word in four.
- `bitbm25.tokenize(text, ...)`, `bitbm25.maybe_quote(word)`: TIN's, with positions and byte
  ranges.
- `bitbm25.explain_query(index, query, field)`, `bitbm25.index_info(index)` (and `_text` twins),
  `bitbm25.explain_error(id)`: inspection for people and agents.
- `bitbm25.score(ctid, dense_ratio, k1, b, term_add, term_replace)`: TIN's scoring controls
  (dense and stop-word terms elided, per-call BM25 parameters, terms added or replaced); matching
  never changes. `bitbm25.max_score(ctid)`, `bitbm25.explain_score(ctid)` and
  `bitbm25.score_inspect(index, query)` follow the relation's scoring policy.
- `bitbm25.more_like_this(index, document)`: ParadeDB's. For a `text` document it returns TINQL
  for a `==>`, and for a `jsonb` document a `jsonb` mapping of fields to queries.
- `bitbm25.facet(value, top)`: an aggregate counting a column's values (an array's elements) into
  jsonb buckets, most frequent first, the rest past `top` summed: `{"buckets": [{"key": ..,
  "count": n}, ..], "other": n, "null": n}`. It runs without the index too; a bitbm25 aggregate
  scan can compute the same buckets in the index.
- `bitbm25.backend_flushes()`, `bitbm25.backend_merges()`: this backend's pending-list flushes, and
  its inserter merges (`merge_on_insert`) by outcome with its flushes' segments and bytes, read in
  one session before and after a statement. `bitbm25.segment_count(index)`: the segments the
  index's manifest lists now.

## Index options

| Option | Values | Default |
|---|---|---|
| `k1` | 0 to 1000 | 1.2 |
| `b` | 0 to 1 | 0.75 |
| `positions` | `true`, `false` (also per field, as an opclass parameter) | `false` |
| `position_gaps` | `collapse`: a token the analysis drops (a stopword, say) takes no position, and a `text[]`'s elements follow on; `preserve`: a dropped token keeps its position, and the elements stand 100 positions apart (also per field, as an opclass parameter) | `collapse` |
| `max_mutable_segment_size` | bytes, at least 131072 | 4194304 |
| `pending_analyzed` | `true`: inserts store each row's analyzed terms in the pending list, so queries and flushes don't analyze it again; `false`: they store its text, except a row whose length doesn't bound its positions, stored analyzed when its analyzed record fits (see "How it stores and maintains the index") (`ALTER INDEX ... SET` takes effect at the next insert, with no rebuild) | `false` |
| `merge_on_insert` | `true`: a statement whose rows flushed the pending list merges once at its end, one run of segments within `max_merged_segment_size` and four times `max_mutable_segment_size`, admitted under `maintenance_work_mem` (see "How it stores and maintains the index"); `false`: merging is left to VACUUM (`ALTER INDEX ... SET` takes effect at the next statement, with no rebuild) | `false` |
| `dead_percent_threshold` | 0 to 1 | 0.2 |
| `engine_tuning` | the engine's build knobs, for experiments | empty |
| `score_stop_words` | comma-separated terms `score(ctid, dense_ratio => ..)` leaves out (stored terms, never analyzed; `ALTER INDEX ... SET` takes effect without a rebuild) | none |
| `target_segment_count` | 1 to 4096: the segments a build aims for (TIN's `initial_segment_count`, which is refused in its favour), and, without `partition_by`, the fewest segments a VACUUM or inserter merge of live segments leaves (TIN's `target_segment_count`) | unset: a build ends with one segment, and merges follow the engine's merge plan |
| `max_merged_segment_size` | kilobytes, at least 64: the most the inputs of a merge of several segments may hold (TIN gives bytes: divide by 1024; an integer option in bytes would stop at 2 GB) | unset: no cap |
| `partition_by` | covered single-valued columns, comma-separated (integer, float, numeric, boolean, date, timestamp, timestamptz, uuid, or a keyword column under `COLLATE "C"`): the build splits the segments into key ranges | none |

The defaults are TIN's default analysis. After `ALTER INDEX ... SET` changes a field's effective
`k1`, `b` or analysis options, queries fail with `run REINDEX after changing k1, b, analysis options
or a column's type` until the index is rebuilt; inserts and VACUUM go on with the options it was built
with.
An index-level change that every field overrides with its own option changes nothing the build
recorded and needs no rebuild.

`merge_on_insert` stores nothing in the index: each statement reads it when it ends, so `ALTER INDEX
... SET` takes effect at the next statement. The merge takes only segments whose cache files are
there. Turned on after a bulk load in one transaction, it passes over the segments whose files that
load didn't write (`left_not_cached` in `bitbm25.backend_merges()`) until a search,
`bitbm25.prewarm(index)`, or a VACUUM that finds dead rows or merges them builds them. With it on, the statement that flushed pays for the
merge, once, so its latency includes it; `bitbm25.backend_merges()` counts how often that happened
and how else each attempt ended. It does not bound the number of segments between VACUUMs (at most
one merge a statement, none while another backend merges the index, none over a segment with
deleted rows): read `bitbm25.segment_count(index)`. What it merges, within what memory, and what
it changes in scores is under "How it stores and maintains the index".

`target_segment_count` and `max_merged_segment_size` change no stored byte: `ALTER INDEX ... SET`
takes effect at the next build, VACUUM or inserter merge, with no rebuild. A build into T segments
also cuts a file every 1/T of the planner's row estimate, then merges the files into T groups of
about equal rows; an estimate far too high (run `ANALYZE`) can leave fewer, and
`max_merged_segment_size` more, since no merge of several segments passes it. The cap doesn't limit
a planned VACUUM rewrite of one segment, but VACUUM skips that rewrite when it needs more memory than
`maintenance_work_mem`, or `autovacuum_work_mem` in an autovacuum worker when that is set. VACUUM
drops a run of segments with no live row even below the target. Neither option changes which rows
match. Over the same indexed row versions, neither changes a score. Deleted and replaced row
versions count in BM25 statistics until a VACUUM merge or rewrite drops them, and the options decide
which merges run. So after updates or deletes, the options can change scores and the rows that a
ranked `LIMIT` keeps.

`partition_by` (ParadeDB's option of that name) clusters the index by a key: the build splits the
keys into at most `target_segment_count` ranges (else max(8, 2 × `max_parallel_workers_per_gather`))
of about equal rows, cut over `ANALYZE`'s statistics of a one-column key, else over a sample of
30,000 keys, and writes one segment per range (more under `max_merged_segment_size`), keys with a
NULL in a range of their own. A key holding more than a range's share stays whole in one range, so a
range can hold more. The columns are part of the index's definition (changing them needs `REINDEX`);
the cuts are the build's, and `bitbm25.index_info` shows them with each range's rows. Its
`unplaced_rows` counts the rows of segments whose stored key bounds don't name a single range.
With several key columns, that can include a segment whose rows all lie in one range, so it
doesn't show poor clustering by itself. A flush of the pending rows writes one segment per range
its rows touch, and a VACUUM or inserter merge takes only segments of one merge group. With a
one-column key a group
is one range, so no segment spans two ranges. With several key columns a group follows the first
column's bounds and can cover neighbouring ranges. A filter on the key settles whole segments
(EXPLAIN ANALYZE's `Segments Pruned`), and the planner counts only the segments such a filter (a
constant at planning) can match, and their share of the postings, for a user who may see the key's
statistics. `partition_by` never changes which rows match, and over the same indexed row versions
it never changes a score. Its merge groups decide which merges run, so after updates or
deletes it can change scores, as the merge options can.

`CREATE INDEX` and `REINDEX` use the parallel workers Postgres plans for them
(`max_parallel_maintenance_workers`, or the table's `parallel_workers`): the leader and each worker
scan part of the table into temporary files within `maintenance_work_mem` divided among them, and the
leader merges them within all of it and publishes the result once (a build needs a few hundred
kilobytes a process at least, and takes them where the setting is lower); `bitbm25.enable_parallel_build = off`
builds serially. A build ends with one segment whatever its size, unless `target_segment_count`,
`partition_by` or `max_merged_segment_size` asks for more. Its files are Postgres's temporary files: in
`temp_tablespaces`, or the index's tablespace where that is empty, and under each process's
`temp_file_limit`. A build
that takes at least `bitbm25.build_summary_min_duration` (default 1 minute; -1 never) ends with
`NOTICE: bitbm25 build: <rows> rows, <segments> segments, <bytes> bytes, <workers> workers, <seconds> s`,
and `pg_stat_progress_create_index` names its phases (scanning table, merging segments, publishing
segments).

### Analysis options

Every analysis option is an index option (`WITH (...)`, a default for every text field) and a text
field's opclass parameter (`body bitbm25_text_ops (stemmer = 'en')`); none is required, and
defaults never depend on the tokenizer (TIN's rule).

| Option | Values | Default | Applies to |
|---|---|---|---|
| `tokenizer` | `unicode`, `whitespace`, `simple`, `literal`, `regex`, `ngram`, `edge_ngram`, `source_code`, `icu`, `chinese_compatible`, `jieba`, `lindera_zh`, `lindera_ja`, `lindera_ko` | `unicode` | |
| `regex_pattern` | a regex (Rust's `regex` syntax), required | | `regex` |
| `ngram_min`, `ngram_max` | 1 to 255, `ngram_min <= ngram_max`, required | | `ngram`, `edge_ngram` |
| `ngram_prefix_only` | `true`, `false` | `false` | `ngram` |
| `token_chars` | a comma list of `letter`, `digit`, `whitespace`, `punctuation`, `symbol` | `letter,digit` | `edge_ngram` |
| `jieba_search_mode` | `true`, `false` | `true` | `jieba` |
| `chinese_convert` | `t2s`, `s2t`, `tw2s`, `tw2sp`, `s2tw`, `s2twp` | none | `jieba`, `chinese_compatible` |
| `lindera_nfkc`, `lindera_keep_whitespace` | `true`, `false` | `false` | `lindera_*` |
| `lindera_reading_form` | `true`, `false` | `false` | `lindera_ja`, `lindera_ko` |
| `case_folding` | `fold`, `preserve` | `fold` | all |
| `accent_folding` | `fold`, `preserve`, `ascii` (Lucene's ASCII folding) | `fold` | all |
| `stemmer` | ar cs da de el en es fi fr hu it nl no pl pt ro ru sv ta tr | none | all but `ngram` |
| `stopwords` | a comma list of language codes: the stemmer's, and sq az eu be bn ca zh he hinglish id kk ne sl tg uz | none | all but the n-gram tokenizers |
| `stopword_list` | your own words, separated by spaces or commas | none | all but the n-gram tokenizers |
| `min_token_bytes` | 0 to 2692 (0: off) | 0 | all but the n-gram tokenizers |
| `max_token_bytes` | 4 to 2692 | 256 | all but the n-gram tokenizers |
| `long_tokens` | `split`, `truncate`, `discard` (past `max_token_bytes`) | `split` | all but the n-gram tokenizers |
| `graphemes` | `emoji`, `retain`, `discard` (what `unicode` keeps between words) | `emoji` | `unicode` |
| `alpha_num_only` | `true`, `false` (drop tokens with anything but ASCII letters and digits) | `false` | all but the n-gram tokenizers |
| `trim` | `true`, `false` | `false` | all but the n-gram tokenizers |

- **Query text** is analyzed by the field's search analyzer: the same options, with any
  `search_<option>` (`search_tokenizer`, `search_stemmer`, ...) replacing its option, per field
  or as a `WITH` default. An autocomplete field: `title bitbm25_text_ops (tokenizer =
  'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode')`.
- **Which setting wins.** A field's own parameter beats a `WITH` one, on the index side and the
  search side alike. A `WITH` option a field's own tokenizer doesn't take is skipped for that
  field (it is only a default: `WITH (stopwords = 'en')` beside an `edge_ngram` field), and so is
  an index-side option under a search tokenizer that doesn't take it. An option written beside a
  tokenizer that doesn't take it (in one `WITH`, or in a field's parameters) is refused with the
  corrected clause; so is a value outside its set (`option-invalid`). `''` clears a `WITH`
  default of `stemmer`, `stopwords`, `stopword_list` or `chinese_convert` for one field.
- The options of one `WITH` clause, or of one column's parameters, may take 1,536 bytes as
  Postgres stores them (a `text[]` of `name=value`): Postgres keeps them in a catalog row that
  can't grow past about 2 KB safely. A stopword list longer than that is better given as a
  language. Per-field `k1` and `b` are checked like the analysis options (0 to 1000, 0 to 1).
  The extension's event trigger `bitbm25_check_create_index` checks this before `CREATE INDEX`
  runs; with `event_triggers = off`, or in single-user mode, a backend's first `CREATE INDEX`
  (the one that loads the library) isn't checked in time.
- **Tokenizers with large data** are cargo features, off in a source build: `icu`, `jieba`,
  `chinese-convert`, `lindera-ja`, `lindera-ko`, `lindera-zh` (`cargo pgrx install --features
  "jieba icu"`). Release packages carry every feature but `lindera-zh`, whose CC-CEDICT
  dictionary is CC BY-SA 4.0 (a build that enables it must carry that notice). An index naming a
  tokenizer the build lacks fails with `analyzer-not-built`, naming the feature.
- **Known limits.** `ngram` emits up to `ngram_max - ngram_min + 1` grams at each character
  position, and `edge_ngram` that many at the start of each word. That count doesn't bound the
  index's size, so measure it on representative data. A wildcard or fuzzy pattern on an n-gram field
  is cut into grams too. For Japanese, use `accent_folding = 'preserve'`: the default
  folding takes dakuten and handakuten off kana (Unicode decomposes them into combining marks).

## Synonyms

Synonyms apply at query time: `bitbm25.expand_synonyms` rewrites the words a user typed into TINQL
with the alternatives that rules give, analyzed as the field's queries are.

```sql
SELECT * FROM docs
WHERE body ==> bitbm25.expand_synonyms('docs_idx', 'body', 'sofa bed',
                                       ARRAY(SELECT rule FROM my_synonyms));
-- with the rule 'sofa, couch, settee chair':  ["couch" "settee chair" "sofa"] "bed"
```

- `bitbm25.expand_synonyms(index regclass, field text, words text, rules text[], mode text DEFAULT
  'all', max_alternatives int DEFAULT 32) RETURNS text`, `STABLE` and `PARALLEL SAFE`.
- Rules are Solr's format: `a, b, c` (any of them finds all of them) and `x y => p, q r` (`x y`
  searches `p` or `q r` instead); `\,` puts a comma in a term; `#` comments and blank lines are
  ignored. At each word the longest matching left side wins, and every rule of that length
  contributes; rules don't chain. Every rule in the array is applied (ParadeDB reads at most 1,024
  per key).
- `field` is an index column's name (`body`, `expr` for an expression) or a jsonb path as
  `meta #>> '{a,b}'`, and may be NULL for an index with one text field; the error for an unknown
  one lists the index's fields. On an index with a jsonb column, the caller needs `SELECT` on the
  table or on that column (its keys name fields).
- `mode => 'any'` ORs the runs instead of ANDing them. `max_alternatives` caps one run's
  alternatives; more is an error (`synonym-too-many-alternatives`) that gives the call with the
  number needed, where ParadeDB drops the rest silently.
- A NULL `words` (or `index`, `mode`, `max_alternatives`) gives NULL; NULL `rules`, or a NULL
  element, mean no rule.
- Alternatives score as ordinary TINQL terms (ParadeDB blends one run into a single term).
- A multi-word alternative is a phrase, so the field needs `positions = true`; a field whose
  search analyzer stacks tokens (n-grams, Jieba's search mode) is refused.
- `bitbm25.check_synonym_rule(rule text) RETURNS boolean` checks one rule without an index, for a
  rules table: `CREATE TABLE my_synonyms (rule text CHECK (bitbm25.check_synonym_rule(rule)))`
  refuses a bad rule at `INSERT`, saying where it fails.

## How it stores and maintains the index

- Everything is in the index's own pages, which follow the WAL rules of Postgres's own indexes:
  crash recovery, streaming replicas, base backups and PITR work as for any index.
- Each backend maps the index's segments from cache files under `$PGDATA/bitbm25_cache`. Whoever
  publishes a segment (a build, a flush, a merge) writes its file first. In a transaction whose
  inserts flush more than once, only the first flush does, unless the index has `merge_on_insert`. A
  missing file is built
  from the pages and checked against them, by the first backend that needs it, the others waiting
  for its lock as for any lock (`pg_locks`, wait event `Lock:page`, `lock_timeout`). A VACUUM never
  waits for that lock: it builds the file itself, so a query never waits on (and cancels) an
  autovacuum worker. The cost is a duplicate build when a query builds the same file at the same
  moment. Where the file system makes hard links, the later builder uses the file already in place,
  so a build never replaces a good file a backend has mapped, save in a window of microseconds when
  two builders both found the same file damaged. Where it makes none, a build falls back to a
  rename, and two builds at once can replace a mapped copy, whose disk stays held until the
  backends that mapped it exit.
- Opening an existing cache file checks its header and layout, not its sections' checksums. Before
  VACUUM or a merge uses a segment, it checks the checksum of what it reads of the file, unless the
  backend already has. It removes a damaged file and logs `cache-file-mismatch` (see
  [docs/operations.md](../docs/operations.md#how-a-cache-file-is-built-and-checked)). Disk use is
  the index plus its cache.
- Cache files are synced as Postgres syncs its own, through the same calls, so their guarantee
  follows Postgres's settings: with `fsync = on` a crash leaves each file whole or absent whenever
  Postgres's own files survive it (on macOS, power loss needs `wal_sync_method =
  fsync_writethrough`, as it does for Postgres's files). With `fsync = off` nothing is synced and
  every start of the server rebuilds the cache, as does turning `fsync` on or off. Unlogged and
  temporary indexes' files are never synced; an unlogged index's cache starts over at each start
  of the server.
- Inserts append to a pending list. Queries search it like any other segment. Once it passes
  `max_mutable_segment_size` bytes or 16,384 rows, the inserting backend flushes it when the
  index's structure lock is free.
- Past four times either threshold, an insert waits to flush (backpressure), and an insert that
  brings a new jsonb path waits to publish it. Both wait for the index's structure lock, which VACUUM holds
  while it excludes dead rows, without joining Postgres's lock queue: the insert tries the lock,
  and while another backend holds it, sleeps on its latch (1 ms, doubling to 10 ms) and tries
  again, as VACUUM's own heap truncation polls for its lock. So neither wait has the deadlock
  check cancel an autovacuum worker (the next item says which waits still can). The wait shows in
  `pg_stat_activity` as wait event `Bitbm25StructureLock` (type `Extension`), not in `pg_locks`.
  A cancel, `statement_timeout` or `transaction_timeout` ends it; `lock_timeout` does not apply.
  Each sleep is at most 10 ms plus however late the
  system wakes the backend, and the waiter has no place in a queue: each time the lock is
  released, another backend can take it first, any number of times.
- That covers the extension's own locks: the structure lock, a cache file's builder lock, which a
  VACUUM never takes, and the merge lock. The merge lock is a page lock on block -1 of the index
  (`pg_locks` shows `locktype = page`, `page = -1`, `ExclusiveLock`), which a merge holds from
  before it plans to after it publishes, and every merge takes it before the structure lock, never
  after. An inserter's merge only tries it: when a VACUUM or another inserter's merge holds it, the
  merge is skipped (`skipped_busy`) and the insert never waits for it. VACUUM's bulk delete and its
  merges wait for it, in Postgres's lock queue (wait event `Lock:page`, and `lock_timeout` applies),
  for the length of one inserter's attempt at most: its planning, assembly and copy, then
  publication's wait. Publication takes the structure lock by polling, as the item above describes,
  but gives up after 16 sleeps (1, 2, 4 and 8 ms, then 10 ms each: about 135 ms) where the other two
  waits go on until cancelled. It then discards its output, gives the pages it claimed back and
  leaves the merge to a later statement (`publish_busy`), so a competing holder that keeps winning
  the structure lock cannot keep the merge lock held. No inserter queues behind a lock a VACUUM
  holds, so the deadlock check has no inserter to cancel an autovacuum worker for. Postgres's own
  locks still queue: while VACUUM truncates empty pages off the end of the table it holds an
  `AccessExclusiveLock` on it, and an INSERT waits for that in the lock queue before the index sees
  the row, where its deadlock check can cancel the VACUUM if an autovacuum worker runs it.
  `vacuum_truncate = off` on the table avoids it.
- With `merge_on_insert`, a statement whose rows flushed the pending list merges once, at its end,
  where the index method's cleanup runs, not at each flush: a `COPY` that crosses the flush
  threshold many times merges once. The merge takes the newest run of two or more segments that the
  engine's merge plan allows (it respects `target_segment_count`, the `partition_by` ranges and
  `max_merged_segment_size`) and whose bytes fit the cap, the smaller of four times
  `max_mutable_segment_size` and `max_merged_segment_size`. It never takes a segment above the cap
  or one with excluded (deleted) rows, so VACUUM keeps both. A statement that flushed nothing merges
  nothing, even when an earlier one left segments to merge. The merge runs outside the structure
  lock, writes the output's cache file, then publishes the output in place of its inputs with one
  swap, WAL-logged as a flush is. The pages of the replaced segments are retired and freed by VACUUM
  as before, so on the primary no page is reused while a snapshot that could read it is open. A
  standby has that protection only through `hot_standby_feedback = on`, outside its lag and but for
  a rare moment. Without it, a standby query that meets a page the primary has since reused reads the
  index again, and fails with SQLSTATE 40001 only in the cases that docs/operations.md lists
  ("Replicas"). A merge left undone is never an error: the statement succeeds and the
  segments wait for a later statement or VACUUM. A cancel or timeout that arrives before the
  attempt's last check ahead of publication makes it leave its merge and give its claimed pages
  back; the statement then ends with that error as it would at any other check. One that arrives
  after that check ends the statement with its error too, but the merge is already published and
  stays published, as a published merge does through any later failure (below). Any other error
  in the attempt is an error of the statement.
- That merge is admitted against `maintenance_work_mem`, read at each attempt, before it takes a
  chain id or claims a page, so a merge that would not fit is left, not started. Its estimate counts
  every buffer whose size grows with the data or the schema: the engine's, sized from the index's
  current fields and columns (the output's schema, which can be wider than its inputs'), and the
  access method's own (the manifest's decoded and encoded copies, the claim's page lists, the
  inputs' mappings, and the growth of the backend's tables of mappings, which hold every index's),
  plus 4 MiB of fixed buffers. Planning has an admission of its own at the manifest's size and that
  growth, and a manifest over 4 MiB encoded defers the merge whatever the setting. A run
  whose estimate doesn't fit is left (`left_over_budget`) and an older one tried. An attempt also
  maps at most 64 cache files (a file that maps counts, whatever its checks then find), probes at
  most 256, prepares at most four runs and reads at most twice
  the cap in bytes; its output may not pass the cap, nor its scratch files twice it
  (`output_over_cap`). Like Postgres's own accounting of `work_mem` and `maintenance_work_mem`, this
  is an estimate made at admission, not a limit on the process's allocator. VACUUM admits its
  merges with the same estimate, against `maintenance_work_mem` (`autovacuum_work_mem` in an
  autovacuum worker, when set), counting the inputs' exclusions too, which only VACUUM merges. It
  has none of the inserter's limits: no bound on the manifest, no cap on the output, whose page
  list is counted at its exact size once the segment is assembled, before VACUUM takes a chain id
  or claims a page. VACUUM checks the estimate in steps: before it opens each input and reads its
  exclusion, before the sizing pass, before it assembles the output, and at the manifest's size then
  before each claim of pages and before it publishes. A merge the inputs' rows and fields alone show
  cannot fit is refused before its inputs are opened, and a sizing pass stops as soon as the terms it
  has read show the merge cannot fit.

  VACUUM first drops the segments with no live row left. It reads none of their contents, only the
  pages of their exclusions, to free them. It then tries each run whole. A run that does not fit it
  merges in parts, the newest segments first: after a refusal, the next part it tries holds at most
  half the bytes of the one refused, and when it has none that small it goes on with the smallest
  part left, until one is refused. One refused smallest part stands for the others of its size. A
  part keeps the merge plan's rule: its oldest segment holds no more live rows than its others
  together, so a large segment is not rewritten to take in a few small new ones. A whole run is
  exempt, also one that `max_merged_segment_size` or `target_segment_count` cut from a longer run, so
  there VACUUM can rewrite a large segment to take in small ones. What one run needs never decides
  what VACUUM tries in another. When nothing merges any more, VACUUM tries once to rewrite each
  segment whose deleted share is past `dead_percent_threshold`, and does so if that fits.

  VACUUM limits its work on merges that turn out not to fit: their sizing passes read less than twice
  the bytes of the runs it first plans, and the bytes of each segment tried for a rewrite once. It
  also checksums each segment it opens once, and assembles the few merges that it refuses only at
  their output's size or because the manifest grew. So when one merge does not fit, VACUUM can leave
  other segments of that run unmerged although they would fit. The next VACUUM goes on with them if
  this one merged something of that run. If it merged nothing there, the next one tries the same
  merges again, and only more memory helps.

  To see whether an index needs that, compare `bitbm25.segment_count(index)` before and after a
  VACUUM. If the count stays high, raise `maintenance_work_mem`, or `autovacuum_work_mem` where that
  is set and autovacuum does the work.

  The inserter's merge also needs this backend to hold the index's current descriptor in memory, as
  the rows it inserts leave it: after another backend publishes a new jsonb path, this backend's
  attempts are deferred (`deferred_planning`) until a row it inserts has used the new descriptor. It
  merges only segments whose cache files this backend can map, and builds none.
- Merging on insert changes no score by itself. Two indexes given the same statements, one with the
  option and one without, return the same rows with the same score bits, until a VACUUM rewrites a
  segment of either to drop its deleted rows: the statistics sum over the same rows however they are
  grouped in segments, and an inserter's merge drops none. A VACUUM that only excludes deleted rows
  changes no score. A rewrite happens when a segment's deleted share passes
  `dead_percent_threshold`, and two indexes whose segments are grouped differently reach it at
  different times, so afterwards they can score the same visible rows differently. Two indexes whose
  flushes or VACUUMs fell at different times already differ this way. Statistics that exclude
  deleted rows exactly are a different design, not this one.
- Each backend counts its attempts in memory (`bitbm25.backend_merges()`; nothing is shared or
  stored, and a pooled connection keeps its count). Every attempt is counted once, however it ends:
  merged, no run, deferred, skipped, over the cap, interrupted, publication busy, refused or
  errored, so `attempts` is the sum of the nine. A refused swap, one whose inputs or their
  exclusions changed since planning (a VACUUM's bulk delete), also logs at `LOG`: `a merge's swap
  was refused`. Read before and after a statement in one session, the difference is what that
  statement did. `bitbm25.segment_count(index)` reads the segments the manifest lists now.
- The mark that a flush happened, and the merge it asks for, belong to one `IndexInfo`, the
  executor's handle for the index in one execution of a statement. Each cleanup takes the mark
  first, so it merges at most once however many rows flushed, and a statement that opens the index
  twice (a trigger's nested statement does) cleans up each handle apart, without one handle's flush
  or error leaving a mark on the other. A statement that errors before the index's cleanup merges
  nothing for it. A merge the cleanup published stays published whatever fails afterwards: a later
  index's cleanup, a deferred constraint, a cancel that arrived after the attempt's last check, or
  the transaction's abort, as GIN's cleanup does, since it reorganizes only rows already in the
  index. With several bitbm25 indexes on a table, each one
  that flushed merges at its own cleanup.
- Upgrading: install the new files, restart Postgres, then run `ALTER EXTENSION pg_bitbm25 UPDATE`
  in each database. [docs/upgrading.md](docs/upgrading.md) gives the steps, what each update
  changes, and the check that refuses index writes until the restart.
- Each pending row is one record: its text and covered values, or under `pending_analyzed` its
  analyzed terms and covered values. A list can hold both kinds, so changing the option needs no
  rebuild. Without `pending_analyzed`, a row whose text length doesn't bound its positions within
  the builder's limits (below) is analyzed in full to check it and, when its analyzed record fits,
  stored analyzed, so no flush or query analyzes it again: an index with the option off can hold
  analyzed records too. An insert that analyzes a row holds, while it runs, the row's converted
  text, the analysis of the field it is on (about 8 bytes a term occurrence and 80 a distinct term,
  plus the term's bytes) and the record it writes (at most the record body's limit, below); an
  insert that doesn't, the text and the record. A backend keeps at most 1 MiB of the analysis's
  buffers and 256 KiB of the record's between inserts. A record's body holds at most 2^31 - 1 bytes;
  a row whose record would be longer is refused before anything of it is written
  (`pending-record-too-large`), and an analyzed record can pass that where the row's text would not.
  Every read of a record checks it whole, and a damaged one is refused as `index-corrupted`, never
  read past.
- An insert checks a row against the builder's limits (positions in a field below 2^32 - 1, terms
  below 2^32) before writing it, so every pending row can be flushed. Upgrading from an earlier
  release: a row that release stored past those limits is refused wherever it is read (a query, a
  flush, VACUUM) with `row-positions-over-limit`, naming the row's TID; REINDEX refuses it too
  while it is live, so delete it, then REINDEX. Under physical replication, upgrade standbys before
  the primary: an earlier release refuses an analyzed record (`index-corrupted`) rather than read
  it. To go back to an earlier release, build the indexes again, as
  [docs/upgrading.md](docs/upgrading.md#going-back-to-010) describes.
- VACUUM frees the page claims of writers that ended without publishing, then excludes dead rows,
  flushes, merges segments as the engine's merge plan and the merge options say within
  `maintenance_work_mem` (admitted as the inserter's merge is; a run whose merge needs more is
  merged in parts that fit), and frees pages no snapshot can read. The index does not shrink except through REINDEX.
- Deleted rows count toward BM25 statistics until VACUUM rewrites their segment
  (`dead_percent_threshold`).

## Index shape

An index covers text fields and typed columns, chosen per column by operator class:

| Operator class | Column types | What it is |
|---|---|---|
| `bitbm25_text_ops` (default for text) | text, varchar, citext | a searchable text field |
| `bitbm25_text_array_ops` (default for text[]) | text[] | one text field of the elements (`position_gaps` says whether a phrase may span two) |
| `bitbm25_json_ops` (default for jsonb) | jsonb | every key path discovered as it is seen: a text sub-field (`meta->>'k' ==> q`) and keyword, integer, float or bool sub-columns for filters |
| `bitbm25_column_ops` (default for the rest) | integers, floats, `numeric` of any precision (constrained or not), bool, uuid, date, timestamp, timestamptz, their ranges and arrays (one-dimensional, from 1) | a covered column for filters, sort keys and aggregates |
| `bitbm25_keyword_ops` | text, varchar, text[] | exact values (`=`, `IN`, `LIKE 'prefix%'`), grouping and `min`/`max` under `C` |

Text fields take per-field options as opclass parameters, e.g. `(title bitbm25_text_ops (k1 = 0.9,
search_stemmer = 'en'), body)`; unset ones inherit the index's `WITH` options. A text-only index
holds the rows where some text field is not NULL; an index with any covered column holds every row.
Covered columns are index columns, so an `UPDATE` that changes one is never HOT.

## Feature cost and switches

| Class | Examples | Cost when unused | Switch | Turning it on or off |
|---|---|---|---|---|
| **Query-only** | phrases on an index with positions, wildcards, fuzzy, boosts, `AT LEAST`, highlighting, `tokenize` | none: no stored bytes, no hot-path branch | none | nothing to do |
| **Storage** | positions, covered columns, extra text fields, jsonb sub-fields, n-grams and other analysis, a separate search analyzer, per-field k1/b | none for indexes that don't declare it: absent sections are absent, and a one-field index without positions or columns stores and reads today's bytes | the index definition (columns, opclass parameters, `WITH` options) | a new index definition, switched over with no error window ([Rebuilding without downtime](#rebuilding-without-downtime)), or `REINDEX` |
| **Execution** | matcher scan, opt-in elision, query-time k1/b, parallel scan, fuzzy transposition cost | some, whenever enabled (the transposition cost: none, but it changes which rows a fuzzy term matches) | a GUC (`bitbm25.enable_matcher_scan`, `bitbm25.fuzzy_transposition_cost`, ...), settable per session, role or database; once the library is loaded (a backend's first bitbm25 index), the `bitbm25.` prefix is reserved and a misspelt setting is an error (set before that, Postgres warns at load and drops it; `session_preload_libraries = 'pg_bitbm25'` loads it at connection) | `SET`/`ALTER ... SET`; no rebuild |

What positions cost, measured on synthetic-500000 (500,000 rows) against an index without them:
the index is 92.4 MB instead of 59.2 MB (+56%), and builds in 9.7 to 13.9 s instead of 8.9 to
9.0 s. Through Task 20's gate (5 to 10 pairs, ratios to `main`'s index, which has no positions),
positions-on lost the top-10 term workloads at 0.86 to 0.92 of the qps with a p99 1.14 to 1.39
times higher, against 0.85 to 0.94 without them, and its cold first query took p99 1,481 ms against
379 ms. So `positions` defaults to `false`: phrases need an index built with `positions = true`.

What query shape (boosts, `AT LEAST`, `ANY`, dis-max, joins, several indexes) costs queries that
don't use it, by instructions retired against the code before it (`ed045fb`; `postgres --single`
over 100,000-row tables, six alternating pairs, medians, setup subtracted): top 10 and count of OR
and AND on clean and churned heaps, two-field and sparse workloads 0.980-1.000x; planning them
0.991-0.994x, and a residual beside a `==>` 1.001x; `REINDEX` 1.001x. Planning is below 1.0 because
the access method's oid is now cached per backend (reset by a syscache invalidation), a lookup the
code before made several times a plan; without that, query shape's own planning work is under 2%
of a plan. Using it (instructions per top-10 statement, against the plain query): `'a^2 b'` 1.77x
`'a b'`, `'(a b)^-0.5'` 2.49x, `'a^=1'` 3.74x `'a'`, `AT LEAST 2 OF [a b c d]` 2.62x their `OR`.
Wall clock, one client: `title ==> 'x' OR body ==> 'x'` takes 1.8 ms on one index over both
columns and 3.9 s on two indexes (the matcher reads every row); a `LATERAL` top 3 for each of
1,000 authors 15 ms.

## Rebuilding without downtime

To rebuild an index as it is defined, `REINDEX INDEX CONCURRENTLY docs_idx`: Postgres builds a copy
beside it while writes go on, then swaps the copy in. After a failed run, Postgres's
[`REINDEX`](https://www.postgresql.org/docs/18/sql-reindex.html) documentation says which invalid
index it left and which one to drop.

To change the definition (another tokenizer, positions, more columns), build the new index beside
the old one with `retired = true`, switch both indexes' `retired` settings in one transaction, and
drop the old index. `retired = true` (settable with `ALTER INDEX ... SET`, no rebuild) takes an
index out of planning. For positions on one field, the
[phrase-needs-positions](docs/errors/phrase-needs-positions.md) HINT writes this switchover from
the catalog. A standby can raise the HINT but can't run it, and shares the primary's system
identifier: get the HINT on the writable primary, and run it there. Save it to a file and run it
with the line the HINT ends with, `env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d
'<connection string of the writable primary>' -f <file>`, once you fill in the placeholders. It
clears `PGSERVICE` and `PGHOSTADDR` so that they can't redirect it. Its first
`DO` block refuses unless it runs in the HINT's database and cluster and the old index is still
valid and not retired. Once its second `DO` block commits, the new index serves queries, even if
the final `DROP` fails.
[docs/operations.md](../docs/operations.md#rebuild-without-downtime) says what that SQL checks and
what to do after a failed step. An index attached to a partitioned index can't be switched alone.

Two indexes that are not retired and can answer the same `==>` (a partial index only for a query
that implies its predicate) make it fail with
[index-settings-conflict](docs/errors/index-settings-conflict.md) when the searched field's
analyzer, search analyzer, `k1` or `b` differ, so the new index is built retired and the two are
flipped in one transaction. Cached plans are replanned at the flip. Both concurrent builds use
parallel workers as `CREATE INDEX` does, block no writes, and end with the build summary NOTICE
when they take at least `bitbm25.build_summary_min_duration`. `t/042_concurrently.pl` tests both
builds, serial and with two workers, under concurrent inserts, updates and deletes, and then the
switchover.

## Execution and scale

`EXPLAIN (ANALYZE)` of a bitbm25 scan (rows, counts and aggregates) shows what the search and the
heap did: `Segments`, `Segments Pruned`, `Blocks Scored`, `Blocks Skipped By Bound`, `Blocks
Skipped By Filter`, `Rows Scored`, `Searches`, `Heap Fetches`, `Heap Pages`, `Cache Files Mapped`,
`Cache Files Built` and `Pending Rows Searched`, typed in every format. Beside them, the pending
rows' preparation: `Pending Prepared` (pending parts built from the list as the scan's views were
opened), `Pending Built` (pending segments parallel participants built from the leader's range of
the list), `Pending Claims` (pending parts a parallel participant searched), `Pending
Bytes` (the parts' serialized bytes the participants held), `Pending Peak` (the most serialized
bytes one compaction held: its inputs, the other parts and its output) and `Pending Rewritten` (rows
compactions copied). A parallel leader adds `Pending Accounting: complete`, or `incomplete` when it
finished before every worker reported (a `LIMIT` reached). They are counted only under `ANALYZE`.
An aggregate that wrote temporary files adds what a HashAggregate shows: `Batches` (the parts read
into memory), `Memory Usage` and `Disk Usage` (the most at once; `Peak Memory Usage` and `Disk Usage` in
the other formats). It visits its rows twice, once until its memory is full and again to write them, and
the counters above count both.
A role that may not see the table's statistics (row-level security, or no `SELECT` on the index's
columns, `pg_stats`' rule) sees `Engine Counters: hidden (row-level security)` in place of the row
and block counts and of the data-dependent pending counters (all but `Pending Prepared`).

Five switches change how a scan reads the heap and the pending rows, and how it is planned. Each is a
`Userset` GUC. `bitbm25.enable_pending_reuse` is on by default, and the others are off this round:

| Switch | What it does | Shown in `EXPLAIN` |
|---|---|---|
| `bitbm25.enable_read_stream` | Scans of heap tables that fetch rows in score order, or in the heap's order, read the rows' pages through Postgres' read stream (17+), the batch's blocks queued ahead, up to `effective_io_concurrency` (the tablespace's, where it sets one) at a time | `Heap Pages` |
| `bitbm25.enable_index_only` | A scan whose outputs and filters are all covered columns of the index (exact types: integers, floats, `bool`, `uuid`, dates and timestamps, `numeric` with a typmod, `text` and `varchar` keywords, integer, date and timestamp ranges; not a plain `numeric` or `numrange`), with `ctid` read only as `score`'s or `score_bound`'s argument, returns them from the index for rows on all-visible pages, reading the heap only for the rest, as an index-only scan does | `Output From Index: ...`, `Heap Fetches` |
| `bitbm25.enable_join_limit_hint` | A `LIMIT` above a join to tables reached through validated, enforced, non-deferrable foreign keys over `NOT NULL` columns (so each row joins exactly once) sizes the scan's first batch for the limit | `Join Limit Hint: n` |
| `bitbm25.enable_pending_reuse` | A backend keeps the segments it built of an index's pending rows as parts over runs of the list: after more inserts it builds only the rows appended since, after a flush only the run of the part the new head cut through (the parts after it stay), and it merges a part into the one before it once it holds as many rows, so it keeps about log₂ of the pending rows' parts. Off, a backend reuses its pending segment while the list's endpoints are unchanged and builds the whole list again when they move | `Pending Rows Searched`, `Pending Built`, `Pending Rewritten` |
| `bitbm25.enable_generic_order_pushdown` | A generic plan whose estimate comes from a parameter is planned without the unordered scans (one index's, and those over several indexes) when an ordered scan gives the query's whole `ORDER BY` under a constant `LIMIT` (and `OFFSET`): one table (a partitioned one too), no `GROUP BY`, `DISTINCT`, aggregate, set-returning function, `WITH TIES` or `FOR UPDATE`. The estimate is the parameter's when the most selective condition holding a `==>` (outside `NOT`) reads a parameter, as `$1`, `lower($1)`, `$1::text` or `ANY ($1)` do; a rarer literal `==>` beside it keeps both scans. A window `count(*) OVER ()` beside such a top k is answered by the count beside the ordered scan alone; a window with its own `ORDER BY` is left as it is. Generic plans: a prepared statement's after its custom plans, or under `plan_cache_mode = force_generic_plan`; PL/pgSQL's likewise (its custom plans read the variables' values); a `LANGUAGE sql` function's statements on every call on Postgres 17, which plans them without the arguments' values, and once its plan cache makes a generic plan on 18. A generic plan estimates a parameter's matches at Postgres's default selectivity (0.5% of the rows) and so may sort an unordered scan of many thousands; the ordered scan bounded by the `LIMIT` is several times faster there, and up to 0.6 ms slower where the query matches only a few thousand rows | `Sort Keys`, no `Sort` above the scan |

A single-index scan (rows in any order, a top k, a matcher) can run in parallel under Gather or
Gather Merge. `bitbm25.max_parallel_workers` caps its workers under Postgres's
`max_parallel_workers_per_gather` (-1: that setting alone); it is 0 by default this round, so no
parallel scan is planned until it is set. A row scan plans at most one worker fewer than the index's
parts (its segments, and its pending rows as one more), and a matcher scan as many as Postgres plans
for the table's pages (none when an index expression or the index's predicate calls a function not
marked `PARALLEL SAFE`: its participants compute them for each row), when the scan is expected to
read at least `bitbm25.parallel_min_matches` (45,000, calibrated) matches, or rows for a matcher. The leader
opens the index once and passes its view (each segment by its place in the index), its statistics
and its pending rows' parts (framed together up to `bitbm25.parallel_pending_bytes`, 64 MB) to the
workers through the query's shared memory. Past that size, and at 0, it passes the range of the
list they cover instead. The participant that claims the pending rows then builds them once as one
segment, or every participant does when `score` options or `explain_score` make each one open every
part. A matcher scan that doesn't rescore reads heap rows and passes none. Every participant searches the leader's parts with the leader's statistics, whatever commits
meanwhile, so a parallel answer is the serial one, rows and scores bit for bit. Rows equal on every
key of an `ORDER BY` may come in another order, and a `LIMIT` inside such a tie may keep other tied
rows: add a unique key to the `ORDER BY`. Under a `LIMIT` the participants share a threshold, raised
only by rows that passed every filter. A matcher scan shares the table's blocks out through
Postgres's parallel heap scan. A parallel scan reads its rows from the heap (no index-only output).
The count and aggregate scans, `max_score`, several indexes, and scores read in a join or under an
aggregate or window function of the scan's own query level run in one process (a subquery with
`OFFSET 0` around the scored scan lets it run in parallel). `EXPLAIN (ANALYZE)` sums every
participant's counters, or shows `Worker Engine Counters: not collected` when a worker was still
running as the leader finished (under a `LIMIT`).

The search operator and `bitbm25.score` are `PARALLEL SAFE`, so at Postgres's default
`max_parallel_workers_per_gather` a `==>` statement is planned for parallel query even while
`bitbm25.max_parallel_workers` is 0: Postgres may put a Gather over another table of the join, and
planning takes 0.2% to 0.8% more instructions (590 to 6,400 a statement in our planning benchmarks).
An index built into 8 segments (`target_segment_count = 8`), which lets a row scan use more workers,
costs today's serial top 10 and count queries 2.6% to 5.2% more instructions than the same index in
one segment.

The planner prices the heap pages a scan in score or column order reads as Postgres prices an
index scan's: the pages `index_pages_fetched` counts, at `random_page_cost` each, as reads from
storage. On data that is cached or on SSD, lower `random_page_cost` (to 1.1, say), as Postgres's
documentation advises. At the default 4, a top k of thousands of rows in column order, or with a
window beside it, can cost more than sorting every match, and the planner picks the Sort when the
ordered scan is several times faster. On a 100,000-row table, the top 5,000 by a column of a query
matching 99% of the rows took 25 ms with the Sort chosen at 4 and 8 ms with the ordered scan chosen
at 1.1.

Under a `LIMIT` the planner charges such a scan the heap of the k rows it returns in full (they
share no pages with the matches past them), and each row its other conditions reject on the way its
share of every match's heap, as Postgres prorates an index scan's. A plan over several indexes in
score or column order, and a scan below a join under `Join Limit Hint`, are priced the same way.

### Partitioned tables

`CREATE INDEX .. ON <parent> USING bitbm25 (..)` makes one index per partition, as Postgres's
partitioned indexes do, and `==>` over the parent (or an inheritance parent) searches each
partition the query doesn't prune through that partition's own index (outside `WHERE` and `ON`, a `==>`
needs the parent's index too, valid); a partition the query reads
without one raises `operator-without-index`, naming it. Pruning is Postgres's. `ORDER BY
bitbm25.score(ctid) DESC LIMIT k` over the parent is a Merge Append of each partition's top `k`.
Scores read through aggregates, window functions or joins over the parent work: the planner binds
each score to the row's partition (`tableoid`) and `ctid`. A `==>` whose query text comes from
another table, in a join clause the join evaluates above the partitions (a hash or merge join, an
outer, semi- or anti-join), and one outside `WHERE` and `ON`, is evaluated by
`bitbm25.match_bound_part`, which analyzes each row with its own partition's index, rows exact as in
each partition's scan; over an inheritance parent both are refused (`operator-without-index` shows
the rewrite).

Each partition scores with its own index's statistics by default, as TIN does: its rows are a
collection of their own, so a term's weight differs from one partition to the next.
`SET bitbm25.partition_statistics = global` scores every partition's rows with all partitions'
statistics summed (pruned ones included, so a score doesn't depend on the `WHERE` clause): each
row scores exactly as in one index over the whole table. Every partition's index must analyze and
score the searched fields alike (`partition-statistics-mismatch`), every partition must have an
index attached under one partitioned index (`query-unsupported` names one that hasn't), and
scoring options (`k1`, `b`, `dense_ratio`, `term_add`, `term_replace`) and
`bitbm25.explain_score` are refused there. Rows with equal scores in two partitions come in Merge
Append's order: add a unique key to the `ORDER BY` for a fixed order. `bitbm25.max_score` over the
parent is refused (`query-unsupported`), as each partition's scores are on its own scale.

`count(*)` and `count(column)` over a partitioned table, without `GROUP BY`, `DISTINCT` or `FILTER`, are
computed in each partition's index, and Postgres adds them up: EXPLAIN shows a `Custom Scan (bitbm25
count)` for each partition under an Append. Every partition that is left after pruning must be able to
count in its index, as one table would. Otherwise, and for every other aggregate, Postgres's Aggregate
runs over each partition's row scan, which is exact and slower. It also does where only a few matches a
partition are expected, since a row scan is as quick there.

### `partition_by`

An index built with `partition_by` (see Index options) keeps each segment within one range of a
one-column key (for several key columns, see Index options), so a filter on the key at the scan
(`tenant = 7`, a range of `at`) skips searching the segments outside it: EXPLAIN ANALYZE counts them
as `Segments Pruned`. Opening the index still maps every segment's cache file, and builds a missing
one. The planner estimates the scan from the segments such a filter can match, when the filter is a
constant at planning and the user may see the key's statistics. Rows equal the same index without
`partition_by`, and so do scores over the same indexed row versions: statistics are the whole
index's. After updates or deletes, scores can differ. VACUUM merges only segments of one merge
group, so it can drop old row versions from the statistics at other times than without the option.
A filter on a column outside the key rarely settles a segment
(each segment holds that column's whole spread): the scan scores and filters every match, as over an
index without the option (a 10% range filter cost 1.87x the search alone, measured before this
round). Choose the key the selective filters use; a key with a few very common values leaves ranges
of uneven rows (a value never spans two ranges). A keyword key's cuts follow `ANALYZE`'s histogram,
which sorts in the column's collation: under a collation other than the index's `"C"`, ranges can be
uneven (rows and scores are unaffected). A build makes a builder for each of its ranges, plus
one for NULL keys, and splits its memory among them, so a large `target_segment_count` means many
builders. A flush writes a segment for each range its rows touch.

`bitbm25.prewarm(index, mode => 'cache')` walks the index's current segments, builds each missing
cache file from the index's pages, and reads each file through. It skips a file that a concurrent
VACUUM removes. `'all'` also reads the index's pages into shared buffers. Later flushes, merges and
evictions can still leave a query a file to build or read. `EXECUTE` is the superuser's to grant, as
for `cache_bytes`, and the role also needs `SELECT` on each index's table.
[docs/operations.md](../docs/operations.md#prewarm-the-cache) has a script that prewarms the
indexes of every database on a server and stops at the first error.

## TINQL equivalents of tsquery operators

| tsquery | TINQL |
|---|---|
| `a & b` | `a b` (or `a AND b`) |
| `a \| b` | `a OR b` |
| `!a` | `AND NOT a` (beside a positive term) |
| `a <-> b` | `"a b"` (needs `positions = true`) |
| `a <N> b` | `"a _ b"` with N−1 `_` (`a <3> b` is `"a __ b"`) |
| `a:*` | `a*` (patterns don't score) |
| weights `A`–`D` | separate text fields: one `==>` a field, combined with `OR` |

## For agents

- `\set VERBOSITY verbose` shows each error's SQLSTATE and DETAIL. The HINT of an error raised
  through the extension's diagnostic catalog ends with `See bitbm25 error <id>.`, and
  `docs/errors/<id>.md` explains it. Some errors the extension raises directly, and Postgres's own,
  have no id.
- `EXPLAIN` shows the scan's `Predicate` (the tree), `Sort Keys`, `Limit Hint` and
  `Not Pushed Down` (each clause Postgres rechecks, and why).
- Under a `Limit`, an ordered scan's total cost in `EXPLAIN` is its whole run: the work of the k
  rows the `Limit` reads, scaled by the scan's rows over k (as Postgres shows an index scan's whole
  run under a `Limit`). The `Limit`'s cost, k over the rows of that run past the scan's startup, is
  what the plan is chosen by.
- `SET bitbm25.planner_warnings = on` makes the planner say, as NOTICEs, what it didn't push down,
  when it chose the matcher scan, and when a `LIMIT` couldn't stop the scan early.
- `EXPLAIN VERBOSE` shows `bitbm25.score_bound(ctid, K)` where you wrote `bitbm25.score(ctid)`,
  and `bitbm25.leaf(S, i)` where a `==>` stays in the scan's quals; both are written by the
  planner and refuse direct calls.

## Documented differences

- Float `sum` and `avg` are exactly rounded; Postgres's are summed in row order. They agree within
  `γ(n−1)·Σ|xᵢ|` plus one unit in the last place (ruling R3), and an exact sum beyond the type's
  range raises Postgres's `value out of range`. A sum whose intermediate overflows only in some row
  order (Postgres raising where the exact sum is finite) is a difference.
- `min`, `max` and group keys of a float column may show `-0` where Postgres shows `0` (or the
  reverse): the two are equal, and which one is shown follows the index's order.
- Equal unconstrained `numeric` values of different display scales (`1.5` and `1.50`, also as
  `numrange` bounds) are one value, and which one is shown differs: the index keeps the lowest
  row's (`min`, `max`, group keys, the `DISTINCT` aggregates), the one whose
  stored form sorts first (ties in `percentile_disc`), and row order among equal values of
  `array_agg(… ORDER BY …)`; Postgres keeps the later in scan order (`numeric_smaller`,
  `numeric_larger`) or its sort's choice. The results are equal by value (`trim_scale`), except
  `avg(DISTINCT x)`, whose result scale comes from the kept values' (`select_div_scale`): over `1`,
  `1.00000000000000000000`, `2` and `4` it is `2.3333333333333333` or `2.33333333333333333333`.
  `numeric(p,s)` columns have one scale and agree exactly.
- The field that orders an index's rows is chosen at build: the `order_field` option, else the only
  text field, else the one with the largest average raw size (ruling R2). It changes speed only,
  never results.
- Scores across several indexes are summed exactly (each leaf's contributions in one `f64`, one
  rounding), as one index over every column would score them; Lead sums each index's `f32` score.
- A span-context `AT LEAST` (inside `NEAR`, `THEN`, a phrase slot) that matches nothing weighs
  nothing; Lead still counts its items' weights.
- A list item with no token (a run of commas, punctuation) drops out before `AT LEAST` counts, and
  a spaced comma in `ALL OF` separates items. Lead counts such an item as one that matches nothing.
  Some queries that Lead refuses, such as a negative boost or a constant score on a bare term, run
  here. `t/lead_queries.txt` lists these cases as `differs` and `superset`.
- `bitbm25.disjunction_max` over elements whose scores are all negative (negative boosts) takes
  the largest, as SQL's `greatest`; Tantivy's dis-max starts from 0 and so scores such a row 0.

## Limits this round

- Positional filters (`IN LAST`, percentages) count the field's terms, as Lead does: under
  `position_gaps = 'preserve'` or across `text[]` elements (100 positions apart) a span can lie
  past the term count and outside an `IN LAST` window.
- Query text from another table under a hash or merge join, or an outer join with the searched
  table outside, is evaluated by `bitbm25.match_bound` at the join (`match_bound_part` over a
  partitioned table; rows exact, no score); a `LATERAL` subquery, or a nested loop's
  parameterized scan, scores per outer row. Over an inheritance parent such a join clause is
  refused.
- Several bitbm25 indexes in one query run as one scan that intersects or unites them (see SQL
  above) when the tree allows. Some ordered plans stop early, and others read every candidate or
  probe heap rows. A tree neither form takes, such as a `==>` under `OR` beside a column no index
  answers, runs as the matcher (a heap scan that analyzes each row under every index, O(table)), or
  fails with [matcher-scan-disabled](docs/errors/matcher-scan-disabled.md) when
  `bitbm25.enable_matcher_scan` is off. Under row-level security, such a query fails when an index
  has expressions or a predicate. One index over every column searched is the fast plan.
- Heap tables only.
- Partitioned tables and inheritance parents: see Execution and scale. Under
  `bitbm25.partition_statistics = global`, an inheritance parent is refused (its children's
  indexes belong to no partitioned index whose statistics could be summed).
- On a replica, a query that meets a page the primary has since reused reads the index again, and
  answers for its own snapshot. It fails with SQLSTATE 40001, and should be retried, if that happens
  on each of three tries, or in any process of a parallel query once the leader has shared its view.
  `bitbm25.verify` fails at the first such page.
  `hot_standby_feedback = on` keeps the pages outside feedback lag, but for a rare moment
  (docs/operations.md, "Replicas").
- Rows in the pending list are searched through segments each backend builds in memory. After more
  inserts it builds only the rows appended since (`bitbm25.enable_pending_reuse`), but every backend
  that searches still analyzes each pending row, normally once, a new connection's first search
  analyzes the whole list, and the list can grow past `max_mutable_segment_size` before a flush.
  `pending_analyzed` moves the analysis to the insert, which makes bulk loads slower.
- Cache files are per server, not replicated: a backend builds a missing one from the index's pages
  when it first needs it, and a `statement_timeout` shorter than one segment's copy keeps
  cancelling that. Prewarm with the timeout off first
  ([docs/operations.md](../docs/operations.md#prewarm-the-cache)). Under `fsync = off`, every start
  of the server starts the cache over, so a restart needs the prewarm too.
- A backend lets go of the cache files of merged-away segments when it next opens the index, so
  idle pooled connections can hold deleted files' disk space.
- BM25 statistics count the indexed, non-NULL field values of every row the index holds: under
  row-level security, scores still reflect the terms of rows the policy hides.
  `bitbm25.score(ctid)` and `==>` ranking use these whole-index statistics (df, average length),
  including RLS-hidden rows, as other Postgres search indexes do; functions that print or choose
  by statistics (`explain_query`, snippets' fragment choice) hide them under row-level security,
  following `pg_stats`, and `index_info` hides discovered `jsonb` paths and `partition_by`'s bounds
  and row counts but still reports the index's own totals.
- Under `unicode`, a run of CJK ideographs is split into single ideographs, so a multi-ideograph
  word is a phrase and needs positions; `whitespace` keeps it whole.
- A writer that runs out of room to record its pages (many writers in flight, or many that died
  since the last VACUUM) fails with `bitbm25 metapage is full`. VACUUM frees the claims of writers
  that died before it claims pages of its own, so only claims of writers that were running when it
  began can refuse VACUUM.
- `pg_upgrade` carries an index to the new server (`t/065_pg_upgrade.pl`), a dump builds it again,
  and a database copied from a template has its own copy (`t/066_copies.pl`).
  [docs/versioning.md](../docs/versioning.md#major-upgrades-of-postgres) gives the steps and lists
  what isn't tested.
- A logical replication subscriber's own index is tested (`t/041_logical_subscriber.pl`), and so is
  an index on a temporary table: inserts past a flush, `DELETE`, `VACUUM`, queries, `verify` and
  errors under a locked page (`t/058_error_under_buffer.pl`).
- Not yet measured: the highest write rate the index sustains, and the memory of a whole server under load.

The order planned for the rest: operations and release (packaging).

## Tests

The tests are the in-backend tests (`cargo pgrx test`), the isolation specs in `specs/`, and the
TAP tests in `t/` (crashes at every allocation point, replicas, concurrent inserts). They need
Postgres built with `--enable-injection-points --enable-tap-tests`. `check.sh` runs all three for
one Postgres version with the default features, and CI runs it for Postgres 17 and 18 on every pull
request and every push to `main`. [CONTRIBUTING.md](../CONTRIBUTING.md) gives the setup and the
commands. The optional tokenizer tests and the Lead comparisons need more setup.

`t/030_lead_compat.pl` compares match sets with a running Lead server (`LEAD_PORT`; see
`scripts/lead-fixtures.sh` for the image) on 20,000 texts under both tokenizers.

## Benchmark

In December 2026, pg_bitbm25 answered 1.5 to 4.1 times as many queries a second as ParadeDB's pg_search 0.28.4, at the
faster of two settings of pg_search. Phrase queries need `positions = true`, which made pg_bitbm25's index 1.7 times
the size of pg_search's. The OR and AND figures are from a smaller index without positions, and weren't
measured with them. That comparison ran pg_search's index partitioned, with a target of 8 segments. In the test below, one
segment made pg_search 2.3 times as fast as that layout without writers. We haven't tried it on this data, where it may lower
these ratios.

In a separate test on short documents, split at spaces, pg_bitbm25 answered 2.5 times as many searches a second as pg_search
at the best settings for searches that we found, and 6.2 times as many while rows were added. Its index was 1.5 times the
size. See [Searches during writes](#searches-during-writes).

These are runs on one desktop PC, over data sets that fit in memory. They don't measure larger tables or other languages.

### Queries a second

Each figure is the median of five 15-second runs. "No workers" is `max_parallel_workers_per_gather = 0`, and 6 is what
ParadeDB's image set on this PC. pg_bitbm25 used no parallel workers. "p99" is the time that 99% of queries stayed
under.

After loading:

| Query | Clients | pg_search, up to 6 workers | pg_search, no workers | pg_bitbm25 | Against the better | p99, better pg_search | p99, pg_bitbm25 |
|---|---|---|---|---|---|---|---|
| top 10, OR | 1 | 208 | 711 | 2,554 | 3.6x | 5.3 ms | 1.7 ms |
| top 10, AND | 1 | 626 | 883 | 3,145 | 3.6x | 3.5 ms | 1.1 ms |
| top 10, phrase | 1 | 464 | 580 | 1,966 | 3.4x | 6.5 ms | 3.1 ms |
| count, OR | 1 | 980 | 987 | 2,396 | 2.4x | 2.7 ms | 1.5 ms |
| count, AND | 1 | 1,094 | 1,105 | 2,926 | 2.6x | 2.0 ms | 1.2 ms |
| count, phrase | 1 | 540 | 557 | 833 | 1.5x | 13.7 ms | 10.3 ms |
| top 10, OR | 8 | 472 | 4,411 | 15,726 | 3.6x | 7.1 ms | 2.4 ms |
| top 10, AND | 8 | 3,531 | 5,411 | 19,480 | 3.6x | 5.2 ms | 1.6 ms |
| top 10, phrase | 8 | 2,212 | 3,578 | 12,748 | 3.6x | 10.2 ms | 4.1 ms |
| count, OR | 8 | 5,970 | 6,019 | 14,832 | 2.5x | 3.4 ms | 2.0 ms |
| count, AND | 8 | 6,756 | 6,828 | 18,329 | 2.7x | 2.8 ms | 1.5 ms |
| count, phrase | 8 | 2,105 | 3,435 | 5,275 | 1.5x | 17.9 ms | 14.2 ms |

After rewriting 10% of the rows with the same text, then running `VACUUM ANALYZE` until every page of the table was
marked all-visible:

| Query | Clients | pg_search, up to 6 workers | pg_search, no workers | pg_bitbm25 | Against the better | p99, better pg_search | p99, pg_bitbm25 |
|---|---|---|---|---|---|---|---|
| top 10, OR | 1 | 180 | 573 | 2,269 | 4.0x | 6.2 ms | 2.5 ms |
| top 10, AND | 1 | 505 | 690 | 2,763 | 4.0x | 4.0 ms | 1.3 ms |
| top 10, phrase | 1 | 385 | 481 | 1,782 | 3.7x | 10.3 ms | 3.6 ms |
| count, OR | 1 | 589 | 596 | 2,150 | 3.6x | 3.5 ms | 1.6 ms |
| count, AND | 1 | 782 | 788 | 2,695 | 3.4x | 2.8 ms | 1.3 ms |
| count, phrase | 1 | 447 | 447 | 801 | 1.8x | 14.7 ms | 10.5 ms |
| top 10, OR | 8 | 409 | 3,497 | 13,975 | 4.0x | 9.2 ms | 3.3 ms |
| top 10, AND | 8 | 2,774 | 4,202 | 17,266 | 4.1x | 6.1 ms | 1.8 ms |
| top 10, phrase | 8 | 1,695 | 2,943 | 11,520 | 3.9x | 11.2 ms | 4.7 ms |
| count, OR | 8 | 3,505 | 3,672 | 13,413 | 3.7x | 5.2 ms | 2.2 ms |
| count, AND | 8 | 4,776 | 4,824 | 16,827 | 3.5x | 3.9 ms | 1.7 ms |
| count, phrase | 8 | 1,798 | 2,761 | 5,026 | 1.8x | 19.7 ms | 14.6 ms |

In every row, the slowest of pg_bitbm25's five runs beat the fastest of pg_search's ten. No query failed. One of the five
rounds after the update was disturbed: the PC read 30 GB from disk and swapped, for a reason we didn't find. The round
after it was partly slow too. Some of pg_search's runs fell to 0.72 of their median, and some of pg_bitbm25's to 0.86. The
medians of the first three rounds alone are at most 2.4% from the medians shown.

The wait for all-visible pages matters. In an earlier run, one `VACUUM` left none in pg_search's table, and its
counts stayed much slower until the next one. Neither index was rebuilt after the update. ParadeDB's documentation says
that a partitioned index slows down as writes accumulate, and that `REINDEX` restores its partitions.

### Correct answers

The share of results that match an exact BM25 reference, with ties at the 10th score counted as correct:

| Query | pg_search, loaded | pg_bitbm25, loaded | pg_search, updated | pg_bitbm25, updated |
|---|---|---|---|---|
| top 10, OR | 0.962 | 1.000 | 0.968 | 0.994 |
| top 10, AND | 0.964 | 1.000 | 0.968 | 0.996 |
| top 10, phrase, and every count | 1.000 | 1.000 | 1.000 | 1.000 |

The "loaded" columns come from an earlier build of the same tables with the same versions. After updates, pg_bitbm25's
top 10 can differ slightly from the reference, which knows live rows only: replaced row versions count in BM25
statistics until VACUUM rewrites their segments.

### Size and build time

| | pg_search | pg_bitbm25 | pg_bitbm25, `positions = true` |
|---|---|---|---|
| Build | 94 s | 52 s | 76 s |
| Size, loaded | 3,500 MB | 2,450 MB | 5,867 MB |
| Size, updated | 3,840 MB | 3,240 MB | 6,755 MB |

pg_search's index answers phrases, so the last column is the one to compare for them. pg_bitbm25's sizes are its index
pages plus its cache files. pg_search's index has `pnorms=true`, which is off by default. It speeds up top 10 queries, and makes
the index larger and slower to build. On a laptop that was short of memory, an earlier version of pg_bitbm25 built more
slowly than pg_search 0.26.6: 838 s against 433 s.

### Searches during writes

Eight clients searched for 10 minutes, then again for 10 minutes while eight writers added 1,600 rows a second between them.
Each figure is the median of three rounds:

| | pg_bitbm25 | pg_search, tuned | pg_search, partitioned |
|---|---|---|---|
| Searches a second, no writers | 41,337 | 16,612 | 7,362 |
| Searches a second, with writers | 23,771 | 3,831 | 2,593 |
| p50, no writers | 0.19 ms | 0.47 ms | 1.03 ms |
| p50, with writers | 0.28 ms | 1.90 ms | 2.82 ms |
| p99, no writers | 0.25 ms | 0.81 ms | 1.50 ms |
| p99, with writers | 1.25 ms | 4.9 ms | 7.2 ms |
| Write transaction, p50 | 8.45 ms | 9.29 ms | 9.02 ms |
| Write transaction, p99 | 13.8 ms | 15.7 ms | 15.1 ms |
| Slowest write transaction | 239 ms | 9,994 ms | 1,380 ms |
| Index size at the end | **978.5 MB** | 642.8 MB | 417.1 MB |

Bold marks where pg_bitbm25 was worse in every round. Its index was 1.5 times the size of the tuned pg_search's and 2.3 times
the partitioned one's. Its searches were faster in every round, with and without writers. The p50 of write transactions moved
by 2 to 4 ms from round to round on every side, so the test shows no clear difference there.

pg_bitbm25's settings were at their present defaults, but two options of its index weren't: `positions = true`, because
pg_search's index answers phrases too, and `tokenizer = 'whitespace'`, which does less work for each row than the default,
`unicode`. pg_search used `pdb.unicode_words('pnorms=true')`. Both give the same words on this data. Searches during writes
weren't measured with `unicode`.

**How pg_search was tuned.** We ran eight setups under this load once each, for 3 minutes a phase, and kept the one with the
most searches a second while rows were added. All had `pnorms=true`, which makes the index larger, and none was tried without:

| Setup of pg_search | Searches a second, with writers | No writers | Slowest write | Index size |
|---|---|---|---|---|
| Every option at its default | 3,167 | 10,518 | 968 ms | 241 MB |
| `partition_by = 'ctid'`, `target_segment_count = 8` (the partitioned column) | 2,918 | 7,371 | 694 ms | 288 MB |
| `target_segment_count = 1` | 3,811 | 16,656 | 4,760 ms | 367 MB |
| `mutable_segment_rows = 100` | 3,725 | 10,523 | 1,635 ms | 247 MB |
| `mutable_segment_rows = 10000` | 2,774 | 10,542 | 48 ms | 229 MB |
| `background_layer_sizes = '100MB, 1GB'` | 2,006 | 10,538 | 132 ms | 252 MB |
| Default options, with the image's parallel workers | 2,453 | 5,571 | 57 ms | 229 MB |
| `target_segment_count = 1`, `mutable_segment_rows = 100` (the tuned column) | 4,224 | 16,665 | 4,356 ms | 334 MB |

The last setup joins the two options that each gave at least 5% more searches than the defaults. It is the best of these for
searches, not for writes: in the three rounds of the comparison, its slowest write waited 9.7, 11.2 and 10.0 seconds. In three
of the other setups, no write of their 3 minutes waited longer than 132 ms, less than pg_bitbm25's 239 ms in 10 minutes. A
setup we didn't try may be better still.

A second test ran pg_bitbm25 alone, for 5 minutes a phase, to choose the defaults of two settings. Each figure is the median
of three rounds:

| | Both off | `enable_pending_reuse` only | `pending_analyzed` only | Both on |
|---|---|---|---|---|
| Searches a second, with writers | 1,289 | 21,167 | 2,193 | 21,209 |
| p99, with writers | 127 ms | 1.4 ms | 85 ms | 1.4 ms |
| `COPY`, `whitespace` | 59,287 rows/s | 60,606 rows/s | 55,538 rows/s | 54,896 rows/s |
| `COPY`, `unicode` with the English stemmer | 45,993 rows/s | 46,455 rows/s | 40,954 rows/s | 40,874 rows/s |

Each `COPY` added 100,000 rows to a table that already had its index. So `bitbm25.enable_pending_reuse` is on by default, and
the index option `pending_analyzed`, which slows bulk loads, is off. **Leave reuse on where rows are added.** With it off, each
connection builds all the pending rows again after any insert. In an earlier run beside the partitioned pg_search, in which no
search was prepared, that made pg_bitbm25 the slower one: 1,166 searches a second against 2,176.

In both tests every side kept up with the writers, no statement failed, and once the writes had ended, the counts of all
200 queries matched a sequential scan. The top 10 results weren't checked. The versions, machine and server settings are
those listed below. pg_bitbm25's commit is older than the present default of `enable_pending_reuse`, so the comparison turned it
on. These differ:

- **Data:** 500,000 made-up documents, about 80 words each on average, drawn from 50,000 words with a few very common, and 200
  queries, each the top 10 for one word OR another. The queries' words are the 21st to the 2,000th most common. The table grew
  to about 1.36 million rows during the writes, so the figures with and without writers differ in table size too.
- **Writers:** a transaction added 10 rows, then deleted one row and rewrote another. Each writer reused
  2,000 texts. `fsync` and `synchronous_commit` were on, `max_wal_size` was 1 GB, and autovacuum ran. A transaction is timed
  from its first statement, so the time it waited behind a slow one before it isn't counted.
- **Clients:** Python processes on the same PC, outside the container. Their own time is included on every side. Searches were
  prepared statements in the comparison and the tuning. In the second test every search was planned again.
- **Parallel workers:** off for pg_search, except where the tuning table says otherwise. pg_bitbm25 uses none by default.
- **Disturbances:** other programs, which we didn't identify, ran for 7 of the 10 minutes in which the tuned pg_search was
  searched during writes in round 2, and the PC swapped. That round gave 3,373 searches a second, and the other two gave
  3,831 each. The tuned pg_search's write p50 in the table, 9.29 ms, is that round's. The other two gave 7.27 and 9.38 ms.
  In the second test, the p50 of write transactions moved between about 3.5 and 9 ms from round to round, so its write
  times aren't compared here.

### How the queries a second were measured

- **Data:** ParadeDB's Wikipedia benchmark, 4,640,493 articles, and the 302 query texts of its benchmarker, each run as OR,
  AND and a phrase. The text was first reduced to lowercase words of a-z and 0-9, without accents or words
  longer than 39 characters, so both tokenizers give the same words. Speed on raw text wasn't measured.
- **Versions:** Postgres 18.7 in ParadeDB's image, pg_search 0.28.4, and pg_bitbm25 0.1.1 from commit `42c28425`.
- **Machine:** AMD Ryzen 5 7600 (6 cores, 12 threads), 30 GB of RAM, an NVMe drive, Fedora 45, the `powersave` governor.
- **Settings:** those that ParadeDB's image chose for this PC, for both extensions: `shared_buffers` 7,821 MB, `work_mem`
  78 MB, `maintenance_work_mem` 1,955 MB. pg_search's own settings were at their defaults.
- **Indexes:** pg_search with `pdb.unicode_words('pnorms=true')`, `target_segment_count = 8` and
  `partition_by = ctid`; pg_bitbm25 with `tokenizer = 'whitespace'`, and a second table with `positions = true` for the phrases.
  pg_bitbm25 built one segment, its default. pg_search's segment count wasn't tuned for the runs without workers.
- **Load:** pgbench with prepared statements, in the server's container. Each query was picked at random by a small
  `SELECT`, whose time is included for both extensions. The order of the extensions changed from round to round.
  With 6 workers, pg_search's top 10 queries were planned again at each execution. All other queries came to reuse a plan.
- **Limit:** the data was in memory. Without parallel workers, each client kept about one processor thread busy, so these are
  processor speeds.

The harness isn't part of this repository. This section replaces an earlier comparison with pg_search 0.26.6 on a laptop, whose
largest ratio was 13.5x. That run didn't try pg_search without parallel workers, which probably explains it.
