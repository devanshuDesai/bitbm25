# Deterministic instruction counts (macOS and Linux)

The standard method for per-piece instruction-count gates: A/B pairs of whole processes, each with
fixed hash seeds and no ASLR, compared on instructions retired.

## Why

`/usr/bin/time -l` counts vary from process to process, even for identical binaries:

- **Hash seeds.** `std`'s `HashMap` seeds itself from the OS per process. A workload grouping
  50k keys landed in one of two modes about 1.3% apart (62.5G / 63.3G instructions), so medians of
  6 to 12 runs read anywhere from +0.2% to +1.2% for a change that was really +2.3%.
- **ASLR.** Addresses differ per process; it shifts allocator and layout work a little more.

With both fixed, the same group-by's spread fell to about ±0.1%.

## The tools

- `fixseed.c`: a dylib that interposes `getentropy`, `CCRandomGenerateBytes` and `arc4random_buf`
  with a constant byte (loaded through `DYLD_INSERT_LIBRARIES`), so every process gets the same
  seeds. A program reading the clock is still timing-dependent.
- `measure.c`: `measure <path> [args...]` spawns the program without ASLR and prints its
  `instructions retired` (from `proc_pid_rusage`, before the child is reaped) to stderr. It is
  not `/usr/bin/time`: a SIP-protected binary drops `DYLD_*` variables, so the interposer would never
  reach the child.
- `seed_check.rs`: prints a `HashMap`'s order, to check the interposer works.
- `detalloc.c`: a dylib that interposes `malloc`, `calloc`, `realloc`, `free`, `posix_memalign`,
  `aligned_alloc` and `malloc_size` with a size-class allocator (four classes per power of two,
  LIFO free lists, one mmapped arena; foreign pointers go to the real calls). libmalloc's own
  instruction count depends on the heap's layout: two builds of the same hot code differed by
  0.9% on `tin/slop2/top10` (1,200 allocations a query), and `MallocNanoZone=0` moved one
  binary's ratio to the base by 1.1%. Under `detalloc` those builds agree within 0.15%. Its
  run-to-run spread is wider (about ±0.4%: the arena's first touches are page faults), so take
  medians of pairs. Load it after `fixseed`: `DYLD_INSERT_LIBRARIES=fixseed.dylib:detalloc.dylib`.
- `ab.py`: runs an A/B pair through both.

## Use

```sh
sh bench/det/build.sh                                   # into target/det/
target/det/seed_check; target/det/seed_check            # two orders
DYLD_INSERT_LIBRARIES=$PWD/target/det/fixseed.dylib target/det/seed_check   # always one order

# 6 alternating pairs of A (old binary) and B (new); VAR=value words set the environment
python3 bench/det/ab.py 6 'ONLY=covered SEG=/x/v2.seg /x/old corpus.txt 250000 q.tsv' \
                          'ONLY=covered SEG=/x/v2.seg /x/new corpus.txt 250000 q.tsv'
```

A leading `STDIN=<path>` word gives the command that file as its standard input (popped like a
`VAR=value` word, not put in the environment): `'STDIN=w.sql /x/bin/postgres --single -D /x/data gate'`.

`ab.py REPS A B [OPEN_A OPEN_B]`: two more commands, doing only the setup (opening the index,
say), have their medians subtracted, so a ratio is the workload's own. Build A and B from their own
commits, copy each binary aside (`cargo` reuses `target/`), and give the commands absolute paths.

Each command runs once untimed first: the first run after its files were cold counted 15% more
in one test (the kernel's page-fault work is in the count). Read the medians' ratio; the per-pair
ratios show what noise is left (one seed is one hash layout, the same for A and B). Setup that maps
and faults in files still varies about ±1.5% (2G instructions opening a 250k-row index), so where a
gate subtracts a setup-only run, prefer more loops of the workload over more pairs.

## Linux

The same method with Linux's means (`build.sh` picks the platform; `ab.py` sets `LD_PRELOAD`
instead of `DYLD_INSERT_LIBRARIES`):

- `measure-linux.c`: `measure <path> [args...]` forks, sets `personality(ADDR_NO_RANDOMIZE)` in the
  child, and counts the child's user-space instructions (its threads and children included). The
  counter is a hardware one through `perf_event_open` (`PERF_COUNT_HW_INSTRUCTIONS`,
  `exclude_kernel`) where the machine has a PMU, else valgrind's callgrind (`valgrind
  --tool=callgrind`: every instruction the program executes, counted by valgrind's JIT, user space
  only). `DET_COUNTER=perf|callgrind` forces one. Cloud VMs mostly have no PMU (`dmesg`: "no PMU
  driver, software events only"; `perf stat -e instructions:u` says `<not supported>`), so there it
  is callgrind: deterministic, but 50 to 100 times slower than the program alone (CPU time: on a
  4-vCPU cloud VM, the engine gate's or/count run took 54 s under callgrind and 0.6 s without).
- `fixseed-linux.c` (`fixseed.so`): defines `getrandom`, `getentropy` and `arc4random*` to return a
  fixed byte. Rust's `std` looks `getrandom` up in libc (a weak symbol, so the preload wins).
- `detalloc-linux.c` (`detalloc.so`): `detalloc.c`'s allocator as glibc's `malloc` family (glibc
  lets a preloaded library replace it). Its lock yields instead of spinning: under valgrind one
  thread runs at a time, and a spinning waiter would count instructions until its slice ended.
  `DETALLOC_ARENA_GB` sizes the arena (default 32). Load it after fixseed:
  `LD_PRELOAD=$PWD/target/det/fixseed.so:$PWD/target/det/detalloc.so`.
- `examples/bench_v2.rs` reads its per-workload counts in process: `perf_event_open` on itself, or
  under `measure`'s callgrind, a callgrind dump (a client request) read back from the file whose
  name `measure` passes in `DET_CALLGRIND_OUT`, with collection off while it reads.
- `DET_JOBS=<n>` makes `ab.py` run up to n commands at once. Use it only with callgrind, whose
  counts do not depend on what else runs. `DET_WARMUP=0` skips `ab.py`'s warm-up runs, which
  callgrind does not need (it counts no page faults).

```sh
sh bench/det/build.sh
target/det/seed_check; LD_PRELOAD=$PWD/target/det/fixseed.so target/det/seed_check
DET_JOBS=4 python3 bench/det/ab.py 6 'REPS=2 MODE=top10 WARM=0 /x/old run seg q-or.tsv /dev/null' \
    'REPS=2 MODE=top10 WARM=0 /x/new run seg q-or.tsv /dev/null' \
    'MODE=top10 WARM=0 /x/old run seg q-empty.tsv /dev/null' 'MODE=top10 WARM=0 /x/new run seg q-empty.tsv /dev/null'
```

`wiki-corpus.py` and `gate-queries.py` make a stand-in for the gate's corpus and query files from a
Wikipedia dump (docs/cloud-pilot.md says which, and how to run them).
