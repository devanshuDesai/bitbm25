# Deterministic instruction counts (macOS)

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
- `pidinstr.c`: `pidinstr <pid>` prints the instructions another process of the same user has retired
  so far (`proc_pid_rusage`), read between a backend's statements.
- `backend_ab.py`: an A/B pair of backends under running postmasters, for what `postgres --single`
  can't show (parallel query's planning, which needs `max_parallel_workers_per_gather` above 0 and
  `IsUnderPostmaster`). Each side's postmaster runs under `measure` with `fixseed` (its backends fork
  from it: no ASLR, the same seeds); each run is one psql connection, counted by `pidinstr` before
  and after a file's statements, less the median of an open file's runs:
  `backend_ab.py REPS 'A <pg-dir> <data-dir> <port> [postgres args]' 'B ...' <workload.sql> <open.sql>`.
- `statements.py`: two installed builds of the extension over one set of about 1,000 statements:
  whether they plan alike (`plans`), and what planning and running a few of them costs (`counts`),
  on Linux too, by callgrind. It makes and fills its own clusters (`statements_setup.sql`):
  `statements.py plans|counts <base-prefix> <head-prefix> <port> <workdir>`.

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
