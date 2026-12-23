# Fix round 7's timed A/Bs on Linux x86

None of round 7's timed A/Bs ran on the Mac: no quiet window opened on 12-22. They compare the round's code head **a893e4c** against **98eb1cb**. The six stages are those round 6 used, and they run in the Fedora container from the public branch `piece-fixes`. Lindera is left out because its build downloads dictionaries.

Everything this page refers to is in `.superpowers/sdd/fixes/` (written `$X` below):

- `fr7-tools/linux/`: the Linux copies and the driver.
- `fr7-tools/fr7-ab-engine-cases.txt`: the round's engine cases.
- Round 6's setups and cases: `fr3-ab-highlight-*`, `fr6-ab-i12-*`, `fr6-ab-cjk-*`.

## Stages

| stage | harness | workload | round 7 code it reaches |
|---|---|---|---|
| `pg` | `linux/pg_ab.sh` | `$X/fr3-ab-highlight-setup.sql`, `-cases.txt` (31 statements) | the highlight bound (C2's charges), the field highlighter's short slots (New), the docs-only M6 |
| `i12` | `linux/pg_ab.sh` | `$X/fr6-ab-i12-setup.sql`, `-cases.txt` (4) | I1 (an array's slices and slots checked first), I2 (`Holds::marked`, the df charge) |
| `cjkpg` | `linux/pg_ab.sh`, features `icu,jieba,chinese-convert` | `linux/cjk-setup.sql`, `linux/cjk-cases.txt` (4: t2s and s2twp highlights, snippets) | M2 (whole pieces, the one-thread pool), C2's OpenCC charge |
| `eng` | `linux/analysis_ab.sh`, same features | `$X/fr7-tools/fr7-ab-engine-cases.txt` (9) | OpenCC, Jieba in both modes, ngram, edge_ngram (C2, M2) |
| `cjkeng` | `linux/analysis_ab.sh`, same features | `linux/cjk-engine-cases.txt` (3) | OpenCC analysis and highlight (M2, C2) |
| `ana` | `linux/analysis_ab.sh`, no features | the harness's default 12 cases and `highlight\|standard\|zz\|dense` | the default analyzers and highlights (C2's bound, New) |

**Both sides must be measured by the same version of the harness.** Since fix round 8 the Postgres stages reach their servers through a Unix socket in a private directory, with `listen_addresses = ''`. Before it they used TCP on localhost, with `trust` authentication. The change can shift a statement's instructions a little. One run always measures both of its sides with one harness, so its percentages stand. Don't compare a run made before the change with one made after it.

The bar is no regression on the cases that the changed code reaches. Each median line gives `head vs base` as a signed percentage, and results must be `equal`: the harness fails a run whose outputs differ. Compare head and base only within one machine and one counter. x86 counts are not ARM counts, and callgrind's are not perf's.

## What the container lacks, and what to do

1. **A release Postgres 18.** The container's 17.12 and 18.7 carry CI's flags. Build 18.7 without asserts as a non-root user (initdb refuses root), then hand it to pgrx:

   ```sh
   ./configure --prefix=$HOME/pg18rel --without-icu CFLAGS=-O2 && make -j12 && make install
   cargo pgrx init --pg18 $HOME/pg18rel/bin/pg_config
   ```

   Every Postgres stage needs `extension_control_path`, which arrived in 18.

2. **Instruction counters.** The harnesses on the Mac read macOS's `proc_pid_rusage`. The Linux copies count in two ways:
   - The Postgres stages run `perf stat -e instructions:u -p <backend>` from `before` to `after`.
   - The engine stages open their own `perf_event_open` counter.

   `perf`'s output and pid files are in the run's own directory (`AB_PERF_DIR`, set by `linux/pg_ab.sh`).

   Both need `perf` (`dnf install perf`) and `perf_event_open` allowed. Run the container with `--cap-add=PERFMON`, or with a seccomp profile that allows the call, on a host with `kernel.perf_event_paranoid` <= 2. Check with `perf stat -e instructions:u true`.

   If the engine stages can't have perf, set `AB_COUNTER=callgrind` (`dnf install valgrind`). Each case then runs under `valgrind --tool=callgrind --collect-atstart=no --toggle-collect=ab_phase`, which counts only the three counted passes. Callgrind counts are deterministic, so `ROUNDS` defaults to 2 there. The Postgres stages have no callgrind route, because a backend under valgrind is not this harness's measurement.

   Under `AB_COUNTER=callgrind` nothing opens a perf counter, so the engine stages need neither `perf` nor the capability. `fr8-tools/fr8-callgrind-check.sh` checks that route on a Mac with a stand-in valgrind: each phase takes callgrind's count, and a run whose valgrind fails or writes no summary is refused.

   The engine stages don't reach a field highlighter or a call site's caches, which fix round 8 changed. Without perf, count those with `sh fr8-tools/fr8-titles-linux.sh 4c01169 HEAD WORKDIR`: short titles through a snippet and a highlight, two commits, under callgrind. A snippet's df table, its HTML check and the exact reservations are in the extension alone, so only the Postgres stages reach them.

3. **Registry sources for the corpora.** The analysis corpora come from rust-stemmers 1.2.0's `test_data`, and the CJK corpora from ferrous-opencc 0.4.0's `benches/data/zuozhuan.txt`. Neither is in the engine's lock, so fetch them once:

   ```sh
   cargo new --vcs none /tmp/fetch && cd /tmp/fetch
   cargo add rust-stemmers@=1.2.0 ferrous-opencc@=0.4.0 && cargo fetch
   ```

   `linux/corpora.py` (fr6-corpora.py without jalong and kolong) prints each corpus's sha256 prefix. The Mac's are: zh `deb7fa5ce372cf67`, zhlong `c2080cd5486f1635`, fr `96793bcbd610e890`, vi `964a7d461a2a5444`, vinfd `b19f8bdfc5fe7515`.

4. **Offline builds.** Each side builds `--offline` against its commit's `Cargo.lock`. The analysis harness also refuses a side that resolves any package its lock doesn't pin. Fetch both commits' packages first:

   ```sh
   for c in a893e4c 98eb1cb; do
     git worktree add /tmp/ab-$c $c
     (cd /tmp/ab-$c && cargo fetch && cd pg && cargo fetch)
   done
   ```

5. **BSD and macOS commands.** `make-linux.py` writes the copies from the repo's harnesses. Every edit must apply exactly once, or it writes nothing. The copies pass `sh -n` and `dash -n`, and they differ from the originals only here:

   | on the Mac | in the Linux copies |
   |---|---|
   | `sysctl -n vm.loadavg` (fr7-ab-clean.sh's quiet gate) | `/proc/loadavg`, field 2 (the 5-minute load) under 4 |
   | `/usr/bin/lockf` on the shared build lock | none: `BUILD_LOCK` unset; `BENCH_LOCK` is a directory under `AB_ROOT` (mkdir, as before) |
   | `sed -i ''` (pg_ab's control file) | `sed ... >file.new && mv` |
   | `stat -f '%Sm'` (build log lines) | `date -r FILE` |
   | `proc_pid_rusage` (main.rs, instructions.py) | `perf_event_open` / `perf stat`, or callgrind |
   | `HERE` from the script's folder; `/Volumes/...` in fr6-env.sh | `AB_HARNESS`, `AB_MAIN`, `AB_INSTRUCTIONS`, `AB_VOC`, `AB_REGISTRY`, `AB_FEATURES`, `AB_PGRX_FEATURES`, set by the driver |

   The copies' `.so` lookup was already portable.

## Commands

From a checkout of `piece-fixes` at or after the ledger commit that adds this page:

```sh
cd <checkout>
L=.superpowers/sdd/fixes/fr7-tools/linux
python3 $L/make-linux.py "$PWD" $L        # rewrite the copies from this checkout's harnesses
export PG_CONFIG=$HOME/pg18rel/bin/pg_config AB_ROOT=$HOME/fr7-ab
sh $L/fr7-ab-linux.sh pg i12 cjkpg eng cjkeng ana
# engine stages without perf:
AB_COUNTER=callgrind sh $L/fr7-ab-linux.sh eng cjkeng ana
```

Each stage waits for a 5-minute load under 4. The logs are `$AB_ROOT/logs/ab-fr7-linux-<stage>-98eb1cb-*.log`, and the driver ends by printing every `# median` line. `HEAD`, `BASE`, `ROUNDS` and `AB_PORT` (default 29776, plus 29777) override the defaults.

What was checked here:
- The copies pass `sh -n` and `dash -n`, and the Python files compile.
- `linux/analysis_main.rs` type-checks in a bench crate against the head with these features (`fr7-tools/fr7-check-linux-main.sh`, logs/fr7-check-linux-main*.log).
- Nothing here ran on Linux.

## The Mac commands, for reference

```sh
sh fr7-tools/fr7-ab-clean.sh a893e4c 1 pg:98eb1cb i12:98eb1cb cjkpg:98eb1cb eng:98eb1cb cjkeng:98eb1cb ana:98eb1cb
```

This waits for a 5-minute load under 4. It was stopped on 12-22 after waiting from 21:51 to 22:50.
