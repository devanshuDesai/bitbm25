# x86-64 Lanes: SSE in place of the scalar fallback

`Lanes` (`src/scan.rs`) holds a saturating u8 sum per row of a 64-row block. The ranked path adds
each scoring term's bound to the rows holding it (`add`), drops a block once no row can reach the
threshold (`any_reaching`), and keeps the rows that can (`reaching`). aarch64 has a NEON
`Lanes`; every other target, x86-64 included, had a scalar `[u8; 64]` with no `#[inline]`. This change gives x86-64 its own SIMD `Lanes` and leaves aarch64's code as it was
(byte for byte, below).

## Why

The cloud pilot (`docs/cloud-pilot.md` on `cloud-pilot`) counted `wave3` (fd58fc6) against Part A
(b1ffea2) on x86-64 Linux with callgrind: engine or/top10 at 1.0093 (the laptop's aarch64: 0.9817)
and 19 of bench_v2's 50 top10 workloads over 1.005, most at 1.02 to 1.027, with count workloads
flat. It traced the difference to `Lanes::any_reaching`, inlined at fd58fc6 and called out of line
at b1ffea2, and to `ranked_block` around the call. Part A made the scan generic over a counting
flag (`const C: bool`), so the scan compiles twice, and LLVM's x86-64 inliner stopped inlining the
scalar `any_reaching` into either copy.

The same happens in x86_64-apple-darwin builds here (rustc 1.100.0 0ef1bc386, release profile,
`target-cpu=x86-64-v2` from `.cargo/config.toml`): see the table under "Code generation".

## What changed

- **x86-64 with SSSE3** (`#[cfg(all(target_arch = "x86_64", target_feature = "ssse3"))]`; x86-64-v2
  has it, so the configured build always takes this path; no runtime detection): NEON's layout,
  four 16-byte vectors, one byte per row (row `16c + i` in byte `i` of vector `c`).
  - `add(rows, weight)`: the mask goes to a vector (`movq`), each lane takes its row's byte of it
    (`_mm_shuffle_epi8` with NEON's `SPREAD` table), then its own bit (`_mm_and_si128` and
    `_mm_cmpeq_epi8` against `BIT`), and the lanes that hold it gain `weight` with
    `_mm_adds_epu8`.
  - `any_reaching(need)`: a `_mm_max_epu8` tree over the four vectors, then one
    `max(m, need) == m` compare and `_mm_movemask_epi8`.
  - `reaching(need)`: the same compare on each vector; the four 16-bit `_mm_movemask_epi8` results
    are the mask's four quarters.
  - All `#[inline]`, as NEON's are.
- **Other targets** keep the scalar fallback (also x86-64 built without SSSE3), its methods now
  `#[inline]` too.
- **aarch64**: nothing; its `Lanes` is untouched.

What LLVM makes of `add` (x86-64-v2, from the disassembly of `ranked_block` at the head): the
spread becomes `punpcklbw` once and a `pshuflw`/`pshufhw` plus `pshufd` per vector (cheaper than
`pshufb` for these constant patterns), and the add-where-set becomes `paddusb` then `pblendvb`
(SSE4.1). 31 instructions an add, the four sums in registers across the term loop; `any_reaching`
inlined is 15.

## Tests

`scan::lanes_tests` (beside `Lanes`, `#[cfg(test)]`) runs whichever `Lanes` the target compiles:

- `lanes_match_a_scalar_model`: 3000 sequences of up to 48 adds against 64 plain saturating u8
  counters. Masks: all-zero, all-ones, one row, one byte, sparse, dense, `0x55..`, `0xaa..`, row 63,
  row 0, random. Weights: 0, 1, 2, 127, 128, 129, 254, 255, small (many distinct sums before
  saturating), random. After every add, `reaching` and `any_reaching` are compared for `need` 0, 1,
  2, 127, 128, 129, 199, 200, 201, 254, 255, a random one, and a random row's sum and that sum + 1.
- `each_row_has_its_own_lane`: row r sums to r + 1 (row 63 then saturates at 255); every `need`
  from 0 to 255, so a lane read for the wrong row shows directly.

Test first: the tests passed against NEON (native) and the x86-64 scalar fallback (Rosetta) as
they were, and failed (both) when the fallback's add wrapped instead of saturating. They then
failed against an SSE stub and pass against the SSE `Lanes`. Three SSE mutants fail both tests:
`_mm_add_epi8` in place of `_mm_adds_epu8` (wrapping), `_mm_max_epi8` in place of `_mm_max_epu8`
(a signed compare), and two `SPREAD` rows swapped (lanes read the wrong mask bytes). With
`RUSTFLAGS="-C target-cpu=x86-64"` (no SSSE3) the fallback compiles on x86-64 and passes.

### The whole suite

`cargo test --offline --no-fail-fast` at 1d18e96, natively (aarch64: the NEON `Lanes`) and with
`--target x86_64-apple-darwin` (under Rosetta: the SSE `Lanes`), each in its own target directory,
while other jobs held the laptop's load average between 35 and 200:

| Test binary | aarch64 | x86-64 (Rosetta) |
|---|---|---|
| lib (unit tests) | 199 passed, 4 failed | 196 passed, 7 failed |
| tests/analysis | 34 passed, 3 failed | 34 passed, 3 failed |
| tests/contract | 50 passed | 50 passed |
| tests/covering | 41 passed | 41 passed |
| tests/covering_memory | 1 ignored | 1 ignored |
| tests/execution_scale | 14 passed | 14 passed |
| tests/foundation | 62 passed | 62 passed |
| tests/functions | 41 passed | 41 passed |
| tests/golden | 2 passed | 2 passed |
| tests/memory | 5 passed | 5 passed |
| tests/query_language | 17 passed, 1 failed | 17 passed, 1 failed |
| tests/query_shape | 13 passed | 13 passed |
| tests/stats | 2 passed | 2 passed |
| doc tests | none | none |
| total | 480 passed, 8 failed, 1 ignored | 477 passed, 11 failed, 1 ignored |

Every failure is a wall-clock assert (`elapsed()` under 1 to 10 s), in tests of parsing,
planning, analysis and highlighting; aarch64's 8 are among x86-64's 11, though aarch64's `Lanes`
did not change. The 11 (lib: `highlight::tests::stacked_highlights_are_bounded`,
`query::tests::{long_words_split_in_linear_time, tin_linear_time, wildcards}`,
`tests::{huge_tree_queries_plan_in_linear_time, pattern_limits}`,
`tin::tests::pathological_text_is_refused`; analysis: `synonyms::huge_alternative_lists_refuse_quickly`,
`synonyms::many_rules_take_linear_time`, `regex_matches`; query_language:
`review::patterns_counted_before_compiling`), rerun alone with the same builds
(`--exact --test-threads=1`, load average about 40): all pass on both but three that sit near their
limit on this machine. x86-64 `tests::pattern_limits` (2 s): 2.29 s, then 1.56, 1.54 and 1.73 s.
aarch64 `query::tests::wildcards` (2 s): 2.28 s, then 0.84, 1.52 and 1.81 s. x86-64
`synonyms::many_rules_take_linear_time` (3 s, debug code translated by Rosetta): 3.05, 3.08 and
3.44 s, then 2.06 s; it expands 100,000 synonym rules and runs no scan (aarch64: 1.27 s).

## Code generation (x86-64)

Release `bench` built for x86_64-apple-darwin at each revision, each in its own target directory;
`objdump -d -C`. bench_v2's copies of these functions are the same size with the same calls
(but fd58fc6's `rank_tree`: 6740). Byte-SIMD counts are those `Lanes` compiles to (`pshufb`,
`pand`, `pcmpeqb`, `paddusb`, `pmaxub`, `pmovmskb`, `por`).

| | fd58fc6 (`wave3`) | 7262d7e (`wave4`) | 1d18e96 (this branch) |
|---|---|---|---|
| `Lanes` methods out of line | none | `any_reaching` (19 instructions + call) | none |
| calls to `Lanes` from the ranked path | none | one in each `ranked_block` (`Scan<false>`, `Scan<true>`) | none |
| `ranked_block` (`ranked_or_block` inlined) | 719 instructions | 753 (`<false>`), 826 (`<true>`) | 733 (`<false>`), 835 (`<true>`) |
| its byte SIMD | 8 pmaxub, 5 pcmpeqb, 1 pmovmskb, 6 por, 1 pshufb: the scalar `any_reaching` vectorized by LLVM over the sums in memory; `add` a scalar loop | 4 pmaxub, 4 pcmpeqb, 6 por (`reaching`); `add` a scalar loop | 8 paddusb, 17 pcmpeqb, 12 pmaxub, 9 pmovmskb, 8 pand, 3 pshufb: both `add`s, `any_reaching`, `reaching` |
| `rank_tree` / `rank_tree_in` (its `Lanes`: `add`, `reaching`) | 6722 (one copy) | 4095 / 4258 | 4101 / 4273, with 8 paddusb |
| `run` / `run_in` | 4178 | 4185 / 4868 | 4185 / 4868 (identical to 7262d7e) |

Function by function (addresses and pc-relative offsets normalized), x86-64 `bench` at 1d18e96
against 7262d7e: 2722 functions identical; 4 differ (`ranked_block` and `rank_tree_in`, both
copies of each); `Lanes::any_reaching` is gone.

What each `Lanes` call costs, read off that disassembly:

| Call | fd58fc6 | 7262d7e | 1d18e96 |
|---|---|---|---|
| `add` | 3, then 10 per row holding the term (a `tzcnt` loop over the sums in memory) | the same | 31, whatever the rows (the four sums stay in registers) |
| `any_reaching` | 16, inlined (LLVM vectorized the scalar loop) | 32: 13 at the call site, 19 in the callee | 15, inlined |
| `reaching` | about 540: LLVM vectorized the scalar `filter`/`fold` into a 16-trip loop of 33 instructions, 4 rows a trip | the same | 22 |

So the SSE `add` is ahead of the fallback's from 3 rows on and behind at 1 or 2 (31 against 13 or
23); `any_reaching` is back to what fd58fc6 paid; `reaching` is 25 times cheaper.

### What that should do to the x86-64 count (an estimate, not a count)

Calls per workload counted by an instrumented aarch64 build (the calls are the same on either
architecture; scratch code, not committed) on the laptop's gate inputs (the engine's 250k segment
and ParadeDB's queries; bench_v2 over the 100k-line corpus prefix), times the per-call costs
above. A share is of the workload's aarch64 instruction count, only to give the scale: x86-64's
totals are not known here (the engine's are one pass less the segment's open, about 142M for
or/top10 and 498M for phrase/top10, each ±10%; bench_v2's are its own per-workload counts).
`new` is left out (four zeroed vectors against four stored ones).

| Workload (one pass) | Adds | Rows per add | `any_reaching` | `reaching` | head − fd58fc6 | head − 7262d7e | 7262d7e − fd58fc6 | Pilot, b1ffea2 / fd58fc6 |
|---|---|---|---|---|---|---|---|---|
| engine or/top10 | 132,090 | 6.7 | 124,245 | 11,785 | −11.36M (−8.0%) | −13.35M (−9.4%) | +1.99M (+1.4%) | 1.0093 |
| engine phrase/top10 | 1,038 | 64.0 | 1,038 | 1,038 | −1.17M (−0.2%) | −1.19M (−0.2%) | +0.02M (+0.0%) | 1.0007 |
| two-field/order-field/top10 | 60,220 | 7.0 | 55,124 | 6,435 | −5.92M (−8.7%) | −6.80M (−10.0%) | +0.88M (+1.3%) | 1.0221 |
| two-field/other-field/top10 | 59,583 | 7.0 | 54,531 | 6,638 | −6.01M (−8.8%) | −6.88M (−10.1%) | +0.87M (+1.3%) | 1.0229 |
| two-field/both/top10 | 116,023 | 7.4 | 95,338 | 8,572 | −9.92M (−8.0%) | −11.45M (−9.2%) | +1.53M (+1.2%) | 1.0270 |
| covered/price<100.00/top10 | 152,777 | 10.1 | 138,884 | 39,797 | −31.97M (−19.1%) | −34.20M (−20.5%) | +2.22M (+1.3%) | 1.0203 |
| covered/price-in/top10 | 50,168 | 33.7 | 22,797 | 19,471 | −25.60M (−0.4%) | −25.96M (−0.4%) | +0.36M (+0.0%) | 1.0002 |
| sparse-field/top10 | 11,529 | 2.2 | 11,022 | 3,029 | −1.51M (−4.2%) | −1.69M (−4.7%) | +0.18M (+0.5%) | 1.0072 |
| filtered/leaf-and-int<100/top10 | 150,860 | 10.0 | 136,767 | 40,317 | −31.85M (−24.9%) | −34.04M (−26.6%) | +2.19M (+1.7%) | 1.0236 |
| filtered/leaf-and-int<1000/top10 | 60,220 | 7.0 | 55,124 | 6,435 | −5.92M (−8.6%) | −6.80M (−9.9%) | +0.88M (+1.3%) | 1.0220 |
| one-field/or-of-leaves/top10 | 60,220 | 7.0 | 55,124 | 6,435 | −5.92M (−8.6%) | −6.80M (−9.9%) | +0.88M (+1.3%) | 1.0225 |
| one-field/and-of-leaves/top10 | 47 | 62.8 | 47 | 47 | −0.05M (−0.2%) | −0.05M (−0.2%) | +0.00M (+0.0%) | 1.0004 |
| tin/slop2/top10 | 1,518 | 24.3 | 0 | 759 | −0.72M (−0.3%) | −0.72M (−0.3%) | +0.00M (+0.0%) | 0.9943 |
| tin/near5/top10 | 1,762 | 23.3 | 0 | 881 | −0.82M (−0.3%) | −0.82M (−0.3%) | +0.00M (+0.0%) | 0.9953 |
| tin/then0-then3/top10 | 168 | 37.2 | 0 | 56 | −0.09M (−0.0%) | −0.09M (−0.0%) | +0.00M (+0.0%) | 0.9936 |
| tin/near10-in-first100/top10 | 1,630 | 23.2 | 0 | 815 | −0.75M (−0.3%) | −0.75M (−0.3%) | +0.00M (+0.0%) | 0.9959 |
| tin/enclosed-by-near20/top10 | 366 | 35.6 | 0 | 122 | −0.18M (−0.1%) | −0.18M (−0.1%) | +0.00M (+0.0%) | 0.9936 |
| tin/phrase-prefix/top10 | 4,634 | 59.1 | 0 | 4,634 | −5.01M (−0.0%) | −5.01M (−0.0%) | +0.00M (+0.0%) | 0.9407 |
| tin/fuzzy2~/top10 | 2,586 | 3.1 | 64 | 2,550 | −1.33M (−0.1%) | −1.33M (−0.1%) | +0.00M (+0.0%) | 0.9592 |

The last column is what the pilot counted on x86-64 for Part A against `wave3` (its corpus and
queries; the engine rows are its `bench` gate). No `Lanes` call at all, on these inputs, in
one-field/and-leaf, tin/phrase2, tin/phrase3, tin/prefix4, tin/suffix3, tin/matches, tin/range,
tin/a* and tin/a*-and-b* (top10). The pilot had tin/matches at 1.0213 and tin/prefix4 at 1.0056:
if those stay over on the count, the cause is elsewhere (`ranked_block` itself is now 733 and 835
instructions against fd58fc6's 719, for instance). The run that counted the calls was stopped
before the qs-* and covered/* workloads after price-in (to free the machine for a gate), so
qs-const, qs-cmp/or4, covered/int<100, covered/ts-range and the covered array and range
workloads have no estimate here.

The 7262d7e − fd58fc6 column is the pilot's regression as this model sees it: the same sign and
a like size (+1.4% against the pilot's +0.93% on or/top10, +1.3% against +2.2% on two-field and
one-field/or-of-leaves; the pilot's counts also hold the spills around the call, on another
corpus).
Most of the gain is `reaching`. The SSE `add` loses only where adds hold 1 or 2 rows: or/top10's
adds hold 1 row in 40% of cases, 2 in 18%, 3 in 10%, 6.7 on average (some hold all 64);
sparse-field's hold 2.2 on average, and it still comes out ahead on `reaching`.

## aarch64: unchanged

`bench` and `bench_v2`, release, built at 7262d7e and at 1d18e96 (each from its own source tree
and target directory) and compared section by section (`otool -s`):

| | `bench` | `bench_v2` |
|---|---|---|
| `__TEXT,__text` | identical (459,872 words) | identical (562,672 words) |
| functions, addresses normalized | 2658 of 2658 identical | 3213 of 3213 identical |
| other `__TEXT` and `__DATA` sections | identical | identical |
| `__DATA_CONST,__const` | 134 words differ, each by +160 | 134 words differ, each by +160 |

The 134 words are panic locations' line numbers in `src/scan.rs`: the branch adds 162 lines and
removes 2 above them. The binaries' UUIDs differ too. The machine code is the same, so the aarch64
instruction gate passes by identity and was not run.

## The count a cloud x86-64 session still owes

The estimate above is a model. To count, with the pilot's callgrind port (on `cloud-pilot`: the
Linux files in `bench/det/` and bench_v2's Linux counter in `examples/bench_v2.rs`), from a clone
of the repository in bash:

```sh
# 0. RUSTFLAGS in the environment replaces .cargo/config.toml's target-cpu=x86-64-v2: x86-64 Linux
#    then builds without SSSE3 or POPCNT, and Lanes falls back to scalar code
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
git fetch origin cloud-pilot wave3 wave4 piece-x86-lanes
X=$(cd .. && pwd)/x86gate; mkdir -p $X/bins $X/runs
git worktree add --detach ../det origin/cloud-pilot           # bench/det's Linux port
(cd ../det && sh bench/det/build.sh)                          # ../det/target/det/{measure,fixseed.so,detalloc.so}

# 1. bench and bench_v2 at each revision (examples/ is the same at all three; bench_v2 takes the
#    pilot's Linux counter)
H=$(git rev-parse --short=7 origin/piece-x86-lanes)           # engine code as at 1d18e96; later commits are docs
for rev in fd58fc6 7262d7e $H; do
  git worktree add --detach ../src-$rev $rev
  git show origin/cloud-pilot:examples/bench_v2.rs > ../src-$rev/examples/bench_v2.rs
  (cd ../src-$rev && cargo build --release --example bench --example bench_v2)
  mkdir -p $X/bins/$rev && cp ../src-$rev/target/release/examples/bench ../src-$rev/target/release/examples/bench_v2 $X/bins/$rev/
done
# check: Lanes out of line at 7262d7e only; the SSE Lanes in the head's binary
for rev in fd58fc6 7262d7e $H; do echo "$rev: $(nm -C $X/bins/$rev/bench | grep -c 'Lanes>::') Lanes symbols, $(objdump -d $X/bins/$rev/bench | grep -c paddusb) paddusb"; done
# x86_64-apple-darwin builds give: fd58fc6 0 and 0; 7262d7e 1 and 0; head 0 and 32 (Linux's may differ a little)

# 2. corpus and queries: docs/cloud-pilot.md, "The corpus and query files" (on cloud-pilot), into $X/data
G=$X/data/gate                                                # corpus.txt, q-{or,and,phrase,empty,v2}.tsv
$X/bins/fd58fc6/bench build $G/corpus.txt 250000 $X/seg       # the segment, built by the base as the pilot did

# 3. engine: 6 workloads, then the build. Callgrind is deterministic (A/A spread 0.00005% or
#    less), so 2 pairs a workload and 1 for the build are enough. Three pairs of revisions.
cd ../det
export DET_JOBS=4 DET_WARMUP=0
B=$X/bins
for pair in "fd58fc6 7262d7e" "fd58fc6 $H" "7262d7e $H"; do
  set -- $pair
  for k in or and phrase; do for m in top10 count; do
    python3 bench/det/ab.py 2 \
      "REPS=60 MODE=$m WARM=0 $B/$1/bench run $X/seg $G/q-$k.tsv /dev/null" \
      "REPS=60 MODE=$m WARM=0 $B/$2/bench run $X/seg $G/q-$k.tsv /dev/null" \
      "MODE=$m WARM=0 $B/$1/bench run $X/seg $G/q-empty.tsv /dev/null" \
      "MODE=$m WARM=0 $B/$2/bench run $X/seg $G/q-empty.tsv /dev/null" > $X/runs/engine-$1-$2-$k-$m.txt 2>&1
  done; done
  python3 bench/det/ab.py 1 "$B/$1/bench build $G/corpus.txt 250000 /dev/null" \
    "$B/$2/bench build $G/corpus.txt 250000 /dev/null" > $X/runs/engine-$1-$2-build.txt 2>&1
done
tail -n 3 $X/runs/engine-*.txt

# 4. bench_v2, one run a side (about 100 minutes a run under callgrind); its top10 rows are the
#    ones owed. Both pairs at once: 4 runs on 4 vCPUs.
for base in fd58fc6 7262d7e; do
  DET_JOBS=2 python3 bench/det/v2ab.py 1 "$B/$base/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" \
    "$B/$H/bench_v2 $G/corpus.txt 100000 $G/q-v2.tsv" --out $X/runs/v2-$base > $X/runs/v2-$base-$H.txt 2>&1 &
done; wait
grep /top10 $X/runs/v2-*-$H.txt
```

Thresholds as on the laptop: queries ≤ 1.005, builds ≤ 1.03 of the base. What to look for: or/top10
and the top10 rows the pilot had over 1.005 (two-field, filtered, one-field/or-of-leaves,
qs-const, qs-cmp/or4, covered/int<100, covered/ts-range, covered/price<100.00, tin/matches,
tin/prefix4) at or under fd58fc6. The estimate expects that wherever `Lanes` is called; tin/matches
and tin/prefix4 make no `Lanes` call on the laptop's inputs, so they are the ones to watch. The
build and the count workloads should not move (the build does not use `Lanes`; counts do not
rank). If a workload is over, one callgrind run a side with `REPS=1` and `callgrind_annotate` says
which function holds it, as in the pilot.

## Left as they were

- Other kernels are NEON-only with a scalar fallback on x86-64: `add_bounds` and `next_reaching`
  in `src/scan.rs`, and the byte spread behind `seg.rs`'s `SPREAD` table (x86-64 builds warn that
  it and a `mut` in `next_reaching` are unused). The same treatment would apply.
- A transposed lane layout (row `8k + i` in vector `i / 2`, byte `8 * (i % 2) + k`) would make the
  spread one broadcast shared by the four vectors (about 24 instructions an add instead of 31, and
  so ahead of the fallback from 2 rows on) at the cost of an unshuffle in `reaching`. Not done: it
  departs from the NEON layout, and the count above should come first.
