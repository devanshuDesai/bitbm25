# x86-64 instruction counts for the SSE `Lanes`

This page records the count that `docs/x86-lanes.md` asks for in "The count a cloud x86-64 session
still owes". Callgrind counted three revisions on x86-64 Linux:

- **fd58fc6** (`wave3`): the base before wave 4.
- **7262d7e** (`wave4` with Part A): the revision where x86-64 regressed.
- **1923fd7** (the head of `piece-x86-lanes`, "the head" below): the SSE `Lanes`. Its engine code
  is as at 1d18e96. 1923fd7 adds only `docs/x86-lanes.md`.

A ratio is the later revision's count over the earlier one's. The thresholds are those of the
laptop's gate: queries ≤ 1.005, builds ≤ 1.03.

## Result

**The SSE `Lanes` undoes the x86-64 regression that the scalar `Lanes` caused.** Where the ranked
path calls `Lanes`, the head now counts fewer instructions than fd58fc6, not more.

- **Engine or/top10:** 7262d7e / fd58fc6 is **1.0092** (over). The head / fd58fc6 is **0.8641**, and
  the head / 7262d7e is **0.8563**. The model in `docs/x86-lanes.md` estimated −8.0% and −9.4%. The
  count gives −13.6% and −14.4%.
- **The other five engine queries:** the head / fd58fc6 is 1.0002 to 1.0011, the same as 7262d7e /
  fd58fc6. The head / 7262d7e is 1.0000 on each. **The build** is 1.0000 in all three pairs.
- **bench_v2, the head / fd58fc6: 3 of the 50 top10 rows are over 1.005:** tin/prefix4 (1.0059),
  tin/matches (1.0212) and qs-const/w0^=1 (1.0222). The fix does not change them: the head / 7262d7e
  is 1.0003, 0.9999 and 1.0001. The profiles below put 96% of each difference in
  `bitbm25::scan::run_in::<false>`, Part A's scan. These rows do not run `Lanes`.
- **The 16 other top10 rows that were over at Part A** (the pilot's 19 less those 3) are now
  0.7523 to 0.9732 of fd58fc6. Against 7262d7e, no top10 row is over 1.005 (the largest is 1.0014,
  covered/order-by-price and covered/order-by-during).
- **Two rows that are not top10 are over 1.005 against fd58fc6:** qs-boost/(w0-w1)^-0.5/count
  (1.0102; the head / 7262d7e is 1.0000), whose difference is in Part A's
  `bitbm25::scan::emit::<false>`, and covered/two-keys/agg (1.0177; the head / 7262d7e is
  **1.0095**).
  covered/two-keys/agg depends on the allocator, as the pilot found. Run alone (`ONLY=two-keys`), it
  is 1.0001 against fd58fc6 and 1.0000 against 7262d7e with `detalloc`, and 1.0001 against fd58fc6
  with `fixseed` only. In the gate's whole run, 98.8% of its difference is in glibc's `malloc.c`,
  for the same allocator calls on both sides.
- **covered/build** (bench_v2's build) is 0.9995 against fd58fc6 and 1.0000 against 7262d7e.

So against fd58fc6 the x86-64 column still has 3 top10 rows and 2 other rows over 1.005. The SSE
`Lanes` did not cause them. Four of them were over at 7262d7e too, and the fix leaves them as they
were (the head / 7262d7e is 0.9999 to 1.0003). The fifth, covered/two-keys/agg, is over against
7262d7e too, but its difference is in glibc's allocator, and run alone the row does not move.

## The machine and the tools

| | |
|---|---|
| Machine | A cloud VM, 4 vCPUs (`nproc` 4), 15.7 GB RAM, no swap, Ubuntu 24.04.5 LTS, Linux 6.18.44, x86-64 |
| CPU | Intel Xeon @ 2.10 GHz, family 6 model 207, until a container restart at about 00:30 local time; then Intel Xeon @ 2.30 GHz, family 6 model 173. "Notes on the run" says which results came from which host. |
| Counter | valgrind 3.22.0, `--tool=callgrind`, through `bench/det`'s Linux `measure` (`cloud-pilot`). The VM has no PMU: the kernel says "no PMU driver, software events only", and `DET_COUNTER=perf measure /bin/true` fails with ENOENT. So `measure` uses callgrind. |
| Rust | rustc 1.100.0 (0ef1bc386 2026-11-09), cargo 1.100.0 (3acc79c0c 2026-11-05): the pilot's and the laptop's. The machine's default rustc is 1.97.0, so each build names the toolchain (`cargo +1.100.0`). |
| Other | gcc 13.3.0 (`bench/det`'s tools), Python 3.13.18 |
| Flags | `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` unset for every build, so `.cargo/config.toml`'s `-C target-cpu=x86-64-v2` applies |

## The revisions and the step-1 check

Each revision built in its own worktree and target directory (release profile, which has debug
info), with `cloud-pilot`'s `examples/bench_v2.rs` (its Linux counter). `examples/` is otherwise the
same at the three revisions. Between 7262d7e and the head, only `src/scan.rs` changes.

| Revision | `Lanes>::` symbols in `bench` | `paddusb` in `bench` | The same in `bench_v2` | `popcnt` in `bench` |
|---|---|---|---|---|
| fd58fc6 | 0 | 0 | 0 and 0 | 123 |
| 7262d7e | 1: `<bitbm25::scan::Lanes>::any_reaching` | 0 | 1 and 0 | 190 |
| 1923fd7 | 0 | 32 | 0 and 32 | 189 |

This is what the step requires, and the same as the x86_64-apple-darwin builds in
`docs/x86-lanes.md`: one out-of-line `Lanes` method at 7262d7e, none at the head, and the SSE
`Lanes` (`paddusb`) in the head's binaries. `popcnt` shows that `target-cpu=x86-64-v2` applied.

## The corpus and the query files

As `docs/cloud-pilot.md` on `cloud-pilot` says: 283,822 articles from two parts of the
enwiki-20261201 dump. The first 250,000 lines are 599,177,863 bytes, the same as the pilot's 599 MB.
The query files hold 300 texts each (`q-or.tsv`, `q-and.tsv`, `q-phrase.tsv`) and 20 (`q-v2.tsv`).
SHA-256:

| File | SHA-256 |
|---|---|
| `corpus.txt` | `157097ec98fd926c64a32643b499e63db5b961116e72fb683628f9a910801957` |
| `q-or.tsv` | `1e08675604464c5ef4535bcf663c9e99321162a4452aa23849c724a77505464b` |
| `q-and.tsv` | `634e4b29125248d829dd16b54c9fff8cfd65ce649eccc7979ff7a9f1047dab3b` |
| `q-phrase.tsv` | `f36861304790ee07011879e4ffe5b634f300d5ac5b5ed3cfba55d619343e547e` |
| `q-v2.tsv` | `0e1a80244d10728115f55d1ee0f2726e43da992aa5fcbc83fd3cb86285c474d1` |

fd58fc6's `bench build` made the 250k segment (238,295,728 bytes, 250,000 rows), as in the pilot.

## The commands

From a clone of the repository, in bash. Steps 3 and 4 are those of `docs/x86-lanes.md`, word for
word. The pilot's corpus host (`dumps.wikimedia.org`) must be open to the session.

```sh
# 0. the pilot's toolchain, and bench/det's Linux port
rustup toolchain install 1.100.0 --profile minimal --no-self-update
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
git fetch origin cloud-pilot wave3 wave4 piece-x86-lanes
X=$(cd .. && pwd)/x86gate; mkdir -p $X/bins $X/runs
git worktree add --detach ../det origin/cloud-pilot
(cd ../det && sh bench/det/build.sh)
D=$(cd ../det && pwd)

# 1. bench and bench_v2 at each revision, and the check
H=$(git rev-parse --short=7 origin/piece-x86-lanes)    # 1923fd7
for rev in fd58fc6 7262d7e $H; do
  git worktree add --detach ../src-$rev $rev
  git show origin/cloud-pilot:examples/bench_v2.rs > ../src-$rev/examples/bench_v2.rs
  (cd ../src-$rev && cargo +1.100.0 build --release --example bench --example bench_v2)
  mkdir -p $X/bins/$rev && cp ../src-$rev/target/release/examples/bench ../src-$rev/target/release/examples/bench_v2 $X/bins/$rev/
done
for rev in fd58fc6 7262d7e $H; do echo "$rev: $(nm -C $X/bins/$rev/bench | grep -c 'Lanes>::') Lanes symbols, $(objdump -d $X/bins/$rev/bench | grep -c paddusb) paddusb"; done

# 2. the corpus and the query files (docs/cloud-pilot.md), and the segment
mkdir -p $X/data/wiki && cd $X/data/wiki
for f in enwiki-20261201-pages-articles17.xml-p20570393p22070392.bz2 \
         enwiki-20261201-pages-articles17.xml-p22070393p23570392.bz2; do
  curl -sSfO https://dumps.wikimedia.org/enwiki/20261201/$f
done
cd ..
python3 -I $D/bench/det/wiki-corpus.py gate wiki/*.bz2
python3 -I $D/bench/det/gate-queries.py gate/corpus.txt gate/titles.txt 250000 300 gate 20
G=$X/data/gate
$X/bins/fd58fc6/bench build $G/corpus.txt 250000 $X/seg

# 3. engine: as docs/x86-lanes.md, step 3 (from ../det, DET_JOBS=4 DET_WARMUP=0, 2 pairs a
#    workload, 1 for the build, three pairs of revisions)
# 4. bench_v2: as docs/x86-lanes.md, step 4 (one run a side, both pairs at once)
```

After the container restart (see "Notes on the run"), the scripts for steps 3 and 4 went on from
where they were: a step whose result file already had its result was not run again
(`grep -q '^median' $X/runs/engine-$1-$2-$k-$m.txt && continue` in step 3, and the same with
`workloads;` for a bench_v2 pair).

Each row over 1.005 has a profile: one callgrind pass a side, fd58fc6 and the head, without ASLR
and with `fixseed`, as `measure` runs a program. bench_v2 has no `REPS`. `ONLY` is the row's name
less its mode, so one workload runs, and bench_v2's in-process counter makes one dump a reading:

```sh
P=$X/prof/<row>; mkdir -p $P
for rev in fd58fc6 $H; do
  setarch -R env LD_PRELOAD=$D/target/det/fixseed.so DET_CALLGRIND_OUT=$P/cg-$rev ONLY='<row less its mode>' \
    valgrind --tool=callgrind -q --compress-strings=no --compress-pos=no --callgrind-out-file=$P/cg-$rev \
    $X/bins/$rev/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv > $P/stdout-$rev.txt &
done; wait
# The dump whose "summary:" equals the row's printed count holds that row's counted pass, and
# nothing else (for the rows here, cg-<rev>.2, or the dump named under each profile)
callgrind_annotate --inclusive=no $P/cg-fd58fc6.2
python3 -I cgself.py $P/cg-fd58fc6.2 $X/bins/fd58fc6/bench_v2 $P/cg-$H.2 $X/bins/$H/bench_v2
```

For the first four rows below, the two runs were stopped once the row had printed on both sides;
the dump of the row was then complete. covered/two-keys/agg is the only workload of `ONLY=two-keys`
(with `ONLY=covered/two-keys`, bench_v2 returns before it gets to that workload), and its runs ran to
their end. Name compression is off (`--compress-strings=no --compress-pos=no`): with it on, a
dump in the middle of a run refers to names that only an earlier dump defines.

covered/two-keys/agg needed two more runs. First, the gate's own command for both pairs, with
`detalloc` added and `ONLY=two-keys`. Second, the gate's own command
again, whole runs through `measure`, with a loop that hard-links each dump as it appears, because
`measure` deletes the dumps when a run ends. This keeps the gate's conditions exactly, name
compression included: bench_v2's counter reads each dump into memory, so the dumps' size is part
of the heap's history.

```sh
cd $D
L="LD_PRELOAD=$D/target/det/fixseed.so:$D/target/det/detalloc.so ONLY=two-keys"
for base in fd58fc6 7262d7e; do
  DET_JOBS=2 python3 bench/det/v2ab.py 1 "$L $X/bins/$base/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" \
    "$L $X/bins/$H/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" &
done; wait

K=$X/prof/v2full; mkdir -p $K
( while [ ! -e $K/.done ]; do
    for f in /tmp/measure-cg.*.*; do [ -e "$f" ] && [ ! -e $K/${f##*/} ] && ln $f $K/; done; sleep 1
  done ) &
DET_JOBS=2 python3 bench/det/v2ab.py 1 "$X/bins/fd58fc6/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" \
  "$X/bins/$H/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" --out $K/out
touch $K/.done; wait
# each dump's "cmd:" line names its binary; the row's dump is again the one whose "summary:"
# equals the row's printed count
```

`callgrind_annotate` alone is not enough here, for two reasons. First, valgrind 3.22.0 reads no
symbols from the head's `bench_v2` (`valgrind -v` prints no "Reading syms from" line for it, and
the dump has `ob=???`). Callgrind then names each of its functions by its load address. Second, a
dump taken in the middle of a run holds the calls still in progress (`main` and its callers), and
`callgrind_annotate --inclusive=no` lists them at 100%. `cgself.py` (below) sums each function's
own cost lines, leaves out the line after each `calls=`, and names a `0x…` function from the
binary's own symbol table (`nm -C -n -S`). A PIE loads at 0x108000 under valgrind without ASLR,
so a function's address less 0x108000 is the start of its symbol. Each name checked: `_start`,
`main`, `bench_v2::main` and the functions below fall exactly on the start of a symbol. Its sums
equal each dump's `summary:`. For a dump with compressed names, it takes the names from the
earlier dumps of the same run too.

One limit stays. With no symbols, callgrind cannot see that a jump enters another function, so a
function that another one enters by a tail jump (`jmp`, not `call`) counts as part of the function
that jumped. This applies to the head only. In the four top10 and count profiles, it changes
nothing that the tables show: each fd58fc6 function with no line at the head is one that Part A
renamed, and its table pairs it. In covered/two-keys/agg it does (see there).

<details><summary><code>cgself.py</code></summary>

```python
"""Self cost per function of two callgrind dumps, and their difference B - A, largest first.

    python3 -I cgself.py <dump A> <binary A> <dump B> <binary B> [rows]

With name compression on (callgrind's default), a dump refers to a function as fn=(id), and only
the first dump of the run that holds the function defines the name, fn=(id) name. So for a dump
<out>.<n>, the names come from <out>.1 to <out>.<n> together.

A cost line that follows a calls= line is the inclusive cost of a call (for a mid-run dump, also of
calls still in progress) and is not self cost. valgrind 3.22 reads no symbols from some binaries
(the object shows as ob=???, functions as fn=0x<address>): such a name is the function's load
address, and the binary's own symbol table names it (a PIE loads at 0x108000 under valgrind with
ASLR off). Functions are named without their hash, as nm -C prints them.
"""
import bisect, re, subprocess, sys

BASE = 0x108000


def symbols(binary):
    out = subprocess.run(["nm", "-C", "-n", "-S", "--defined-only", binary], capture_output=True, text=True, check=True).stdout
    starts, rows = [], []
    for l in out.splitlines():
        p = l.split(" ", 3)
        if len(p) == 4 and p[2] in "tTwW":
            starts.append(int(p[0], 16)); rows.append((int(p[0], 16), int(p[1], 16), p[3]))
    return starts, rows


MAPPED = [0, 0]  # names mapped from an address; of them, at a symbol's first byte


def name_of(addr, syms):
    starts, rows = syms
    i = bisect.bisect_right(starts, addr) - 1
    if i >= 0 and rows[i][0] <= addr < rows[i][0] + max(rows[i][1], 1):
        MAPPED[0] += 1
        MAPPED[1] += rows[i][0] == addr
        return rows[i][2]
    return f"?{addr:#x}"


COMPRESSED = re.compile(r"c?fn=\((\d+)\)(?: (.*))?")


def names(dump):
    """id -> name of the compressed function names in dump and the earlier dumps of its run."""
    m = re.fullmatch(r"(.*)\.(\d+)", dump)
    files = [f"{m.group(1)}.{i}" for i in range(1, int(m.group(2)) + 1)] if m else [dump]
    table = {}
    for f in files:
        for l in open(f):
            c = COMPRESSED.match(l)
            if c and c.group(2) is not None:
                table[c.group(1)] = c.group(2).strip()
    return table


def self_costs(dump, binary):
    syms = symbols(binary)
    table = None
    cost, fn, after_call, total = {}, None, False, None
    for l in open(dump):
        if l.startswith("summary:"):
            total = int(l.split()[1])
        elif l.startswith("fn="):
            fn = l[3:].strip()
            c = COMPRESSED.match(l)
            if c:
                if table is None:
                    table = names(dump)
                fn = table[c.group(1)]
            m = re.fullmatch(r"0x([0-9a-f]+)('\d+)?", fn)  # 'N: callgrind's recursion level
            if m:
                fn = name_of(int(m.group(1), 16) - BASE, syms) + (m.group(2) or "")
            fn = re.sub(r"::h[0-9a-f]{16}$", "", fn)
            after_call = False
        elif l.startswith("calls="):
            after_call = True
        elif l[:1].isdigit() or l[:1] in "+-*":
            if after_call:
                after_call = False
                continue
            parts = l.split()
            if len(parts) >= 2 and fn is not None:
                cost[fn] = cost.get(fn, 0) + int(parts[1])
    return total, cost


def main():
    da, ba, db, bb = sys.argv[1:5]
    rows = int(sys.argv[5]) if len(sys.argv) > 5 else 25
    ta, a = self_costs(da, ba)
    tb, b = self_costs(db, bb)
    print(f"total A {ta:,}  B {tb:,}  B-A {tb - ta:+,}  B/A {tb / ta:.4f}  (self sums: A {sum(a.values()):,}  B {sum(b.values()):,})")
    print(f"names from addresses: {MAPPED[0]}, at a symbol's first byte: {MAPPED[1]}")
    diff = sorted(((b.get(n, 0) - a.get(n, 0), a.get(n, 0), b.get(n, 0), n) for n in set(a) | set(b)), key=lambda r: -abs(r[0]))
    for d, va, vb, n in diff[:rows]:
        if d:
            print(f"{d:+13,}  A {va:>12,}  B {vb:>12,}  {n}")
    print("top self costs, A:")
    for n, v in sorted(a.items(), key=lambda kv: -kv[1])[:8]:
        print(f"  {v:>12,}  {n}")
    print("top self costs, B:")
    for n, v in sorted(b.items(), key=lambda kv: -kv[1])[:8]:
        print(f"  {v:>12,}  {n}")


if __name__ == "__main__":
    main()
```

</details>

## Engine

Medians of 2 pairs a workload (`REPS=60`, each run less the median of 3 runs that only open the
segment), 1 pair for the build. Bold: over the threshold.

| Workload | 7262d7e / fd58fc6 | 1923fd7 / fd58fc6 | 1923fd7 / 7262d7e | Pilot: b1ffea2 / fd58fc6 |
|---|---:|---:|---:|---:|
| or/top10 | **1.0092** | 0.8641 | 0.8563 | **1.0093** |
| or/count | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| and/top10 | 1.0011 | 1.0011 | 1.0000 | 1.0014 |
| and/count | 1.0009 | 1.0009 | 1.0000 | 1.0007 |
| phrase/top10 | 1.0006 | 1.0006 | 1.0000 | 1.0007 |
| phrase/count | 1.0006 | 1.0006 | 1.0000 | 1.0004 |
| build | 1.0000 | 1.0000 | 1.0000 | 1.0000 |

<details><summary>Every median and spread</summary>

Spread is (max − min) / max over a side's runs. Each side has 2 runs; the build has 1.

| Pair | Workload | Median A | Median B | B/A | Spread A / B |
|---|---|---|---|---|---|
| 7262d7e / fd58fc6 | or/top10 | 15,285,972,210 | 15,427,240,722 | 1.00924 | 0.00994% / 0.00000% |
| 7262d7e / fd58fc6 | or/count | 6,002,243,653 | 6,003,618,174 | 1.00023 | 0.00001% / 0.00000% |
| 7262d7e / fd58fc6 | and/top10 | 7,344,152,106 | 7,352,559,600 | 1.00114 | 0.00001% / 0.00002% |
| 7262d7e / fd58fc6 | and/count | 3,867,917,774 | 3,871,402,916 | 1.00090 | 0.00000% / 0.00000% |
| 7262d7e / fd58fc6 | phrase/top10 | 19,301,901,674 | 19,313,021,325 | 1.00058 | 0.00000% / 0.00000% |
| 7262d7e / fd58fc6 | phrase/count | 364,916,052,394 | 365,121,906,908 | 1.00056 | 0.00000% / 0.00000% |
| 7262d7e / fd58fc6 | build | 223,485,753,920 | 223,485,754,097 | 1.00000 | 0.00000% / 0.00000% |
| 1923fd7 / fd58fc6 | or/top10 | 15,286,732,296 | 13,209,657,018 | 0.86413 | 0.00000% / 0.00001% |
| 1923fd7 / fd58fc6 | or/count | 6,002,243,856 | 6,003,617,786 | 1.00023 | 0.00001% / 0.00001% |
| 1923fd7 / fd58fc6 | and/top10 | 7,344,151,475 | 7,352,559,440 | 1.00114 | 0.00001% / 0.00000% |
| 1923fd7 / fd58fc6 | and/count | 3,867,917,927 | 3,871,402,996 | 1.00090 | 0.00001% / 0.00000% |
| 1923fd7 / fd58fc6 | phrase/top10 | 19,301,901,639 | 19,313,021,532 | 1.00058 | 0.00000% / 0.00000% |
| 1923fd7 / fd58fc6 | phrase/count | 364,916,051,866 | 365,121,907,572 | 1.00056 | 0.00000% / 0.00000% |
| 1923fd7 / fd58fc6 | build | 223,485,753,952 | 223,485,754,088 | 1.00000 | 0.00000% / 0.00000% |
| 1923fd7 / 7262d7e | or/top10 | 15,427,218,114 | 13,209,656,981 | 0.85626 | 0.00000% / 0.00001% |
| 1923fd7 / 7262d7e | or/count | 6,003,612,540 | 6,003,612,790 | 1.00000 | 0.00001% / 0.00002% |
| 1923fd7 / 7262d7e | and/top10 | 7,352,560,563 | 7,352,560,320 | 1.00000 | 0.00000% / 0.00001% |
| 1923fd7 / 7262d7e | and/count | 3,871,405,614 | 3,871,405,764 | 1.00000 | 0.00001% / 0.00001% |
| 1923fd7 / 7262d7e | phrase/top10 | 19,312,862,490 | 19,312,862,654 | 1.00000 | 0.00000% / 0.00000% |
| 1923fd7 / 7262d7e | phrase/count | 365,121,798,644 | 365,121,798,634 | 1.00000 | 0.00006% / 0.00006% |
| 1923fd7 / 7262d7e | build | 223,485,754,088 | 223,485,754,129 | 1.00000 | 0.00000% / 0.00000% |

</details>

In the first pair, one fd58fc6 or/top10 run counted 1,519,823 instructions (0.0099%) fewer than
the other. The 3 other fd58fc6 or/top10 runs (both pairs that hold fd58fc6) agree to within 390.
That run makes the first pair's spread. With the other run alone, the ratio is still 1.0092.

phrase/top10 did not move between 7262d7e and the head (+207 instructions in 19.3 billion). The
model in `docs/x86-lanes.md` expected −1.17M from 1,038 `Lanes` adds over the laptop's ParadeDB
phrases. On this corpus's phrases, the ranked path that the fix changed does not run.

## bench_v2

`bench_v2 corpus.txt 100000 q-v2.tsv`, one run a side, through `v2ab.py`. The two pairs ran at
once on one host, so the head ran twice: once against fd58fc6 and once against 7262d7e. The
"1923fd7" column is the run against fd58fc6. Each ratio uses its own pair's run of the head. The
two runs of the head agree on 71 of the 109 rows. The largest difference is 84 instructions
(0.0007%, tin/prefix4/top10).

"7262d7e / fd58fc6 (derived)" divides counts from the two pairs' runs. That pair was not asked for.
It shows that the Part A regression is present on this host: 19 top10 rows over 1.005, the same
19 that the pilot found for b1ffea2. "Pilot" is the pilot's fixseed ratio for b1ffea2 (`piece-es-a`,
Part A) against fd58fc6, on the same corpus and query file. 7262d7e's engine code is b1ffea2's with
6 more lines in `src/scan.rs` (cddd37d, 8b2a14e).

| Workload | fd58fc6 | 7262d7e | 1923fd7 | 7262d7e / fd58fc6 (derived) | 1923fd7 / fd58fc6 | 1923fd7 / 7262d7e | Pilot: b1ffea2 / fd58fc6 |
|---|---:|---:|---:|---:|---:|---:|---:|
| two-field/order-field/top10 | 17,108,548 | 17,486,268 | 15,567,414 | **1.0221** | 0.9099 | 0.8903 | **1.0221** |
| two-field/order-field/count | 6,490,771 | 6,492,399 | 6,492,394 | 1.0003 | 1.0003 | 1.0000 | 1.0002 |
| two-field/other-field/top10 | 17,261,933 | 17,657,059 | 15,795,044 | **1.0229** | 0.9150 | 0.8945 | **1.0229** |
| two-field/other-field/count | 6,434,214 | 6,434,164 | 6,434,165 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| two-field/both/top10 | 34,943,945 | 35,885,747 | 32,411,595 | **1.0270** | 0.9275 | 0.9032 | **1.0270** |
| two-field/both/count | 11,547,341 | 11,549,640 | 11,549,627 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| covered/price<100.00/top10 | 39,101,817 | 39,896,161 | 31,853,883 | **1.0203** | 0.8146 | 0.7984 | **1.0203** |
| covered/price<100.00/count | 373,889,418 | 373,893,526 | 373,893,515 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| covered/price-in/top10 | 2,422,364,115 | 2,422,913,327 | 2,410,597,183 | 1.0002 | 0.9951 | 0.9949 | 1.0002 |
| covered/price-in/count | 2,402,546,340 | 2,402,549,951 | 2,402,549,964 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| sparse-field/top10 | 7,037,743 | 7,088,327 | 6,849,314 | **1.0072** | 0.9732 | 0.9663 | **1.0072** |
| sparse-field/count | 4,848,548 | 4,851,098 | 4,851,099 | 1.0005 | 1.0005 | 1.0000 | 1.0005 |
| filtered/leaf-and-int<100/top10 | 33,729,898 | 34,524,490 | 26,162,387 | **1.0236** | 0.7756 | 0.7578 | **1.0236** |
| filtered/leaf-and-int<100/count | 71,671,837 | 71,674,565 | 71,674,542 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| filtered/leaf-and-int<1000/top10 | 17,111,654 | 17,488,426 | 15,569,627 | **1.0220** | 0.9099 | 0.8903 | **1.0220** |
| filtered/leaf-and-int<1000/count | 6,496,893 | 6,496,995 | 6,496,990 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| one-field/or-of-leaves/top10 | 17,103,572 | 17,488,607 | 15,569,808 | **1.0225** | 0.9103 | 0.8903 | **1.0225** |
| one-field/or-of-leaves/count | 6,495,265 | 6,494,349 | 6,494,326 | 0.9999 | 0.9999 | 1.0000 | 0.9999 |
| one-field/and-leaf/top10 | 3,630,925 | 3,634,887 | 3,634,907 | 1.0011 | 1.0011 | 1.0000 | 1.0011 |
| one-field/and-leaf/count | 5,150,416 | 5,154,264 | 5,154,247 | 1.0007 | 1.0007 | 1.0000 | 1.0007 |
| one-field/and-of-leaves/top10 | 3,631,079 | 3,632,561 | 3,632,579 | 1.0004 | 1.0004 | 1.0000 | 1.0004 |
| one-field/and-of-leaves/count | 5,151,973 | 5,152,029 | 5,151,994 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| tin/phrase2/top10 | 13,909,987 | 13,919,377 | 13,919,342 | 1.0007 | 1.0007 | 1.0000 | 1.0007 |
| tin/phrase2/count | 101,674,531 | 101,903,010 | 101,902,969 | 1.0022 | 1.0022 | 1.0000 | 1.0016 |
| tin/phrase3/top10 | 21,038,074 | 21,043,151 | 21,043,144 | 1.0002 | 1.0002 | 1.0000 | 1.0003 |
| tin/phrase3/count | 79,523,414 | 79,645,468 | 79,645,469 | 1.0015 | 1.0015 | 1.0000 | 1.0011 |
| tin/slop2/top10 | 51,826,501 | 51,533,388 | 51,179,865 | 0.9943 | 0.9875 | 0.9931 | 0.9943 |
| tin/slop2/count | 330,802,281 | 330,917,983 | 330,917,948 | 1.0003 | 1.0003 | 1.0000 | 1.0003 |
| tin/near5/top10 | 60,100,371 | 59,819,000 | 59,458,807 | 0.9953 | 0.9893 | 0.9940 | 0.9953 |
| tin/near5/count | 429,891,557 | 430,014,823 | 430,014,803 | 1.0003 | 1.0003 | 1.0000 | 1.0003 |
| tin/then0-then3/top10 | 79,575,737 | 79,068,423 | 78,890,563 | 0.9936 | 0.9914 | 0.9978 | 0.9936 |
| tin/then0-then3/count | 325,271,804 | 325,318,275 | 325,324,900 | 1.0001 | 1.0002 | 1.0000 | 1.0001 |
| tin/near10-in-first100/top10 | 66,846,522 | 66,569,379 | 66,251,359 | 0.9959 | 0.9911 | 0.9952 | 0.9959 |
| tin/near10-in-first100/count | 434,497,470 | 434,592,046 | 434,589,179 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| tin/enclosed-by-near20/top10 | 81,870,466 | 81,350,285 | 81,206,224 | 0.9936 | 0.9919 | 0.9982 | 0.9936 |
| tin/enclosed-by-near20/count | 403,724,092 | 403,785,430 | 403,787,802 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| tin/phrase-prefix/top10 | 1,195,837,373 | 1,124,887,767 | 1,123,137,888 | 0.9407 | 0.9392 | 0.9984 | 0.9407 |
| tin/phrase-prefix/count | 1,592,852,244 | 1,592,975,200 | 1,593,013,143 | 1.0001 | 1.0001 | 1.0000 | 1.0001 |
| tin/prefix4/top10 | 11,429,893 | 11,493,589 | 11,497,626 | **1.0056** | **1.0059** | 1.0003 | **1.0056** |
| tin/prefix4/count | 10,054,203 | 10,058,147 | 10,061,233 | 1.0004 | 1.0007 | 1.0003 | 1.0004 |
| tin/suffix3/top10 | 218,942,969 | 219,118,066 | 219,126,242 | 1.0008 | 1.0008 | 1.0000 | 1.0008 |
| tin/suffix3/count | 216,594,423 | 216,687,687 | 216,697,059 | 1.0004 | 1.0005 | 1.0000 | 1.0004 |
| tin/matches/top10 | 3,337,543 | 3,408,583 | 3,408,325 | **1.0213** | **1.0212** | 0.9999 | **1.0213** |
| tin/matches/count | 1,958,938 | 1,960,519 | 1,960,461 | 1.0008 | 1.0008 | 1.0000 | 1.0008 |
| tin/range/top10 | 22,341,863 | 22,426,789 | 22,428,446 | 1.0038 | 1.0039 | 1.0001 | 1.0038 |
| tin/range/count | 20,639,984 | 20,645,987 | 20,648,056 | 1.0003 | 1.0004 | 1.0001 | 1.0003 |
| tin/fuzzy2~/top10 | 95,071,911 | 91,188,484 | 91,034,046 | 0.9592 | 0.9575 | 0.9983 | 0.9592 |
| tin/fuzzy2~/count | 14,864,377 | 14,865,246 | 14,863,921 | 1.0001 | 1.0000 | 0.9999 | 1.0001 |
| tin/a*/top10 | 2,679,009,145 | 2,681,099,743 | 2,680,184,547 | 1.0008 | 1.0004 | 0.9997 | 1.0008 |
| tin/a*/count | 2,675,662,025 | 2,677,657,849 | 2,676,743,308 | 1.0007 | 1.0004 | 0.9997 | 1.0007 |
| tin/a*-and-b*/top10 | 89,598,378,248 | 89,686,035,185 | 89,686,029,411 | 1.0010 | 1.0010 | 1.0000 | 1.0010 |
| tin/a*-and-b*/count | 89,596,663,582 | 89,684,321,013 | 89,684,321,012 | 1.0010 | 1.0010 | 1.0000 | 1.0010 |
| tin/a*-near3-b*/top10 | 130,188,655,097 | 130,276,981,665 | 130,275,091,891 | 1.0007 | 1.0007 | 1.0000 | 1.0007 |
| tin/a*-near3-b*/count | 130,184,683,698 | 130,272,036,212 | 130,272,919,439 | 1.0007 | 1.0007 | 1.0000 | 1.0007 |
| tin/near5-chain-within30/top10 | 85,886,692 | 85,311,152 | 85,285,452 | 0.9933 | 0.9930 | 0.9997 | 0.9933 |
| tin/near5-chain-within30/count | 174,642,638 | 174,656,176 | 174,661,920 | 1.0001 | 1.0001 | 1.0000 | 1.0001 |
| tin/allof5-near10/top10 | 86,863,881 | 86,139,518 | 86,049,234 | 0.9917 | 0.9906 | 0.9990 | 0.9917 |
| tin/allof5-near10/count | 205,682,373 | 205,704,715 | 205,750,492 | 1.0001 | 1.0003 | 1.0002 | 1.0001 |
| tin/allof4-within20/top10 | 99,944,715 | 99,355,742 | 99,351,107 | 0.9941 | 0.9941 | 1.0000 | 0.9941 |
| tin/allof4-within20/count | 246,256,507 | 246,277,217 | 246,312,898 | 1.0001 | 1.0002 | 1.0001 | 1.0001 |
| tin/list5-near10-list3/top10 | 827,285,328 | 826,882,377 | 821,851,353 | 0.9995 | 0.9934 | 0.9939 | 0.9995 |
| tin/list5-near10-list3/count | 2,392,912,981 | 2,393,170,743 | 2,393,171,511 | 1.0001 | 1.0001 | 1.0000 | 1.0001 |
| qs-boost/w0^2-w1/top10 | 4,855,501 | 4,860,134 | 4,859,579 | 1.0010 | 1.0008 | 0.9999 | 1.0010 |
| qs-boost/w0^2-w1/count | 3,774,201 | 3,775,537 | 3,776,167 | 1.0004 | 1.0005 | 1.0002 | 1.0003 |
| qs-boost/(w0-w1)^-0.5/top10 | 43,169,669 | 42,630,182 | 42,600,391 | 0.9875 | 0.9868 | 0.9993 | 0.9875 |
| qs-boost/(w0-w1)^-0.5/count | 17,547,883 | 17,726,432 | 17,726,232 | **1.0102** | **1.0102** | 1.0000 | **1.0102** |
| qs-const/w0^=1/top10 | 3,590,218 | 3,669,771 | 3,669,970 | **1.0222** | **1.0222** | 1.0001 | **1.0222** |
| qs-const/w0^=1/count | 1,994,297 | 1,995,717 | 1,995,924 | 1.0007 | 1.0008 | 1.0001 | 1.0007 |
| qs-atleast/2-of-4/top10 | 41,887,620 | 41,506,820 | 36,381,508 | 0.9909 | 0.8686 | 0.8765 | 0.9909 |
| qs-atleast/2-of-4/count | 19,505,526 | 19,506,086 | 19,503,348 | 1.0000 | 0.9999 | 0.9999 | 1.0000 |
| qs-atleast/3-of-8/top10 | 27,851,863 | 27,549,886 | 22,644,509 | 0.9892 | 0.8130 | 0.8219 | 0.9892 |
| qs-atleast/3-of-8/count | 10,799,448 | 10,800,908 | 10,800,954 | 1.0001 | 1.0001 | 1.0000 | 1.0001 |
| qs-atleast/2-of-3-near10/top10 | 408,295,938 | 407,827,533 | 406,549,220 | 0.9989 | 0.9957 | 0.9969 | 0.9989 |
| qs-atleast/2-of-3-near10/count | 1,283,484,031 | 1,283,642,769 | 1,283,738,683 | 1.0001 | 1.0002 | 1.0001 | 1.0001 |
| qs-cmp/w0-w1/top10 | 4,834,402 | 4,839,395 | 4,839,748 | 1.0010 | 1.0011 | 1.0001 | 1.0011 |
| qs-cmp/w0-w1/count | 3,771,811 | 3,774,077 | 3,772,962 | 1.0006 | 1.0003 | 0.9997 | 1.0005 |
| qs-cmp/w0/top10 | 8,289,150 | 8,331,658 | 7,114,318 | **1.0051** | 0.8583 | 0.8539 | **1.0051** |
| qs-cmp/w0/count | 143,357 | 143,477 | 143,680 | 1.0008 | 1.0023 | 1.0014 | 1.0006 |
| qs-cmp/or4/top10 | 10,933,775 | 11,170,336 | 9,531,534 | **1.0216** | 0.8718 | 0.8533 | **1.0216** |
| qs-cmp/or4/count | 3,871,058 | 3,871,362 | 3,871,728 | 1.0001 | 1.0002 | 1.0001 | 1.0001 |
| covered/build | 88,388,703,480 | 88,341,180,697 | 88,342,259,150 | 0.9995 | 0.9995 | 1.0000 | 0.9995 |
| covered/int<100/top10 | 36,798,392 | 37,692,010 | 27,683,837 | **1.0243** | 0.7523 | 0.7345 | **1.0243** |
| covered/int<100/count | 80,174,534 | 80,175,515 | 80,177,131 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| covered/ts-range/top10 | 27,969,290 | 28,637,253 | 23,307,577 | **1.0239** | 0.8333 | 0.8139 | **1.0239** |
| covered/ts-range/count | 105,075,949 | 105,081,346 | 105,080,492 | 1.0001 | 1.0000 | 1.0000 | 1.0001 |
| covered/keyword-in/top10 | 61,529,228 | 62,547,034 | 49,558,086 | **1.0165** | 0.8054 | 0.7923 | **1.0165** |
| covered/keyword-in/count | 188,535,865 | 188,418,273 | 188,544,462 | 0.9994 | 1.0000 | 1.0007 | 0.9994 |
| covered/order-by-ts/top10 | 38,960,631 | 37,761,616 | 37,808,281 | 0.9692 | 0.9704 | 1.0012 | 0.9692 |
| covered/order-by-ts/count | 6,217,210 | 6,217,467 | 6,218,843 | 1.0000 | 1.0003 | 1.0002 | 1.0000 |
| covered/order-by-price/top10 | 60,909,384 | 59,933,724 | 60,020,362 | 0.9840 | 0.9854 | 1.0014 | 0.9840 |
| covered/order-by-price/count | 67,772,218 | 67,773,325 | 67,772,963 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| covered/tag-any/top10 | 138,357,917 | 139,637,132 | 118,142,366 | **1.0092** | 0.8539 | 0.8461 | **1.0092** |
| covered/tag-any/count | 581,826,651 | 581,847,287 | 581,664,587 | 1.0000 | 0.9997 | 0.9997 | 1.0000 |
| covered/tags-overlap/top10 | 111,774,137 | 112,844,717 | 94,982,869 | **1.0096** | 0.8498 | 0.8417 | **1.0096** |
| covered/tags-overlap/count | 610,186,044 | 610,020,132 | 610,045,879 | 0.9997 | 0.9998 | 1.0000 | 0.9997 |
| covered/during-overlaps/top10 | 185,053,773 | 186,377,201 | 163,622,191 | **1.0072** | 0.8842 | 0.8779 | **1.0072** |
| covered/during-overlaps/count | 870,430,822 | 870,432,301 | 870,432,278 | 1.0000 | 1.0000 | 1.0000 | 1.0000 |
| covered/order-by-during/top10 | 907,150,111 | 896,267,515 | 897,508,035 | 0.9880 | 0.9894 | 1.0014 | 0.9880 |
| covered/order-by-during/count | 6,215,871 | 6,217,791 | 6,219,487 | 1.0003 | 1.0006 | 1.0003 | 1.0003 |
| covered/count/agg | 467,453,143 | 467,954,803 | 467,954,776 | 1.0011 | 1.0011 | 1.0000 | 1.0011 |
| covered/one-key-sum/agg | 2,828,877,647 | 2,829,570,948 | 2,829,531,438 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| covered/group-keyword/agg | 1,570,182,973 | 1,570,800,383 | 1,570,042,507 | 1.0004 | 0.9999 | 0.9995 | 1.0004 |
| covered/two-keys/agg | 6,682,512,421 | 6,736,799,558 | 6,801,105,355 | **1.0081** | **1.0177** | **1.0095** | **1.0081** |
| covered/date-bin/agg | 1,970,737,785 | 1,971,000,870 | 1,970,646,224 | 1.0001 | 1.0000 | 0.9998 | 1.0001 |
| covered/count-distinct/agg | 4,414,294,129 | 4,414,740,208 | 4,414,778,874 | 1.0001 | 1.0001 | 1.0000 | 1.0001 |
| covered/percentile-cont/agg | 2,727,307,606 | 2,727,809,418 | 2,727,808,792 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| covered/moments/agg | 2,917,731,434 | 2,918,233,163 | 2,918,232,860 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| covered/facet-tags/agg | 2,322,002,414 | 2,322,489,754 | 2,322,479,488 | 1.0002 | 1.0002 | 1.0000 | 1.0002 |
| covered/facets-top10/top10 | 972,983,463 | 973,441,013 | 970,898,760 | 1.0005 | 0.9979 | 0.9974 | 1.0005 |

## The rows over 1.005 against fd58fc6: where the difference is

One callgrind pass a side, as under "The commands". A profile run's environment is not the gate's
(no `measure`, other variables), so its counts differ a little from the gate's. The difference
between the sides is near the gate's; each table gives both. The whole runs for covered/two-keys/agg
are the exception: they are the gate's own command, and count as the gate. Self cost per function,
the head less fd58fc6, largest first; functions with no difference are left out. Part A renamed some
functions (it made the scan generic over a counting flag, `Scan<const C: bool>`): such a function is
on one row, its fd58fc6 name → its name at the head. "Share" is of the whole difference.

None of the five rows runs `Lanes`. At the head, the SSE `Lanes` is inlined into four functions
only (`objdump` finds `paddusb` in no other): `<Scan<false>>::ranked_block`,
`<Scan<true>>::ranked_block`, `rank_tree_in::<false>` and `rank_tree_in::<true>`. No profile has a
line for any of these four functions, or for fd58fc6's `<Scan>::ranked_block`.

The functions with a "0" in the fd58fc6 column have their own symbol at 7262d7e and at the head,
and none at fd58fc6. fd58fc6 inlines `emit`, `<TermPos as SpecFromElem>::from_elem` and
`drop_glue::<RefCell<Adjacency>>`. `bitbm25::lowest_ids` is new in Part A.

### tin/matches/top10

Profile: fd58fc6 3,337,351, the head 3,408,337, difference +70,986 (1.0213). Gate: 3,337,543 and 3,408,325, +70,782 (1.0212). Dumps: `cg-fd58fc6.2`, `cg-1923fd7.2`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `bitbm25::scan::run` → `bitbm25::scan::run_in::<false>` | 563,530 | 631,902 | +68,372 | 96.3% |
| `<bitbm25::scan::TermPos as alloc::vec::spec_from_elem::SpecFromElem>::from_elem::<alloc::alloc::Global>` | 0 | 1,332 | +1,332 | 1.9% |
| `bitbm25::lowest_ids::<false>` | 0 | 1,224 | +1,224 | 1.7% |
| `core::ptr::drop_glue::<core::cell::RefCell<bitbm25::scan::Adjacency>>` | 0 | 868 | +868 | 1.2% |
| `core::ptr::drop_glue::<bitbm25::scan::Scan>` → `core::ptr::drop_glue::<bitbm25::scan::Scan<false>>` | 1,664 | 1,048 | -616 | -0.9% |
| `<bitbm25::scan::Scan>::new` → `<bitbm25::scan::Scan<false>>::new` | 17,690 | 17,194 | -496 | -0.7% |
| `bitbm25::visit_tree` | 4,038 | 4,246 | +208 | 0.3% |
| `__memcmp_avx2_movbe` | 9,107 | 9,228 | +121 | 0.2% |
| `<bitbm25::Search>::ranked` | 11,362 | 11,290 | -72 | -0.1% |
| `bench_v2::main::{closure#7}` | 1,384 | 1,456 | +72 | 0.1% |
| 1 other functions | | | -27 | -0.0% |
| Total | 3,337,351 | 3,408,337 | +70,986 | 100% |

96.3% of the difference is in the scan, `bitbm25::scan::run_in::<false>`. The rest is under 2% a
function.

### qs-const/w0^=1/top10

Profile: fd58fc6 3,590,758, the head 3,670,184, difference +79,426 (1.0221). Gate: 3,590,218 and 3,669,970, +79,752 (1.0222). Dumps: `cg-fd58fc6.2`, `cg-1923fd7.2`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `bitbm25::scan::run` → `bitbm25::scan::run_in::<false>` | 641,775 | 718,420 | +76,645 | 96.5% |
| `<bitbm25::scan::TermPos as alloc::vec::spec_from_elem::SpecFromElem>::from_elem::<alloc::alloc::Global>` | 0 | 1,400 | +1,400 | 1.8% |
| `bitbm25::lowest_ids::<false>` | 0 | 1,360 | +1,360 | 1.7% |
| `core::ptr::drop_glue::<core::cell::RefCell<bitbm25::scan::Adjacency>>` | 0 | 920 | +920 | 1.2% |
| `core::ptr::drop_glue::<bitbm25::scan::Scan>` → `core::ptr::drop_glue::<bitbm25::scan::Scan<false>>` | 1,760 | 1,120 | -640 | -0.8% |
| `<bitbm25::scan::Scan>::new` → `<bitbm25::scan::Scan<false>>::new` | 19,380 | 18,980 | -400 | -0.5% |
| `bitbm25::visit_tree` | 4,140 | 4,380 | +240 | 0.3% |
| `_int_malloc` | 7,481 | 7,382 | -99 | -0.1% |
| 2 other functions | | | +0 | 0.0% |
| Total | 3,590,758 | 3,670,184 | +79,426 | 100% |

96.5% of the difference is in `bitbm25::scan::run_in::<false>`, as for tin/matches.

### tin/prefix4/top10

Profile: fd58fc6 11,430,942, the head 11,495,551, difference +64,609 (1.0057). Gate: 11,429,893 and 11,497,626, +67,733 (1.0059). Dumps: `cg-fd58fc6.2`, `cg-1923fd7.2`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `bitbm25::scan::run` → `bitbm25::scan::run_in::<false>` | 579,621 | 641,829 | +62,208 | 96.3% |
| `<bitbm25::scan::TermPos as alloc::vec::spec_from_elem::SpecFromElem>::from_elem::<alloc::alloc::Global>` | 0 | 10,630 | +10,630 | 16.5% |
| `<bitbm25::scan::Scan>::new` → `<bitbm25::scan::Scan<false>>::new` | 27,962 | 18,893 | -9,069 | -14.0% |
| `core::ptr::drop_glue::<core::cell::RefCell<bitbm25::scan::Adjacency>>` | 0 | 7,000 | +7,000 | 10.8% |
| `core::ptr::drop_glue::<bitbm25::scan::Scan>` → `core::ptr::drop_glue::<bitbm25::scan::Scan<false>>` | 13,940 | 7,150 | -6,790 | -10.5% |
| `bitbm25::visit_tree` | 52,323 | 51,241 | -1,082 | -1.7% |
| `bitbm25::lowest_ids::<false>` | 0 | 1,020 | +1,020 | 1.6% |
| `_int_malloc` | 53,663 | 54,485 | +822 | 1.3% |
| 15 other functions | | | -130 | -0.2% |
| Total | 11,430,942 | 11,495,551 | +64,609 | 100% |

96.3% of the difference is in `bitbm25::scan::run_in::<false>`. Four other lines are larger
than 1% but almost cancel: `Scan::new` and the drop of `Scan` count 15,859 less at the head, and
`TermPos::from_elem` and the drop of `RefCell<Adjacency>`, which fd58fc6 inlines, count 17,630
more.

### qs-boost/(w0-w1)^-0.5/count

Profile: fd58fc6 17,548,194, the head 17,726,577, difference +178,383 (1.0102). Gate: 17,547,883 and 17,726,232, +178,349 (1.0102). Dumps: `cg-fd58fc6.5`, `cg-1923fd7.5`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `bitbm25::scan::emit::<false>` | 0 | 184,008 | +184,008 | 103.2% |
| `bitbm25::visit_tree` | 2,389,194 | 2,382,319 | -6,875 | -3.9% |
| `<bitbm25::scan::TermPos as alloc::vec::spec_from_elem::SpecFromElem>::from_elem::<alloc::alloc::Global>` | 0 | 1,580 | +1,580 | 0.9% |
| `core::ptr::drop_glue::<core::cell::RefCell<bitbm25::scan::Adjacency>>` | 0 | 1,020 | +1,020 | 0.6% |
| `<bitbm25::scan::Scan>::new` → `<bitbm25::scan::Scan<false>>::new` | 20,000 | 19,260 | -740 | -0.4% |
| `core::ptr::drop_glue::<bitbm25::scan::Scan>` → `core::ptr::drop_glue::<bitbm25::scan::Scan<false>>` | 1,960 | 1,220 | -740 | -0.4% |
| `<bitbm25::Search>::count::<bitbm25::AllVisible>` → `<bitbm25::Search>::count_rows::<bitbm25::AllVisible>` | 1,720 | 1,820 | +100 | 0.1% |
| 5 other functions | | | +30 | 0.0% |
| Total | 17,548,194 | 17,726,577 | +178,383 | 100% |

This row counts rows and does not rank them, so `run_in` does not run. The difference is in
`bitbm25::scan::emit::<false>`, which counts or visits the matching rows of one block. fd58fc6
has no `emit` symbol: the compiler inlined it. At 7262d7e and at the head, `emit` has its own
symbol: `visit_tree` calls it 7,667 times, for 24 instructions a call (184,008). `visit_tree`
itself counts 6,875 less. The head / 7262d7e is 1.0000 for this row.

### covered/two-keys/agg

Run alone, this row does not move:

| Run | fd58fc6 | 7262d7e | The head | The head / fd58fc6 | The head / 7262d7e |
|---|---:|---:|---:|---:|---:|
| The gate: whole runs, `fixseed` | 6,682,512,421 | 6,736,799,558 | 6,801,105,355 | **1.0177** | **1.0095** |
| `ONLY=two-keys`, `fixseed` (the profile run) | 6,754,293,896 | | 6,754,795,414 | 1.0001 | |
| `ONLY=two-keys`, `fixseed` and `detalloc` (`v2ab.py`) | 5,619,034,226 | 5,619,536,106 | 5,619,536,106 | 1.0001 | 1.0000 |

The pilot found this row sensitive to the allocator for b1ffea2 against fd58fc6: 1.0081 with
`fixseed`, 1.0001 with `detalloc`. Here the derived 7262d7e / fd58fc6 is 1.0081 too.

**The gate's whole runs.** To find where the gate's difference is, the gate's own command ran
again, and the dumps were kept (see "The commands"). Its counts equal the gate run's on 72
(fd58fc6) and 67 (the head) of the 109 rows, and differ by at most 84 instructions on the others.
On this row they are equal to the instruction.

Profile: fd58fc6 6,682,512,421, the head 6,801,105,355, difference +118,592,934 (1.0177). Gate: 6,682,512,421 and 6,801,105,355, +118,592,934 (1.0177). Dumps: `measure-cg.7fzbRs.286`, `measure-cg.C6QbMj.286`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `_int_malloc` | 560,375,755 | 612,150,843 | +51,775,088 | 43.7% |
| `_int_free_merge_chunk` | 192,313,104 | 218,152,926 | +25,839,822 | 21.8% |
| `_int_free` | 264,944,826 | 281,517,183 | +16,572,357 | 14.0% |
| `unlink_chunk.isra.0` | 83,985,547 | 95,046,417 | +11,060,870 | 9.3% |
| `_int_free_maybe_consolidate` | 72,778,258 | 81,658,948 | +8,880,690 | 7.5% |
| `_int_realloc` | 148,913,746 | 151,866,642 | +2,952,896 | 2.5% |
| `__memcmp_avx2_movbe` | 43,217,225 | 44,125,918 | +908,693 | 0.8% |
| `<bitbm25::Search>::aggregate_by::<bitbm25::AllVisible>::{closure#19}` → `bitbm25::scan::emit::<false>`, which enters it by a tail jump | 733,111,180 | 733,861,420 | +750,240 | 0.6% |
| `bitbm25::visit_tree` | 1,286,440 | 1,036,560 | -249,880 | -0.2% |
| `malloc_consolidate` | 2,697,497 | 2,751,943 | +54,446 | 0.0% |
| 14 other functions | | | +47,712 | 0.0% |
| Total | 6,682,512,421 | 6,801,105,355 | +118,592,934 | 100% |

98.8% of the difference (+117,137,655) is in glibc's allocator, the functions of `malloc.c`. The
program makes the same calls to it on both sides: 2,099,482 `malloc`, 4,097,461 `free`,
2,005,740 `realloc` and 1,997,980 `calloc`. glibc does more work for them at the head: for
example, it calls `_int_free` 369,962 more times and `_int_malloc` 2,577 more times. So the heap
that the earlier workloads leave is not the same for the two binaries. These runs do not show what
makes the heaps differ. The earlier workloads run different code, and bench_v2's counter reads
each dump into memory, where a dump's size depends on the binary; either can change the heap. The
rest of the difference is as when the row runs alone, below.

**Alone** (`ONLY=two-keys`, `fixseed`):

Profile: fd58fc6 6,754,293,896, the head 6,754,795,414, difference +501,518 (1.0001). Dumps: `cg-fd58fc6.4`, `cg-1923fd7.4`.

| Function: fd58fc6 → the head | fd58fc6 | The head | Difference | Share |
|---|---:|---:|---:|---:|
| `<bitbm25::Search>::aggregate_by::<bitbm25::AllVisible>::{closure#19}` → `bitbm25::scan::emit::<false>`, which enters it by a tail jump | 733,111,180 | 733,861,420 | +750,240 | 149.6% |
| `bitbm25::visit_tree` | 1,286,440 | 1,036,560 | -249,880 | -49.8% |
| `<bitbm25::scan::TermPos as alloc::vec::spec_from_elem::SpecFromElem>::from_elem::<alloc::alloc::Global>` | 0 | 1,080 | +1,080 | 0.2% |
| `core::ptr::drop_glue::<core::cell::RefCell<bitbm25::scan::Adjacency>>` | 0 | 720 | +720 | 0.1% |
| `core::ptr::drop_glue::<core::option::Option<std::collections::hash::map::IntoValues<alloc::vec::Vec<u8>, bitbm25::agg::Entry>>>` | 500 | 0 | -500 | -0.1% |
| `core::ptr::drop_glue::<core::iter::adapters::chain::Chain<std::collections::hash::map::IntoValues<u64, bitbm25::agg::Entry>, std::collections::hash::map::IntoValues<alloc::vec::Vec<u8>, bitbm25::agg::Entry>>>` | 420 | 920 | +500 | 0.1% |
| `core::ptr::drop_glue::<bitbm25::scan::Scan>` → `core::ptr::drop_glue::<bitbm25::scan::Scan<false>>` | 1,160 | 720 | -440 | -0.1% |
| `<bitbm25::scan::Scan>::new` → `<bitbm25::scan::Scan<false>>::new` | 18,140 | 17,860 | -280 | -0.1% |
| 6 other functions | | | +78 | 0.0% |
| Total | 6,754,293,896 | 6,754,795,414 | +501,518 | 100% |

Run alone, the allocator's lines differ by 20 instructions or less. The difference (+501,518) is
Part A's: the per-row work counts 750,240 more and `visit_tree` 249,880 less.

Three groups of lines in these two tables are functions that the head's missing symbols name
differently ("One limit stays", above):

- At the head, `bitbm25::scan::emit::<false>` ends in a tail jump (`jmp *0x20(%rax)`) into the
  `Sink::Blocks` closure, which is `aggregate_by::{closure#19}`. Callgrind counts the closure as
  part of `emit`. `visit_tree` calls the closure 31,260 times at fd58fc6 and `emit` 31,260 times at
  the head. At fd58fc6, `emit` is inlined into `visit_tree`. The table puts them on one line.
- `bitbm25::agg::canon_into` enters `<bitbm25::value::Value>::encode` by a tail jump at both
  revisions. At fd58fc6 they are two lines, at the head one. Their sum is 158,000,000 on both
  sides, so the table leaves them out.
- The three lines of the stable sort in `Groups::finish` (callgrind's recursion levels) sum to the
  same on both sides: 10,700,054 in the whole run, 10,798,509 alone. The table leaves them out.

## Notes on the run

- **The container restarted once, at about 00:30.** It stopped every process. Lost: the first
  bench_v2 attempt (two pairs, after 2.5 hours, near the end of its `tin` workloads) and the
  build of the second engine pair. Kept: every completed result file. After the restart, bench_v2
  ran again from its start, alone on the machine, and then the engine steps that were not complete.
- **The restart moved the session to another host.** fd58fc6 / 7262d7e (all of it) and the queries
  of fd58fc6 / the head ran on the first host (family 6 model 207, as the pilot's). bench_v2, the
  build of fd58fc6 / the head, all of 7262d7e / the head, and the profiles ran on the second host
  (family 6 model 173). Both sides of a pair always ran on one host. Valgrind gives the program a
  fixed CPUID for each feature level, so the host should not change a count. The data agree:
  - On the second host, fd58fc6's bench_v2 counts equal the pilot's (on a host of the first
    model) to the instruction on 61 of 109 rows. The others differ by at most 3,267 instructions
    (covered/two-keys/agg, 0.00005%), except covered/percentile-cont/agg (+62,520 of 2.7 billion,
    0.0023%).
  - fd58fc6's build counts 223,485,753,920 on the first host and 223,485,753,952 on the second.
  - The same 7262d7e and head binaries count at most 0.00082% apart between the hosts (phrase/top10).
    Both move by the same amount, so the ratio does not change.
- **The first attempt ran bench_v2 and the engine at once** (8 callgrind processes on 4 vCPUs). Load
  does not change a callgrind count; only wall time.
- **Memory:** a bench_v2 run under callgrind used about 930 MB, a `bench run` about 270 MB. After the
  restart, a sample once a minute never showed less than 11.7 GB free. Before it, the samples were by
  hand (11.2 GB free at 22:33); none covers the minutes before the restart, so its cause is not known.
- **Wall times:** builds 3 min 13 s (fd58fc6), 2 min 12 s and 2 min 6 s (incremental); corpus
  download about 2 min, extraction 2 min 38 s. Engine, fd58fc6 / 7262d7e: 82 min (beside the first
  bench_v2 attempt). bench_v2 after the restart: 58 min (4 runs at once, alone).
  Engine, fd58fc6 / the head: queries 54 min (beside the first bench_v2 attempt), build
  14 min. Engine, 7262d7e / the head: 48 min (beside the first profiles). Profiles: about 13 min a
  row for the first four (both sides at once, stopped after the row); covered/two-keys/agg alone
  30 min (beside the `detalloc` check); the whole runs for covered/two-keys/agg 57 min (both sides
  at once, alone on the machine).

## Files not committed

The binaries, the corpus, the segment, the run files (`$X/runs/engine-*.txt`, `$X/runs/v2-*`) and
the callgrind dumps stay on the session's machine. The tables above hold every count in the run
files.
