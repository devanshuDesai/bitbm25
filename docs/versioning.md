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
example, `bitbm25.enable_read_stream` is off by default today. Turning it on by default would raise
`PATCH` while the major version is 0, and `MINOR` after 1.0. Such changes still go in the
changelog.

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

A reader can read more than one version of a format. This one reads descriptor versions 4 and 5,
and the segment versions in `SEGMENT_FORMATS`. A release is breaking for the indexes that use a
format its reader can't read, since those indexes need a rebuild. A new format version that the
reader adds beside the old ones breaks nothing. `ANALYSIS_VERSION` rises whenever any analyzer's
output changes for any text, and the extension refuses an index whose text fields were analyzed
under another version.

`tests/golden.rs` pins the section checksums of one segment, built from one fixture without
positions. A change to those bytes fails the test even when no version number moved. The test
doesn't cover other fixtures, positions or covered columns.

### Scores

A change to the score of any row under default settings is breaking. `default_score_unchanged` in
`pg/src/functions_tests.rs` pins the top 10 of 200 fixed queries over one fixture table, scores bit
for bit. A change that moves those scores fails the test. A change that moves only other scores
doesn't. A change to which rows match a query is breaking too.

## How upgrades ship

No release has gone through an upgrade yet, so this section describes the intended process. An
upgrade has two parts, the shared library and the SQL objects.

1. Install the new package. A backend loads the library the first time it opens a bitbm25 index,
   so a backend that loaded the old library keeps it until it exits. Reconnect pooled
   connections.
2. Run `ALTER EXTENSION pg_bitbm25 UPDATE;` in each database that has the extension, with
   `psql -v ON_ERROR_STOP=1`. That runs the update scripts, `pg_bitbm25--<old>--<new>.sql`, which
   change the SQL objects. Check that
   `SELECT extversion FROM pg_extension WHERE extname = 'pg_bitbm25';` returns the new version in
   each database before you go on.
3. Rebuild the indexes that the release notes name, if any, as
   [Rebuild without downtime](operations.md#rebuild-without-downtime) describes.

No update script exists yet, because no release exists yet. The first release that changes the
SQL objects ships the first one.

### Which changes need a REINDEX

| Change | Rebuild needed | Notes |
|---|---|---|
| A release whose reader can't read a format that an index uses | Yes, that index | Queries on it fail with `reindex-required` until the rebuild. |
| `ALTER INDEX ... SET` of an option the build records: a text field's analysis options, `k1`, `b`, `positions` or `position_gaps`, or the index's `engine_tuning`, `order_field` or `partition_by` | Yes, that index | Queries fail with `reindex-required` from the `ALTER` until the rebuild. Inserts and VACUUM go on with the options the index was built with. To make the change without failing queries, build a new index and use the `retired` switchover. A change that leaves the effective value the same, such as an index-level option that a column's own option overrides, needs no rebuild. |
| The indexed columns | A new index | Build it and use the `retired` switchover. |
| `target_segment_count` | No | Without `partition_by`, it takes effect at the next build and VACUUM. With `partition_by`, it sets the number of key ranges at the next rebuild. |
| `max_merged_segment_size` | No | Takes effect at the next VACUUM. |
| `score_stop_words`, `retired` | No | Takes effect without a rebuild. |
| A `bitbm25.*` setting | No | Settable per session, role or database. |

The tests check that the extension refuses an index with an old metapage layout
(`old_layout_refused` in `pg/src/descriptor_tests.rs`). No upgrade from one released version to
another has been tested, since no release exists. A release that drops a format reader will say in
the changelog which indexes need a rebuild, and whether writes go on before it.

To rebuild without blocking writes, use `REINDEX INDEX CONCURRENTLY`, or the `retired` switchover
in [docs/operations.md](operations.md#rebuild-without-downtime). The switchover is for a standalone
index. An index on a partition can't be switched alone, and that section says what to do instead.

## Postgres versions

pg_bitbm25 supports Postgres 17 and 18. The extension builds for each through the `pg17` and `pg18`
cargo features. `packaging/build.sh` builds a release package for either version on the machine it
runs on. The packaging workflow in `.github/workflows/package.yml` builds, installs and
smoke-tests the packages for both versions on x86-64 and arm64. It runs on a `v*` tag, on a pull
request that changes the packaging files or the manifests, and by hand. It publishes nothing, and
it is the repository's only CI workflow, so the extension's test suite doesn't run in CI.
`pg/check.sh`, run inside `pg/`, runs the default-feature extension tests against either version.
[CONTRIBUTING.md](../CONTRIBUTING.md) lists the tests it leaves out.

<!-- owner to set: the policy for adding a Postgres major version once it is released, and for
dropping one, for example when the PostgreSQL project ends its support. -->

### Major upgrades of Postgres

`pg_upgrade` is untested with bitbm25 indexes today. A `pg_dump` and restore is untested too. A
restore rebuilds every index with `CREATE INDEX` on the new server.

`pg_upgrade` copies relation files, not `$PGDATA/bitbm25_cache`, so the new server starts with no
cache files. After any major upgrade, run `bitbm25.verify(index)` on each index, which checks
every page chain and checksum, and prewarm the cache as
[docs/operations.md](operations.md#prewarm-the-cache) describes.
