# Versioning and support

This page says how pg_bitbm25 numbers its versions, what counts as a breaking change, how an
upgrade reaches an installed server, and which Postgres versions it supports.

## Version numbers

pg_bitbm25 follows [Semantic Versioning](https://semver.org/). A version is `MAJOR.MINOR.PATCH`:

- `MAJOR` rises for a breaking change, as defined below.
- `MINOR` rises for a change that adds something and breaks nothing.
- `PATCH` rises for a fix that changes no documented behaviour.

While the major version is 0, the rule shifts one place, as Cargo's does. A breaking change raises
`MINOR`, and anything else raises `PATCH`.

The extension's version comes from `pg/Cargo.toml`. The control file's `default_version` takes it
at build time, and `bitbm25.index_info(index) ->> 'extension_version'` reports the version that is
running. The engine crate `bitbm25` has its own version in `Cargo.toml`, and it is not published.

No release exists yet. Every manifest on `main` says 0.1.0, and `META.json` marks the release
status `unstable`. [CHANGELOG.md](../CHANGELOG.md) records each release.

## What counts as breaking

A change is breaking if it can make a working installation fail or answer differently. There are
three kinds.

### The SQL surface

- Removing or renaming a function, operator, operator class, index option or setting.
- Changing a function's arguments, their defaults, or the shape of its result.
- Changing an error's id or SQLSTATE. Clients may match on them, and each id has a page in
  `pg/docs/errors/`.
- Changing a default in a way that changes rows or scores. `bitbm25.fuzzy_transposition_cost` is
  one such setting, since it changes which rows a fuzzy term matches.

Changing the default of a switch that changes plans but never rows or scores is not breaking. For
example, `bitbm25.enable_read_stream` is off by default today, and turning it on by default would
be a minor change. Such changes still go in the changelog.

### The on-disk format

Every index records the formats it was written in, and the extension refuses an index whose
formats it can't read. A query on such an index fails with `reindex-required`:
`the index was built by another version of pg_bitbm25; run REINDEX`. These are the versions it
checks:

| Format | Current version | Where it is defined |
|---|---|---|
| Metapage layout | 2 | `pg/src/page/meta.rs`, `LAYOUT_VERSION` |
| Schema descriptor | 5 with `partition_by`, 4 without | `pg/src/descriptor.rs`, `VERSION` |
| Segment | 7 | `src/seg.rs`, `VERSION`, read through `bitbm25::SEGMENT_FORMATS` |
| Exclusion | 1 | `src/exclusion.rs`, `VERSION` |
| Analysis | 2 | `src/analyzer.rs`, `ANALYSIS_VERSION` |

`bitbm25.index_info(index) -> 'formats'` shows an index's layout, descriptor and segment versions.
Raising any version in the table is a breaking change, because every index written before it
needs a rebuild. `ANALYSIS_VERSION` rises whenever any analyzer's output changes for any text.

`tests/golden.rs` pins the bytes of a one-field segment, so a change to the bytes fails a test even
when no version number moved.

### Scores

A change to the score of any row under default settings is breaking. `default_score_unchanged` in
`pg/src/functions_tests.rs` pins the top 10 of 200 queries, scores bit for bit, so such a change
fails a test. A change to which rows match a query is breaking too.

## How upgrades ship

An upgrade has two parts, the shared library and the SQL objects.

1. Install the new package. A backend loads the library the first time it opens a bitbm25 index,
   so a backend that loaded the old library keeps it until it exits. Reconnect pooled
   connections.
2. Run `ALTER EXTENSION pg_bitbm25 UPDATE;` in each database that has the extension. That runs the
   update scripts, `pg_bitbm25--<old>--<new>.sql`, which change the SQL objects.
3. Rebuild the indexes that the release notes name, if any.

No update script exists yet, because no release exists yet. The first release that changes the
SQL objects ships the first one.

### Which changes need a REINDEX

| Change | Rebuild needed | Notes |
|---|---|---|
| A release that raises a format version in the table above | Yes, every index | Queries fail with `reindex-required` until the rebuild. |
| `ALTER INDEX ... SET` of `k1`, `b` or an analysis option | Yes, that index | Queries fail with `run REINDEX after changing k1, b or analysis options` until the rebuild. Inserts and VACUUM go on with the options the index was built with. |
| `positions` or `partition_by` | Yes, that index | Set the option with `ALTER INDEX ... SET`, then `REINDEX`. Or build a new index and use the `retired` switchover. |
| The indexed columns | A new index | Build it and use the `retired` switchover. |
| `target_segment_count`, `max_merged_segment_size` | No | Takes effect at the next build or VACUUM. |
| `score_stop_words`, `retired` | No | Takes effect without a rebuild. |
| A `bitbm25.*` setting | No | Settable per session, role or database. |

No release has raised a format version yet, so that path is untested. A release that raises one
will say in the changelog which indexes need a rebuild, and whether writes go on before it.

To rebuild without blocking writes, use `REINDEX INDEX CONCURRENTLY`, or the `retired` switchover
in [docs/operations.md](operations.md#rebuild-without-downtime).

## Postgres versions

pg_bitbm25 supports Postgres 17 and 18. The extension builds for each through the `pg17` and `pg18`
cargo features, `packaging/build.sh` builds release packages for both on x86-64 and arm64, and
`pg/check.sh` runs the whole test suite against either one.

<!-- owner to set: the policy for adding a Postgres major version once it is released, and for
dropping one, for example when the PostgreSQL project ends its support. -->

### Major upgrades of Postgres

`pg_upgrade` is untested with bitbm25 indexes today. A `pg_dump` and restore is untested too. A
restore rebuilds every index with `CREATE INDEX` on the new server.

`pg_upgrade` copies relation files, not `$PGDATA/bitbm25_cache`, so the new server starts with no
cache files. After any major upgrade, run `bitbm25.verify(index)` on each index, which checks
every page chain and checksum, and prewarm the cache as
[docs/operations.md](operations.md#prewarm-the-cache) describes.
