# Cloud pilot: suites and instruction-count gates in a cloud session

Can a Claude Code cloud session run (a) this project's test suites and (b) its instruction-count
gates (queries ≤ 1.005, builds ≤ 1.03 of the base)? This page records one session's attempt on
`piece-es-a` at b1ffea2, with `wave3` at fd58fc6 as the gate's base.

## Verdict

**(a) Suites: yes.** Every suite ran here: the engine's, pgrx's on pg18 and pg17, the isolation
specs and the TAP tests, in about 1.5 hours of wall time after about 25 minutes of installs. It took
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
   1.0093 here (fails) and 0.9817 on the laptop (passes)**. The difference is one inlining decision
   of LLVM's for x86-64 (below). So a cloud x86-64 gate is a gate of x86-64 code: it can fail
   where the laptop passes, and the reverse.
2. **It is slow.** Callgrind runs 30 to 95 times slower than the program. The engine A/B gate took
   65 minutes on 4 vCPUs with phrase/count and the build at 2 pairs (about 2.8 hours at 6 pairs);
   bench_v2 V2VERDICT.
3. **The corpus differs.** Wikipedia articles here (1.45 times longer lines) and queries drawn
   from them, against the laptop's corpus and ParadeDB's queries. I could not separate its effect
   from the instruction set's, except for or/top10, whose difference is in the code generated.

What it would take to run the laptop's gates in the cloud:

- **An aarch64 Linux machine**, to count the same instruction set. Callgrind works there too, so a
  machine without a PMU still gives exact counts; Linux and macOS code generation for aarch64 still
  differ (target CPU, calling conventions), so its ratios would need a check against the laptop's.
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
- It is slow: 30 to 95 times the program's own CPU time, and valgrind runs a program's threads one
  at a time. Measured here (user CPU, one run): engine or/count 0.58 s natively, 53.8 s under
  callgrind (93 times); or/top10 1.8 s and about 100 s (55 times); phrase/count 48.6 s and about
  27 min (about 33 times, with other jobs on the machine); the 250k build 48 s and 25 min (31
  times). With 4 vCPUs, `DET_JOBS=4` runs 4 at once.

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
to about a thousand instructions in billions, three to four orders of magnitude less. (What still
varies is small: the environment's and the stack's layout, not the code path.)

## A/B: `wave3` (fd58fc6) against `piece-es-a` (b1ffea2)

Both sides built here by rustc 1.100.0 (0ef1bc386), release, from the same path (one worktree,
checked out at each revision in turn; `bench` and `bench_v2` copied aside). The engine's code is the same at b1ffea2 as at e110a67 (`git diff e110a67 b1ffea2` touches
only `pg/` and the ledger), so the laptop's comparison is its gate `u2` (e110a67 against fd58fc6),
from the ledger.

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
out-of-line call at b1ffea2, +1.80M instructions for the 300 queries; `Scan::ranked_block` +0.86M;
the sum, +2.74M on 388M, is the run's whole difference. That is an inlining choice of LLVM's for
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

ABV2

## Wall times

| Step | Wall time |
|---|---|
| Installs (rustup, cargo-pgrx, apt, Postgres 18 and 17) | about 18 min (table above) |
| Corpus and query files (download and extraction) | about 5 min |
| Release `bench` and `bench_v2` at both revisions | 192 s (fd58fc6), 100 s (b1ffea2, incremental) |
| Engine suites | 3 min |
| pgrx pg18 and pg17 (lint allowed) | 20.7 + 24.3 min |
| `check.sh` from its install step, both versions, twice | 4.1 + 3.4 + 6.4 + 6.1 min |
| A/A queries, 6 pairs (with warm-ups; the first five shared the machine with the suites) | or/top10 731 s, or/count 477 s, and/top10 339 s, and/count 234 s, phrase/top10 564 s, phrase/count 6,766 s: 2.5 h |
| A/A build, 2 pairs | 1,494 s |
| A/B queries, fixseed (phrase/count 2 pairs) | 2,547 s |
| A/B build, 2 pairs | 1,373 s |
| A/B queries, fixseed plus detalloc (phrase/count 2 pairs) | 2,531 s |
| bench_v2, fixseed and fixseed plus detalloc, one run a side each, the four at once | V2TIME |

The engine half of the gate as run here (A/B only, fixseed, phrase/count at 2 pairs, the build at
2 pairs) took 65 minutes of wall time on 4 vCPUs; at the laptop's 6 pairs throughout it would be
about 2.8 hours (phrase/count and the build each three batches of four 25-minute runs).
