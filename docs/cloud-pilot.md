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

TBD

## The corpus and query files

TBD

## A/A: the same binary on both sides

TBD

## A/B: `wave3` (fd58fc6) against `piece-es-a` (b1ffea2)

TBD

## Wall times

TBD
