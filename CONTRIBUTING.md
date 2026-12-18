# Contributing

This guide covers how to build bitbm25 and pg_bitbm25, how to run every test suite, and the two
rules every change follows: tests come first, and hot paths don't get slower.

## Repository layout

| Path | What it holds |
|---|---|
| `src/`, `tests/`, `examples/` | The engine crate `bitbm25`, its conformance tests, and its benchmark programs |
| `pg/` | The Postgres extension `pg_bitbm25`: `src/` with its in-backend tests (`*_tests.rs`), `specs/` and `expected/` for isolation tests, `t/` for TAP tests, `docs/errors/` and `docs/functions/` |
| `packaging/` | Release package definitions, `build.sh` and `smoke.sh` |
| `scripts/` | Fixture generators and instruction-count gates |
| `bench/det/` | Deterministic instruction counts for A/B comparisons |
| `fixtures/` | Analysis fixtures generated from Lead and ParadeDB |
| `docs/superpowers/specs/` | Design specs |
| `docs/superpowers/plans/` | Implementation plans and their ledgers |

## Prerequisites

- Rust with cargo. The repository pins no toolchain.
- [cargo-pgrx](https://github.com/pgcentralfoundation/pgrx) 0.20.1, the version `pg/Cargo.toml`
  pins: `cargo install cargo-pgrx --version 0.20.1 --locked`.
- Postgres 17 and 18 for the extension's tests, each built by `cargo pgrx init` with
  `--enable-injection-points` and `--enable-tap-tests` passed to Postgres's configure script.
- Perl with `IPC::Run`, which Postgres's TAP tests need.
- [uv](https://docs.astral.sh/uv/) and Python 3.12 or later, for the Python module and the
  fixture scripts.
- Docker, to run Lead or ParadeDB for the tests and fixtures that compare with them.

## Build

Build and test the engine from the repository root:

```sh
cargo build
cargo test
```

`cargo test` checks results against the brute-force BM25 reference in `bitbm25::oracle`. Tests of
the large-data tokenizers run only with their cargo features:

```sh
cargo test --features "icu jieba chinese-convert lindera-ja lindera-ko lindera-zh"
```

Build the Python module with `uv pip install .`.

Build and install the extension into a Postgres from `pg/`:

```sh
cd pg
cargo pgrx install --release --pg-config "$(which pg_config)"
```

That build has none of the large-data tokenizers. `sh packaging/build.sh 18 "$(which pg_config)"`
builds the release set.

## Run the extension's tests

`pg/check.sh 18`, or `pg/check.sh 17`, runs every extension test for one Postgres version. It runs
these steps from `pg/`:

1. `cargo pgrx test pg18` runs the in-backend tests in `pg/src/*_tests.rs`.
2. `cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config "$PG_CONFIG"`
   installs a test build with injection points into pgrx's Postgres. Never package this build.
3. `cargo pgrx start pg18` starts that Postgres.
4. `make installcheck PG_CONFIG="$PG_CONFIG" PGPORT=28818 PGHOST=localhost` runs the isolation
   specs in `pg/specs/` against the running server, and the TAP tests in `pg/t/`, which make their
   own clusters. The port is `28817` for Postgres 17.

`$PG_CONFIG` is the `pg_config` under pgrx's install of that version. `check.sh` finds it under
`$PGRX_HOME`.

`check.sh` sets `RUSTUP_HOME`, `CARGO_HOME` and `PERL5LIB` to fixed directories on its lines 6 to
8. On another machine, change those lines, or run the four steps yourself.

To run some TAP tests alone, name them in `PROVE_TESTS`:

```sh
make installcheck PG_CONFIG="$PG_CONFIG" PGPORT=28818 PGHOST=localhost PROVE_TESTS='t/020_replica.pl t/043_prewarm.pl'
```

Run the suite on both Postgres 17 and 18 before you ask for review.

## Run the tests that compare with Lead

`pg/t/030_lead_compat.pl`, `031_lead_analysis.pl`, `032_lead_shapes.pl` and
`033_lead_functions.pl` compare pg_bitbm25 with a running Lead server, PlanetScale's
TIN-compatible extension. Without `LEAD_PORT`, the comparisons are skipped.

1. Start Lead, with the image that `scripts/lead-fixtures.sh` names:

   ```sh
   docker run -d --name lead -p 127.0.0.1:55432:5432 -e POSTGRES_PASSWORD=fixtures planetscale/lead:1.0.6-pg18
   ```

2. Run the four tests with `LEAD_PORT` set:

   ```sh
   LEAD_PORT=55432 make installcheck PG_CONFIG="$PG_CONFIG" PGPORT=28818 PGHOST=localhost \
   	PROVE_TESTS='t/030_lead_compat.pl t/031_lead_analysis.pl t/032_lead_shapes.pl t/033_lead_functions.pl'
   ```

`LEAD_PASSWORD` defaults to `fixtures`. For `030` and `032`, `LEAD_LAYOUT=parallel` or
`LEAD_LAYOUT=partitioned` runs the comparison again over that layout.

The engine's analysis tests compare with fixture files instead of a live server.
`scripts/lead-fixtures.sh` regenerates `fixtures/tin-analysis/` from Lead, and
`scripts/pdb-fixtures.sh` regenerates `fixtures/pdb-analysis/` from ParadeDB. Both need Docker.

## Tests come first

Every change to behaviour starts with a test that fails on the base revision and passes with the
change. A bug fix starts with a test that reproduces the bug. Put the test where the behaviour is
observed:

- Engine results go in `tests/`, checked against `bitbm25::oracle`.
- SQL behaviour goes in `pg/src/*_tests.rs` as a `#[pg_test]`.
- Concurrency goes in an isolation spec in `pg/specs/`, with its output in `pg/expected/`.
- Crashes, replicas, restarts and anything that needs its own cluster go in a TAP test in `pg/t/`.

Some tests pin outputs on purpose. `tests/golden.rs` pins segment bytes, and
`default_score_unchanged` in `pg/src/functions_tests.rs` pins the default scores of 200 queries bit
for bit. A change that moves either one changes the on-disk format or the scores, so it is a
breaking change under [docs/versioning.md](docs/versioning.md).

A new error id needs a page in `pg/docs/errors/` and an entry in `ERROR_PAGES` in
`pg/src/inspect.rs`. A test checks that the two list the same ids. A new SQL function needs a page
in `pg/docs/functions/` and a line in `pg/docs/llms.txt`.

## Hot paths don't get slower

A change to a hot path gets an instruction-count A/B against its base revision. The hot paths are
the engine's scans and scoring, segment builds and merges, and the extension's planning and
execution. On every workload that the change doesn't aim to speed up, the candidate's instruction
count stays within ±0.1% of the base, a ratio from 0.999 to 1.001. On a workload it aims to speed
up, show the gain.

Count with the tools in `bench/det/`, which fix hash seeds and turn off address randomization, so
the spread between runs of one binary is about ±0.1%. They run on macOS. `bench/det/README.md`
explains them:

- `bench/det/ab.py` runs alternating pairs of two commands and prints the medians' ratio. Use it
  for engine workloads from `examples/bench.rs` and `examples/bench_v2.rs`, and for
  `postgres --single` runs.
- `bench/det/backend_ab.py` does the same for backends under running postmasters, for what a
  single-user backend can't show, such as parallel query's planning.

Build A and B from their own commits, copy each binary aside, and give the commands absolute
paths. Put the medians' ratio and the per-pair spread in the pull request.

## Licences

The code is licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. Unless you explicitly state otherwise, any
contribution you intentionally submit for inclusion, as defined in the Apache-2.0 license, is
dual licensed as above, without any additional terms or conditions.

Code and data from other projects stay under their own licences, with their full texts in
`licenses/analysis/`. The README's [Analysis data licences](README.md#analysis-data-licences)
lists them. Copy nothing from ParadeDB or Lead, which are both AGPL. Run them only to make test
fixtures and comparisons.

## Design specs

Design specs live in `docs/superpowers/specs/`, and implementation plans with their ledgers in
`docs/superpowers/plans/`. Read the spec for the area you change first. A spec can bind tests:
`tests/golden.rs` lets its pinned bytes move only where the parity foundation spec allows.
