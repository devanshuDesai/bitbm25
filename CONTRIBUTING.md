# Contributing

This guide covers how to build bitbm25 and pg_bitbm25, how to run the test suites, and the two
rules every change follows: tests come first, and hot paths don't get slower.

## Repository layout

| Path | What it holds |
|---|---|
| `src/`, `tests/`, `examples/` | The engine crate `bitbm25`, its conformance tests, and its benchmark programs |
| `pg/` | The Postgres extension `pg_bitbm25`: `src/` with its in-backend tests (`*_tests.rs`), `specs/` and `expected/` for isolation tests, `t/` for TAP tests, `docs/errors/` and `docs/functions/` |
| `packaging/` | Release package definitions, `build.sh` and `smoke.sh` |
| `scripts/` | Fixture generators and instruction-count gates |
| `bench/det/` | Deterministic instruction counts for A/B comparisons |
| `bench/engine_ab/`, `bench/analysis_ab/`, `bench/pg_ab/` | A/B scripts that build two commits fresh and compare their instruction counts, with their tests in `bench/ab_tests/` and `bench/engine_ab/test_ab.sh` |
| `vendor/rust-stemmers/` | The `rust-stemmers` crate with one fix, which both `Cargo.toml` files patch in |
| `fixtures/` | Analysis fixtures generated from Lead and ParadeDB |
| `docs/superpowers/specs/` | Design specs |
| `docs/superpowers/plans/` | Implementation plans and their ledgers |

## Prerequisites

- Rust with cargo. The repository pins no toolchain.
- [cargo-pgrx](https://github.com/pgcentralfoundation/pgrx) 0.20.1, the version `pg/Cargo.toml`
  pins.
- What Postgres needs to build from source, which its
  [installation requirements](https://www.postgresql.org/docs/18/install-requirements.html) list,
  and libclang, which pgrx uses to generate its bindings.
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

The tests of a merge's memory estimate count the process's allocations, so they run alone, with
features that only tests use:

```sh
cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1
```

Build the Python module into a new virtual environment, from the repository root.
`uv pip install .` builds the module with maturin, which needs the Rust toolchain:

```sh
uv venv --python 3.12
uv pip install .
```

Every command block below starts at the repository root. To build and install the extension into
a Postgres whose `pg_config` you name, run `cargo pgrx install` inside `pg/`. The `pg18` feature is
on by default. For Postgres 17, add `--no-default-features --features pg17`:

```sh
(cd pg && cargo pgrx install --release --pg-config /path/to/pg_config)
```

That build has none of the large-data tokenizers. To build the release set, run
`sh packaging/build.sh 18 /path/to/pg_config`.

## Set up the test servers

The extension's tests need Postgres 17 and 18 built by pgrx with injection points and TAP support,
and three of Postgres's test modules installed beside them:

Give these installations their own `PGRX_HOME`, apart from the one you use to install the extension
into other Postgres installations, because `cargo pgrx init` rewrites the installation that
`$PGRX_HOME/config.toml` registers for a version. Export it in every shell that runs a command
below, and stop if `cargo pgrx info pg-config 17` or `18` names anything outside it.

```sh
export PGRX_HOME="$HOME/.pgrx-bitbm25-tests"
cargo install cargo-pgrx --version 0.20.1 --locked
cargo pgrx init --pg17 download --pg18 download \
	--configure-flag=--enable-injection-points \
	--configure-flag=--enable-tap-tests
```

pgrx keeps each source tree under `$PGRX_HOME`, which is `~/.pgrx` when unset, and installs it with
`make install-world-bin`, which leaves out the test modules. Install them from each tree.
`cargo pgrx info path 18` prints the install directory, `pgrx-install`, inside that tree. pgrx
gives `PGRX_PG_CONFIG_PATH` precedence over those trees, so the block unsets it. It stops at the
first error:

```sh
(
	set -eu
	unset PGRX_PG_CONFIG_PATH
	for v in 17 18; do
		prefix=$(cargo pgrx info path "$v")
		tree=$(dirname "$prefix")
		make -C "$tree/src/test/modules/injection_points" install
		make -C "$tree/src/test/isolation" install
		make -C "$tree/src/test/perl" install
	done
)
```

## Run the extension's tests

Run the tests only on the disposable pgrx installations set up above. `check.sh` refuses to start
while `PGRX_PG_CONFIG_PATH` is set, which would send pgrx to another Postgres, or `PGRX_TEST_SKIP`
is nonempty, which makes pgrx skip its in-backend tests. It names the variable and says to unset
it. It also asks `cargo pgrx info pg-config` which `pg_config` pgrx will use, and refuses
unless that is the installation it validated, which happens when `cargo pgrx init` registered
another one in `$PGRX_HOME/config.toml`. Then give the test installations their own `PGRX_HOME`. It also clears libpq's environment variables and runs the isolation specs on the server that
pgrx starts. The TAP tests
make their own clusters, and the Lead tests among them also connect to the Lead server that
`LEAD_PORT` names. The commands below that run TAP tests clear `LEAD_PORT`, or set it to the port
of a Lead container that you started.

`pg/check.sh` runs every extension test for one Postgres version, as CI does for Postgres 17 and
18:

```sh
(unset LEAD_PORT; cd pg && ./check.sh 18)
(unset LEAD_PORT; cd pg && ./check.sh 17)
```

It takes `RUSTUP_HOME`, `CARGO_HOME`, `PGRX_HOME` and `PERL5LIB` from the environment, and
`PGRX_HOME` is `~/.pgrx` when unset. It stops at the first failure:

1. It finds the `pg_config` of pgrx's Postgres 18 under `$PGRX_HOME`, and fails if that Postgres
   was built without `--enable-injection-points` or `--enable-tap-tests`, or if pgrx would use a
   different `pg_config`.
2. On macOS, it links the library's test binary once without the `dynamic_lookup` flag of
   `pg/.cargo/config.toml`, in a target directory of its own, `pg/target/link-check`. That binary is
   not a backend, so a Postgres symbol in it is an error. Linux reports one at every link. macOS
   would report it only as a crash.
3. `cargo pgrx test pg18` runs the in-backend tests in `pg/src/*_tests.rs`.
4. `cargo pgrx install` installs a test build with injection points into that Postgres. Never
   package this build.
5. `cargo pgrx stop pg18`, then `cargo pgrx start pg18`, restarts that Postgres and leaves it
   running. A server that ran an earlier build would refuse writes by the new one
   (`restart-required`). `check.sh` reads the port from `$PGRX_HOME/data-18/postmaster.pid`, so it
   follows whatever port pgrx chose (28818 by default), and it fails if that file has no port.
6. `make installcheck` runs the isolation specs in `pg/specs/` against it, through its socket in
   `$PGRX_HOME`, then the TAP tests in `pg/t/`, four files at a time. `PROVE_FLAGS` replaces the
   `-j4` that `check.sh` gives `prove`, and `PROVE_FLAGS=` runs the files one by one.

It fails when pgrx runs no tests, or when the isolation or TAP run covers a different number of
files than `pg/specs/` or `pg/t/` holds. It keeps each suite's output in `pg/check_logs/`.
`./check.sh 17` takes the same steps with Postgres 17, on port 28817 by default. CI doesn't run
`pg/test-check.sh` or `pg/test-check-target.sh`, the tests of `check.sh` itself.

These steps leave out four groups of tests:

- The in-backend tests of the large-data tokenizers, which run only with their cargo features.
  pgrx drops and creates its `pgrx_tests` database with `dropdb` and `createdb`, and `PGHOSTADDR`
  or a service that `PGSERVICE` names can send them to another server, so unset both. This block
  also unsets the two variables that `check.sh` refuses, which pgrx reads here too, and stops, as
  `check.sh` does, if pgrx would use a `pg_config` outside `$PGRX_HOME`:

  ```sh
  (
  	set -eu
  	unset PGHOSTADDR PGSERVICE PGRX_PG_CONFIG_PATH PGRX_TEST_SKIP
  	: "${PGRX_HOME:?export PGRX_HOME as in Set up the test servers}"
  	cd pg
  	case $(cargo pgrx info pg-config 18) in
  		"$PGRX_HOME"/18.*/pgrx-install/bin/pg_config) ;;
  		*) echo "pgrx would use a pg_config outside $PGRX_HOME" >&2; exit 1 ;;
  	esac
  	cargo pgrx test pg18 \
  		--features "icu jieba chinese-convert lindera-ja lindera-ko lindera-zh"
  )
  ```

- The comparisons with Lead, which skip themselves without `LEAD_PORT`. The next section runs them.

- The cases of `pg/t/050_pending_records.pl` and `pg/t/059_upgrade.pl` that need another build. They
  skip themselves unless `BITBM25_PREV_INSTALL` names a copy of the Postgres installation with an
  earlier build installed into it, or `BITBM25_TWO_BUILDS` a directory with two builds of the library.

- The upgrade from an older Postgres in `pg/t/065_pg_upgrade.pl`. Without a setting, the test upgrades
  only within one version. Set `BITBM25_OLD_INSTALL` to an installation of Postgres 17 to test the
  upgrade to 18, as a job in CI does. Install pg_bitbm25 into both with the same features, because
  `pg_upgrade` needs every C function of the old one in the new one.

To run some TAP tests alone, name them in `PROVE_TESTS`, and set `ISOLATION=` to leave out the
isolation specs. The block first installs the test build with injection points, because
`cargo pgrx test`, the tokenizer command above included, installs a build without them. Like
`check.sh`, it stops if pgrx would install outside `$PGRX_HOME`:

```sh
(
	set -eu
	unset LEAD_PORT PGRX_PG_CONFIG_PATH
	: "${PGRX_HOME:?export PGRX_HOME as in Set up the test servers}"
	cd pg
	PG_CONFIG=$(cargo pgrx info pg-config 18)
	case $PG_CONFIG in
		"$PGRX_HOME"/18.*/pgrx-install/bin/pg_config) ;;
		*) echo "pgrx would use $PG_CONFIG, not a test installation in $PGRX_HOME" >&2; exit 1 ;;
	esac
	cargo pgrx install --features "pg18 injection_points" --no-default-features \
		--pg-config "$PG_CONFIG"
	make installcheck PG_CONFIG="$PG_CONFIG" ISOLATION= \
		PROVE_TESTS='t/020_replica.pl t/043_prewarm.pl'
)
```

Run the suite on both Postgres 17 and 18 before you ask for review.

## Run the tests that compare with Lead

`pg/t/030_lead_compat.pl`, `031_lead_analysis.pl`, `032_lead_shapes.pl` and
`033_lead_functions.pl` compare pg_bitbm25 with a running Lead server, PlanetScale's
TIN-compatible extension. Without `LEAD_PORT`, the comparisons are skipped. Each test connects as
`postgres` to `127.0.0.1` on `LEAD_PORT`, creates a database named `bitbm25_lead_<pid>_<epoch>`,
works only in it, and drops it when the test exits. A test killed by a signal leaves its database
behind. Run them against a Lead container that you start for them and remove afterwards.

1. Start Lead, with the image that `scripts/lead-fixtures.sh` names, on a port that nothing else
   uses, and keep the container's ID. If `docker run` fails, stop and don't run the tests, since
   the port can belong to another server:

   ```sh
   cid=$(docker run -d -p 127.0.0.1:55432:5432 -e POSTGRES_PASSWORD=fixtures \
   	planetscale/lead:1.0.6-pg18)
   ```

2. Wait until that server accepts connections on port 55432. Then, with the test build installed
   as above, run the four tests:

   ```sh
   (
   	set -eu
   	unset PGRX_PG_CONFIG_PATH
   	cd pg
   	PG_CONFIG=$(cargo pgrx info pg-config 18)
   	LEAD_PORT=55432 make installcheck PG_CONFIG="$PG_CONFIG" ISOLATION= \
   		PROVE_TESTS='t/030_lead_compat.pl t/031_lead_analysis.pl t/032_lead_shapes.pl t/033_lead_functions.pl'
   )
   ```

3. Remove that container, and only it, with `docker rm -f "$cid"`.

`LEAD_PASSWORD` defaults to `fixtures`. For `030` and `032`, `LEAD_LAYOUT=parallel` or
`LEAD_LAYOUT=partitioned` runs the comparison again over that layout.

The engine's analysis tests compare with fixture files instead of a live server.
`scripts/lead-fixtures.sh` regenerates `fixtures/tin-analysis/` from Lead, and
`scripts/pdb-fixtures.sh` regenerates `fixtures/pdb-analysis/` from ParadeDB. Both need Docker
and uv. Each starts its own container, clears libpq's environment variables, and creates a
database with a random name inside the container through `docker exec`. The Python half writes
only in that database. It connects to `127.0.0.1` on the published port, and it stops without
writing when that connection doesn't reach a server with that database. That is what happens when
the Docker daemon is remote or another server holds the port. Each script removes only its
container, by its ID, when it exits. A script killed with `SIGKILL` leaves its container behind.
`lead-fixtures.sh` uses port 55432 unless `LEAD_PORT` names another, and `pdb-fixtures.sh` uses
port 55435 unless `PDB_PORT` names another. The script stops if Docker can't start the container.
Remove the Lead container from the comparison above before you run `lead-fixtures.sh`, or give the
script another `LEAD_PORT`. CI doesn't run these generators or their test,
`scripts/test-fixtures.sh`, and the generators haven't yet run against the real Lead and ParadeDB
images.

## Tests come first

Every change to behaviour starts with a test that fails on the base revision and passes with the
change. A bug fix starts with a test that reproduces the bug. Put the test where the behaviour is
observed:

- Engine results go in `tests/`, checked against `bitbm25::oracle`.
- SQL behaviour goes in `pg/src/*_tests.rs` as a `#[pg_test]`.
- Concurrency goes in an isolation spec in `pg/specs/`, with its output in `pg/expected/`.
- Crashes, replicas, restarts and anything that needs its own cluster go in a TAP test in `pg/t/`.

Some tests pin outputs on purpose. `tests/golden.rs` pins the section checksums of one segment,
built from one fixture without positions. `default_score_unchanged` in
`pg/src/functions_tests.rs` pins the top 10 of 200 fixed queries over one fixture table, scores bit
for bit. A change that fails either one needs investigation. It is a breaking change under
[docs/versioning.md](docs/versioning.md) if it makes existing indexes unreadable, or changes which
rows match or what the default scores are. A changed checksum, or a new order among rows with
equal scores, doesn't by itself make it one. These tests see changes only in their fixtures. A
format or score change elsewhere needs its own test.

A new error id needs a page in `pg/docs/errors/` and an entry in `ERROR_PAGES` in
`pg/src/inspect.rs`. A test checks that the two list the same ids. A new SQL function needs a page
in `pg/docs/functions/` and a line in `pg/docs/llms.txt`.

## Hot paths don't get slower

A change to a hot path gets an instruction-count A/B against its base revision. The hot paths are
the engine's scans and scoring, segment builds and merges, and the extension's planning and
execution. On every workload that the change doesn't aim to speed up, the candidate's instruction
count stays within ±0.1% of the base, a ratio from 0.999 to 1.001. On a workload it aims to speed
up, show the gain.

Count with the tools in `bench/det/`, which fix hash seeds and turn off address randomization. They
run on macOS. `bench/det/README.md` explains them and the spreads they measured. With both fixes,
one group-by workload's spread between runs of one binary fell to about ±0.1%. Under the
deterministic allocator `detalloc`, the spread is about ±0.4%. Measure the spread of each workload
you compare. Where it is wider than the gate, take the medians of more pairs.

- `bench/det/ab.py` runs alternating pairs of two commands and prints the medians' ratio. Use it
  for engine workloads from `examples/bench.rs` and `examples/bench_v2.rs`, and for
  `postgres --single` runs.
- `bench/det/backend_ab.py` does the same for backends under running postmasters, for what a
  single-user backend can't show, such as parallel query's planning.

Three more scripts build two commits and compare them in one run. Each needs `AB_DIR`, a directory
for its builds, and its header gives its arguments. They run on macOS too.

- `bench/engine_ab/ab.sh` times and counts a segment build and merges.
- `bench/analysis_ab/ab.sh` counts analysis, highlights and the start of a search, and fails when
  the two sides' results differ.
- `bench/pg_ab/ab.sh` counts SQL statements in a backend of each side's release build, and fails when
  their results differ.

For the tools in `bench/det/`, build A and B from their own commits, copy each binary aside, and give
the commands absolute paths. Put the medians' ratio and the per-pair spread in the pull request.

## New features start switched off

A new feature starts behind an index option or a setting that is off by default, and changes nothing while it is off.
The [roadmap](docs/roadmap.md#rules-for-every-item) lists the rules, which protect indexes that people already have.

## Licences

The code is licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. Unless you explicitly state otherwise, any
contribution you intentionally submit for inclusion, as defined in the Apache-2.0 license, is
dual licensed as above, without any additional terms or conditions.

Code and data from other projects stay under their own licences, with their full texts in
`licenses/analysis/`, or in the crate's own directory for one in `vendor/`. The README's
[Analysis data licences](README.md#analysis-data-licences) lists the analysis code and data. Copy
nothing from ParadeDB or Lead, which are both AGPL. Run them only to make test fixtures and
comparisons.

## Design specs

Design specs live in `docs/superpowers/specs/`, and implementation plans with their ledgers in
`docs/superpowers/plans/`. Read the spec for the area you change first. A spec can bind tests:
`tests/golden.rs` lets its pinned bytes move only where the parity foundation spec allows.
