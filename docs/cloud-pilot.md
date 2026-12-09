# Cloud pilot: suites and instruction-count gates in a cloud session

Can a Claude Code cloud session run (a) this project's test suites and (b) its instruction-count
gates (queries ≤ 1.005, builds ≤ 1.03 of the base)? This page records one session's attempt on
`piece-es-a` at b1ffea2, with `wave3` at fd58fc6 as the gate's base.

**Verdict:** TBD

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
2. **`pg/check.sh` is macOS-bound.** It exports `RUSTUP_HOME`, `CARGO_HOME` and `PERL5LIB` under
   `/Volumes/ExternalData/XDG/` unconditionally (only `PGRX_HOME` can be overridden). Run
   unchanged here through symlinks: `/Volumes/ExternalData/XDG/{rustup,cargo,perl5}` → `dev`'s.
   It also expects Postgres built with injection points and TAP, with the isolation tester and the
   `injection_points` module installed: a plain `cargo pgrx init` gives neither.
3. **No PMU** (above): the instruction gates count with valgrind's callgrind instead.

## Suites on `piece-es-a` (b1ffea2)

TBD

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
- It is slow: 15 to 30 times the program's own time (about 150 million instructions a second per
  core here, 4 at once on 4 vCPUs). The engine gate's or/top10 run (15.4G instructions) takes
  about 100 s alone.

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

TBD

## A/B: `wave3` (fd58fc6) against `piece-es-a` (b1ffea2)

TBD

## Wall times

TBD
