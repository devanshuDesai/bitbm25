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

No release exists yet. On `main`, the engine's `Cargo.toml` says 0.1.0. The extension's
`pg/Cargo.toml`, `META.json` and the package definitions in `packaging/` say 0.1.1, and `META.json`
marks the release status `unstable`. Earlier builds of the extension from `main` called themselves
0.1.0. [CHANGELOG.md](../CHANGELOG.md) records each release.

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

The metapage can end with one more field than earlier builds wrote: the transaction id at which the
last change retired pages. It needs no new layout version. An older build ignores it and doesn't write
it back, and this build then waits for the snapshots open at its own next change before it reuses any
retired page.

The rows of the pending list have no version of their own. Extension 0.1.1 can store a row's analyzed
terms there, and reads the rows that 0.1.0 stored. A 0.1.0 build reports a row of analyzed terms as
`index-corrupted`.

The inspection functions don't all read every format, so a success from one is not proof that the
index is compatible. A function raises `reindex-required` only for a format it reads:

| Format | `verify` | `prewarm` | `index_info` |
|---|---|---|---|
| Metapage layout, descriptor encoding | yes | yes | yes |
| Analysis version | yes | yes | yes |
| Segment | every segment, before any segment checksum | every segment | the first 64 segments, or every one with `partition_by` ranges |
| Exclusion | each segment's exclusion, after that segment's checksums | no | no |

`verify` and `prewarm` read the descriptor and every segment, so they find a layout, encoding,
analysis or segment mismatch. Only `verify` reads exclusions, and it reports an exclusion it
can't decode as `index-corrupted`. Follow the release's rebuild instructions even when an
inspection function succeeds.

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

No release has gone through an upgrade yet, so this section describes the intended process. It holds
for an upgrade from a build of `main` that calls itself 0.1.0 to 0.1.1 too. An
upgrade has two parts, the shared library and the SQL objects.

1. Install the new package on every server.
2. Restart Postgres, physical standbys before the primary. A backend loads the library the first time
   it opens a bitbm25 index and keeps it until it exits, and two builds that write one index at the
   same time can damage it. [pg/docs/upgrading.md](../pg/docs/upgrading.md) says why, and what the
   extension refuses when the restart is skipped.
3. Run `ALTER EXTENSION pg_bitbm25 UPDATE;` in each database that has the extension, with
   `psql -v ON_ERROR_STOP=1`. Postgres runs the chain of update scripts,
   `pg_bitbm25--<old>--<new>.sql`, from the installed version to the new one, and refuses when no
   chain exists. `SELECT * FROM pg_extension_update_paths('pg_bitbm25');` lists the chains that the
   installed files offer. Check that
   `SELECT extversion FROM pg_extension WHERE extname = 'pg_bitbm25';` returns the new version in
   each database before you go on.
4. Rebuild the indexes that the release notes name, if any, as
   [Rebuild without downtime](operations.md#rebuild-without-downtime) describes.

One update script exists, `pg/sql/pg_bitbm25--0.1.0--0.1.1.sql`. It adds `bitbm25.backend_merges()`,
`bitbm25.backend_flushes()` and `bitbm25.segment_count(index)`, gives `==>` and the bound highlight and snippet functions their
planner support, and changes no index. No script goes back to an earlier version.
[Going back to 0.1.0](../pg/docs/upgrading.md#going-back-to-010) says what to do instead. The
extension's version follows the crate's, so every release changes it. Each release ships an update
script from the versions it supports upgrading from, even when no SQL object changes. Postgres's
[extension
packaging](https://www.postgresql.org/docs/18/extend-extensions.html#EXTEND-EXTENSIONS-UPDATES)
documentation describes update scripts.

### Which changes need a REINDEX

| Change | Rebuild needed | Notes |
|---|---|---|
| A release whose reader can't read a format that an index uses | Yes, that index | Queries on it fail with `reindex-required` until the rebuild. |
| `ALTER INDEX ... SET` of an option the build records: a text field's analysis options, `k1`, `b`, `positions` or `position_gaps`, or the index's `engine_tuning`, `order_field` or `partition_by` | Yes, that index | Queries fail with `reindex-required` from the `ALTER` until the rebuild. Inserts and VACUUM go on with the options the index was built with. To make the change without failing queries, build a new index and use the `retired` switchover. A change that leaves the effective value the same, such as an index-level option that a column's own option overrides, needs no rebuild. |
| The indexed columns | A new index | Build it and use the `retired` switchover. |
| `ALTER TABLE ... ALTER COLUMN ... TYPE` from `numeric(p,s)` to `numeric`, or from `numeric(p,s)[]` to `numeric[]`, on a covered column | Yes, that index | Postgres keeps the index, which holds `s` digits after the point. Until the rebuild, queries with `==>` fail with `reindex-required`, queries that only filter use other plans, and a write of a number with more digits fails. |
| Another change of a column's type | No | Postgres builds the index again itself, or keeps it where the values stay as they are: a longer `varchar`, more digits before a `numeric`'s point, a finer timestamp. |
| `target_segment_count` | No | Without `partition_by`, it takes effect at the next build and merge. With `partition_by`, it sets how many key ranges the next build asks for, and merges don't use it. |
| `max_merged_segment_size` | No | Takes effect at the next build and merge. |
| `pending_analyzed` | No | Takes effect at the next insert. Rows already in the pending list stay as they were stored. |
| `merge_on_insert` | No | Takes effect at the next statement. |
| `score_stop_words`, `retired` | No | Takes effect without a rebuild. |
| A `bitbm25.*` setting | No | Settable per session, role or database. Only a superuser can set `bitbm25.highlight_memory_limit`. |

The tests check that the extension refuses an index with an old metapage layout
(`old_layout_refused` in `pg/src/descriptor_tests.rs`). Given an installation of an earlier build,
`pg/t/050_pending_records.pl` writes indexes with that build, reads and extends them with the new
one, and runs the update script, and `pg/t/059_upgrade.pl` goes back to it. CI doesn't run those
cases. No upgrade from one released version to
another has been tested, since no release exists. A release that drops a format reader will say in
the changelog which indexes need a rebuild, and whether writes go on before it.

To rebuild without blocking writes, use `REINDEX INDEX CONCURRENTLY`, or the `retired` switchover
in [docs/operations.md](operations.md#rebuild-without-downtime). An index attached to a partitioned
index can't be switched alone, and that section says what to do instead.

## Postgres versions

pg_bitbm25 supports Postgres 17 and 18. Use 17.8 or later, or 18.2 or later. In earlier releases, if
Postgres fails to create the shared memory that the extension's build check uses, every write to a
bitbm25 index fails until the next restart. The extension builds for each through the `pg17` and `pg18`
cargo features. `.github/workflows/ci.yml` runs the extension's tests on both versions for every
pull request and every push to `main`. `packaging/build.sh` stages a release build for either
version on the machine it runs on. For both versions on x86-64 and arm64,
`.github/workflows/package.yml` smoke-tests the staged files and the Docker image and builds the
Debian package. It runs on a `v*` tag, on a pull request that changes the packaging files or the
manifests, and by hand, and publishes nothing. [CONTRIBUTING.md](../CONTRIBUTING.md) says how to
run the tests against either version.

<!-- owner to set: the policy for adding a Postgres major version once it is released, and for
dropping one, for example when the PostgreSQL project ends its support. -->

### Major upgrades of Postgres

`pg_upgrade` and a dump both carry bitbm25 indexes to a new major version. `pg_upgrade` moves each
index's pages as they are, so every query gives the rows and the scores that it gave before. A dump
holds no index pages. Its restore builds each index again from its table, as `REINDEX` does, so
scores can change where the old index still counted deleted rows.

#### Upgrade with `pg_upgrade`

`pg/t/065_pg_upgrade.pl` runs the commands of these steps as they are written here. In CI it upgrades
to the version that the old server has already. Given an installation of an older Postgres, it
upgrades from that one too.

1. Install pg_bitbm25 for the new Postgres version, at the version that the old server has.

   A later version works too, and step 6 then updates the extension. Read the changelog between the two
   versions first:

   - If it says to rebuild indexes, run `REINDEX` on them after step 6. Until then their queries fail
     with `reindex-required`.
   - If it says that a C function was removed, `pg_upgrade` can't go there, since it needs every function
     that the old database names. `--check` passes, and `pg_upgrade` stops while it restores the schema,
     before it moves a file. Upgrade pg_bitbm25 on the old server first, as
     [How upgrades ship](#how-upgrades-ship) describes.
2. Create the new cluster with `initdb`. Data checksums must be on in both clusters or off in both.
   Postgres 18 turns them on by default and Postgres 17 doesn't, so for an old cluster without
   checksums run `initdb --no-data-checksums`.
3. Name the programs and the data directories of the two servers:

   ```sh
   export PGBINOLD=/usr/lib/postgresql/17/bin PGBINNEW=/usr/lib/postgresql/18/bin
   export PGDATAOLD=/var/lib/postgresql/17/main PGDATANEW=/var/lib/postgresql/18/main
   ```

   Each is the directory that holds the server's `postgresql.conf`. A cluster made by the packages of
   Debian and Ubuntu has it apart from the data: there `PGDATAOLD` is `/etc/postgresql/17/main`.
4. Stop both servers, and check that they can be upgraded:

   ```sh
   "$PGBINNEW/pg_upgrade" --check
   ```

   If it reports missing libraries and the file it names lists `pg_bitbm25`, the new Postgres has no
   pg_bitbm25 yet.
5. Upgrade. `--link` works too, and so does `--swap`, which Postgres 18 added:

   ```sh
   "$PGBINNEW/pg_upgrade"
   ```

6. Start the new server. If `pg_upgrade` wrote `update_extensions.sql` where you ran it, run that
   script:

   ```sh
   "$PGBINNEW/psql" -X -v ON_ERROR_STOP=1 -d postgres -f update_extensions.sql
   ```

7. Collect the planner's statistics that `pg_upgrade` didn't carry over, then all of them anew:

   ```sh
   "$PGBINNEW/vacuumdb" --all --analyze-in-stages --missing-stats-only
   "$PGBINNEW/vacuumdb" --all --analyze-only
   ```

   To Postgres 17 no statistics are carried over, and its `vacuumdb` has no `--missing-stats-only`: leave
   that option out.

8. Build the cache files with the script from [Prewarm the cache](operations.md#prewarm-the-cache).
   The new server starts with none, and without this step the first queries build them:

   ```sh
   /usr/local/bin/bitbm25-prewarm.sh
   ```

9. In each database, check every index. The query fails at the first one that is damaged:

   ```sql
   SELECT c.oid::regclass AS index, bitbm25.verify(c.oid::regclass)
   FROM pg_class c
   JOIN pg_am a ON a.oid = c.relam AND a.amname = 'bitbm25'
   JOIN pg_index i ON i.indexrelid = c.oid
   WHERE c.relkind = 'i' AND i.indisvalid;
   ```

The old server's cache files stay in its data directory and go when you delete it. An invalid index,
such as one that a failed `CREATE INDEX CONCURRENTLY` left, is not carried over.

#### Move with a dump

`pg_dump` and `pg_restore` work with their usual options, `-j` included. Use the programs of the new
version. The restore runs `CREATE EXTENSION`, so it needs pg_bitbm25 installed on the new server and
a superuser. `pg/t/066_copies.pl` restores dumps on one server, and `pg/t/065_pg_upgrade.pl` restores
one from an older Postgres when it is given one.

Afterwards, run the prewarm script. The restore has written the cache files, so the script only reads
them into memory.

#### What isn't tested

- `pg_upgrade --clone` and `--copy-file-range`, which copy the files as `--copy` does, by other means.
- Standbys upgraded with `rsync`, as the
  [`pg_upgrade` documentation](https://www.postgresql.org/docs/18/pgupgrade.html) describes. Make
  the standbys again from the new primary with `pg_basebackup`.
