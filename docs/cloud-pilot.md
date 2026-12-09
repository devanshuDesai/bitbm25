# Cloud pilot: suites and instruction-count gates in a cloud session

Can a Claude Code cloud session run (a) this project's test suites and (b) its instruction-count
gates (queries ≤ 1.005, builds ≤ 1.03 of the base)? This page records one session's attempt on
`piece-es-a` at b1ffea2, with `wave3` at fd58fc6 as the gate's base.

## Verdict

**(a) Suites: yes.** Every suite ran here: the engine's, pgrx's on pg18 and pg17, the isolation
specs and the TAP tests, in about 1.3 hours of wall time after about 16 minutes of installs. It took
workarounds, none in product code: a non-root user (Postgres refuses root) with an offline
toolchain (the network proxy serves root only), Postgres built from source (pgrx's download host is
closed), and symlinks for `check.sh`'s fixed macOS paths. What failed is the branch, not the
machine: rustc 1.100.0 rejects `pg/src/scan/plan.rs` (6 errors), and with that lint allowed 7 pgrx
tests (6 on pg17), one isolation spec (no expected file) and 2 TAP files fail. Each failure has a
cause I could find in the code or the test, and none of the causes depends on the platform
(details below).

**(b) The 1.005 gates: the counting, yes; the laptop's verdicts, no.** The VM has no hardware
counters, so `bench/det`'s Linux port counts with valgrind's callgrind. That counter is exact
enough for any threshold: A/A spreads are 0.00005% or less, where the laptop's are about ±0.1%. But:

1. **It counts a different instruction set.** The VM is x86-64 and the laptop aarch64. Five of the
   six engine workloads and the build agree with the laptop to within 0.0035; **or/top10 reads
   1.0093 here (fails) and 0.9817 on the laptop (passes)**. Two functions of the ranked path hold
   the difference: `Lanes::any_reaching`, which LLVM inlines for x86-64 at fd58fc6 and calls out of
   line at b1ffea2, and the code around its call (below). bench_v2 shows the same on a larger scale: 19 of its 50
   top10 workloads are over 1.005 here (most at 1.02 to 1.027), where the laptop's detalloc run
   had none. So a cloud x86-64 gate is a gate of x86-64 code: it can fail where the laptop
   passes, and the reverse.
2. **It is slow.** Callgrind runs 24 to 95 times slower than the program. The engine A/B gate took
   65 minutes on 4 vCPUs with phrase/count and the build at 2 pairs (about 2.8 hours at 6 pairs);
   bench_v2 took 1.7 hours for one run a side under fixseed and one under detalloc, the four
   at once; the laptop's fixseed N=3 plus detalloc N=1 would be about 3.3 hours.
3. **The corpus differs.** Wikipedia articles here (1.45 times longer lines) and queries drawn
   from them, against the laptop's corpus and ParadeDB's queries. I could not separate its effect
   from the instruction set's, except for or/top10, whose difference is in the code generated.

What it would take to run the laptop's gates in the cloud:

- **An aarch64 Linux machine**, to count the same instruction set. Callgrind works there too, so a
  machine without a PMU still gives exact counts; Linux and macOS code generation for aarch64 still
  differ (target CPU, ABI details), so its ratios would need a check against the laptop's.
- **A PMU** (bare metal, or a VM whose hypervisor exposes the counters) to count at native speed:
  `measure-linux.c` and `bench_v2` read `perf_event_open`'s instruction counter when there is one.
  That path is untested: this VM has none.
- **The laptop's corpus and query files**, or a decision that the Wikipedia stand-in is the cloud
  gate's own baseline.
- Or **accept a separate x86-64 gate**: deterministic and cheap to interpret, but a second set of
  verdicts that would need its own rulings when it disagrees with the laptop's.

## The machine

- A Firecracker VM: 4 vCPUs (Intel Xeon, family 6 model 207), 15 GB RAM, no swap, Ubuntu 24.04,
  kernel 6.18. x86-64. The laptop is an Apple-silicon Mac (aarch64), so the two count
  different instruction sets.
- **No hardware performance counters.** The guest kernel says "Performance Events: unsupported CPU
  family 6 model 207 no PMU driver, software events only"; `/sys/bus/event_source/devices` has
  no `cpu`; `perf_event_open` of `PERF_COUNT_HW_INSTRUCTIONS` (or raw `0xc0`) fails with ENOENT,
  user-only or not; `perf stat -e instructions:u` prints `<not supported>`.
  `perf_event_paranoid` is 2 (it would allow user-space counting if there were a PMU).
- The network goes through a proxy that admits only allowed hosts and only root's connections.

## What was installed, and the obstacles

| Step | What | Wall time |
|---|---|---|
| Network | A new personal environment, `bitbm25`, adding `dumps.wikimedia.org` and `ftp.postgresql.org` (the owner approved it). `www.postgresql.org` stays closed, so `cargo pgrx init --pg18 download` cannot work (it reads `versions.json` there). | — |
| Rust | `rustup toolchain install 1.100.0 --profile minimal`: rustc 1.100.0 (0ef1bc386 2026-11-09), the laptop's | 15 s |
| cargo-pgrx | `cargo +1.100.0 install cargo-pgrx --version 0.20.1 --locked` | 2 min 38 s |
| apt | `libipc-run-perl` (TAP), `libreadline-dev zlib1g-dev libicu-dev pkg-config libclang-dev flex bison libxml2-dev libssl-dev` (Postgres, pgrx), `linux-tools-generic` (perf, to confirm it fails), `time`. Present already: valgrind 3.22.0, gcc 13, clang 18, Perl 5.38, Python 3.13, uv. | 6 min 33 s |
| Postgres | 18.7 and 17.12 from `ftp.postgresql.org` (sha256 checked), built as `cargo pgrx init` builds them (its prefix layout, `--enable-debug --enable-cassert`, `CPPFLAGS=-DUSE_ASSERT_CHECKING=1 -DRANDOMIZE_ALLOCATED_MEMORY=1`) plus `--enable-injection-points --enable-tap-tests`, then `make install` in `src/test/isolation` and `src/test/modules/injection_points`; registered with `cargo pgrx init --pg17 <pg_config> --pg18 <pg_config> --base-port 29500 --base-testing-port 33500` | 215 s (18), 198 s (17) |

Obstacles, each worked around:

1. **Root.** The session runs as root; `initdb` and `postgres` refuse root. The suites ran as a new
   user, `dev`. But the proxy refuses connections from any user but root, so `dev` has no network:
   root installed `dev`'s toolchain (a copy of rustup's 1.100.0), prefetched the crates into
   `dev`'s `CARGO_HOME` (`cargo fetch` in `/` and `pg/`), and `dev` builds with
   `CARGO_NET_OFFLINE=true`.
2. **`pg/check.sh` is macOS-bound.** It sets `RUSTUP_HOME`, `CARGO_HOME` and `PERL5LIB` to the
   laptop's fixed directories (lines 6 to 8; only `PGRX_HOME` can be overridden). Run unchanged
   here through symlinks at those paths to `dev`'s directories.
   It also expects Postgres built with injection points and TAP, with the isolation tester and the
   `injection_points` module installed: a plain `cargo pgrx init` gives neither.
3. **No PMU** (above): the instruction gates count with valgrind's callgrind instead.

## Suites on `piece-es-a` (b1ffea2)

All as user `dev`, rustc 1.100.0 (0ef1bc386), cargo-pgrx 0.20.1, Postgres 18.7 and 17.12 built here.

| Suite | Result | Wall time |
|---|---|---|
| `cargo test --test execution_scale` | 14 passed, 0 failed | 74 s (with the build) |
| `cargo test --lib` | 201 passed, 0 failed | 107 s (with the build) |
| `cd pg && cargo pgrx test pg18` | **does not compile**: 6 errors, below | 283 s |
| `cd pg && cargo pgrx test pg17` | **does not compile**: the same 6 errors | 221 s |
| `cargo pgrx test pg18`, the lint allowed | 609 passed, **7 failed** (below) | 1,239 s (20.7 min) |
| `cargo pgrx test pg17`, the lint allowed | 608 passed, **6 failed**: pg18's 7 less `pg_index_only_read_ahead` (pg18 only) | 1,457 s (24.3 min) |
| `PGPORT=29518 ./check.sh 18`, the lint allowed | stops after its pgrx step (`set -e`); run by hand from there: isolation 5 passed, then **bails out** at `index_only` (below); with `index_only` left out, isolation **9 of 9 passed**, TAP **25 files, 421 tests, 2 files fail** (below), 3 skipped (`LEAD_PORT` unset, as on the laptop) | install + isolation 245 s; again without `index_only`, with TAP, 385 s |
| `PGPORT=29517 ./check.sh 17`, the lint allowed | the same as pg18: stops after its pgrx step; isolation 5 passed, then bails out at `index_only`; without it, isolation **9 of 9 passed**, TAP **25 files, 421 tests, the same 2 files fail**, 3 skipped | 202 s; 365 s |

**Finding 1: the extension does not compile with rustc 1.100.0.** The lint
`dangerous_implicit_autorefs` is deny-by-default in 1.100.0, and `pg/src/scan/plan.rs` trips it 6
times, all in `trusted_fkey` (b06e92f, "LIMIT below foreign-key joins"): lines 1424 and 1430, and
four times on line 1451 (`(*c).conkey[..n] != (*fk).conkey[..n]` and the same for `confkey`: a
slice of a field behind a raw pointer makes an implicit reference). Nothing here depends on the
platform: the code, the bindings' types and the compiler are the laptop's. So either the laptop
builds `pg/` with another rustc (the ledger names Homebrew's 1.100.1 as the shell's `cargo`), or
these lines have not been compiled there with 1.100.0. The ledger records no suite run on the pg
commits after e110a67. To go on, the suites here ran with
`RUSTFLAGS="-C target-cpu=x86-64-v2 -A dangerous_implicit_autorefs"` (`RUSTFLAGS` replaces the
repository's `.cargo/config.toml` flags, so its `target-cpu` is given again). No product code was
changed.

**Finding 2: 7 pgrx tests fail on pg18 and 6 on pg17, all in `scale_tests`** (Part A's new tests;
`pg_index_only_read_ahead` is `#[cfg(feature = "pg18")]`):

| Test | Failure | Cause, as far as I could find it |
|---|---|---|
| `pg_index_only_values_exact`, `pg_index_only_leaf_in_quals`, `pg_index_only_not_planned`, `pg_index_only_read_ahead` | `==> on u.body needs a bitbm25 index on that column` at the first `EXPLAIN` | `u_table` updates rows (`WHERE id % 13 = 0`) **before** `CREATE INDEX u_idx`. One of the 153 updates is HOT (its page had room for the smaller row), so `CREATE INDEX` sets `pg_index.indcheckxmin`, and Postgres's planner leaves such an index out until a later transaction. A pg_test is one transaction. Reproduced by hand on a scratch pg18 cluster: `n_tup_hot_upd` 1, `indcheckxmin` true, the same error in that transaction, and `Custom Scan (bitbm25) on u, Index: u_idx` in the next one. Nothing in this depends on the platform. |
| `pg_read_stream_equals_fetch` | `assert!(many >= 500)` fails: `420` | The test's own data gives 420: of `s`'s 1,900 live rows, exactly 420 hold one of `w1` to `w8` (counted from the `INSERT` and `DELETE` with the same expressions). It cannot pass anywhere. |
| `pg_explain_counters_every_format` | `DatumError(IncompatibleTypes { rust_type: "String", datum_type: "xml" })` | The `explain()` helper reads each row as `String`; `EXPLAIN (FORMAT XML)` returns type `xml`, which pgrx 0.20.1 refuses to read as `String`. Not platform-dependent. |
| `pg_multi_source_counters` | Plan has `Combine: union`, `Heap Fetches` 47; the test wants `intersect` and 7 | The test forces the driving set (`FORCE_DRIVING`) but not the form; `multi_paths` still offers the union plan, and the planner picks it. The test's twin, `query_shape_tests::implied_per_plan`, also sets `bitbm25.debug_multi_index = 'intersect'`. I found no platform-dependent input to these costs. |

I first suspected `effective_io_concurrency` (its default is 16 on Linux, which has
`posix_fadvise`, and 0 on macOS). But the extension reads it in one place only, the read stream's
batch size (`pg/src/scan/exec.rs:1140`), and none of the 7 causes above passes through it. So I did
not rerun with it at 0.

**Finding 3: `make installcheck` cannot finish.** `specs/index_only.spec` (91529ee) has no
`expected/index_only.out`, so `pg_isolation_regress` bails out at it ("diff: ... No such file or
directory"), before the later specs and before the TAP tests. To get their results I ran
`make installcheck` again with `ISOLATION` set to the other 9 specs (a make variable on the command
line; no file changed).

**Finding 4: two TAP files fail, on pg18 and on pg17:**

| File | Failure | Cause, as far as I could find it |
|---|---|---|
| `t/044_index_only.pl` | dies before its first test: "Subroutine explain redefined at t/044_index_only.pl line 48" | The file defines `sub explain` under `use warnings FATAL => 'all'`, and `Test::More` exports a function `explain` (it has since 0.82; here 1.302194). The redefinition warning is fatal at compile time. Not platform-dependent. |
| `t/043_prewarm.pl` | test 8, 'it maps them': `Cache Files Mapped` is 0 after `bitbm25.prewarm`, wanted ≥ 1 | The counter is the scan's own: the backend's mappings after the scan opens its views minus before (`pg/src/scan/exec.rs:351-353`). But planning maps the files first: the cost model reads the segments' statistics through `view::segment_parts` (`pg/src/scan/cost.rs:174`), which maps each segment (`cache::ensure`, counting it) and keeps it in the backend's `SEGMENTS` map. The scan then finds every segment there, maps none, and reports 0. `safe_psql` starts a new backend for the `EXPLAIN`, so this is the path every time. Not platform-dependent. |


## Counting instructions on Linux

`bench/det` now has a Linux path beside the macOS one (the macOS files are unchanged):

| macOS | Linux |
|---|---|
| `measure.c`: `posix_spawn` with `_POSIX_SPAWN_DISABLE_ASLR`, `proc_pid_rusage` instructions retired | `measure-linux.c`: `fork`, `personality(ADDR_NO_RANDOMIZE)`, `execv`; user-space instructions from `perf_event_open` (hardware counter, `exclude_kernel`, `inherit`, enabled at exec) where there is a PMU, **else valgrind's callgrind** (`DET_COUNTER=perf|callgrind` forces one) |
| `fixseed.c` through `DYLD_INSERT_LIBRARIES` | `fixseed-linux.c` through `LD_PRELOAD`: `getrandom`, `getentropy`, `arc4random*` |
| `detalloc.c` (interposes the malloc family) | `detalloc-linux.c`: the same allocator as glibc's replaceable `malloc` family; the lock yields instead of spinning |
| `bench_v2`: `proc_pid_rusage` in process | `bench_v2`: `perf_event_open` on itself, or under callgrind a dump (client request) read back from `DET_CALLGRIND_OUT` with collection off while it reads |
| `build.sh`, `ab.py` | the same files pick the platform; `ab.py` gains `DET_JOBS=n` (parallel runs, for callgrind) |

New, both platforms: `bench/det/v2ab.py` (bench_v2's A/B: whole runs, per-workload medians,
ratios and spreads; the laptop's `gate.sh` does this outside the repository).

Here the counter is **callgrind** (valgrind 3.22.0, `--tool=callgrind -q`): it counts every
instruction the program executes, in user space only, under valgrind's JIT. What it shares with the
laptop's counter, and what it doesn't:

- It counts the program's own instructions, so a ratio of two binaries is a ratio of code paths, as
  on the laptop. Kernel work (page faults) is not in it; on the laptop it is (the README's 15% cold
  first run). So callgrind has no cold-run effect and no setup noise from faulting files in.
- It is deterministic: the same command line gives the same count to within a few hundred
  instructions in billions (the A/A below), where the laptop's hardware counter varies ±0.1%.
- Valgrind decides CPUID for the program, so glibc's string functions take valgrind's
  feature set's paths (no AVX-512), the same on both sides.
- `rep`-prefixed string instructions count once per iteration under valgrind, once per instruction
  on hardware; memset and memcpy of large blocks weigh more here.
- It is slow: 24 to 95 times the program's own CPU time, and valgrind runs a program's threads one
  at a time. Measured here (user CPU, one run): engine or/count 0.58 s natively, 53.8 s under
  callgrind (93 times); or/top10 1.8 s and about 100 s (55 times); phrase/count 48.6 s and about
  27 min (about 33 times, with other jobs on the machine); the 250k build 48 s and 25 min (31
  times); bench_v2 243 s and 97 min (24 times). With 4 vCPUs, `DET_JOBS=4` runs 4 at once.

Checks: `seed_check` prints a different order on each plain run and one order under
`LD_PRELOAD=fixseed.so` (also under valgrind and with detalloc). `DET_COUNTER=perf measure /bin/true`
fails here with ENOENT (no PMU), as expected; the perf path is untested on hardware.

## The corpus and query files

Not in git. Regenerate with (about 5 minutes and 810 MB of downloads):

```sh
mkdir -p data/wiki && cd data/wiki
for f in enwiki-20261201-pages-articles17.xml-p20570393p22070392.bz2 \
         enwiki-20261201-pages-articles17.xml-p22070393p23570392.bz2; do
  curl -sSfO https://dumps.wikimedia.org/enwiki/20261201/$f
done
cd ..
python3 -I bench/det/wiki-corpus.py gate wiki/*.bz2              # gate/corpus.txt, gate/titles.txt
python3 -I bench/det/gate-queries.py gate/corpus.txt gate/titles.txt 250000 300 gate 20
```

(`bench/det/` is the repository's; paths otherwise relative.)

- **Corpus:** 283,822 articles (main namespace, not redirects) from two parts of the
  enwiki-20261201 dump (page ids 20,570,393 to 23,570,392), one per line in dump order, title words
  first, lowercased, every run of characters outside `[0-9a-z]` one space (as `scripts/gate-corpus.py`
  normalizes). Markup stripped with regular expressions (templates, tables, references, tags, file
  and category links). The first 250,000 lines are 599 MB, **2,111 bytes a line on average: 1.45 times
  the laptop's 1,458** (365 MB); these are whole articles, and later page ids than a uniform sample's.
  Extraction took 187 s.
- **Engine query files:** 300 texts, written three times as `q-or.tsv`, `q-and.tsv`, `q-phrase.tsv`
  (`or<TAB>walter medhurst`, ...), and an empty `q-empty.tsv`. Two thirds are article titles of 2 or 3
  words, one third 2 or 3 consecutive words of an article's body, all from the first 250,000 lines,
  fixed seed. The laptop's are ParadeDB's 302 query texts (302 or, 302 and, 604 phrase).
- **bench_v2's query file:** `q-v2.tsv`, 20 `or` texts of consecutive body words, 2, 3, 4, 5 and 8 words
  long (four of each). bench_v2 needs texts of up to 8 words (`qs-atleast/3-of-8`) and panics when a
  workload gets none (`examples/bench_v2.rs:246`, an index into an empty list): with only 2- and
  3-word texts it did. 20 rather than 300 texts because of callgrind's cost (below).

## A/A: the same binary on both sides

`piece-es-a`'s release `bench` against itself, through `ab.py` as the laptop's gate runs it: 6
pairs, `REPS=60`, the empty-query open subtracted, the 250k segment built by `wave3`'s `bench`
(`DET_JOBS=4`). Spread is (max − min) / median over a side's 6 runs.

| Workload | Median A | Median B | B/A | Spread A / B |
|---|---|---|---|---|
| or/top10 | 15,427,255,492 | 15,427,255,132 | 1.00000 | 0.000007% / 0.000003% |
| or/count | 6,003,608,093 | 6,003,608,023 | 1.00000 | 0.000019% / 0.000020% |
| and/top10 | 7,354,244,772 | 7,354,244,283 | 1.00000 | 0.000015% / 0.000019% |
| and/count | 3,870,785,564 | 3,870,785,515 | 1.00000 | 0.000031% / 0.000029% |
| phrase/top10 | 19,314,910,018 | 19,314,909,435 | 1.00000 | 0.000008% / 0.000006% |
| phrase/count | 365,065,896,048 | 365,065,896,151 | 1.00000 | 0.0000004% / 0.0000004% |
| build 250k (2 pairs) | 223,485,754,548 | 223,485,753,703 | 1.00000 | 0.000001% / 0.000000% |

The laptop's hardware counter varies about ±0.1% run to run; callgrind varies by a few hundred
to about a thousand instructions in billions, three to four orders of magnitude less. I did not
trace what still varies.

## A/B: `wave3` (fd58fc6) against `piece-es-a` (b1ffea2)

Both sides built here by rustc 1.100.0 (0ef1bc386), release, from the same path (one worktree,
checked out at each revision in turn; `bench` and `bench_v2` copied aside). `bench_v2` at both
revisions has this branch's `examples/bench_v2.rs` (its Linux counter); `examples/` is otherwise
the same at both. The engine's code is the same at b1ffea2 as at e110a67 (`git diff e110a67
b1ffea2` touches only `pg/` and the ledger), so the laptop's comparison is its gate `u2` (e110a67
against fd58fc6), from the ledger.

The commands, from the repository's root, with `fd58/` and `head/` holding each side's binaries,
`seg` the 250k segment built by `fd58/bench build corpus.txt 250000 seg`, and the query files from
"The corpus and query files" above:

```sh
sh bench/det/build.sh
export DET_JOBS=4 DET_WARMUP=0
# engine, one workload (k in or, and, phrase; m in top10, count); 6 pairs, phrase/count 2
python3 bench/det/ab.py 6 \
  'REPS=60 MODE=top10 WARM=0 fd58/bench run seg q-or.tsv /dev/null' \
  'REPS=60 MODE=top10 WARM=0 head/bench run seg q-or.tsv /dev/null' \
  'MODE=top10 WARM=0 fd58/bench run seg q-empty.tsv /dev/null' \
  'MODE=top10 WARM=0 head/bench run seg q-empty.tsv /dev/null'
# under detalloc: the same, each command starting with
#   LD_PRELOAD=$PWD/target/det/fixseed.so:$PWD/target/det/detalloc.so
# the build, 2 pairs
python3 bench/det/ab.py 2 'fd58/bench build corpus.txt 250000 /dev/null' \
  'head/bench build corpus.txt 250000 /dev/null'
# bench_v2, one run a side
DET_JOBS=2 python3 bench/det/v2ab.py 1 'fd58/bench_v2 corpus.txt 100000 q-v2.tsv' \
  'head/bench_v2 corpus.txt 100000 q-v2.tsv' --out runs
```

### Engine, fixseed

6 pairs (phrase/count: 2, one of its runs takes about 25 minutes here), `REPS=60`, the open
subtracted, `DET_WARMUP=0`.

| Workload | Here: B/A | Spread A / B | Laptop `u2` | Here − laptop |
|---|---|---|---|---|
| or/top10 | **1.0093** | 0.000010% / 0.000014% | 0.9817 | +0.0276 |
| or/count | 1.0002 | 0.000035% / 0.000008% | 0.9998 | +0.0004 |
| and/top10 | 1.0014 | 0.000014% / 0.000022% | 1.0005 | +0.0009 |
| and/count | 1.0007 | 0.000019% / 0.000026% | 1.0021 | −0.0014 |
| phrase/top10 | 1.0007 | 0.000007% / 0.000004% | 1.0010 | −0.0003 |
| phrase/count | 1.0004 | 0.0000000% / 0.0000000% | 1.0037 | −0.0033 |
| build 250k (2 pairs) | 1.0000 (223,485,754,566 against 223,485,754,372) | 0.000001% / 0.000001% | 1.0002 | −0.0002 |

The build counts the same at both revisions to within 200 instructions in 223 billion: between
them only `src/lib.rs` and `src/scan.rs` changed (the search side), and the build's path compiles
to the same instructions (the binaries differ; both are rustc 0ef1bc386's).

Here or/top10 fails the 1.005 gate; on the laptop the same code passes it by 1.8%. Where the
+0.93% comes from (one callgrind run a side with `REPS=1`, `callgrind_annotate`, self cost):
`Lanes::any_reaching` (`src/scan.rs`, `#[inline]` at both revisions) is inlined at fd58fc6 and an
out-of-line call at b1ffea2, +1.80M instructions for the 300 queries; `Scan::ranked_block` (where
its caller, `ranked_or_block`, is counted) +0.86M; the sum, +2.74M on 388M, is the run's whole
difference. That is an inlining choice of LLVM's for
x86-64 in a caller that changed (b1ffea2 compiles the scan twice, on a const counting flag),
and the laptop's ledger records the same workload swinging on inlining before (`add_bounds`:
1.0124 against 0.9816). So on this workload the gate measures the target's code generation more
than the change, and x86-64's verdict is not aarch64's.

### Engine, fixseed plus detalloc

The same runs with `LD_PRELOAD=fixseed.so:detalloc.so` (the laptop's `u2` ran its engine half
under fixseed only).

| Workload | B/A, detalloc | Spread A / B | B/A, fixseed (above) |
|---|---|---|---|
| or/top10 | **1.0105** | 0.000007% / 0.000003% | 1.0093 |
| or/count | 1.0002 | 0.000017% / 0.000012% | 1.0002 |
| and/top10 | 1.0014 | 0.000010% / 0.000013% | 1.0014 |
| and/count | 1.0007 | 0.000045% / 0.000035% | 1.0007 |
| phrase/top10 | 1.0007 | 0.000004% / 0.000005% | 1.0007 |
| phrase/count (2 pairs) | 1.0004 | 0.0000000% / 0.0000000% | 1.0004 |

The allocator moves or/top10 by 0.12 points and nothing else past the fourth decimal: the
difference from the laptop is in the engine's code, not in malloc.

### bench_v2

`bench_v2 corpus.txt 100000 q-v2.tsv`, whole runs, per-workload counts read in process (a callgrind
dump per reading), through `v2ab.py`: **one run a side** under fixseed and one under fixseed plus
detalloc, the four at once. One run took 97 minutes (fixseed) and 103 minutes (detalloc) here,
against 243 s of CPU natively (about 24 times). With one run a side, `v2ab.py`'s spread column is
0 by construction; that the counts repeat rests on the engine's A/A above and on an earlier check
here (bench_v2 run twice: a workload's count the same, or 18 apart in 14.3 million).

| | fixseed | fixseed plus detalloc |
|---|---|---|
| Workloads | 109 | 109 |
| B/A median | 1.0002 | 1.0003 |
| B/A range | 0.9407 to 1.0270 | 0.9399 to 1.0273 |
| Over 1.005 | **21** | **20** |
| Laptop `u2`, over 1.005 | 7 (fixseed N=3) | none but 3 that its isolated runs clear |

What is over 1.005 here is nearly all one kind: **19 of the 50 top10 workloads**, most at 1.02 to
1.027 (two-field, filtered, one-field/or-of-leaves, qs-const, qs-cmp/or4, covered/int<100,
covered/ts-range, covered/price<100.00, tin/matches), the rest at 1.005 to 1.017. Other top10
workloads gain (tin's proximity workloads 0.99, tin/fuzzy2~ 0.96, tin/phrase-prefix 0.94,
covered/order-by-ts 0.97). Of the 59 count and aggregate workloads, 2 are over under fixseed
(qs-boost/(w0-w1)^-0.5/count 1.0102, covered/two-keys/agg 1.0081) and 1 under detalloc; 54 are
within 0.001 of 1. The laptop's detalloc run had every workload at 1.0038 or less but 3 that are
noise of its run. So bench_v2 says what the engine's or/top10 says: on x86-64 much of the ranked
(top10) path costs 0.5% to 2.7% more at b1ffea2 than at fd58fc6, and on aarch64 it does not.
The same two functions hold it: in a callgrind profile of `ONLY=one-field/or-of-leaves` (bench_v2
runs a warm-up pass and the counted pass of top10), `Lanes::any_reaching` is +469,792 at b1ffea2
(an out-of-line call; none at fd58fc6) and `Scan::ranked_block` +280,864. Half their sum, one
pass, is 375,328: 97% of the workload's +385,035 in the gate.

The allocator: under fixseed alone covered/two-keys/agg reads 1.0081 and under detalloc 1.0001,
the pattern the laptop's ledger has for the same workload at 818269d (fixseed 1.0189, detalloc
1.0001; its "D6 watch list"). The laptop's other fixseed-only items read near 1
here under fixseed: covered/during-overlaps/count (1.0774 there) 1.0000, covered/keyword-in/count
(1.0082) 0.9994, qs-cmp/w0/count (1.0158) 1.0006. glibc's malloc does not repeat what macOS's
libmalloc did with them. covered/during-overlaps/top10 (1.0598 there) reads 1.0072 here under
fixseed and 1.0074 under detalloc: here that is the ranked path's cost, not the allocator.

<details><summary>Every bench_v2 workload (instructions, one run a side)</summary>

| Workload | A (fd58fc6) | B (b1ffea2) | B/A fixseed | B/A detalloc | Laptop `u2` (fixseed N=3 / detalloc) |
|---|---|---|---|---|---|
| two-field/order-field/top10 | 17,108,548 | 17,486,268 | **1.0221** | **1.0223** |  |
| two-field/order-field/count | 6,490,783 | 6,492,387 | 1.0002 | 1.0003 |  |
| two-field/other-field/top10 | 17,261,933 | 17,657,059 | **1.0229** | **1.0228** |  |
| two-field/other-field/count | 6,434,208 | 6,434,158 | 1.0000 | 1.0003 |  |
| two-field/both/top10 | 34,943,945 | 35,885,739 | **1.0270** | **1.0273** |  |
| two-field/both/count | 11,547,347 | 11,549,628 | 1.0002 | 1.0001 |  |
| covered/price<100.00/top10 | 39,101,817 | 39,896,161 | **1.0203** | **1.0204** |  |
| covered/price<100.00/count | 373,889,418 | 373,893,508 | 1.0000 | 1.0000 |  |
| covered/price-in/top10 | 2,422,364,115 | 2,422,913,327 | 1.0002 | 1.0002 |  |
| covered/price-in/count | 2,402,546,340 | 2,402,549,957 | 1.0000 | 1.0000 |  |
| sparse-field/top10 | 7,037,743 | 7,088,330 | **1.0072** | **1.0074** |  |
| sparse-field/count | 4,848,566 | 4,851,074 | 1.0005 | 1.0003 |  |
| filtered/leaf-and-int<100/top10 | 33,729,898 | 34,524,490 | **1.0236** | **1.0240** |  |
| filtered/leaf-and-int<100/count | 71,671,837 | 71,674,559 | 1.0000 | 1.0000 |  |
| filtered/leaf-and-int<1000/top10 | 17,111,654 | 17,488,426 | **1.0220** | **1.0223** |  |
| filtered/leaf-and-int<1000/count | 6,496,905 | 6,497,001 | 1.0000 | 1.0003 |  |
| one-field/or-of-leaves/top10 | 17,103,572 | 17,488,607 | **1.0225** | **1.0223** |  |
| one-field/or-of-leaves/count | 6,495,259 | 6,494,349 | 0.9999 | 1.0003 |  |
| one-field/and-leaf/top10 | 3,630,925 | 3,634,897 | 1.0011 | 1.0009 |  |
| one-field/and-leaf/count | 5,150,416 | 5,154,201 | 1.0007 | 1.0003 |  |
| one-field/and-of-leaves/top10 | 3,631,079 | 3,632,571 | 1.0004 | 1.0009 |  |
| one-field/and-of-leaves/count | 5,151,991 | 5,151,966 | 1.0000 | 1.0003 |  |
| tin/phrase2/top10 | 13,909,981 | 13,920,081 | 1.0007 | 1.0007 |  |
| tin/phrase2/count | 101,674,507 | 101,841,650 | 1.0016 | 1.0016 |  |
| tin/phrase3/top10 | 21,038,074 | 21,043,387 | 1.0003 | 1.0004 |  |
| tin/phrase3/count | 79,523,414 | 79,613,356 | 1.0011 | 1.0011 |  |
| tin/slop2/top10 | 51,826,501 | 51,533,412 | 0.9943 | 0.9941 |  |
| tin/slop2/count | 330,802,293 | 330,917,995 | 1.0003 | 1.0004 |  |
| tin/near5/top10 | 60,100,377 | 59,819,000 | 0.9953 | 0.9951 |  |
| tin/near5/count | 429,891,539 | 430,014,823 | 1.0003 | 1.0003 |  |
| tin/then0-then3/top10 | 79,575,737 | 79,068,390 | 0.9936 | 0.9934 |  |
| tin/then0-then3/count | 325,271,792 | 325,318,275 | 1.0001 | 1.0002 |  |
| tin/near10-in-first100/top10 | 66,846,522 | 66,569,379 | 0.9959 | 0.9956 |  |
| tin/near10-in-first100/count | 434,497,464 | 434,592,070 | 1.0002 | 1.0002 |  |
| tin/enclosed-by-near20/top10 | 81,870,466 | 81,350,285 | 0.9936 | 0.9934 |  |
| tin/enclosed-by-near20/count | 403,724,116 | 403,785,430 | 1.0002 | 1.0001 |  |
| tin/phrase-prefix/top10 | 1,195,837,369 | 1,124,887,791 | 0.9407 | 0.9399 | 0.7954 / — |
| tin/phrase-prefix/count | 1,592,852,244 | 1,592,975,182 | 1.0001 | 1.0000 |  |
| tin/prefix4/top10 | 11,429,893 | 11,493,589 | **1.0056** | **1.0056** |  |
| tin/prefix4/count | 10,054,203 | 10,058,117 | 1.0004 | 1.0003 |  |
| tin/suffix3/top10 | 218,942,969 | 219,118,066 | 1.0008 | 1.0006 |  |
| tin/suffix3/count | 216,594,433 | 216,687,690 | 1.0004 | 1.0003 |  |
| tin/matches/top10 | 3,337,543 | 3,408,583 | **1.0213** | **1.0213** |  |
| tin/matches/count | 1,958,962 | 1,960,519 | 1.0008 | 1.0007 |  |
| tin/range/top10 | 22,341,860 | 22,426,789 | 1.0038 | 1.0039 |  |
| tin/range/count | 20,639,984 | 20,645,987 | 1.0003 | 1.0003 |  |
| tin/fuzzy2~/top10 | 95,071,911 | 91,188,488 | 0.9592 | 0.9588 |  |
| tin/fuzzy2~/count | 14,864,377 | 14,865,246 | 1.0001 | 1.0003 |  |
| tin/a*/top10 | 2,679,009,145 | 2,681,099,743 | 1.0008 | 1.0004 |  |
| tin/a*/count | 2,675,662,025 | 2,677,657,849 | 1.0007 | 1.0004 |  |
| tin/a*-and-b*/top10 | 89,598,378,248 | 89,686,035,185 | 1.0010 | 1.0010 |  |
| tin/a*-and-b*/count | 89,596,663,582 | 89,684,321,013 | 1.0010 | 1.0010 |  |
| tin/a*-near3-b*/top10 | 130,188,655,097 | 130,276,981,665 | 1.0007 | 1.0007 |  |
| tin/a*-near3-b*/count | 130,184,683,698 | 130,272,036,212 | 1.0007 | 1.0007 |  |
| tin/near5-chain-within30/top10 | 85,886,692 | 85,311,162 | 0.9933 | 0.9931 |  |
| tin/near5-chain-within30/count | 174,642,638 | 174,656,176 | 1.0001 | 1.0001 |  |
| tin/allof5-near10/top10 | 86,863,881 | 86,139,518 | 0.9917 | 0.9914 |  |
| tin/allof5-near10/count | 205,682,397 | 205,704,727 | 1.0001 | 1.0001 |  |
| tin/allof4-within20/top10 | 99,944,715 | 99,355,742 | 0.9941 | 0.9943 |  |
| tin/allof4-within20/count | 246,256,531 | 246,277,217 | 1.0001 | 1.0001 |  |
| tin/list5-near10-list3/top10 | 827,285,314 | 826,882,377 | 0.9995 | 0.9995 |  |
| tin/list5-near10-list3/count | 2,392,912,963 | 2,393,170,743 | 1.0001 | 1.0001 |  |
| qs-boost/w0^2-w1/top10 | 4,855,501 | 4,860,588 | 1.0010 | 1.0012 |  |
| qs-boost/w0^2-w1/count | 3,774,177 | 3,775,327 | 1.0003 | 1.0005 |  |
| qs-boost/(w0-w1)^-0.5/top10 | 43,169,669 | 42,630,182 | 0.9875 | 0.9875 |  |
| qs-boost/(w0-w1)^-0.5/count | 17,547,889 | 17,726,468 | **1.0102** | **1.0102** |  |
| qs-const/w0^=1/top10 | 3,590,176 | 3,669,774 | **1.0222** | **1.0223** |  |
| qs-const/w0^=1/count | 1,994,291 | 1,995,717 | 1.0007 | 1.0009 |  |
| qs-atleast/2-of-4/top10 | 41,887,614 | 41,506,820 | 0.9909 | 0.9907 |  |
| qs-atleast/2-of-4/count | 19,505,526 | 19,506,092 | 1.0000 | 1.0000 | — / 1.0538 (isolated 0.9967, 0.9950) |
| qs-atleast/3-of-8/top10 | 27,851,869 | 27,549,886 | 0.9892 | 0.9890 |  |
| qs-atleast/3-of-8/count | 10,799,442 | 10,800,902 | 1.0001 | 1.0000 | 1.0093 / 1.7777 (isolated 0.9938, 0.9912) |
| qs-atleast/2-of-3-near10/top10 | 408,295,926 | 407,827,533 | 0.9989 | 0.9988 |  |
| qs-atleast/2-of-3-near10/count | 1,283,484,043 | 1,283,642,769 | 1.0001 | 1.0001 |  |
| qs-cmp/w0-w1/top10 | 4,834,402 | 4,839,837 | 1.0011 | 1.0012 |  |
| qs-cmp/w0-w1/count | 3,771,811 | 3,773,873 | 1.0005 | 1.0005 |  |
| qs-cmp/w0/top10 | 8,289,150 | 8,331,658 | **1.0051** | **1.0051** |  |
| qs-cmp/w0/count | 143,387 | 143,477 | 1.0006 | 1.0015 | 1.0158 / 1.0003 |
| qs-cmp/or4/top10 | 10,933,775 | 11,170,336 | **1.0216** | **1.0213** |  |
| qs-cmp/or4/count | 3,871,052 | 3,871,362 | 1.0001 | 1.0003 |  |
| covered/build | 88,388,703,490 | 88,341,180,695 | 0.9995 | 1.0000 | 1.0095 / 1.0235 (isolated 0.9986, 1.0022) |
| covered/int<100/top10 | 36,798,392 | 37,691,980 | **1.0243** | **1.0244** |  |
| covered/int<100/count | 80,174,534 | 80,175,527 | 1.0000 | 1.0000 |  |
| covered/ts-range/top10 | 27,969,290 | 28,637,253 | **1.0239** | **1.0235** |  |
| covered/ts-range/count | 105,075,904 | 105,081,358 | 1.0001 | 1.0000 |  |
| covered/keyword-in/top10 | 61,529,243 | 62,547,028 | **1.0165** | **1.0158** | 1.0072 / 0.9984 |
| covered/keyword-in/count | 188,535,910 | 188,418,279 | 0.9994 | 0.9990 | 1.0082 / 0.9996 |
| covered/order-by-ts/top10 | 38,960,631 | 37,761,616 | 0.9692 | 0.9690 |  |
| covered/order-by-ts/count | 6,217,210 | 6,217,467 | 1.0000 | 1.0003 |  |
| covered/order-by-price/top10 | 60,909,427 | 59,933,724 | 0.9840 | 0.9840 |  |
| covered/order-by-price/count | 67,772,263 | 67,773,364 | 1.0000 | 1.0000 |  |
| covered/tag-any/top10 | 138,357,917 | 139,637,132 | **1.0092** | **1.0093** |  |
| covered/tag-any/count | 581,826,663 | 581,847,248 | 1.0000 | 1.0000 |  |
| covered/tags-overlap/top10 | 111,774,137 | 112,844,717 | **1.0096** | **1.0107** |  |
| covered/tags-overlap/count | 610,186,044 | 610,020,144 | 0.9997 | 1.0000 |  |
| covered/during-overlaps/top10 | 185,053,773 | 186,377,201 | **1.0072** | **1.0074** | 1.0598 / 0.9998 |
| covered/during-overlaps/count | 870,430,747 | 870,432,331 | 1.0000 | 1.0000 | 1.0774 / 1.0000 |
| covered/order-by-during/top10 | 907,150,111 | 896,267,515 | 0.9880 | 0.9875 |  |
| covered/order-by-during/count | 6,215,841 | 6,217,791 | 1.0003 | 1.0003 |  |
| covered/count/agg | 467,453,143 | 467,954,843 | 1.0011 | 1.0011 |  |
| covered/one-key-sum/agg | 2,828,877,395 | 2,829,571,044 | 1.0002 | 1.0002 |  |
| covered/group-keyword/agg | 1,570,182,797 | 1,570,800,553 | 1.0004 | 1.0003 |  |
| covered/two-keys/agg | 6,682,515,688 | 6,736,796,729 | **1.0081** | 1.0001 |  |
| covered/date-bin/agg | 1,970,737,733 | 1,971,001,000 | 1.0001 | 1.0003 |  |
| covered/count-distinct/agg | 4,414,294,129 | 4,414,740,248 | 1.0001 | 1.0001 |  |
| covered/percentile-cont/agg | 2,727,245,086 | 2,727,809,458 | 1.0002 | 1.0002 |  |
| covered/moments/agg | 2,917,731,434 | 2,918,233,203 | 1.0002 | 1.0002 |  |
| covered/facet-tags/agg | 2,322,002,414 | 2,322,489,794 | 1.0002 | 1.0002 |  |
| covered/facets-top10/top10 | 972,983,463 | 973,441,013 | 1.0005 | 1.0005 |  |

</details>

## Wall times

| Step | Wall time |
|---|---|
| Installs (rustup, cargo-pgrx, apt, Postgres 18 and 17) | 16 min (table above) |
| Corpus and query files (download and extraction) | about 5 min |
| Release `bench` and `bench_v2` at both revisions | 192 s (fd58fc6), 100 s (b1ffea2, incremental) |
| Engine suites | 3 min |
| pgrx pg18 and pg17: the failing compiles, then with the lint allowed | 283 + 221 s; 20.7 + 24.3 min |
| `check.sh` from its install step, both versions, twice | 4.1 + 3.4 + 6.4 + 6.1 min |
| A/A queries, 6 pairs (with warm-ups; each shared the machine with the suites for part of its time) | or/top10 731 s, or/count 477 s, and/top10 339 s, and/count 234 s, phrase/top10 564 s, phrase/count 6,766 s: 2.5 h |
| A/A build, 2 pairs | 1,494 s |
| A/B queries, fixseed (phrase/count 2 pairs) | 2,547 s |
| A/B build, 2 pairs | 1,373 s |
| A/B queries, fixseed plus detalloc (phrase/count 2 pairs) | 2,531 s |
| bench_v2, fixseed and fixseed plus detalloc, one run a side each, the four at once | 6,206 s (fixseed 5,822 s, detalloc 6,206 s) |

The engine half of the gate as run here (A/B only, fixseed, phrase/count at 2 pairs, the build at
2 pairs) took 65 minutes of wall time on 4 vCPUs; at the laptop's 6 pairs throughout it would be
about 2.8 hours (phrase/count and the build each three batches of four 25-minute runs).
