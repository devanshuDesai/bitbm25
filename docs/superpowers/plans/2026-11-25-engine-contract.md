# Engine Contract Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The bitbm25 engine's public API becomes the engine contract: ids only, opaque versioned bytes, a host visibility trait, a typed query with TIN's grammar. A conformance suite in `tests/` checks every promise through that API alone.

**Architecture:** The crate's public surface shrinks to the contract's types (`Segment`, `Builder`, `Exclusion`, `Part`, `Search`, `Cursor`, `Visibility`, `Merge`, `merge_plan`, `Query`, `Matcher`, `Analyzer`). Everything row-shaped (`row_of`, `id(row)`, `SegView`, `Order`) becomes `pub(crate)`. The scoring loop, posting forms and file layout don't change, except the exclusion format, which is new. `Collection` and the Python module move onto the public API.

**Tech Stack:** Rust 2021 (Homebrew cargo 1.99), the existing crates (`memmap2`, `crc32fast`, `regex`, `rust-stemmers`, `unicode-*`, `stop-words`), Docker for Lead, Miri (nightly through rustup, on the external volume).

**Spec:** `docs/superpowers/specs/2026-11-25-engine-contract-design.md`. Read it before any task. Section names below refer to it. The extension spec (`2026-11-20-postgres-extension-design.md`) is the first host; its query table and options table are part of this contract.

## Global Constraints

- One branch, `engine-contract`, in the worktree `/Volumes/ExternalData/repos/bitbm25-contract`. It is cut from `claude/fts-framework-e3d4ec`, with `pg-extension-design` merged in for the docs. `main` is not ported.
- Before each task, run `git log --oneline engine-contract..claude/fts-framework-e3d4ec`. If other sessions added commits there, merge them first, resolving conflicts toward the contract.
- Shell: `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo` in every shell. Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`, since the shell aliases those. Every download goes under `/Volumes/ExternalData`.
- The scoring loop, bound arithmetic and posting forms are not touched. In-process speed on `synthetic-500000` stays within 5% (Task 11 measures it).
- The contract types are `Send + Sync + 'static` as the spec says. No global state, no environment variables, no printing, no signal handlers. Files only under paths a host passes.
- `panic = "unwind"` in every profile. Host closures are called only from the calling thread.
- Every public options or result struct is `#[non_exhaustive]`, and so is `Query`. All fallible calls return `io::Result`, with the kinds in the spec's error table.
- Exactness: each score within 1e-5 of the oracle's (relative, floor 1.0). Pruned results equal unpruned ones bit for bit. Ties go to the lower id.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push unless asked.
- The machine has 16 GB of RAM and is shared. Tests use corpora of at most 50,000 rows. The only larger run is Task 11's benchmark.

## Review Focus

1. **Every id at once:** 0, `u64::MAX`, gaps of 2^16, added in descending order, across parts that reuse ids. The ranking and the counts are right, and nothing overflows near `u64::MAX`. Test: `ids::extreme_and_reused` in Task 8.
2. **An empty segment, and a segment where every row is excluded.** Search, count, cursor, merge and `merge_plan` all work on them. A merge whose only input is fully excluded writes a valid zero-row segment. Test: `empty::everything_on_nothing` in Task 9.
3. **A query with no terms left after analysis** (`"!!"`, stopwords only, `[]` refused). It matches nothing everywhere: `top_k`, `count`, the cursor, `for_each` and `Matcher`. Test: `text::empty_queries` in Task 8.
4. **Visibility answers that change between calls:** `all_visible` says true for a range once and false for the same range later. The count stays exact, and no row inside any true range reaches `count_visible`. Test: `visibility::fickle_host` in Task 8.
5. **A writer that fails partway** (disk full after N bytes) in `Builder::write_to`, `Merge::write_to` and `Exclusion::write_to`. The error comes back with its own kind, and the scratch directory is left empty. Test: `bytes::failing_writer` in Task 10.

---

## Files

- `Cargo.toml`: features `oracle` and `lab`, the self dev-dependency, `panic = "unwind"` (Task 2).
- `src/oracle.rs`: the brute-force reference and the random corpora and queries, public behind `oracle` (Task 2).
- `src/lib.rs`: module wiring, `Params`, the `Search`/`Cursor`/`Visibility` API (Task 8), `Merge` and `merge_plan` (Task 9), `Incompatible` (Task 10), the Python module (Task 11).
- `src/analyzer.rs`: the switches, `FromStr`/`Display`, `ANALYSIS_VERSION` (Task 4).
- `src/query.rs`: `#[non_exhaustive]`, `parse_tin`, `Matcher` (Task 5).
- `src/seg.rs`: `Segment`, `SegmentInfo`, `BuildOptions`, `Builder` (Task 6).
- `src/exclusion.rs`: `Exclusion` and its bytes (Task 7).
- `src/collection.rs`: moved onto the public API (Task 11).
- `tests/contract.rs`: the conformance suite, one `mod` per spec property (Tasks 2 to 10).
- `tests/memory.rs`: allocation bounds under a counting global allocator, in its own test binary (Tasks 6 and 9).
- `fixtures/tin-analysis/`: `corpus.txt`, `unicode.jsonl`, `whitespace.jsonl` (Task 3).
- `scripts/lead-fixtures.sh`: regenerates the fixtures from Lead (Task 3).
- `README.md`: the Rust section rewritten for the contract API (Task 11).

---

### Task 2: Features, the public oracle, the suite skeleton

(Task 1 is the extension's loading spike, in the extension plan. It doesn't depend on this one.)

**Files:**
- Create: `src/oracle.rs`, `tests/contract.rs`
- Modify: `Cargo.toml`, `src/lib.rs` (the `tests` module's reference helpers move out), `src/lab.rs` (gated)

**Interfaces:**
- Produces, behind `#[cfg(any(test, feature = "oracle"))] pub mod oracle`:
  - `pub fn score(rows: &[(u64, &str, bool /*excluded*/)], q: &Query, p: Params, a: &Analyzer) -> Vec<(u64, f64)>`. This is today's `brute_rows`, moved: every matching, unexcluded row, score descending then id ascending, with statistics over all rows.
  - `pub fn corpus(n: usize, seed: u64, max_len: u64) -> Vec<String>` and `pub fn random_query(seed: u64, depth: u32) -> Query`, moved.
  - `pub fn check_ranking(got: &[(u64, f32)], want: &[(u64, f64)], k: usize) -> Result<(), String>`. It applies the spec's tolerance rule: each score within 1e-5 (relative, floor 1.0), with scores inside the tolerance treated as ties. Today's `check_query` assertions move into it.
- `[features] oracle = []`, `lab = []`. `pub mod lab` exists only with `lab`. The `prof` feature stays.
- `[dev-dependencies] bitbm25 = { path = ".", features = ["oracle"] }`, so plain `cargo test` builds the suite with the oracle. This was tried with cargo 1.99 and works.
- `panic = "unwind"` set explicitly in `[profile.release]`, `[profile.dev]` and `[profile.test]`.

- [ ] **Step 1: Set up the branch and worktree.**
  ```bash
  cd /Volumes/ExternalData/repos/bitbm25
  git worktree add -b engine-contract /Volumes/ExternalData/repos/bitbm25-contract claude/fts-framework-e3d4ec
  cd /Volumes/ExternalData/repos/bitbm25-contract && git merge --no-edit pg-extension-design
  ```
  Expected: the merge adds only `docs/superpowers/`, with no conflicts.
- [ ] **Step 2: Write the failing test.** In `tests/contract.rs`, add `mod oracle { #[test] fn hand_computed_bm25() }`. Under `Analyzer::whitespace()` with default params, rows `(1, "a b")`, `(2, "a")`, `(3, "b b b")` and `Query::Term("a")`, `oracle::score` returns `[(2, 0.590862…), (1, 0.470003…)]`, each within 1e-12 of `ln(1.6) * 2.2 / 1.75` and `ln(1.6) * 2.2 / 2.2`.
- [ ] **Step 3: Run it to make sure it fails.** Run `cargo test --test contract`. Expected: FAIL to compile (no `bitbm25::oracle`).
- [ ] **Step 4: Move the helpers.** Move `brute_rows`, `corpus`, `random_query`, `edits`, `wild` and the scoring part of `check_query` into `src/oracle.rs`. The inline tests call `crate::oracle::*`. Gate `lab` and set the features and profiles above.
- [ ] **Step 5: Run everything.** Run `cargo test && cargo test --features lab && cargo build --release --features python`. Expected: PASS, and the inline test count is unchanged (25 in `lib.rs` before the move).
- [ ] **Step 6: Commit.** `git commit -m "Engine: public brute-force oracle behind a feature; conformance suite skeleton"`

### Task 3: Lead fixtures for TIN's default analysis

**Files:**
- Create: `scripts/lead-fixtures.sh`, `fixtures/tin-analysis/corpus.txt`, `fixtures/tin-analysis/unicode.jsonl`, `fixtures/tin-analysis/whitespace.jsonl`
- Modify: `tests/contract.rs` (`mod text`)

**Interfaces:**
- Produces two constants in `tests/contract.rs`, which the extension's option mapping copies verbatim:
  - `TIN_UNICODE = "standard case=fold accents=fold maxtoken=256"`;
  - `TIN_WHITESPACE = "whitespace case=fold accents=fold maxtoken=256"`.
- Each fixture line is `{"text": str, "terms": [str], "len": int}`. `len` is the row length Lead's scoring uses.

- [ ] **Step 1: Write `corpus.txt`,** one text per line, written by us (never copied from Lead's tests). At least 200 lines covering:
  - emoji: single, skin-tone modified, ZWJ sequences, flags, emoji next to letters;
  - tokens of 255, 256, 257, 600 and 3000 ASCII bytes, and 300-byte words of 2-, 3- and 4-byte characters;
  - CJK, Thai and Arabic runs;
  - apostrophes (straight and curly), possessives, contractions;
  - numbers with `.`, `,`, `-` and `:`; hyphens, underscores, slashes and URLs;
  - accents in NFC and NFD; mixed case; tabs and non-ASCII spaces;
  - stopword-only lines and empty-after-analysis lines.
- [ ] **Step 2: Write `scripts/lead-fixtures.sh`.**
  - It clones `https://github.com/planetscale/lead` into `/Volumes/ExternalData/repos/_ext/lead` if absent, and builds and runs it in Docker following Lead's README (Colima VM on the external volume). It never copies Lead's code into this repo.
  - For each line, under default options and under `tokenizer = 'whitespace'`, it records the terms from Lead's function that returns a text's terms (TIN documents `tokenize`). It records the length that function reports, or else the term count.
  - **If Lead has no such function, stop and report.** The spec's definition of TIN's default analysis would need revisiting.
  - The output is written sorted and stable, so reruns diff cleanly.
- [ ] **Step 3: Run the script and commit the fixtures' first version.** Run `scripts/lead-fixtures.sh`. Expected: both `.jsonl` files have one line per corpus line.
- [ ] **Step 4: Write the failing test** `text::default_analysis_matches_lead`. For each fixture, `TIN_UNICODE.parse::<Analyzer>()` (or `TIN_WHITESPACE`) `.terms(text)` equals `terms`, and its length equals `len`. On failure it prints the first 20 differing lines.
- [ ] **Step 5: Run it to make sure it fails.** Run `cargo test --test contract text::`. Expected: FAIL (the switches don't exist yet).
- [ ] **Step 6: Commit.** Mark the test `#[ignore = "analyzer switches land in Task 4"]` so the branch stays green, then `git commit -m "Engine: TIN analysis fixtures generated from Lead"`.

### Task 4: Analyzer switches, text form, analysis version

**Files:**
- Modify: `src/analyzer.rs`, `src/lib.rs` (re-export `ANALYSIS_VERSION`), `tests/contract.rs` (`mod text`)

**Interfaces:**
- `impl FromStr for Analyzer` (Err = `io::Error`, kind `InvalidInput`) replaces `Analyzer::parse`. `Display` writes the canonical form with every key, and `s.parse::<Analyzer>()?.to_string()` is a fixed point.
- The grammar is `<standard|whitespace> [case=fold|preserve] [accents=fold|preserve] [stem=<lang>] [stop=<lang>] [maxtoken=<4..=2692>]`.
  - Defaults under `standard`: `case=fold accents=fold maxtoken=256`.
  - Under `whitespace`: `case=preserve accents=preserve` and no split, so today's `whitespace` output is unchanged and the benchmark's oracle still holds.
  - `stem=` with `case=preserve` is refused.
- Emoji rule, always on under `standard`: a grapheme cluster holding an `Extended_Pictographic` code point, which UAX #29 word splitting drops, becomes its own term.
- `maxtoken=N` splits a longer term into pieces of at most N bytes on char boundaries, each piece a term. Where it splits, and how pieces count towards length, follows the Lead fixtures.
- `pub const ANALYSIS_VERSION: u32 = 1;` A comment above it says when to bump it: whenever any analyzer's output for any text changes.
- A row's length is the number of terms emitted. Today's code already does this; a test pins it.

- [ ] **Step 1: Write the failing tests** (inline in `analyzer.rs`):
  - `case_and_accent_switches`: `standard case=preserve` keeps `Café`; `standard accents=preserve` gives `café`; `whitespace case=fold accents=fold` gives `cafe`.
  - `emoji_are_terms`: `standard` on `"I ❤️ 🍕 pizza"` gives `["i", "❤️", "🍕", "pizza"]`, and `👩‍💻` is one term.
  - `long_tokens_split`: under `maxtoken=256`, a 600-byte ASCII word gives pieces of 256, 256 and 88 bytes. A 300-byte word of 3-byte characters never splits inside one.
  - `stemmer_needs_fold`: `"standard case=preserve stem=english".parse::<Analyzer>()` is `InvalidInput`.
  - `text_form_round_trips` for every combination of the keys.
  - `whitespace_unchanged`: `whitespace` gives today's output on `oracle::corpus(2000, 7, 40)`.
- [ ] **Step 2: Add contract test** `text::analyzer_text_forms` (round trip, refusals). Remove the `#[ignore]` from `default_analysis_matches_lead`.
- [ ] **Step 3: Run them to make sure they fail.** Run `cargo test analyzer:: && cargo test --test contract text::`. Expected: FAIL.
- [ ] **Step 4: Implement.** Use `unicode-segmentation`'s graphemes for the emoji rule. Add no dependency if its tables can tell `Extended_Pictographic`; otherwise add the smallest crate that exposes it. Where a Lead fixture disagrees with these unit tests, the fixture wins: change the unit test, and note it in the commit message.
- [ ] **Step 5: Run.** Run `cargo test`. Expected: PASS, including `default_analysis_matches_lead` for both tokenizers.
- [ ] **Step 6: Commit.** `git commit -m "Analyzer: case/accent switches, emoji terms, long-token split; FromStr text form; ANALYSIS_VERSION"`

### Task 5: Query: TIN grammar, `Matcher`, non-exhaustive

**Files:**
- Modify: `src/query.rs`, `src/highlight.rs` (callers of the renamed internals), `tests/contract.rs` (`mod text`)

**Interfaces:**
- `#[non_exhaustive] pub enum Query`, with the variants unchanged.
- `pub fn parse_tin(a: &Analyzer, text: &str) -> io::Result<Query>`: the extension spec's "Query language" table, exactly. Errors are `InvalidInput`, with the message naming the construct. `Query::parse` keeps the engine's own grammar, unchanged.
- `pub fn matcher(&self) -> io::Result<Matcher>`, and `pub struct Matcher`, `Clone + Send + Sync`, with `pub fn matches(&self, a: &Analyzer, text: &str) -> bool`. It analyzes `text` itself, and every pattern is compiled once when the `Matcher` is built.
- The present private `fn matcher(&self) -> Option<…>` (one pattern's matcher) is renamed `pattern(&self)`. `Query::matches(&[String])` and `Query::words` become `pub(crate)`.

- [ ] **Step 1: Write the failing tests** in `src/query.rs`, under `whitespace` unless stated, with `t` for a term:
  - `tin_juxtaposition_is_and`: `"a b"` gives `And[t(a), t(b)]`.
  - `tin_and_not`: `"a AND NOT b"` gives `And[t(a), Not(t(b))]`. `"NOT b"` and `"a NOT b"` are errors.
  - `tin_minus_is_not_negation`: under `standard`, `"-apple"` gives `t(apple)`; under `whitespace`, `t(-apple)`.
  - `tin_precedence`: `"a OR b c AND NOT d"` gives `Or[t(a), And[t(b), t(c), Not(t(d))]]`.
  - `tin_alternatives`: `"[a b c]"` and `"[a, b, c]"` give `Or[a, b, c]`; `"ALL OF [a b]"` gives `And[a, b]`; `"[]"` is an error.
  - `tin_contains`: `"CONTAINS a"` gives `t(a)`.
  - `tin_lowercase_keywords_are_terms`: `"a and b"` gives `And[t(a), t(and), t(b)]`.
  - `tin_multi_term_word_refused`: under `standard`, `"wi-fi"` errors with a message containing `phrases are not supported yet` and `wi AND fi`.
  - `tin_unsupported_constructs`: each of these errors with `not supported yet` and the construct's name: `"\"a b\""`, `a_b`, `a~2`, `a*`, `p?ach`, `a TO c`, `MATCHES a.*`, `a^2`, `a THEN/1 b`, `a NEAR/2 b`, `(a b) WITHIN 3`, `a ENCLOSES b`, `a IN FIRST 3 WORDS`, `AT LEAST 2 OF [a b c]` and `*`.
  - `tin_empty`: `""` and `"!!"` give `Or[]`; `"\"\""` is an error.
  - `tin_linear_time`: a 1 MB query parses in under 50 ms of instructions. Copy `huge_queries_take_linear_time`'s method.
  - `parse_unchanged`: every existing `Query::parse` test still passes untouched.
- [ ] **Step 2: Add contract test** `text::tin_parser`, which runs the same table through the public API.
- [ ] **Step 3: Run them to make sure they fail.** Run `cargo test query:: && cargo test --test contract text::`. Expected: FAIL.
- [ ] **Step 4: Implement `parse_tin`** as its own tokenizer and recursive-descent parser next to `Parser`. It shares `MAX_DEPTH` and the analyzer's word splitting. The refused constructs are detected in the tokenizer, before analysis. `AND NOT` is one binary operator at the tightest level.
- [ ] **Step 5: Implement `Matcher`** over today's `eval`, holding the compiled patterns.
- [ ] **Step 6: Run** `cargo test`. Expected: PASS.
- [ ] **Step 7: Commit.** `git commit -m "Query: TIN's subset as parse_tin; Matcher rechecks a row from its text; non_exhaustive"`

### Task 6: `Segment`, `SegmentInfo`, `BuildOptions`, `Builder`

**Files:**
- Modify: `src/seg.rs`, `src/lib.rs` (callers), `src/lab.rs`, `src/collection.rs` (compiles against the rename; moved properly in Task 11)
- Create: `tests/memory.rs`
- Modify: `tests/contract.rs` (`mod segments`)

**Interfaces:**
- `#[derive(Clone)] pub struct Segment(Arc<Index>)`, with today's `Index` kept as the private inner type.
  - `pub fn from_bytes(bytes: Arc<dyn AsRef<[u8]> + Send + Sync>) -> io::Result<Segment>`: O(1), refusing a buffer that is not 8-aligned (`InvalidInput`).
  - `pub fn open(path: impl AsRef<Path>) -> io::Result<Segment>`, `pub fn verify(&self) -> io::Result<()>`, `pub fn info(&self) -> SegmentInfo`.
  - `id`, `row_of`, `order`, `rows`, `size_bytes`, `save`, `write_to` and `build` become `pub(crate)`.
- `#[non_exhaustive] #[derive(Clone, Debug, PartialEq)] pub struct SegmentInfo { pub rows: u64, pub format_version: u32, pub params: Params, pub positions: bool, pub bytes: u64, pub tuning: String }`.
- `#[non_exhaustive] #[derive(Clone, Debug, Default)] pub struct BuildOptions { pub params: Params, pub analyzer: Analyzer, pub positions: bool, pub threads: usize, pub tuning: String }`. `threads` 0 means 1.
- Tuning text is space-separated `key=value`. The one knob today is `order=length|added`; `Order` becomes `pub(crate)`. An unknown key or value is `InvalidInput`. The segment records its tuning in the fields its header already has (the order). `info().tuning` writes back the canonical form, every knob included (`order=length`).
- `Builder`:
  - `pub fn new(o: BuildOptions) -> io::Result<Builder>`;
  - `pub fn add(&mut self, id: u64, text: &str) -> io::Result<()>`;
  - `pub fn rows(&self) -> usize`;
  - `pub fn memory_bytes(&self) -> usize`;
  - `pub fn interrupt(self, f: impl Fn() -> bool + Send + 'static) -> Builder`;
  - `pub fn finish(self) -> io::Result<Segment>`;
  - `pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>`, which writes the file format front to back with no seeks;
  - `Builder::order` and `Builder::positions` go, replaced by the options.
- The interrupt closure is polled every few thousand rows in `add` and between terms in `finish`/`write_to`. When it is true, the call returns `Interrupted`.

- [ ] **Step 1: Write the failing contract tests** in `mod segments`. `TUNINGS = ["", "order=length", "order=added"]`, and every test loops over it:
  - `round_trip`: `finish()` and `write_to(&mut Vec)` then `from_bytes` give equal `info()`, and both pass `verify`.
  - `unaligned_refused`: `from_bytes` on a buffer offset by one byte is `InvalidInput`.
  - `tuning_text`: `info().tuning == "order=added"` for `order=added`; `"order=length"` for `""`; `"order=sideways"` and `"color=red"` are `InvalidInput`.
  - `options_recorded`: rows, params, positions and bytes in `info()` match what was built.
  - `interrupt_build`: a closure that turns true after 100 adds makes `add` or `finish` return `Interrupted`.
- [ ] **Step 2: Write `tests/memory.rs`.** It installs a `#[global_allocator]` that wraps `System` and counts live and peak bytes in atomics. Every test in it first locks one shared `static SERIAL: Mutex<()>`, so tests never allocate concurrently. Tests:
  - `builder_memory_bytes_tracks_heap`: while adding `oracle::corpus(20000, 3, 60)`, the live heap growth after every 1,000 rows lies within [0.5x, 2x] of `memory_bytes()`, and `memory_bytes()` never decreases.
  - `clone_is_cheap`: cloning a segment of 50,000 rows allocates nothing.
- [ ] **Step 3: Run them to make sure they fail.** Run `cargo test --test contract segments:: && cargo test --test memory`. Expected: FAIL to compile.
- [ ] **Step 4: Implement.** Rename through the crate, so the inline tests keep passing against `Segment`. `SegView` temporarily becomes `(&Segment, &[u64])` until Task 8. `write_to` streams through the existing `Assembler`. If the header needs offsets that are known only at the end, compute them before writing; never seek.
- [ ] **Step 5: Run** `cargo test`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "Engine: Segment, SegmentInfo, BuildOptions with tuning text; Builder memory_bytes, interrupt, write_to"`

### Task 7: Exclusions

**Files:**
- Create: `src/exclusion.rs`
- Modify: `src/lib.rs`, `tests/contract.rs` (`mod exclusions`)

**Interfaces:**
- `#[derive(Clone)] pub struct Exclusion`, which is `Send + Sync`. Inside are a row bitset (`Arc<[u64]>`, one bit per row) and the segment's header CRC.
  - `pub fn excluded(&self) -> u64`;
  - `pub fn write_to(&self, out: &mut impl Write) -> io::Result<()>`.
- `impl Segment`:
  - `pub fn exclude(&self, base: Option<&Exclusion>, dead: impl FnMut(u64) -> bool) -> io::Result<Exclusion>`. It calls `dead` once per row not already in `base`, in row order. A `base` from another segment is `InvalidInput`.
  - `pub fn live_ids<'a>(&'a self, ex: Option<&'a Exclusion>) -> impl Iterator<Item = u64> + 'a`;
  - `pub fn exclusion_from_bytes(&self, bytes: &[u8]) -> io::Result<Exclusion>`.
- Byte layout (my call; the spec leaves it open), little-endian: `magic b"BBEX"`, `version: u32 = 1`, `segment header crc: u32`, `rows: u64`, `excluded: u64`, `ceil(rows/64)` words, and a trailing CRC32 of everything before it.
  - Wrong magic, length or CRC is `InvalidData`.
  - Another segment's CRC is `InvalidData` with the message `exclusion belongs to another segment`.
  - Another version is `Incompatible` (Task 10 adds the payload; until then, plain `InvalidData`).

- [ ] **Step 1: Write the failing contract tests** in `mod exclusions`, over `TUNINGS`:
  - `live_is_added_minus_excluded`: with random ids and a random dead set, `live_ids` as a set equals the added ids minus the dead ones.
  - `idempotent`: `exclude(Some(&e), same_predicate)` gives the same `excluded()` and bytes.
  - `dead_called_once_per_live_row`: the closure sees each non-excluded id exactly once and no excluded id.
  - `bytes_round_trip`: `exclusion_from_bytes(write_to(e)) == e` (by `excluded()` and `live_ids`).
  - `other_segment_refused`: the bytes loaded against a different segment are `InvalidData`.
  - `panicking_dead_unwinds`: a `dead` that panics on its 10th call unwinds out of `exclude` (`catch_unwind`), and the segment still searches and excludes correctly afterwards.
- [ ] **Step 2: Run them to make sure they fail.** Expected: FAIL to compile.
- [ ] **Step 3: Implement.** Use the segment's internal `id(row)` to call `dead`, which is what keeps row numbers out of the API.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Engine: Exclusion, built from host ids, with versioned bytes tied to its segment"`

### Task 8: `Search`, `Cursor`, `Visibility`

**Files:**
- Modify: `src/lib.rs` (the API; `top_k`, `top_k_exhaustive`, `count`, `for_each_match`, `expand`, `Cursor::new` and `SegView` become private or go), `src/oracle.rs` (`top_k_exhaustive`), `src/scan.rs` (only the count sink, to collect per-block id ranges), `tests/contract.rs`

**Interfaces:**
- `#[non_exhaustive] #[derive(Clone)] pub struct Part { pub segment: Segment, pub exclusion: Option<Exclusion> }`, with `Part::new(segment, exclusion)`. It is needed because the struct is non-exhaustive.
- `#[derive(Clone)] pub struct Search`, which is `Send + Sync + 'static` and owns `Vec<Part>`, the expanded query and the statistics.
  - `pub fn new(parts: Vec<Part>, q: Query) -> io::Result<Search>`. It runs `check`, expands patterns against the parts' lexicons, and computes statistics.
  - `pub fn interrupt(self, f: impl Fn() -> bool + Send + Sync + 'static) -> Search`. The closure must also be `Sync`, since `Search` is `Clone + Sync` and holds it in an `Arc` (my call; the spec's signature omits `Sync`).
  - `pub fn top_k(&self, k: usize) -> io::Result<Vec<(u64, f32)>>`;
  - `pub fn cursor(self) -> Cursor`;
  - `pub fn count(&self, vis: &mut impl Visibility) -> io::Result<u64>`;
  - `pub fn for_each(&self, f: impl FnMut(u64) -> ControlFlow<()>) -> io::Result<()>`.
- `pub struct Cursor`, which is `Send` and implements `Iterator<Item = io::Result<(u64, f32)>>`. It keeps today's doubling refills. A refill error is yielded as one `Err` item, and the cursor then ends.
- `pub trait Visibility { fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool; fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64>; }`, and `pub struct AllVisible;`, whose `all_visible` is always true.
- `#[cfg(feature = "oracle")] pub fn oracle::top_k_exhaustive(s: &Search, k: usize) -> io::Result<Vec<(u64, f32)>>`.
- **How `count` meets the spec's rule** (the grouping is my call; the rule is the spec's):
  1. While scanning, for each 64-row block with matches, ask `all_visible(min_id..=max_id)` over its matching, unexcluded ids.
  2. Keep each true range in a sorted interval set, and buffer the other blocks' ids.
  3. At the end, drop buffered ids that fall in any true range and count them as visible.
  4. Sort the rest, and pass them to `count_visible` in ascending chunks of at most 65,536 ids.
  5. Without `count_visible` calls (all answers true), the count is today's popcount path.

- [ ] **Step 1: Write the failing contract tests.** Each runs over `TUNINGS`, with 1, 3 and 7 parts of different average lengths:
  - `exactness::random`: 200 `oracle::random_query` trees with k in {1, 2, 10, 100, 1000}. `check_ranking(top_k, oracle::score, k)` passes, and `top_k` equals `oracle::top_k_exhaustive` bit for bit.
  - `splitting::same_rows_any_parts`: the same 5,000 rows as 1, 2 or 5 parts give identical `top_k` (scores compared bit for bit) and `count`.
  - `ids::extreme_and_reused` (Review Focus 1): ids 0, `u64::MAX`, `block << 16 | offset` shapes, added descending. An id excluded in one part and live in another comes back once, scored from the live part.
  - `exclusions::not_returned_but_counted`: excluded rows never come back, and a query's idf equals the oracle's with those rows included in N and df.
  - `visibility::exact_under_random_maps`: a test host with a random visible set, whose `all_visible` answers truthfully or, at random, false. It records every true range and every `count_visible` call. Checks:
    - the count equals the oracle's count over visible rows;
    - no id passed to `count_visible` lies in any recorded true range;
    - every other matching, unexcluded id is passed exactly once;
    - ids ascend within each call.
  - `visibility::fickle_host` (Review Focus 4): `all_visible` alternates true and false for the same range. The same four checks hold.
  - `visibility::all_visible_is_plain_count`: `count(&mut AllVisible)` equals the oracle's match count.
  - `cursor::prefixes_equal_top_k`: the first n items of `cursor()` equal `top_k(n)` for n in {1, 10, 11, 500}.
  - `cursor::outlives_handles`: build a `Search`, call `cursor()`, then drop every `Segment` and `Part` the test holds. The cursor still yields every match, and its length equals the oracle's count.
  - `for_each::once_and_breaks`: each match is visited once, and `Break` after 5 visits stops at 5.
  - `interrupts::search`: a closure true from the start makes `top_k`, `count` and `for_each` return `Interrupted`. One that turns true after the first refill yields an `Err(Interrupted)` item from the cursor, then `None`.
  - `text::matcher_agrees_with_search`: for 100 random queries and every row of the corpus, `matcher().matches(analyzer, text)` is true exactly for the rows `for_each` visits.
  - `text::empty_queries` (Review Focus 3): `parse_tin("!!")` and a stopword-only query give empty `top_k`, zero `count`, an empty cursor and `for_each`, and a `Matcher` true for no row.
  - `types::send_sync`: compile-time assertions that `Segment`, `Exclusion`, `Search` and `Matcher` are `Send + Sync + 'static`, and `Cursor` is `Send + 'static`.
- [ ] **Step 2: Run them to make sure they fail.** Expected: FAIL to compile.
- [ ] **Step 3: Implement** `Search` over today's `search`, `prepare` and `scan::run`. Inline tests move to the new API or become contract tests; delete any inline test the suite now covers.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Engine: Search builder over parts; owned Cursor; counts through a host Visibility"`

### Task 9: `Merge` and `merge_plan`

**Files:**
- Modify: `src/lib.rs` (`merged` behind `Merge`; `merge`, `merge_to` and `SegView` removed), `src/collection.rs` (uses `merge_plan`), `tests/contract.rs` (`mod merges`, `mod empty`), `tests/memory.rs`

**Interfaces:**
- `#[non_exhaustive] #[derive(Clone, Copy, Debug)] pub struct SegmentStats { pub rows: u64, pub excluded: u64, pub bytes: u64 }`, with `SegmentStats::new`.
- `pub fn merge_plan(segs: &[SegmentStats], rewrite_excluded_fraction: f64) -> Vec<Vec<usize>>`. Segments are given oldest first. It returns disjoint groups, each ascending and contiguous. A group of one only rewrites a segment whose `excluded / rows > rewrite_excluded_fraction`.
- `pub struct Merge`:
  - `pub fn new(parts: Vec<Part>) -> io::Result<Merge>`. Different k1/b, or mixed positions, is `InvalidInput`.
  - `pub fn memory_needed(&self) -> usize`;
  - `pub fn memory(self, bytes: usize) -> Merge`;
  - `pub fn scratch(self, dir: &Path) -> Merge`;
  - `pub fn interrupt(self, f: impl Fn() -> bool + Send + 'static) -> Merge`;
  - `pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>`.
- The output keeps the oldest input's tuning. Below `memory_needed()` it returns `OutOfMemory` before writing a byte.
- Scratch files, if any, go under `dir` with names starting `bitbm25-merge-`, and are removed before returning, on success or error. The temporary-directory spill moves from `merge_to` into this.
- `memory_needed()` is computed before the merge: the per-row arrays (`rows`, `new_of`) plus the largest term's live postings and positions, plus a fixed constant. The heap accounting in `tests/memory.rs` is what keeps this honest.

- [ ] **Step 1: Write the failing contract tests:**
  - `merges::equals_oracle_over_live_rows`: 3 parts with random exclusions, merged. A `Search` over the output equals `oracle::score` over the live rows, for 50 random queries. The output passes `verify`, and ids are kept.
  - `merges::keeps_tuning`: inputs `order=added` (oldest) and `order=length` give an output whose `info().tuning` is `order=added`.
  - `merges::refuses_mixed`: different k1/b, and mixed positions, are `InvalidInput`.
  - `merges::out_of_memory_first`: `memory(memory_needed() - 1)` gives `OutOfMemory`, and the writer received 0 bytes.
  - `merges::scratch_left_empty`, both after success and after a writer that fails halfway.
  - `merges::interrupted`: returns `Interrupted`, and scratch is empty.
  - `merges::plan_bounds`: simulate appends, applying `merge_plan` (fraction 0.2) after each and tracking each segment's rewrite count. After every step, segments ≤ 2·log2(rows) + 2, and the most rewrites any row has had ≤ 2·log2(rows) + 2. Sequences:
    - sizes 1000, 999, …, 1 (today's policy fails this one);
    - 10,000 appends of 1;
    - sizes 1 to 1000;
    - 500 seeded random sizes in [1, 10000];
    - alternating 1000 and 1.
  - `merges::plan_rewrites_excluded`: a segment at 25% excluded with fraction 0.2 is a group of one; at 15%, it isn't.
  - `empty::everything_on_nothing` (Review Focus 2): a zero-row segment, and a segment whose every row is excluded, work through `Search` (`top_k`, `count`, cursor, `for_each`), `Merge` and `merge_plan`. Merging the fully excluded one writes a valid zero-row segment.
- [ ] **Step 2: Add `merge_heap_within_budget` to `tests/memory.rs`.** Merge three 15,000-row parts with positions. Peak live heap minus the baseline before `write_to` stays within `max(memory, memory_needed())`, for `memory` = `memory_needed()` and `memory_needed() * 4`.
- [ ] **Step 3: Run them to make sure they fail.** Expected: FAIL.
- [ ] **Step 4: Implement `merge_plan`.** Its policy is the builder's choice, but it must pass every `plan_bounds` sequence. One that does: merge the newest suffix of segments whenever the oldest segment of that suffix holds no more live rows than all newer ones together, choosing the longest such suffix. Then `Collection::commit` calls `merge_plan` in place of its loop.
- [ ] **Step 5: Run** `cargo test`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "Engine: Merge with a heap budget and scratch dir; merge_plan with log bounds on segments and rewrites"`

### Task 10: Errors, versions, bytes, panics, environment

**Files:**
- Modify: `src/lib.rs` (`Incompatible`), `src/seg.rs` and `src/exclusion.rs` (version checks), `tests/contract.rs` (`mod bytes`, `mod panics`, `mod errors`)

**Interfaces:**
- `#[non_exhaustive] #[derive(Debug, Clone)] pub struct Incompatible { pub what: &'static str /* "segment" | "exclusion" */, pub found: u32, pub supported: RangeInclusive<u32> }`, implementing `Error + Display`. It is returned as `io::Error::new(InvalidData, Incompatible{..})`, so a host gets it with `e.get_ref().and_then(|e| e.downcast_ref::<Incompatible>())`.
- `pub const SEGMENT_FORMATS: RangeInclusive<u32>` and `pub const EXCLUSION_FORMATS: RangeInclusive<u32>`: the versions this build reads.

- [ ] **Step 1: Write the failing contract tests:**
  - `bytes::wrong_version_incompatible`: patch the version field of a segment, and of an exclusion. `from_bytes` and `exclusion_from_bytes` give `InvalidData` with an `Incompatible` payload naming `found`.
  - `bytes::flips_and_truncation`: flipping each of 2,000 random bytes, and truncating at 50 random lengths, is caught by `from_bytes` or `verify`, never a panic in either.
  - `bytes::unverified_no_ub`: queries over flipped but unverified bytes may error, panic (caught) or return wrong results. Run small cases under Miri (Step 4).
  - `bytes::failing_writer` (Review Focus 5): a writer that returns `ErrorKind::StorageFull` after N bytes, for N in {0, 1, 4095, 100,000}. `Builder::write_to`, `Merge::write_to` and `Exclusion::write_to` return that kind, and the merge's scratch dir is empty.
  - `panics::host_closures`: panicking `Visibility::count_visible`, `Visibility::all_visible`, `for_each`'s `f` and an interrupt closure each unwind out, and the same `Search` answers correctly afterwards.
  - `errors::kinds`: table-driven over the spec's error table. A bad query is `InvalidInput`; a phrase on segments without positions is `Unsupported`; parts with different k1/b are `InvalidInput`.
- [ ] **Step 2: Run them to make sure they fail.** Expected: FAIL.
- [ ] **Step 3: Implement.** Grep for anything that breaks the environment rules:
  ```bash
  grep -rnE 'println!|eprintln!|dbg!|std::env::|static mut|thread_local!|OnceLock|lazy_static|signal' src/ | grep -vE 'src/(lab|oracle)\.rs|mod py'
  ```
  Expected: no output. Fix what it finds.
- [ ] **Step 4: Run Miri on the byte cases.** Install rustup on the external volume, only for Miri:
  ```bash
  export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup
  curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain none
  $CARGO_HOME/bin/rustup toolchain install nightly --component miri
  MIRIFLAGS=-Zmiri-disable-isolation $CARGO_HOME/bin/cargo +nightly miri test --test contract bytes::miri_
  ```
  Expected: PASS. The `miri_` tests are small versions of the byte tests over `Vec`-backed `from_bytes`, with no file mapping.
- [ ] **Step 5: Run** `cargo test`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "Engine: Incompatible versions, byte-corruption and panic tests, Miri on the byte paths"`

### Task 11: `Collection` and Python on the contract; README; no slowdown

**Files:**
- Modify: `src/collection.rs`, `src/lib.rs` (the `py` module), `README.md`, `src/lib.rs` (remaining `pub` items not in the contract become `pub(crate)`)

**Interfaces:**
- `Collection` keeps its public methods. Inside, it holds `Vec<(Segment, Option<Exclusion>)>`, applies deletes with `Segment::exclude(base, |id| pending.contains(&id))`, stores `.del` files as `Exclusion` bytes, and merges with `merge_plan(.., 0.2)` and `Merge`. `MANIFEST_HEADER` gets a new version, and an old manifest is refused with `Incompatible`.
- The Python module keeps its Python-facing names and builds on `Search`/`Builder`/`Merge`. `build_file` stays, as a convenience over `Builder` and `Merge` (the spec leaves this to the builder).
- `cargo doc` of the crate's public items lists only the contract's types, `Params`, `Collection`, `highlight`, `snippet`, `ANALYSIS_VERSION`, the format ranges and the feature-gated `oracle`/`lab`.

- [ ] **Step 1: Write the failing tests:**
  - `collection.rs`'s existing inline tests, unchanged in what they assert, plus `collection_shrinking_commits_stay_logarithmic`: 1,000 commits of sizes 1000 down to 1 leave at most 2·log2(rows) + 2 segments.
- [ ] **Step 2: Run them to make sure they fail.** Expected: the shrinking-commits test FAILs.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Check the public surface.** Run `cargo doc --no-deps && /bin/ls target/doc/bitbm25/`. Expected: only the items listed under Interfaces.
- [ ] **Step 5: Check speed.** Build the Python module from this worktree and from `claude/fts-framework-e3d4ec`. For each, install it into the bench venv and run the in-process engine:
  ```bash
  cd /Volumes/ExternalData/repos/open-search-bench
  uv pip install /Volumes/ExternalData/repos/bitbm25-contract   # then the framework worktree, for the baseline
  uv run bench run synthetic-500000 --engines bitbm25 --clients 1 --warmup 1
  ```
  Expected: every workload's qps is within 5% of the baseline, with correctness 1.000. Record both tables in the commit message. Reinstall whatever the bench had before when done.
- [ ] **Step 6: Rewrite README's "Rust" section** for the contract API, with a pointer to the spec for the promises.
- [ ] **Step 7: Run** `cargo test && cargo test --features lab && cargo clippy --all-targets -- -D warnings`. Expected: PASS.
- [ ] **Step 8: Commit.** `git commit -m "Collection and Python on the contract API; README; only the contract is public"`
