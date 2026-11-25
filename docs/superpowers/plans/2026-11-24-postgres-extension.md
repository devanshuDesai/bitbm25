# pg_bitbm25 Implementation Plan

> **Superseded (2026-11-25), do not execute.** The extension spec now uses only the engine contract
> (`docs/superpowers/specs/2026-11-25-engine-contract-design.md`). This plan's core tasks (2–5) and
> everything that relies on ctid-ordered segments will be rewritten once the contract is approved.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A pgrx extension, `pg_bitbm25`, that adds a `bitbm25` index access method with a custom scan. It gives Postgres tables exact-BM25 search with TIN's SQL (`==>`, `bitbm25.score(ctid)`), and is benchmarked against pg_search at a 2x gate.

**Architecture:**
- **Storage:** segments live as stamped, WAL-logged page chains in the index relation, and are mapped by every backend from a verified local cache file. New rows go to a pending list; VACUUM applies deletes and merges.
- **Search:** a planner hook replaces scans of any table with `==>` by a custom scan, driving the core's `Cursor` and `for_each_match`. An upper-path hook computes `count(*)` from block popcounts and the visibility map.

**Tech Stack:** Rust, pgrx (latest release supporting Postgres 17 and 18), Postgres 17 and 18, the bitbm25 core crate (path dependency), Python with psycopg for multi-session tests, and Docker (paradedb image) for the benchmark.

**Spec:** `docs/superpowers/specs/2026-11-20-postgres-extension-design.md`. Read it before any task; every task argues from it, and section names below refer to it.

## Global Constraints

- Postgres 17 and 18 only; every pgrx test runs on both (`cargo pgrx test pg17` and `pg18`).
- All downloads and builds on `/Volumes/ExternalData`: `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx` in every shell. Docker runs in the Colima VM on `/Volumes/ExternalData`.
- The shell aliases `rm`, `mv`, `cp`, `ls`, `df` and `du`: use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`.
- Names: extension `pg_bitbm25`, access method `bitbm25`, schema `bitbm25`. The operator `==>` and the default opclass `bitbm25_text_ops` go in the extension's install schema. Never `tin`.
- The core crate gains no Postgres or pgrx types. Core changes never touch the scoring loop; `cargo test` at the core root passes, and the Wikipedia in-process numbers don't regress.
- Exactness: scores match the brute-force oracle over the index's physical row set within relative 1e-5; results match the heap snapshot exactly.
- Nothing returns a wrong row or count. Where the design can't continue safely it raises an error: corruption on a primary, SQLSTATE 40001 on a replica. It never continues on a newer index state.
- Error text for unsupported things says "not supported yet" and names the construct.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Commit only on the work branch; never push unless asked.
- Machine: 16 GB RAM, shared and often loaded. Run full 5M-document benchmarks only in Tasks 13 and 25, and use instruction counts or small prefixes for experiments.

## Review Focus

1. **Text that analyzes to nothing, or NULL.** A row of only punctuation or stopwords, an empty string, or NULL: it's never returned, never crashes the build, and counts correctly (zero-length rows still count toward the row total). Test: `empty_and_null_rows` in Task 8.
2. **Huge documents.** A single 50 MB text in INSERT and in CREATE INDEX: it's stored across overflow pages and searchable. Test: `huge_document` in Task 14. Memory stays bounded by the segment cut in Task 8.
3. **The same query text as a constant, a prepared parameter, and a generic plan.** All three give identical results (`plan_cache_mode = force_generic_plan`). Test: `param_and_generic_plan` in Task 11.
4. **A table with no rows, or an index whose only rows are pending.** Both scan and count return empty or zero, and the score is defined. Test: `empty_index_and_pending_only` in Task 14.
5. **Non-ASCII queries against the `unicode` tokenizer:** accented, CJK, emoji, mixed case. A query term matches exactly what the same text indexed as. Test: `unicode_round_trip` in Task 8.

---

## Files

Core (`/Volumes/ExternalData/repos/bitbm25`):
- `src/query.rs`: TIN-subset grammar (Task 2).
- `src/analyzer.rs`: case and accent switches, emoji, long-token split (Task 3).
- `src/lib.rs`:
  - `Builder::memory_bytes` and `for_each_match_block` (Task 4);
  - `merge` interleaving rows by id (Task 5);
  - the brute-force reference moved to `pub mod oracle` behind feature `oracle` (Task 4).
- `src/collection.rs`, `README.md`: the at-most-twice merge rule (Task 5).

Extension (`/Volumes/ExternalData/repos/bitbm25/pg/`), one responsibility per file:
- `Cargo.toml`, `pg_bitbm25.control`, `src/lib.rs`: module wiring, `_PG_init`, hook chaining (Task 1).
- `src/am.rs`: `IndexAmRoutine` handler, `amoptions`, cost stubs (Tasks 1 and 6).
- `src/sql.rs`: `==>`, `bitbm25.score`, `bitbm25.verify`, opclass SQL (Tasks 1, 8 and 10).
- `src/options.rs`: reloptions to core `Analyzer` and `Params`, and refusals (Task 6).
- `src/ids.rs`: ctid to u64 (Task 6).
- `src/page/stamp.rs`, `src/page/meta.rs`, `src/page/chain.rs`: stamps, metapage, chain write and read (Task 7).
- `src/page/manifest.rs`, `src/page/alloc.rs`: manifest, delta swaps, in-flight claims, free list and retired list (Task 7b).
- `src/build.rs`: `ambuild`, `ambuildempty` (Task 8).
- `src/cache.rs`: cache files, stamp file, sweeps (Task 9).
- `src/view.rs`: per-backend view of an index (segments, bitsets, pending) (Task 9).
- `src/scan/plan.rs`: `set_rel_pathlist_hook`, index eligibility, errors, paths (Task 10).
- `src/scan/exec.rs`: custom scan execution, score state, EvalPlanQual (Tasks 11 and 19).
- `src/scan/count.rs`: `create_upper_paths_hook` and the count executor (Tasks 12 and 18).
- `src/pending.rs`: `aminsert`, pending entries, flush (Tasks 14 and 15).
- `src/vacuum.rs`: `ambulkdelete`, `amvacuumcleanup`, merge policy, recycling (Tasks 16 and 17).
- `src/testing.rs` (feature `pg_test`): pause points, oracle glue (Task 1 onward).
- `tests/cluster/*.py`: multi-session, crash and replica scripts, run by `tests/cluster/run.sh` (Tasks 15 onward).

Benchmark (`/Volumes/ExternalData/repos/open-search-bench`):
- `docker/pg_bitbm25.Dockerfile`, `docker-compose.yml`, `bench/engines/postgres.py`, `bench/engines/__init__.py`, `README.md` (Tasks 13 and 25).

Work happens on branch `pg-extension`, created from `pg-extension-design` in a worktree. The bench gets its own branch `pg-bitbm25-engine`.

---

## Milestone A: Loading spike

### Task 1: Scaffold `pg/` and prove the hooks load in time

**Files:**
- Create: `pg/Cargo.toml`, `pg/pg_bitbm25.control`, `pg/src/lib.rs`, `pg/src/am.rs`, `pg/src/sql.rs`, `pg/src/testing.rs`, `pg/.gitignore`
- Create: `pg/tests/cluster/run.sh`, which starts the pgrx-managed cluster for a given version (`cargo pgrx start pg18`) and runs `uv run --with psycopg[binary] python -I tests/cluster/<name>.py` for each name given, against it. Also `pg/tests/cluster/common.py`, with connection helpers and `pause(conn, point)` / `release(conn)`.
- Test: `#[pg_test]` functions in `pg/src/lib.rs`, and `pg/tests/cluster/loading.py`

**Interfaces:**
- Produces:
  - `bitbm25_handler(internal) -> index_am_handler`, a stub AM: build creates an empty metapage only, and `aminsert` is a no-op until Task 14.
  - SQL `CREATE ACCESS METHOD bitbm25 TYPE INDEX HANDLER bitbm25_handler`.
  - Operator `==>(text, text) -> bool`, STABLE and parallel-unsafe. Its body raises `==> can only be used with a bitbm25 index scan`.
  - Opclass `bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS OPERATOR 1 ==> (text, text)`.
  - `static PLANNED: AtomicU64`, test-only: incremented by our `set_rel_pathlist_hook` whenever it sees a rel with a bitbm25 index.
  - Hook chaining: `prev_set_rel_pathlist` and `prev_create_upper_paths` are saved in `_PG_init` and called first.
  - `pub fn pause_point(name: &str)` in `testing.rs`, compiled to a no-op without feature `pg_test`. When the GUC `bitbm25.test_pause` equals `name`, it waits on `pg_advisory_lock_shared(4242)`. A test holds the exclusive advisory lock to keep a backend paused at that point, and polls `pg_stat_activity.wait_event = 'advisory'` to know it got there. Later tasks add named points; each task names its own.

- [ ] **Step 1: Set up the toolchain on the external volume.**
  Run:
  ```bash
  export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx
  cargo install cargo-pgrx --version "$PGRX_VERSION" --locked
  cargo pgrx init --pg17 download --pg18 download
  ```
  Set `PGRX_VERSION` first, to the newest pgrx release on crates.io that supports both pg17 and pg18. The same exact version goes into `pg/Cargo.toml` (`pgrx = "=<v>"`, `pgrx-tests = "=<v>"`) and the Task 13 Dockerfile.

  Expected: `$PGRX_HOME/17.*` and `18.*` exist; nothing new under `~/.pgrx`.
- [ ] **Step 2: Create the crate.** Run `cargo pgrx new pg` in the repo root, then move the result into place. Set `[dependencies] bitbm25 = { path = "..", features = ["oracle"] }`, and `[features] pg_test = []`. Don't add `pg/` to any workspace with the core.
- [ ] **Step 3: Write the failing tests.** Loading depends on a fresh backend process, which a `#[pg_test]` can't give, so these live in `tests/cluster/loading.py`. Each case opens a brand-new psycopg connection, runs `EXPLAIN`, then reads `bitbm25.test_planned()`, a pg_test-only SQL function returning `PLANNED`:
  - `hook_fires_in_same_planning`: on a table with a bitbm25 index, the first `EXPLAIN SELECT * FROM t WHERE body ==> 'a'` in the connection leaves `test_planned() >= 1`. The same holds for `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` and for `count(*)`.
  - `no_index_errors_at_execution`: `SELECT 'a' ==> 'a'` in a fresh connection raises `==> can only be used with a bitbm25 index scan`.

  And one `#[pg_test]`, `previous_hooks_still_called`: a test-only hook installed as the "previous" pointer before ours records a call, and planning still records it.
- [ ] **Step 4: Run them to make sure they fail.**
  Run: `cd pg && cargo pgrx test pg18 && tests/cluster/run.sh loading`.
  Expected: FAIL (the hooks are not installed yet).
- [ ] **Step 5: Implement `_PG_init`.** It installs both hooks with chaining, and the AM handler stub and SQL above. Use `extension_sql!` for the AM, operator and opclass.
- [ ] **Step 6: Run on pg17 and pg18.**
  Expected: PASS. **If the same-planning case fails on either version:**
  - make `_PG_init` refuse to install hooks outside `shared_preload_libraries` (`process_shared_preload_libraries_in_progress`) with a clear error;
  - make the cluster tests set `shared_preload_libraries = 'pg_bitbm25'`;
  - record the outcome in `pg/README.md`, and change spec goal 5 to "preload required" in the same commit.
- [ ] **Step 7: Commit.** `git commit -m "pg: scaffold pg_bitbm25; hooks chain and load before path building"`

---

## Milestone B: Core changes

All in the core crate, with inline `#[cfg(test)]` tests, as the core already does. Before each task, `git log main -- src/query.rs src/analyzer.rs src/lib.rs` to see whether other sessions changed these files, and rebase onto `main` if so.

### Task 2: TIN-subset query grammar

**Files:**
- Modify: `src/query.rs` (tokenizer in `parse`, `Parser::{or, and, unary, atom, word}`, tests `parses_the_grammar`, `parse_edge_cases`)
- Modify: `src/lib.rs`, the `py` module: none, since `Query::parse` keeps its signature
- Modify: `README.md`, the "Text and queries" section

**Interfaces:**
- Produces: `Query::parse(analyzer: &Analyzer, text: &str) -> io::Result<Query>`, same signature with new grammar (spec "Query language"). Errors are `InvalidInput`.

- [ ] **Step 1: Write the failing tests** in `src/query.rs` (`t` and `p` are the existing helpers). Under `whitespace` unless stated:
  - `juxtaposition_is_and`: `p("a b") == And[t(a), t(b)]`.
  - `and_not`: `p("a AND NOT b") == And[t(a), Not(t(b))]`. `p("NOT b")` errors. `p("a NOT b")` errors.
  - `minus_is_a_term_char`: under `standard`, `p("-apple") == t("apple")`. Under `whitespace`, `p("-apple") == t("-apple")`.
  - `precedence`: `p("a OR b c AND NOT d") == Or[t(a), And[t(b), t(c), Not(t(d))]]`.
  - `alternatives`: `p("[a b c]")` and `p("[a, b, c]")` equal `Or[a, b, c]`. `p("ALL OF [a b]") == And[a, b]`. `p("[]")` errors.
  - `contains`: `p("CONTAINS a") == t(a)`.
  - `lowercase_keywords_are_terms`: `p("a and b") == And[t(a), t(and), t(b)]`.
  - `multi_term_word_refused`: under `standard`, `p("wi-fi")` errors with a message containing `phrases are not supported yet` and `wi AND fi`.
  - `unsupported_constructs`: each of `"\"a b\""`, `a_b`, `a~2`, `a*`, `p?ach`, `a TO c`, `MATCHES a.*`, `a^2`, `a THEN/1 b`, `a NEAR/2 b`, `(a b) WITHIN 3`, `a ENCLOSES b`, `a IN FIRST 3 WORDS`, `AT LEAST 2 OF [a b c]` and `*` errors with `not supported yet` and the construct's name.
  - `empty`: `p("")` and `p("!!")` give `Or[]`. `p("\"\"")` errors.
  - Delete or rewrite every existing test that asserts OR juxtaposition or `-` negation.
- [ ] **Step 2: Run** `cargo test query::`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement the grammar.** Add tokens `Open`, `Close`, `And`, `Or`, `Not`, `LBracket`, `RBracket`, `Comma`, `AllOf`, `Contains` and `Word`. Detect the refused constructs in the tokenizer, before analysis. `AND NOT` is one binary operator at the tightest level. `MAX_DEPTH` and linear-time behaviour are kept (`huge_queries_take_linear_time` must still pass).
- [ ] **Step 4: Run** `cargo test`. Expected: all PASS, including the oracle tests over `random_query`. Update `random_query` if it builds text.
- [ ] **Step 5: Update the README's "Text and queries" section to the new grammar, then commit.** `git commit -m "Query grammar: TIN's subset (juxtaposition is AND, AND NOT, alternatives, refusals)"`

### Task 3: Analyzer switches for TIN's default analysis

**Files:**
- Modify: `src/analyzer.rs` (`Analyzer` fields, `parse`, `Display`, `terms`), plus its tests

**Interfaces:**
- Produces: the text form gains `case=fold|preserve`, `accents=fold|preserve` and `maxtoken=<4..2692>`. Defaults: `fold`, `fold`, `256`. The emoji rule is always on in `standard`.
  - Under `whitespace`, the defaults are `preserve`, `preserve` and no split, so today's `whitespace` is unchanged and the benchmark oracle still matches.
  - Task 6 maps TIN's `tokenizer='whitespace'` to `whitespace case=fold accents=fold maxtoken=256`.
  - `Analyzer::parse(&a.to_string())` round-trips.

- [ ] **Step 1: Write the failing tests:**
  - `case_and_accent_switches`: `standard case=preserve` keeps `Café` as `Café`; `standard accents=preserve` gives `café`; `whitespace case=fold accents=fold` gives `cafe`.
  - `emoji_are_terms`: `standard` on `"I ❤️ 🍕 pizza"` gives `["i", "❤️", "🍕", "pizza"]`. A ZWJ sequence such as `👩‍💻` is one term.
  - `long_tokens_split`: a 600-byte ASCII word under `standard` becomes three tokens of at most 256 bytes, split on char boundaries. A 300-byte multibyte word never splits inside a char.
  - `stemmer_needs_fold`: `standard case=preserve stem=english` errors.
  - `text_form_round_trips` for every combination.
  - `whitespace_unchanged`: `whitespace` on the existing fixtures gives today's output.
- [ ] **Step 2: Run** `cargo test analyzer::`. Expected: FAIL.
- [ ] **Step 3: Implement.** Emoji: a grapheme cluster with an `Extended_Pictographic` code point that UAX #29 word splitting drops becomes its own term. Use `unicode-segmentation`'s graphemes, and add no new dependency if its tables suffice; otherwise add the smallest crate that exposes `Extended_Pictographic`.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Analyzer: case/accent switches, emoji terms, long-token split (TIN's defaults)"`

### Task 4: Memory estimate, block match visit, public oracle

**Files:**
- Modify: `src/lib.rs` (`Builder`, a new `for_each_match_block` next to `for_each_match`, the `tests` module)
- Modify: `Cargo.toml` (`[features] oracle = []`)

**Interfaces:**
- Produces:
  - `Builder::memory_bytes(&self) -> usize`: an estimate, within 2x of true heap use, of what `finish()` will hold at peak.
  - `pub fn for_each_match_block(segs: &[SegView], q: &Query, f: impl FnMut(usize /*seg*/, usize /*block*/, u64 /*mask of matching, non-excluded rows*/)) -> io::Result<()>`, visiting only blocks with a non-zero mask, in ascending block order per segment. Row = `block * 64 + bit`, and `Index::ids()[row]` gives the id.
  - `#[cfg(any(test, feature = "oracle"))] pub mod oracle { pub fn brute_rows(rows: &[(u64, &str, bool)], q: &Query, p: Params, analyzer: &Analyzer) -> Vec<(u64, f64)> }`: the existing test function, moved unchanged.

- [ ] **Step 1: Write the failing tests:**
  - `block_masks_equal_for_each_match`: for 20 random queries over `corpus(5000, ..)` in 3 segments with random exclusions, the set of `(seg, ids[block*64+bit])` from masks equals `for_each_match`'s set.
  - `memory_estimate_tracks_growth`: `memory_bytes` is monotone as rows are added, and is within [0.5x, 2x] of `size_bytes()` of the finished index for `corpus(20000, ..)`.
- [ ] **Step 2: Run** `cargo test`. Expected: FAIL.
- [ ] **Step 3: Implement.** Move `brute_rows` and its helpers into `oracle`, and make the tests use `crate::oracle::brute_rows`.
- [ ] **Step 4: Run** `cargo test` and `cargo test --features oracle`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Core: Builder memory estimate, per-block match masks, oracle feature"`

### Task 5: Id-ordered merge and the at-most-twice policy

**Files:**
- Modify: `src/lib.rs` (`merge`), `src/collection.rs` (the policy at "Merge the newest adjacent pair"), `README.md` (the "Merges" paragraph)

**Interfaces:**
- Produces: `merge(segs)` returns rows in ascending id order when each input is ascending; otherwise it is an `InvalidInput` error. Ids are kept, and deleted rows dropped.

- [ ] **Step 1: Write the failing tests:**
  - `merge_interleaves_by_id`: two segments with ids `{0,2,4,...}` and `{1,3,5,...}` merge to `ids() == 0..n`, and top-k over the merge equals top-k over the inputs for 50 random queries (oracle).
  - `merge_rejects_unsorted_input`.
  - `collection_segment_count_is_logarithmic`: committing 1000 batches of sizes 1000, 999, ..., 1 leaves at most `log2(total) + 1` segments.
- [ ] **Step 2: Run** `cargo test`. Expected: FAIL.
- [ ] **Step 3: Implement `merge`.**
  - Compute the global id order with a k-way merge of the inputs' `ids()`, giving an old (seg, row) to new row map.
  - For each term in the union of lexicons, in byte order, merge the inputs' postings by new row before `b.push`, since `Builder::push` requires ascending rows.
  - Policy: merge the newest adjacent pair while older <= 2 x newer, by live rows.
- [ ] **Step 4: Run** `cargo test`, then the open-search-bench in-process run on the 1M-document Wikipedia prefix: `cd ../open-search-bench && uv run bench run paradedb-wikipedia --engines bitbm25 --docs 1000000`. Expected: tests PASS; the qps are within noise of the last log (`data/pw-bitbm25-v5.log`) scaled to 1M.
- [ ] **Step 5: Commit.** `git commit -m "merge: rows in id order; Collection merges while older <= 2x newer"`

---

## Milestone C: A read-only index, benchmarked early

### Task 6: Options and row ids

**Files:**
- Create: `pg/src/options.rs`, `pg/src/ids.rs`
- Modify: `pg/src/am.rs` (`amoptions`)

**Interfaces:**
- Produces:
  - `pub struct IndexOptions { pub analyzer: Analyzer, pub analyzer_text: String, pub params: Params, pub max_mutable_segment_size: u64, pub dead_percent_threshold: f64 }`.
  - `pub fn from_relation(index: &PgRelation) -> IndexOptions`.
  - `pub fn validate(reloptions) -> Result<(), String>`, called by `amoptions`.
  - `pub fn pack(tid: ItemPointerData) -> u64` (`block << 16 | offset`) and `pub fn unpack(u64) -> ItemPointerData`.
  - The option table is spec "Index options", with exact names, ranges and defaults. TIN codes map to the core's language names through `LANGUAGES` order.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `defaults`: a plain `CREATE INDEX ... USING bitbm25 (body)` gives `analyzer_text == "standard case=fold accents=fold maxtoken=256"`, k1 1.2, b 0.75, 4194304 and 0.2.
  - `tin_whitespace_maps_to_folding`: `tokenizer='whitespace'` gives `whitespace case=fold accents=fold maxtoken=256`.
  - `stemmer_codes`: `stemmer='en'` gives `... stem=english`. `stemmer='xx'` errors. `stemmer='en', case_folding='preserve'` errors.
  - `ranges`: `k1=1001` errors with "k1"; `b=1.5` errors; `max_mutable_segment_size=1000` errors.
  - `refused_options`: each of `score_stop_words`, `position_gaps`, `initial_segment_count`, `target_segment_count`, `max_merged_segment_size`, `graphemes='retain'` and `long_tokens='truncate'` errors with `not supported yet`. `graphemes='emoji'` and `long_tokens='split'` are accepted.
  - `tid_round_trip`: `unpack(pack(t)) == t` for block 0 offset 1, block `u32::MAX - 1` offset `u16::MAX`, and 1000 random tids; and `pack` is order-preserving.
- [ ] **Step 2: Run** `cargo pgrx test pg18 options`. Expected: FAIL.
- [ ] **Step 3: Implement** with `add_reloption_kind`-style string and real options, registered in `_PG_init`, and parsed with `build_reloptions`.
- [ ] **Step 4: Run** on pg17 and pg18. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: index options mapped to the core analyzer; ctid packing"`

### Task 7: Stamped page chains and the metapage

**Files:**
- Create: `pg/src/page/mod.rs`, `pg/src/page/stamp.rs`, `pg/src/page/meta.rs`, `pg/src/page/chain.rs`

**Interfaces:**
- Produces:
  - `#[repr(C)] pub struct Stamp { kind: u8, ordinal: u32, chain_id: u64, next: BlockNumber }`, in the special space. `pub enum Kind { Meta, Manifest, Segment, Bitset, Pending, Overflow }`.
  - `pub struct PendingPos { block: BlockNumber, offset: u16 }` and `pub struct PendingRef { head: PendingPos, tail: PendingPos, rows: u64, bytes: u64 }`, both all-zero until Task 14.
  - `pub struct Claim { owner: TransactionId, pages: Vec<BlockNumber> }`; Task 7b creates them.
  - `pub struct Meta { version: u32, incarnation: u64, analyzer_text: String, k1: f64, b: f64, next_chain_id: u64, generation: u64, pending: PendingRef, manifest: ChainRef, in_flight: Vec<Claim> }`, with `pub fn read_meta(index) -> Meta` (share lock, copy out) and `pub fn update_meta(index, f: impl FnOnce(&mut Meta))` (exclusive lock, Generic WAL, data below `pd_lower`).
  - `#[derive(Copy)] pub struct ChainRef { first: BlockNumber, chain_id: u64, bytes: u64, pages: u32 }`.
  - `pub enum WriteMode { Bulk /* smgr_bulk_*, build only */, Shared /* shared buffers, BAS_BULKWRITE ring, log_newpage */ }`.
  - `pub struct ChainWriter`, which implements `std::io::Write`. `ChainWriter::new(index, kind, chain_id, pages: Vec<BlockNumber> /* claimed */, mode)`, and `finish(self) -> ChainRef`.
  - `pub fn read_chain(index, r: &ChainRef, kind) -> Result<AlignedBytes, ReadError>`, and `pub fn copy_chain(index, r, kind, w: &mut impl Write) -> Result<(), ReadError>`. Both check every page's stamp under the buffer lock.
  - `pub enum ReadError { StampMismatch { block, expected: Stamp, found: Stamp } }`. `AlignedBytes` is an 8-aligned `Vec<u64>`-backed buffer implementing `AsRef<[u8]>`.
  - `pub fn stamp_mismatch_error(e: ReadError) -> !` raises `ERRCODE_DATA_CORRUPTED` on a primary, and `ERRCODE_T_R_SERIALIZATION_FAILURE` (40001) with "replay reused pages this query was reading; retry" during recovery.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `chain_round_trip`: write 0, 1, 8191, 8192 and 1,000,000 bytes, in both modes, read them back equal, and the result is 8-aligned.
  - `stamp_mismatch_detected`: overwrite one page's stamp `chain_id`, and `read_chain` returns `StampMismatch` with that block.
  - `meta_update_survives_wal`: `update_meta` changes the generation. After `CHECKPOINT` and a restart via the cluster script `tests/cluster/meta_restart.py`, the change is still there.
  - `pd_lower_covers_data`: for every page kind written, `pd_lower` is at least the data end.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** on pg17 and pg18, plus `tests/cluster/run.sh meta_restart`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: stamped page chains, metapage with Generic WAL"`

### Task 7b: Manifest, claims, free list

**Files:**
- Create: `pg/src/page/manifest.rs`, `pg/src/page/alloc.rs`

**Interfaces:**
- Consumes: Task 7's `ChainWriter`, `read_chain`, `update_meta`.
- Produces:
  - `pub struct SegmentEntry { chain: ChainRef, rows: u64, bitset: Option<ChainRef>, deleted: u64, bitset_crc: u32, header_crc: u32 }`.
  - `pub struct Retired { pages: Vec<BlockNumber>, horizon: FullTransactionId, cache: Option<(u64 /*chain_id*/, u32 /*header_crc*/)> }`.
  - `pub struct Manifest { segments: Vec<SegmentEntry>, retired: Vec<Retired>, free: Vec<BlockNumber> }`, with `pub fn read_manifest(index, meta: &Meta) -> Manifest`.
  - `pub fn claim(index, n: u32) -> Claim` (`Claim` is from Task 7). It pops from `free`, else extends the file; records the claim in `Meta::in_flight` with one WAL record; and returns before any page is written.
  - `pub enum Delta { AddSegment { seg: SegmentEntry, pending_head: PendingPos, claim: Claim }, ReplaceBitsets { bitsets: Vec<(u64 /*seg chain_id*/, ChainRef, u64 /*deleted*/, u32 /*crc*/)>, claims: Vec<Claim> }, ReplaceSegments { inputs: Vec<u64>, output: SegmentEntry, claim: Claim }, Recycle { horizon_ok: Box<dyn Fn(FullTransactionId) -> bool> }, ReclaimInFlight }`.
  - `pub fn swap(index, d: Delta)`. Precondition: the caller holds the structure lock. It rereads the current manifest and metapage under the metapage exclusive lock, applies only `d`, writes a new manifest chain, and updates the metapage (manifest pointer, generation + 1, claims cleared, pending head if `AddSegment`). The pending tail is never written. Old manifest pages go to `retired`.
  - `pub fn structure_lock(index, wait: bool) -> Option<StructureGuard>`: a heavyweight lock on the index (exact tag left to the builder). It must never be called while a buffer lock is held; a debug assertion checks that.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `claims_never_collide`: two claims back to back share no page.
  - `swap_keeps_concurrent_additions`: build manifest M with segment A. Prepare `ReplaceSegments{inputs:[A]}`; meanwhile swap in `AddSegment(B)`; then apply the replacement. The result holds the merged segment and B.
  - `swap_never_moves_tail`: append pending entries after preparing an `AddSegment` delta, and they stay after the swap.
  - `recycle_waits_for_horizon`: a retired chain with a horizon newer than an open snapshot (second connection, via `tests/cluster/recycle.py`) stays retired until that snapshot closes.
  - `reclaim_in_flight`: a claim whose owner xid aborted returns its pages to `free` on `ReclaimInFlight`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Use `ReadNextFullTransactionId()` for the horizon at retirement, and `GlobalVisCheckRemovableFullXid` to recycle.
- [ ] **Step 4: Run** both versions and the cluster script. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: copy-on-write manifest with delta swaps, claimed allocation, horizon-gated free list"`

### Task 8: CREATE INDEX, REINDEX, verify

**Files:**
- Create: `pg/src/build.rs`
- Modify: `pg/src/am.rs` (`ambuild`, `ambuildempty`), `pg/src/sql.rs` (`bitbm25.verify(regclass) -> void`)

**Interfaces:**
- Consumes: `IndexOptions`, `pack`, `ChainWriter` (`Bulk` mode), `claim`, `swap`.
- Produces:
  - An index whose manifest holds id-ascending segments. A new random `incarnation` and the built-with options are in the metapage.
  - `bitbm25.verify(regclass)` checks every chain's stamps and checksums (`Index::verify` on segment bytes, CRC on bitsets and pending entries) and that cache files equal page bytes. On failure it raises `ERRCODE_DATA_CORRUPTED` naming the chain.
  - `pub fn test_segments(regclass) -> SETOF (chain_id bigint, rows bigint)`, pg_test only.

- [ ] **Step 1: Write the failing `#[pg_test]`s.** Create a table of `corpus`-style texts with the oracle from `bitbm25::oracle`:
  - `build_matches_oracle`: 20,000 rows. For 50 random queries, `bitbm25::top_k` over the index's segments, read directly via `read_chain`, equals `oracle::brute_rows` over `SELECT ctid, body` (relative 1e-5, ties as equal).
  - `build_cuts_segments_at_memory`: with `maintenance_work_mem = '1MB'` and 50,000 rows, there is more than one segment before the final merge, then the at-most-twice invariant holds; each segment's `ids()` is strictly ascending.
  - `sync_scan_wrap_splits`: force `synchronize_seqscans` with a concurrent seq scan (cluster script `tests/cluster/syncscan.py`). Every segment's ids stay ascending.
  - `broken_hot_chain`: CREATE INDEX after a HOT update makes `indcheckxmin` true, and results still match.
  - `empty_and_null_rows` (Review Focus 1): rows `''`, `'!!!'`, `NULL` and normal rows. The build succeeds, only the normal rows match, and the empty texts count toward `rows()`.
  - `unicode_round_trip` (Review Focus 5): rows `Café`, `東京タワー`, `I ❤️ pizza`, `MiXeD`. The queries `cafe`, `CAFÉ`, `東京`, `❤️` and `mixed` each find exactly their row.
  - `unlogged_index`: an unlogged table's index survives `pg_ctl restart -m immediate` as empty and valid (cluster script).
  - `verify_detects_corruption`: flip one byte in a segment page via `pg_test`-only `bitbm25.test_corrupt(regclass, block)`; `verify` raises.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement `ambuild`.**
  - Use `table_index_build_scan` with a callback calling `Builder::add(pack(tid), text)`.
  - Cut a segment when `memory_bytes() > maintenance_work_mem`, or when a tid is lower than the previous one (sync-scan wrap).
  - Merge by the at-most-twice rule at the end.
  - Finish the bulk writer before returning.
  - `ambuildempty` writes the metapage to the init fork and WAL-logs it.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: CREATE INDEX into id-ordered segments; bitbm25.verify"`

### Task 9: Cache files and the per-backend view

**Files:**
- Create: `pg/src/cache.rs`, `pg/src/view.rs`

**Interfaces:**
- Consumes: `read_meta`, `read_manifest`, `copy_chain`, `read_chain`.
- Produces:
  - `pub struct View { pub generation: u64, pub incarnation: u64, pub options: IndexOptions, pub entries: Vec<SegmentEntry>, pub segments: Vec<Arc<Index>>, pub bitsets: Vec<Arc<AlignedBytes>>, pub pending: Option<Arc<Index>> }`.
  - `pub fn open_view(index: &PgRelation) -> View`. It reads the metapage once, and uses the backend cache keyed by `(RelFileLocator, incarnation, chain_id)` for segments and bitsets, and `(head, tail, generation)` for pending. Pending stays `None` until Task 14.
  - `impl View { pub fn seg_views(&self) -> Vec<SegView<'_>> }`.
  - `cache::segment_path(locator, incarnation, chain_id, header_crc) -> PathBuf` under `$PGDATA/bitbm25_cache/`.
  - `cache::ensure(index, entry) -> Arc<Index>`: copy pages to `<path>.tmp.<pid>.<rand>`, run `verify`, fsync, rename, then `Index::open`. A "not found" on rename or open rebuilds.
  - `cache::check_stamp_file()` wipes the cache root when the system identifier or timeline differs.
  - `cache::sweep(index)`, at most once a minute per backend: removes final files absent from a fresh manifest, temp files whose pid isn't running, and directories of dropped relations or old incarnations.

- [ ] **Step 1: Write the failing tests:**
  - `view_equals_pages`: a view's `top_k` equals the direct `read_chain` results.
  - `cache_rebuilt_when_deleted`: delete the cache dir, and results are unchanged.
  - `truncate_same_transaction`: `BEGIN; CREATE TABLE; CREATE INDEX; insert, then rebuild with a table rewrite; TRUNCATE; insert other rows; query` serves no old segment. A pg_test case.
  - `timeline_change_wipes`: rewrite the stamp file's timeline, and the next open deletes old files.
  - `concurrent_builders_and_sweeps`: `tests/cluster/cache_race.py`. Eight connections open the same index while one runs `bitbm25.test_sweep()` in a loop; every query succeeds and matches.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and the cluster script. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: verified, fsynced cache files; per-backend index view"`

### Task 10: Planner hook: eligibility, errors, paths

**Files:**
- Create: `pg/src/scan/mod.rs`, `pg/src/scan/plan.rs`
- Modify: `pg/src/sql.rs` (`bitbm25.score(tid) -> real`, STABLE and parallel-unsafe; its body reads scan state, Task 11, and errors when there is none)

**Interfaces:**
- Consumes: `IndexOptions` and the metapage options (for the REINDEX-needed check).
- Produces:
  - `struct ScanPlanInfo { index_oid: Oid, query_expr: Expr, key_expr: Expr, ordered: bool, score_used_above: bool }`, serialized into `custom_private` and `custom_exprs`. Planning adds `index_oid` to `glob->relationOids` so cached plans are invalidated.
  - `CustomScanMethods` named `bitbm25`, and `EXPLAIN` output `Index: <name>`, `Query: <expr>`.
  - Exact plan-time errors, from spec "Planning":
    - `==> on <table>.<column> needs a bitbm25 index on that column`, with the hint `the partial index <name> does not cover this query` when one exists;
    - `bitbm25 indexes <a> and <b> on <column> have different settings; drop one`;
    - `more than one ==> on one table is not supported yet`;
    - `==> under OR or NOT is not supported yet`;
    - `==> in INSERT ... ON CONFLICT is not supported yet`;
    - `bitbm25.score with two bitbm25 scans in one query is not supported yet`;
    - `query text from another table is not supported yet`.

- [ ] **Step 1: Write the failing `#[pg_test]`s** (`EXPLAIN (FORMAT JSON)` assertions):
  - `custom_scan_chosen`: `WHERE body ==> 'a'` plans `Custom Scan (bitbm25)` even with `enable_seqscan = on` and a 10-row table.
  - `ordered_path_has_no_sort`: `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` has no Sort node.
  - `partial_index`: a partial index on `WHERE published` is used for `WHERE published AND body ==> 'a'`, and the query without `published` raises the partial-index hint.
  - `two_indexes`: the same settings use the smaller index; different settings raise the error.
  - Each error above, triggered by its query.
  - `plan_invalidated_on_drop`: a prepared statement, then `DROP INDEX`, then `EXECUTE` re-plans and raises "needs a bitbm25 index".
  - `options_changed_needs_reindex`: `ALTER INDEX ... SET (k1 = 2)`, then a query raises `run REINDEX after changing k1, b or analysis options`.
  - `hooks_chain` (from Task 1) still passes.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
  - **Eligibility:** take indexes from `rel->indexlist` (an `IndexOptInfo` with `relam` of bitbm25 and `predOK` true for partial indexes), and match the key with `match_index_to_operand`.
  - **Paths:** replace `rel->pathlist` with the custom paths; the ordered path's pathkeys come from `root->query_pathkeys` when the first key's expression is `bitbm25.score(<this rel>.ctid)` DESC.
  - **Marking:** the paths are `parallel_safe = false`.
  - **Execution stub:** the scan errors with "not implemented" until Task 11.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: planner hook picks eligible bitbm25 indexes and plans the custom scan"`

### Task 11: Custom scan execution and scores

**Files:**
- Create: `pg/src/scan/exec.rs`
- Modify: `pg/src/sql.rs` (the `score` body)

**Interfaces:**
- Consumes: `open_view`, `ScanPlanInfo`, `unpack`.
- Produces:
  - `struct ScanState { view: View, query: Query, mode: Mode /* Ordered | UnorderedScored | Unordered */, last: Option<(ItemPointerData, f32)>, above: Option<HashMap<u64 /*returned tid*/, Option<f32>>> }`, stored per plan node and registered in a backend-local slot for `score()`.
  - `bitbm25.score(tid)` returns `last` when the tid equals it, else looks it up in `above`, and errors `bitbm25.score requires a bitbm25 index scan in the same query` when there's no scan state.

- [ ] **Step 1: Write the failing `#[pg_test]`s** against the oracle (helper `assert_matches_oracle(sql, query)` in `testing.rs`):
  - `ordered_top_k`: 30 random queries, `LIMIT 10`, ids and scores equal the oracle.
  - `ordered_with_filter`: `AND id % 7 = 0 ORDER BY score DESC LIMIT 10` equals oracle-then-filter (the cursor keeps pulling).
  - `unordered_all_matches`: `SELECT ctid FROM t WHERE body ==> q` equals the oracle's match set.
  - `score_above_join_and_sort`: `SELECT p.id, bitbm25.score(p.ctid) FROM t p JOIN other o USING (id) ORDER BY 2 DESC` equals the oracle; and after a HOT update of a matching row, its score is still found.
  - `score_without_scan_errors`.
  - `param_and_generic_plan` (Review Focus 3): constant, `$1`, and `plan_cache_mode = force_generic_plan` give identical results.
  - `rescan`: in a nested loop with the bitbm25 scan as the inner side over a 3-row outer, results are right for each outer row (the query is a constant, so a rescan restarts).
  - `serializable_lock_before_read`: under SERIALIZABLE, `pg_locks` shows a relation-level `SIReadLock` on the heap after the scan, taken before the metapage is read (assert by order of events through a pause point `before_meta_read`).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement the modes.**
  - **Ordered:** `Cursor` over `view.seg_views()`; fetch each tid with `table_index_fetch_tuple` under the query snapshot; skip invisible; apply quals with `ExecQual`.
  - **Unordered:** `for_each_match`, sort, fetch.
  - **UnorderedScored:** drain `Cursor`, sort by id, fetch.
  - **SERIALIZABLE:** `PredicateLockRelation(heap, snapshot)` before `open_view`. Tuple fetches use the standard `heap_fetch` conflict-out checks.
  - **Rescan:** reset everything.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: custom scan returns matches best first; bitbm25.score anywhere above it"`

### Task 12: Count pushdown

**Files:**
- Create: `pg/src/scan/count.rs`

**Interfaces:**
- Consumes: `open_view`, `for_each_match_block`, `unpack`.
- Produces:
  - `create_upper_paths_hook` handling `UPPERREL_GROUP_AGG` for exactly `count(*)` with one base rel, one `==>` and no other quals, GROUP BY, HAVING, DISTINCT or joins. It adds a custom path returning one `int8` row, cheaper than the Agg over the scan.
  - `fn count_view(view: &View, query: &Query, snapshot, heap) -> CountResult { total: u64, allvisible_blocks: Vec<(usize, usize, u64)> }`, also used by Task 18.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `count_plan_shape`: `EXPLAIN SELECT count(*) ... WHERE body ==> q` shows `Custom Scan (bitbm25 count)` and no Aggregate. With `AND id > 5` it shows the Aggregate over the scan.
  - `count_matches_oracle_vacuumed`: after `VACUUM`, 30 queries equal the oracle count, and the heap-fetch counter (a pg_test-only `bitbm25.test_heap_fetches()`) stays 0.
  - `count_matches_oracle_unvacuumed`: before VACUUM, and with 10% of rows updated, counts are exact and heap fetches are positive.
  - `count_serializable`: the predicate lock is taken as in Task 11.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
  - For each block mask, take pages `[page(min tid), page(max tid)]` from the block's matching rows.
  - If `visibilitymap_get_status` is all-visible for every page in that range (read VM bytes directly when the range is long), add `popcount(mask)`.
  - Otherwise, for each row on a not-all-visible page, `table_index_fetch_tuple` under the snapshot.
  - Then the stale-view check from spec "Count" in its primary form: same generation, or bitsets only, or recompute. The full cases are tested in Task 18.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: count(*) computed in the index from block popcounts and the visibility map"`

### Task 13: Benchmark engine and the early gate

**Files** (in `open-search-bench`, branch `pg-bitbm25-engine`):
- Create: `docker/pg_bitbm25.Dockerfile`
- Modify: `docker-compose.yml`, `bench/engines/postgres.py`, `bench/engines/__init__.py`, `bench/run.py`, `README.md`

**Interfaces:**
- Consumes: the extension at its Task 12 state.
- Produces:
  - Engine `bitbm25-pg`, class `BitBm25Pg(_Postgres)` with `table, index = "docs_bb", "docs_bb_idx"`. `create_index` runs `CREATE EXTENSION IF NOT EXISTS pg_bitbm25` and `CREATE INDEX docs_bb_idx ON docs_bb USING bitbm25 (body) WITH (tokenizer = 'whitespace')`.
  - Queries: `top10` builds the query text as `" OR ".join(terms)` or `" ".join(terms)`, then `SELECT id FROM docs_bb WHERE body ==> %s ORDER BY bitbm25.score(ctid) DESC LIMIT 10`. `count` is `SELECT count(*) FROM docs_bb WHERE body ==> %s`. Phrase workloads report unsupported.
  - `size_bytes` returns index pages plus the cache directory size: `pg_relation_size` plus `bitbm25.cache_bytes(regclass)`, a non-test SQL function added in this task.

- [ ] **Step 1: Pin the image.** Find the paradedb tag that ran 18.6 with pg_search 0.26.6 (from the 2026-11-19 results, or `docker image ls`), and set `PARADEDB_TAG` to it as the compose default.
- [ ] **Step 2: Write the Dockerfile.** A build stage `FROM paradedb/paradedb:<tag>` as root installs build tools, `postgresql-server-dev-18`, rustup and `cargo-pgrx` at the plan's pinned version. It then runs `cargo pgrx init --pg18 $(which pg_config)` and `cargo pgrx package` on `pg/`, copied in as the build context from `../bitbm25`. A final stage, the same base, copies the package files. The compose service builds this image.
- [ ] **Step 3: Write the failing harness test** `tests/test_bitbm25_pg.py::test_synthetic_correct`. Run the engine on `synthetic-50000` and assert correctness 1.000 on every workload except phrase, with zero errors. Fix `bench/run.py` so a run with errors, or with fewer completed queries than the workload has, is reported as failed (spec "Gate"), with its own test `test_errors_fail_run`. Add `test_pg_search_still_planned_after_bitbm25`: in one connection, run a `bitbm25-pg` query, then a ParadeDB query, and assert `EXPLAIN` of the latter still shows pg_search's custom scan (spec "Hooks chain").
- [ ] **Step 4: Run.**
  ```bash
  docker compose build && docker compose up -d
  uv run pytest tests/test_bitbm25_pg.py -v
  ```
  Expected: FAIL first (no engine), then PASS after the engine is added.
- [ ] **Step 5: Run the gate.**
  ```bash
  uv run bench run paradedb-wikipedia --engines paradedb,bitbm25-pg --clients 1,8
  ```
  Expected: every top-10 and count workload for `bitbm25-pg` shows at least 2x pg_search's qps, correctness 1.000, and 0 errors. Save the log as `data/pw-bitbm25-pg-v1.log`. **If it misses,** profile with `samply` (`/Volumes/ExternalData/XDG/cargo/bin/samply`) on the backend pid, and fix the top cause before Milestone D. Record the numbers and the cause in the commit message.
- [ ] **Step 6: Commit** in the bench repo: `git commit -m "Add bitbm25-pg engine (pg_bitbm25 in the ParadeDB image); runs with errors fail"`

---

## Milestone D: Writes

### Task 14: Pending list

**Files:**
- Create: `pg/src/pending.rs`
- Modify: `pg/src/am.rs` (`aminsert`), `pg/src/view.rs` (pending segment)

**Interfaces:**
- Consumes: `claim`, `update_meta`, `ChainWriter`.
- Produces (`PendingRef` and `PendingPos` are from Task 7):
  - `pub fn append(index, tid: ItemPointerData, text: &str)`. Entries are `(ctid, len, bytes, crc32)`. An entry that fits the tail page is one Generic WAL record; a longer one claims overflow pages, writes them, then links them with one record.
  - `pub fn read_pending(index, r: &PendingRef) -> Vec<(u64, String)>`, which checks stamps and CRCs.
  - In `view.rs`, the pending segment is a `Builder` over `read_pending` sorted by id, cached by `(head, tail, generation)`.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `inserted_rows_found`: insert 500 rows after CREATE INDEX; ordered, unordered and count results equal the oracle over all rows.
  - `pending_sorted_for_count`: insert rows whose ctids arrive out of order (update rows on early pages after later inserts), and the count is exact with the VM shortcut on.
  - `huge_document` (Review Focus 2): a 50 MB text inserts, is found by a term only it contains, and `verify` passes.
  - `empty_index_and_pending_only` (Review Focus 4): an empty table gives 0 rows and count 0; a table whose only rows are pending gives correct results and scores.
  - `aborted_insert_hidden`: `BEGIN; INSERT; ROLLBACK`, then the row isn't returned; the score's IDF follows the physical-set oracle.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: inserts go to a WAL-logged pending list, searched as one more segment"`

### Task 15: Flush, structure lock, backpressure

**Files:**
- Modify: `pg/src/pending.rs` (`maybe_flush`), `pg/src/page/manifest.rs` (uses `Delta::AddSegment`)
- Create: `tests/cluster/flush.py`, `tests/cluster/run.sh` (if not yet created)

**Interfaces:**
- Produces: `pub fn flush_all(index, guard: &StructureGuard)` flushes every entry up to the current tail; Task 16 uses it. And `pub fn maybe_flush(index)`, called at the end of `aminsert`. Over `max_mutable_segment_size` bytes or 16,384 rows it calls `structure_lock(index, false)`. At four times the limit it releases buffer locks and waits with `structure_lock(index, true)`. With the lock it sorts the entries up to the observed tail, builds a segment, claims pages, writes, and applies `swap(AddSegment)`.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] flush_at_threshold`: with `max_mutable_segment_size = 131072`, insert until a flush happens. The segment count goes up by one, pending shrinks, and results still equal the oracle.
  - `flush.py::concurrent_inserts_during_flush`: 8 connections insert 20,000 rows each while flushes happen. Afterwards every inserted id is found exactly once.
  - `flush.py::backpressure_no_deadlock`: hold the structure lock from a connection with a pg_test-only `bitbm25.test_hold_structure_lock(regclass, seconds)`. Insert past the hard limit from another; the insert waits, then completes when the lock is released. Run with `deadlock_timeout = 100ms` and assert no deadlock error.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `tests/cluster/run.sh flush` and the pg tests. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: inserters flush the pending list under the structure lock, with backpressure"`

---

## Milestone E: VACUUM

### Task 16: ambulkdelete and CREATE INDEX CONCURRENTLY

**Files:**
- Create: `pg/src/vacuum.rs`
- Modify: `pg/src/am.rs` (`ambulkdelete`)

**Interfaces:**
- Consumes: `structure_lock`, `maybe_flush`'s flush body as `flush_all(index)`, `swap(ReplaceBitsets)`.
- Produces: bitsets with already-set bits kept, published before return. `IndexBulkDeleteResult` with `num_index_tuples` equal to live rows and `tuples_removed` set.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] deletes_hidden_after_vacuum`: delete 30% of rows and VACUUM. Results equal the oracle (deleted rows still in the statistics), and `pg_stat` shows no index tuples for the removed rows.
  - `#[pg_test] repeated_rounds_idempotent`: with `maintenance_work_mem` minimal, forcing several bulk-delete rounds, the counts are exact.
  - `vacuum.py::insert_during_bulkdelete`: a pause point `bulkdelete_after_flush` holds VACUUM; another connection inserts and commits a matching row; after VACUUM, the row is found.
  - `vacuum.py::cic_keeps_rows`: `CREATE INDEX CONCURRENTLY` while 4 connections insert. Afterwards every committed row is found exactly once, and `bitbm25.verify` passes.
  - `vacuum.py::cursor_across_vacuum`: open a cursor and fetch 5 rows, then delete and VACUUM, insert rows that reuse those ctids, and fetch the rest. No row with non-matching text appears, and no row twice.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: VACUUM marks dead rows in per-segment bitsets under the structure lock"`

### Task 17: amvacuumcleanup: merges and recycling

**Files:**
- Modify: `pg/src/vacuum.rs`, `pg/src/am.rs` (`amvacuumcleanup`), `pg/src/cache.rs` (delete retired files)

**Interfaces:**
- Produces:
  - `fn merge_plan(entries: &[SegmentEntry], threshold: f64, budget: usize) -> Vec<MergeStep>`, a pure function: newest adjacent pair while older <= 2 x newer by live rows; rewrite when deleted share > threshold; skip steps whose estimate (the sum of the inputs' `Index::size_bytes()`, times 2) exceeds the budget.
  - Cleanup does: flush; apply `merge_plan`; build each merge without the lock; `swap(ReplaceSegments)` under it; `Recycle`; `ReclaimInFlight`. It returns early for `analyze_only`.

- [ ] **Step 1: Write the failing tests:**
  - `#[test] merge_plan_cases` (plain Rust, no Postgres): sizes `[1000, 999, ..., 1]` reach a log-bounded count; a 25%-deleted segment with threshold 0.2 is rewritten; an over-budget step is skipped.
  - `#[pg_test] merges_keep_results`: 20 rounds of insert, delete and VACUUM. After each, results equal the oracle; segment ids stay ascending; the segment count respects the bound.
  - `vacuum.py::insert_during_merge`: a pause point `merge_before_swap` holds the merge, inserts flush meanwhile, and after the swap all rows are found.
  - `#[pg_test] index_size_stable`: 50 rounds of updating 10% of rows and VACUUMing keep `pg_relation_size` within 2x of its size after round 5, so pages are reused.
  - `#[pg_test] analyze_only_noop` and `index_cleanup_off`: neither merges nor errors.
  - `#[pg_test] retired_cache_files_deleted`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: VACUUM merges segments by the at-most-twice rule and recycles pages past their horizon"`

### Task 18: Count stale-view check, complete

**Files:**
- Modify: `pg/src/scan/count.rs`, `pg/src/testing.rs` (pause point `count_after_vm`)

**Interfaces:** as Task 12; adds the bitsets-only subtraction, the recompute-with-fallback after 3 tries, and the replica 40001 cancel (`RecoveryInProgress()`).

- [ ] **Step 1: Write the failing tests** in `tests/cluster/count_stale.py`. Each pauses a count at `count_after_vm` and runs on the primary:
  - `bitsets_only`: delete matching rows, then VACUUM up to bulk-delete plus heap removal (no merge, `dead_percent_threshold = 1`). The resumed count equals the snapshot's true count.
  - `merge_during_count`: VACUUM rewrites the segment, which disappears. The count is exact.
  - `flush_by_vacuum`: the dead rows were pending and VACUUM flushed them. The count is exact.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: counts stay exact when VACUUM changes the index mid-count"`

---

## Milestone F: Semantics, durability, replicas, compatibility

### Task 19: EvalPlanQual and SERIALIZABLE

**Files:**
- Modify: `pg/src/scan/exec.rs` (`ExecScan` recheck callback)
- Create: `tests/cluster/isolation.py`

**Interfaces:** the recheck callback evaluates `key_expr` on the replacement slot (NULL never matches), analyzes it with `IndexOptions::analyzer`, runs `Query::matches`, applies quals, and sets `above[tid] = None` and `last = None` for that row.

- [ ] **Step 1: Write the failing tests** in `isolation.py`, using two connections stepped explicitly:
  - `epq_update_still_matches`: T1 starts `UPDATE t SET n = n + 1 WHERE body ==> 'apple'` and blocks on a row that T2 updated to text that still contains apple. After T2 commits, T1 updates it.
  - `epq_update_no_longer_matches`: same, with T2's text without apple. T1 skips it.
  - `epq_expression_index`: same with an index on `lower(body)` and `WHERE lower(body) ==> 'apple'`.
  - `epq_returning_score_null`: `UPDATE ... RETURNING bitbm25.score(ctid)` gives NULL for the rechecked row and the true score for the others.
  - `for_update`: `SELECT ... FOR UPDATE` with a concurrent update behaves like the UPDATE cases.
  - `serializable_write_skew`: for both the row scan and the count plan, and in every interleaving including T2's insert committing before T1's scan reads, T1 and T2 each read zero matches then insert a match, and exactly one fails with 40001.
- [ ] **Step 2: Run** `tests/cluster/run.sh isolation`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: EvalPlanQual rechecks with Query::matches; SERIALIZABLE predicate locks"`

### Task 20: Crash tests

**Files:**
- Create: `tests/cluster/crash.py`, `pg/src/testing.rs` (pause points `flush_after_claim`, `flush_after_write`, `merge_after_write`, `overflow_after_write`)

Interfaces: `bitbm25.test_page_accounting(regclass) -> TABLE(reachable bigint, free bigint, retired bigint, in_flight bigint, unaccounted bigint)`, pg_test only. It walks every block's stamp and classifies it against the manifest, free list, retired list and in-flight claims.

- [ ] **Step 1: Write the tests.** For each pause point: start the operation, wait until the backend reaches the point, run `pg_ctl stop -m immediate`, then start the cluster again. Assert:
  - results equal the oracle over committed rows;
  - `bitbm25.verify` passes;
  - `bitbm25.test_page_accounting(regclass)` reports every block as reachable, free or reclaimed, with zero unaccounted, after one VACUUM.
- [ ] **Step 2: Run.** Expected: PASS, or a failure that points at a bug, which is fixed here with a regression test.
- [ ] **Step 3: Commit.** `git commit -m "pg: crash tests at every allocation and publication point"`

### Task 21: Replicas

**Files:**
- Create: `tests/cluster/replica.py` (a standby with `pg_basebackup` under `/Volumes/ExternalData/XDG/pgrx-test-clusters/`)

- [ ] **Step 1: Write the tests:**
  - `standby_exact`: the primary runs inserts, deletes and VACUUM in a loop; the standby's results and counts equal the oracle at matching LSNs.
  - `reuse_cancels`: with `hot_standby_feedback = off`, pause a standby scan at `copy_after_first_page` (the cache build); the primary merges, VACUUMs twice and reuses the pages; the standby query fails with SQLSTATE 40001, not a wrong result.
  - `feedback_prevents_cancel`: the same with `hot_standby_feedback = on` doesn't cancel.
  - `count_on_standby`: the stale-view cases from Task 18 on a standby. Bitsets-only stays exact; a merge cancels with 40001.
  - `promotion_wipes_cache`: promote the standby. The cache stamp's timeline changes, the cache is rebuilt, and results are exact.
- [ ] **Step 2: Run.** Expected: PASS after fixes.
- [ ] **Step 3: Commit.** `git commit -m "pg: replica tests: exact or 40001, never wrong"`

### Task 22: TIN compatibility against Lead

**Files:**
- Create: `tests/cluster/lead_compat.py`, `tests/cluster/lead_queries.txt`

- [ ] **Step 1: Build Lead** (AGPL; run, never copied into this repo):
  ```bash
  git clone https://github.com/planetscale/lead /Volumes/ExternalData/repos/_ext/lead
  ```
  Build it following its README against `$PGRX_HOME`'s Postgres 18, in a separate cluster.
- [ ] **Step 2: Write the test.** Load the same 20,000 texts into both clusters, including hyphens, emoji, accents, CJK and 300-byte tokens. Index with default options and with `tokenizer = 'whitespace'`. For every query in `lead_queries.txt` that our grammar accepts, the match sets are equal. Cover alternatives with and without commas, `CONTAINS`, `AND NOT`, nesting and keyword case. For every query our grammar refuses, assert the error says `not supported yet`.
- [ ] **Step 3: Run.** Expected: PASS. Any mismatch is fixed in the core analyzer or grammar with a core regression test.
- [ ] **Step 4: Commit.** `git commit -m "pg: match sets equal Lead's on TIN's supported subset"`

### Task 23: Final benchmark, churned run, docs

**Files:**
- Modify: `open-search-bench/bench/run.py` (`--churn 0.1`: update 10% of rows, then VACUUM, before timing), `open-search-bench/README.md` (engine row), `pg/README.md` (install, SQL, options, limits, the spec's parity list)

- [ ] **Step 1: Write the failing test.** `tests/test_churn.py::test_churn_updates_and_vacuums` checks that after `--churn 0.1` on `synthetic-50000`, 10% of rows have a new xmin and `pg_stat_user_tables.n_dead_tup` is 0.
- [ ] **Step 2: Implement the option.**
- [ ] **Step 3: Run the gate on the clean heap.**
  ```bash
  uv run bench run paradedb-wikipedia --engines paradedb,bitbm25-pg --clients 1,8
  ```
  Expected: at least 2x on every top-10 and count workload, correctness 1.000, 0 errors. Then run the same with `--churn 0.1` and report it.
- [ ] **Step 4: Write the docs.** Put the numbers in both READMEs, with the machine and settings.
- [ ] **Step 5: Commit** in each repo: `git commit -m "Benchmark pg_bitbm25 against pg_search: clean and churned heaps"`
