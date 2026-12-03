# pg_bitbm25

Exact BM25 full-text search for Postgres 17 and 18: the bitbm25 engine as an index access method.
Queries are written in a subset of TIN's query language, the one PlanetScale's Lead speaks, and
return the same rows Lead returns for it.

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

## Install

Needs Rust and [cargo-pgrx](https://github.com/pgcentralfoundation/pgrx) 0.20.1.

```bash
cargo install cargo-pgrx --version 0.20.1 --locked
cargo pgrx init --pg18 "$(which pg_config)"
cargo pgrx install --release --pg-config "$(which pg_config)"
```

No `shared_preload_libraries` entry is needed: the library loads when a backend first opens a
bitbm25 index.

## SQL

- `text ==> text`: whether the row's text matches the query. The left side is the indexed column
  or expression; the right side is query text fixed for the execution (a constant, a parameter, a
  stable expression). It is answered only by a bitbm25 index scan: with no index on that
  column the query is an error, never a sequential scan with a guessed analyzer.
- `bitbm25.score(ctid)`: the row's exact BM25 score for the `==>` on its table, anywhere above
  that table's scan (select list, `ORDER BY`, joins, subqueries, `RETURNING`). One scored scan a
  query. A row rechecked after a concurrent update (READ COMMITTED) has a NULL score.
- `SELECT count(*) FROM t WHERE col ==> q`, with nothing else, is answered in the index: from the
  visibility map where it can, from the heap where it must. It is exact under every isolation
  level.
- `bitbm25.verify(index)` checks every page chain and checksum of an index, and its cache files.
  `bitbm25.cache_bytes(index)` is the size of the cache files beside `pg_relation_size`.
- Works in `UPDATE`, `DELETE`, `SELECT ... FOR UPDATE`, cursors, prepared statements and generic
  plans, under row-level security, with expression indexes and partial indexes, on unlogged
  tables, and on streaming replicas.

### Query text

| Syntax | Meaning |
|---|---|
| `apple`, `CONTAINS apple` | a term, analyzed like the index |
| `apple grape`, `apple AND grape` | both |
| `apple OR grape` | either |
| `apple AND NOT grape` | the first without the second |
| `( ... )` | grouping |
| `[mango plum pear]`, `[mango, plum]` | any of the terms |
| `ALL OF [a b c]` | all of the terms |

Keywords are upper case; lower-case `and` is a term. Every other TIN construct (phrases, wildcards,
fuzzy terms, ranges, `NEAR`, boosts) is refused with an error that names it and says `not supported
yet`: a valid TIN query either means what it means in TIN or is refused. A word the tokenizer
splits (`wi-fi` under `unicode`) is a phrase in TIN, so it is refused too.

## Index options

| Option | Values | Default |
|---|---|---|
| `k1` | 0 to 1000 | 1.2 |
| `b` | 0 to 1 | 0.75 |
| `tokenizer` | `unicode`, `whitespace` | `unicode` |
| `case_folding` | `fold`, `preserve` | `fold` |
| `accent_folding` | `fold`, `preserve` | `fold` |
| `stemmer` | ar da nl en fi fr de el hu it no pt ro ru es sv ta tr | none |
| `max_token_bytes` | 4 to 2692 | 256 |
| `max_mutable_segment_size` | bytes, at least 131072 | 4194304 |
| `dead_percent_threshold` | 0 to 1 | 0.2 |
| `engine_tuning` | the engine's build knobs, for experiments | empty |

The defaults are TIN's default analysis. After `ALTER INDEX ... SET` changes `k1`, `b` or an
analysis option, queries fail with `run REINDEX after changing k1, b or analysis options` until the
index is rebuilt; inserts and VACUUM go on with the options it was built with.

## How it stores and maintains the index

- Everything is in the index's own pages, WAL-logged with Postgres's Generic WAL and full page
  images: crash recovery, streaming replicas, base backups and PITR work as for any index.
- Each backend maps the index's segments from cache files under `$PGDATA/bitbm25_cache`, built on
  first use from the pages and checked against them. Disk use is the index plus its cache.
- Inserts append to a pending list. Queries search it like any other segment. Once it passes
  `max_mutable_segment_size` bytes or 16,384 rows, the inserting backend flushes it into a new
  segment.
- VACUUM excludes dead rows, flushes, merges segments as the engine's merge plan says within
  `maintenance_work_mem` (a merge that needs more is skipped), and frees pages no snapshot can
  read. The index does not shrink except through REINDEX.
- Deleted rows count toward BM25 statistics until VACUUM rewrites their segment
  (`dead_percent_threshold`).

## Limits this round

- No phrases or positions, no prefix, wildcard, fuzzy or range terms, no highlighting.
- One `==>` per table in a query, not under SQL `OR`; query text can't come from another table.
- Heap tables only. Builds and scans are single-threaded.
- A partitioned table or an inheritance parent is refused by `==>`; search each partition (or
  `ONLY parent`) by name.
- On a replica, a query that reads pages the primary has since reused, or a count that a merge
  overtakes, fails with SQLSTATE 40001 and should be retried. `hot_standby_feedback = on` keeps the
  first from happening outside feedback lag.
- Rows in the pending list are searched through a segment each backend builds in memory, again
  after every insert by anyone: a table under steady inserts pays up to
  `max_mutable_segment_size` of text analysis per backend per change. Lower the option, or
  expect slower queries, on such tables.
- Cache files are per server, not replicated: after a failover (or a restore) every segment's file
  is rebuilt from the index's pages by the first backend that needs it, and a `statement_timeout`
  shorter than one segment's copy keeps cancelling that. Run one query without the timeout first.
- A backend lets go of the cache files of merged-away segments when it next opens the index, so
  idle pooled connections can hold deleted files' disk space.
- BM25 statistics count every row of the table, as any index's statistics do: under row-level
  security, scores still reflect the terms of rows the policy hides.
- Under `unicode`, a run of CJK ideographs is split into single ideographs, so a multi-ideograph
  word is a phrase and is refused; `whitespace` keeps it whole.
- A writer that runs out of room to record its pages (very many crashed writers since the last
  VACUUM) fails with `bitbm25 metapage is full`; VACUUM clears it.
- Untested this round: temporary tables, `pg_upgrade`, databases created from a template that has
  an index, logical replication.
- Not yet measured: write throughput under load, memory.

The order planned for the rest: positions (phrases, `NEAR`, spans); term expansion (prefix,
wildcard, fuzzy, ranges); query shape (`AT LEAST n OF`, boosts, several `==>` per table); functions
(highlighting, `tokenize`, k1 and b at query time); scale (parallel build and scan, partitioned
tables).

## Tests

`./check.sh 18` (or `17`) runs everything for one Postgres version: the in-backend tests
(`cargo pgrx test`), the isolation specs in `specs/`, and the TAP tests in `t/` (crashes at every
allocation point, replicas, concurrent inserts). It needs Postgres built by `cargo pgrx init` with
`--enable-injection-points --enable-tap-tests`.

`t/030_lead_compat.pl` compares match sets with a running Lead server (`LEAD_PORT`; see
`scripts/lead-fixtures.sh` for the image) on 20,000 texts under both tokenizers.

## Benchmark

Measured with [open-search-bench](https://github.com/devanshuDesai/open-search-bench) on ParadeDB's
own Wikipedia benchmark: 4,640,493 articles and the 302 query texts from ParadeDB's benchmarker,
each run as OR and as AND, top 10 by BM25 and `count(*)`. Both extensions run in the same
Postgres 18 container (the ParadeDB 0.26.6 image with pg_bitbm25 built in;
`shared_buffers=2GB`, `work_mem=64MB`, `maintenance_work_mem=1GB`), on an Apple M4 laptop with
16 GB of RAM, Docker given 10 CPUs and 8 GB. Queries per second from 1 and 8 clients, after an
untimed warm-up pass; "correct" is the share of results that match an exact BM25 reference
(ties at the 10th score count as correct).

Clean heap, the code in this branch:

| workload | clients | pg_search qps | pg_bitbm25 qps | ratio | correct (pg_search / pg_bitbm25) |
|---|---|---|---|---|---|
| top 10, OR | 1 | 206 | 1,828 | 8.9x | 0.962 / 1.000 |
| top 10, AND | 1 | 605 | 1,598 | 2.6x | 0.964 / 1.000 |
| count, OR | 1 | 699 | 2,231 | 3.2x | 1.000 / 1.000 |
| count, AND | 1 | 881 | 1,877 | 2.1x | 1.000 / 1.000 |
| top 10, OR | 8 | 381 | 5,140 | 13.5x | 0.962 / 1.000 |
| top 10, AND | 8 | 2,590 | 6,776 | 2.6x | 0.964 / 1.000 |
| count, OR | 8 | 1,967 | 8,481 | 4.3x | 1.000 / 1.000 |
| count, AND | 8 | 4,383 | 8,308 | 1.9x | 1.000 / 1.000 |

Build: pg_search 433 s and 4,981 MB; pg_bitbm25 838 s and 2,450 MB (index pages plus cache
files). The machine was swapping hard through this run; the same benchmark on the code before
the review fixes, with less memory pressure, built pg_bitbm25 in 478 s and measured 2.4x on
count/AND at 8 clients, so treat the narrowest ratios as noisy.

After 10% of rows are updated in place and the table is vacuumed (`--churn 0.1`; measured on the
code before the review fixes, whose read path is the same):

| workload | clients | pg_search qps | pg_bitbm25 qps | correct (pg_search / pg_bitbm25) |
|---|---|---|---|---|
| top 10, OR | 1 | 25.6 | 1,042 | 0.968 / 0.994 |
| top 10, AND | 1 | 35.8 | 1,052 | 0.968 / 0.996 |
| count, OR | 1 | 2.9 | 1,159 | 1.000 / 1.000 |
| count, AND | 1 | 19.0 | 1,135 | 1.000 / 1.000 |
| top 10, OR | 8 | 60.8 | 4,781 | 0.968 / 0.994 |
| top 10, AND | 8 | 177.7 | 4,938 | 0.968 / 0.996 |
| count, OR | 8 | 5.7 | 6,502 | 1.000 / 1.000 |
| count, AND | 8 | 67.4 | 6,326 | 1.000 / 1.000 |

The churn took 168 s on pg_search and 245 s on pg_bitbm25. Below 1.000 top-10 correctness after
churn is the statistics rule above: replaced row versions count in BM25 statistics until VACUUM
rewrites their segments, so scores drift slightly from a reference computed on live rows only.

Phrases are not supported yet, so the phrase workloads are pg_search's alone. Reproduce with
`uv run bench run paradedb-wikipedia --engines paradedb,bitbm25-pg --clients 1,8 [--churn 0.1]`.
