# pg_bitbm25 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A pgrx extension, `pg_bitbm25`, that adds a `bitbm25` index access method with a custom scan. It gives Postgres tables exact-BM25 search with TIN's SQL (`==>`, `bitbm25.score(ctid)`), and is benchmarked against pg_search at a 2x gate.

**Architecture:**
- **Storage:** the engine's segment and exclusion bytes live, opaque, in stamped, WAL-logged page chains in the index relation. Every backend maps a segment from a verified local cache file. New rows go to a pending list; VACUUM applies deletes and merges.
- **Search:** a planner hook replaces scans of any table with `==>` by a custom scan driving the engine's `Search` (`cursor`, `for_each`). An upper-path hook computes `count(*)` with `Search::count` and a `Visibility` backed by the visibility map.
- **Engine use:** the extension uses only the engine contract's public API. It never relies on row order, row numbers or byte layouts.

**Tech Stack:** Rust, pgrx (the newest release supporting Postgres 17 and 18), Postgres 17 and 18 built with injection points and TAP support, the bitbm25 engine (path dependency, contract API), Postgres's isolation tester and TAP framework, Docker (paradedb image) for the benchmark.

**Spec:** `docs/superpowers/specs/2026-11-20-postgres-extension-design.md`, which uses only `docs/superpowers/specs/2026-11-25-engine-contract-design.md`. Read both before any task. Section names below refer to the extension spec. The engine work is `docs/superpowers/plans/2026-11-25-engine-contract.md`. Tasks 12 onward need its Task 11 merged in. Task 1 doesn't.

## Global Constraints

- Postgres 17 and 18 only. Every pgrx test runs on both (`cargo pgrx test pg17` and `pg18`), and so do `make installcheck` isolation and TAP runs.
- All downloads and builds on `/Volumes/ExternalData`. In every shell, `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5`. Docker runs in the Colima VM on `/Volumes/ExternalData`.
- The shell aliases `rm`, `mv`, `cp`, `ls`, `df` and `du`: use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`.
- Names: extension `pg_bitbm25`, access method `bitbm25`, schema `bitbm25`. The operator `==>` and the default opclass `bitbm25_text_ops` go in the extension's install schema. Never `tin`.
- **Contract only.** `pg/` calls only the engine's public API (enforced, since it's another crate), and assumes nothing the spec's "What a host may not assume" lists. If the extension needs something the contract lacks, stop and report. It becomes an engine contract change, never a workaround here.
- **Postgres's own mechanisms first:**
  - Generic WAL and the bulk-write API;
  - the visibility map;
  - `pgsql_tmp` for scratch;
  - injection points to pause backends;
  - the isolation tester for multi-session schedules;
  - TAP (`PostgreSQL::Test::Cluster`) for restarts, crashes and replicas.
  No home-made pause, lock or test-runner mechanisms.
- Exactness: scores match the oracle (`bitbm25::oracle`) over the index's physical row set, under the contract's tolerance rule. Results match the heap snapshot exactly.
- Nothing returns a wrong row or count. Where the design can't continue safely it raises an error: corruption on a primary, SQLSTATE 40001 on a replica. It never continues on a newer index state.
- Error text for unsupported things says "not supported yet" and names the construct.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Commit only on the work branches; never push unless asked.
- Machine: 16 GB RAM, shared and often loaded. Run full 5M-document benchmarks only in Tasks 20 and 30. Experiments use instruction counts or small prefixes.

## Review Focus

1. **Text that analyzes to nothing, or NULL.** A row of only punctuation or stopwords, an empty string, or NULL is never returned, never crashes the build, and counts correctly (zero-length rows still count toward N). Test: `empty_and_null_rows` in Task 15.
2. **Huge documents.** A single 50 MB text works in INSERT and in CREATE INDEX: it's stored across overflow pages and searchable, and memory stays bounded by `memory_bytes` cuts. Tests: `huge_document` in Task 21, `huge_row_in_build` in Task 15.
3. **The same query text as a constant, a prepared parameter, and a generic plan** (`plan_cache_mode = force_generic_plan`) gives identical results. Test: `param_and_generic_plan` in Task 18.
4. **A table with no rows, or an index whose only rows are pending.** Both scan and count return empty or zero, and the score is defined. Test: `empty_index_and_pending_only` in Task 21.
5. **Non-ASCII queries against the `unicode` tokenizer** (accented, CJK, emoji, mixed case). A query term matches exactly what the same text indexed as. Test: `unicode_round_trip` in Task 15.

---

## Files

Extension (`pg/` in the bitbm25 repo), one responsibility per file:
- `Cargo.toml`, `pg_bitbm25.control`, `src/lib.rs`: module wiring, `_PG_init`, hook chaining (Task 1).
- `Makefile`: no build, only `make installcheck` through PGXS. It runs `ISOLATION` specs from `specs/` and TAP tests from `t/` (Task 1).
- `src/inject.rs`: `injection_point(name)`, a no-op unless built with feature `injection_points` (Task 1).
- `src/am.rs`: `IndexAmRoutine` handler, `amoptions`, cost stubs (Tasks 1 and 12).
- `src/sql.rs`: `==>`, `bitbm25.score`, `bitbm25.verify`, opclass SQL (Tasks 1, 15 and 17).
- `src/options.rs`: reloptions to the engine's `Analyzer`, `Params` and tuning, and refusals (Task 12).
- `src/ids.rs`: ctid to u64 (Task 12).
- `src/errors.rs`: engine `io::Error` to Postgres errors (Task 18).
- `src/page/stamp.rs`, `src/page/meta.rs`, `src/page/chain.rs`: stamps, metapage, chain writer and reader (Task 13).
- `src/page/manifest.rs`, `src/page/alloc.rs`: in-flight claims (Task 13); manifest, delta swaps, free and retired lists (Task 14).
- `src/build.rs`: `ambuild`, `ambuildempty` (Task 15).
- `src/cache.rs`, `src/view.rs`: cache files and the per-backend view of an index (Task 16).
- `src/scan/plan.rs`: `set_rel_pathlist_hook`, eligibility, errors, paths (Task 17).
- `src/scan/exec.rs`: execution, score state, EvalPlanQual (Tasks 18 and 26).
- `src/scan/count.rs`: `create_upper_paths_hook`, the count executor and its `Visibility` (Tasks 19 and 25).
- `src/pending.rs`: `aminsert`, pending entries, flush (Tasks 21 and 22).
- `src/vacuum.rs`: `ambulkdelete`, `amvacuumcleanup` (Tasks 23 and 24).
- `src/testing.rs` (feature `pg_test`): oracle glue and pg_test-only SQL helpers.
- `specs/*.spec` and `expected/*.out`: isolation tests. `t/*.pl`: TAP tests.

Benchmark (`/Volumes/ExternalData/repos/open-search-bench`): `docker/pg_bitbm25.Dockerfile`, `docker-compose.yml`, `bench/engines/postgres.py`, `bench/engines/__init__.py`, `bench/run.py`, `README.md` (Tasks 20 and 30).

**Branches:**
- `pg-extension`, in the worktree `/Volumes/ExternalData/repos/bitbm25-pg`, is cut from `engine-contract` (whatever state it is in). Before Task 12, and whenever the engine branch moves, run `git merge engine-contract`.
- The bench work goes on `pg-bitbm25-engine` in open-search-bench.

---

## Milestone A: Loading spike and test harness

### Task 1: Scaffold `pg/`, prove the hooks load in time, stand up the test tools

**Files:**
- Create: `pg/Cargo.toml`, `pg/pg_bitbm25.control`, `pg/src/lib.rs`, `pg/src/am.rs`, `pg/src/sql.rs`, `pg/src/inject.rs`, `pg/src/testing.rs`, `pg/Makefile`, `pg/.gitignore`, `pg/t/001_loading.pl`, `pg/specs/smoke.spec`, `pg/expected/smoke.out`

**Interfaces:**
- Produces:
  - `bitbm25_handler(internal) -> index_am_handler`, a stub AM: the build creates an empty metapage only, and `aminsert` is a no-op until Task 21.
  - SQL `CREATE ACCESS METHOD bitbm25 TYPE INDEX HANDLER bitbm25_handler`.
  - Operator `==>(text, text) -> bool`, STABLE and parallel-unsafe. Its body raises `==> can only be used with a bitbm25 index scan`.
  - Opclass `bitbm25_text_ops DEFAULT FOR TYPE text USING bitbm25 AS OPERATOR 1 ==> (text, text)`.
  - `bitbm25.test_planned() -> bigint` (pg_test and `injection_points` builds only): how often our `set_rel_pathlist_hook` saw a rel with a bitbm25 index in this backend.
  - Hook chaining: `prev_set_rel_pathlist` and `prev_create_upper_paths` are saved in `_PG_init` and called first.
  - `pub fn injection_point(name: &CStr)` in `inject.rs`, which calls `pg_sys::InjectionPointRun` (PG 18 takes a second `arg`, passed null) under `#[cfg(feature = "injection_points")]`, and is empty otherwise. Point names are `bitbm25-<operation>-<place>`. Later tasks add points and name them.
  - `pg/Makefile`:
    ```make
    PG_CONFIG ?= pg_config
    ISOLATION = $(basename $(notdir $(wildcard specs/*.spec)))
    ISOLATION_OPTS = --load-extension=injection_points --load-extension=pg_bitbm25
    TAP_TESTS = 1
    PGXS := $(shell $(PG_CONFIG) --pgxs)
    include $(PGXS)
    ```

- [ ] **Step 1: Set up the toolchain on the external volume.**
  ```bash
  export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx
  cargo install cargo-pgrx --version "$PGRX_VERSION" --locked
  cargo pgrx init --pg17 download --pg18 download \
    --configure-flag=--enable-injection-points --configure-flag=--enable-tap-tests
  ```
  - Set `PGRX_VERSION` first, to the newest pgrx release on crates.io that supports both pg17 and pg18. The same exact version goes into `pg/Cargo.toml` (`pgrx = "=<v>"`, `pgrx-tests = "=<v>"`) and the Task 20 Dockerfile.
  - If this pgrx's `init` has no `--configure-flag`, check `cargo pgrx init --help` for its way to pass configure flags, and use that.
  - Then, for each version's source tree under `$PGRX_HOME`, run `make -C <tree> -C src/test/modules/injection_points install`, `make -C <tree> -C src/test/isolation install` and `make -C <tree> -C src/test/perl install`.
  - Install `IPC::Run` under `/Volumes/ExternalData/XDG/perl5` (`PERL_MM_OPT=INSTALL_BASE=/Volumes/ExternalData/XDG/perl5 cpan IPC::Run`).

  Expected: `$PGRX_HOME/17.*` and `18.*` exist, `pg_config --configure` shows both flags, and nothing new is under `~/.pgrx`.
- [ ] **Step 2: Create the crate.**
  - Create the worktree: `git worktree add -b pg-extension /Volumes/ExternalData/repos/bitbm25-pg engine-contract`.
  - Run `cargo pgrx new pg` in the repo root and move the result into place.
  - Set `[dependencies] bitbm25 = { path = ".." }`, `[dev-dependencies] bitbm25 = { path = "..", features = ["oracle"] }`, and `[features] pg_test = [] injection_points = []`.
  - Don't add `pg/` to any workspace with the engine.
- [ ] **Step 3: Write the failing tests.**
  - `t/001_loading.pl` (TAP, `PostgreSQL::Test::Cluster`). Each `safe_psql` is a fresh backend, which a `#[pg_test]` can't give. Cases:
    - `hook fires in same planning`: on a table with a bitbm25 index, the first `EXPLAIN SELECT * FROM t WHERE body ==> 'a'` in a fresh connection, followed by `SELECT bitbm25.test_planned()` in the same session, gives at least 1. The same holds for `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` and for `count(*)`.
    - `no index errors at execution`: `SELECT 'a' ==> 'a'` raises `==> can only be used with a bitbm25 index scan`.
  - `specs/smoke.spec` (isolation): session 1 runs a pg_test-only `bitbm25.test_pause()`, which hits injection point `bitbm25-test-pause`. Session 2 attaches it with `injection_points_attach('bitbm25-test-pause', 'wait')`, sees session 1 blocked, and wakes it with `injection_points_wakeup`. This proves the injection points and the isolation tester work together.
  - `#[pg_test] previous_hooks_still_called`: a test-only hook installed as the "previous" pointer before ours records a call, and planning still records it.
- [ ] **Step 4: Run them to make sure they fail.**
  ```bash
  cd pg && cargo pgrx test pg18
  cargo pgrx install --features "pg_test injection_points" --pg-config $(cargo pgrx info pg-config pg18)
  cargo pgrx start pg18
  make installcheck PG_CONFIG=$(cargo pgrx info pg-config pg18)
  ```
  Expected: FAIL (no hooks yet).
- [ ] **Step 5: Implement `_PG_init`.** It installs both hooks with chaining, and the AM handler stub and SQL above. Use `extension_sql!` for the AM, operator and opclass.
- [ ] **Step 6: Run on pg17 and pg18.**
  Expected: PASS. **If the same-planning case fails on either version:**
  - make `_PG_init` refuse to install hooks outside `shared_preload_libraries` (`process_shared_preload_libraries_in_progress`), with a clear error;
  - make the TAP and isolation setups preload `pg_bitbm25`;
  - record the outcome in `pg/README.md`, and change spec goal 5 to "preload required" in the same commit.
- [ ] **Step 7: Commit.** `git commit -m "pg: scaffold pg_bitbm25; hooks chain and load before path building; injection points, isolation and TAP wired up"`

---

## Milestone B: Engine contract

Tasks 2 to 11 are in `2026-11-25-engine-contract.md`, on branch `engine-contract`. Merge it into `pg-extension` before Task 12.

---

## Milestone C: A read-only index, benchmarked early

### Task 12: Options and row ids

**Files:**
- Create: `pg/src/options.rs`, `pg/src/ids.rs`
- Modify: `pg/src/am.rs` (`amoptions`)

**Interfaces:**
- Produces:
  - `pub struct IndexOptions { pub analyzer: Analyzer, pub params: Params, pub tuning: String, pub max_mutable_segment_size: u64, pub dead_percent_threshold: f64 }`.
  - `pub fn from_relation(index: &PgRelation) -> IndexOptions`, and `pub fn validate(reloptions) -> Result<(), String>`, called by `amoptions`.
  - `pub fn pack(tid: ItemPointerData) -> u64` (`block << 16 | offset`), `pub fn unpack(u64) -> ItemPointerData`, and `pub fn page_ids(block: BlockNumber) -> RangeInclusive<u64>` (`block << 16 ..= block << 16 | 0xFFFF`).
- The option table is the spec's "Index options", with exact names, ranges and defaults:
  - `tokenizer = 'unicode'` maps to `"standard case=fold accents=fold maxtoken=256"`, and `tokenizer = 'whitespace'` to `"whitespace case=fold accents=fold maxtoken=256"`. These are the engine Task 3 constants; `case_folding`, `accent_folding` and `max_token_bytes` override their keys.
  - TIN's stemmer codes map to the engine's language names, so `en` becomes `stem=english`.
  - `engine_tuning` is passed to `BuildOptions::tuning` unparsed; the engine validates it.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `defaults`: a plain `CREATE INDEX ... USING bitbm25 (body)` gives `analyzer.to_string() == "standard case=fold accents=fold maxtoken=256"`, k1 1.2, b 0.75, tuning `""`, 4194304 and 0.2.
  - `tin_whitespace_maps_to_folding`: `tokenizer='whitespace'` gives `whitespace case=fold accents=fold maxtoken=256`.
  - `stemmer_codes`: `stemmer='en'` gives `... stem=english`. `stemmer='xx'` errors, and so does `stemmer='en', case_folding='preserve'`.
  - `ranges`: `k1=1001` errors naming k1; `b=1.5` errors; `max_mutable_segment_size=1000` errors; `max_token_bytes=3` errors.
  - `refused_options`: each of `score_stop_words`, `position_gaps`, `initial_segment_count`, `target_segment_count`, `max_merged_segment_size`, `graphemes='retain'` and `long_tokens='truncate'` errors with `not supported yet`. `graphemes='emoji'` and `long_tokens='split'` are accepted.
  - `engine_tuning_validated`: `engine_tuning='order=added'` is accepted, and `engine_tuning='nope=1'` errors at CREATE INDEX with the engine's message.
  - `tid_round_trip`: `unpack(pack(t)) == t` for block 0 offset 1, block `u32::MAX - 1` offset `u16::MAX`, and 1,000 random tids. `pack` preserves order, and `page_ids(b)` contains `pack` of every tid on page b.
- [ ] **Step 2: Run** `cargo pgrx test pg18 options`. Expected: FAIL.
- [ ] **Step 3: Implement** with string and real reloptions registered in `_PG_init`, parsed with `build_reloptions`. Validation builds the analyzer with `str::parse::<Analyzer>` and the tuning with a throwaway `Builder::new`.
- [ ] **Step 4: Run** on pg17 and pg18. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: index options mapped to the engine's analyzer and tuning; ctid packing"`

### Task 13: Stamped page chains and the metapage

**Files:**
- Create: `pg/src/page/mod.rs`, `pg/src/page/stamp.rs`, `pg/src/page/meta.rs`, `pg/src/page/chain.rs`, `pg/src/page/alloc.rs`, `pg/t/002_meta_restart.pl`

**Interfaces:**
- Produces:
  - `#[repr(C)] pub struct Stamp { kind: u8, ordinal: u32, chain_id: u64, next: BlockNumber }`, in the special space, and `pub enum Kind { Meta, Manifest, Segment, Exclusion, Pending, Overflow }`.
  - `pub struct PendingPos { block: BlockNumber, offset: u16 }` and `pub struct PendingRef { head: PendingPos, tail: PendingPos, rows: u64, bytes: u64 }`, both all-zero until Task 21.
  - `pub struct Claim { owner: TransactionId, pages: Vec<BlockNumber> }`, and `pub fn claim(index, n: u32) -> Claim` in `alloc.rs`. It extends the file, and records the claim in `Meta::in_flight` with one WAL record before any page is written. Task 14 makes it take pages from the free list first.
  - `pub struct Meta { layout_version: u32, incarnation: u64, analyzer_text: String, analysis_version: u32, k1: f64, b: f64, tuning: String, next_chain_id: u64, generation: u64, pending: PendingRef, manifest: ChainRef, in_flight: Vec<Claim> }`.
    - `pub fn read_meta(index) -> Meta` copies it out under a share lock.
    - `pub fn update_meta(index, f: impl FnOnce(&mut Meta))` takes the exclusive lock, writes Generic WAL, and keeps data below `pd_lower`.
  - `#[derive(Copy)] pub struct ChainRef { first: BlockNumber, chain_id: u64, bytes: u64, pages: u32 }`.
  - `pub enum WriteMode { Bulk /* smgr bulk write, build only */, Shared /* shared buffers, BAS_BULKWRITE ring, log_newpage */ }`.
  - `pub struct ChainWriter`, which implements `std::io::Write` and is what `Builder::write_to`, `Merge::write_to` and `Exclusion::write_to` write into. The output's size isn't known in advance, so it claims pages itself, 64 at a time, as it fills them.
    - `ChainWriter::new(index, kind, chain_id, mode)`, and `finish(self) -> (ChainRef, u32 /*crc32 of all bytes written*/, Vec<Claim>)`.
    - The CRC is computed as bytes pass through, so the extension never reads inside engine bytes.
    - Pages of its claims that it didn't fill go to the free list when the claims are published (`swap`, Task 14).
  - `pub fn read_chain(index, r: &ChainRef, kind) -> Result<AlignedBytes, ReadError>` and `pub fn copy_chain(index, r, kind, w: &mut impl Write) -> Result<(), ReadError>`. Both check every page's stamp under the buffer lock.
  - `pub enum ReadError { StampMismatch { block, expected: Stamp, found: Stamp } }`. `AlignedBytes` is an 8-aligned buffer backed by a `Vec<u64>` that implements `AsRef<[u8]>`, ready for `Segment::from_bytes`.
  - `pub fn stamp_mismatch_error(e: ReadError) -> !` raises `ERRCODE_DATA_CORRUPTED` on a primary. During recovery it raises `ERRCODE_T_R_SERIALIZATION_FAILURE` (40001) with "replay reused pages this query was reading; retry".

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] chain_round_trip`: write 0, 1, 8191, 8192 and 1,000,000 bytes in both modes, and read them back equal and 8-aligned.
  - `#[pg_test] engine_bytes_through_chain`: `Builder::write_to(&mut ChainWriter)`, then `read_chain` and `Segment::from_bytes`, passes `verify` and equals the builder's `SegmentInfo`.
  - `#[pg_test] stamp_mismatch_detected`: after overwriting one page's stamp `chain_id`, `read_chain` returns `StampMismatch` with that block.
  - `#[pg_test] pd_lower_covers_data`: for every page kind written, `pd_lower` is at least the data's end.
  - `t/002_meta_restart.pl`: `update_meta` (via a pg_test SQL helper) bumps the generation; after `$node->restart` and after `$node->stop('immediate'); $node->start`, the change is there.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** on pg17 and pg18, plus `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: stamped page chains as io::Write, metapage with Generic WAL"`

### Task 14: Manifest, claims, free list

**Files:**
- Create: `pg/src/page/manifest.rs`, `pg/src/page/alloc.rs`, `pg/t/003_recycle.pl`

**Interfaces:**
- Consumes: Task 13's `ChainWriter`, `read_chain`, `update_meta`.
- Produces:
  - `pub struct SegmentEntry { chain: ChainRef, rows: u64, format_version: u32, exclusion: Option<ChainRef>, excluded: u64, exclusion_crc: u32, header_crc: u32 }`.
    - `header_crc` is `ChainWriter::finish`'s CRC32 of the segment's bytes. It serves only to name cache files and to check copies.
    - `fn stats(&self) -> SegmentStats` gives `rows`, `excluded` and `chain.bytes`.
  - `pub struct Retired { pages: Vec<BlockNumber>, horizon: FullTransactionId, cache: Option<(u64 /*chain_id*/, u32 /*header_crc*/)> }`.
  - `pub struct Manifest { segments: Vec<SegmentEntry> /* oldest first */, retired: Vec<Retired>, free: Vec<BlockNumber> }`, and `pub fn read_manifest(index, meta: &Meta) -> Manifest`.
  - `claim` (Task 13) now pops from `free` before extending the file.
  - `pub enum Delta`:
    - `AddSegment { seg, pending_head: PendingPos, claims: Vec<Claim> }`;
    - `ReplaceExclusions { exclusions: Vec<(u64 /*seg chain_id*/, ChainRef, u64 /*excluded*/, u32 /*crc*/)>, claims: Vec<Claim> }`;
    - `ReplaceSegments { inputs: Vec<u64>, output: SegmentEntry, claims: Vec<Claim> }`;
    - `Recycle`;
    - `ReclaimInFlight`.
  - `pub fn swap(index, d: Delta)`. Precondition: the caller holds the structure lock.
    1. Under the metapage exclusive lock, it rereads the current manifest and metapage, and applies only `d`.
    2. It writes a new manifest chain and updates the metapage: manifest pointer, generation + 1, and the pending head for `AddSegment`. The delta's claims leave `in_flight`: their written pages are now in the manifest, and their unwritten pages go to `free`.
    3. The pending tail is never written. The old manifest's pages go to `retired`.
  - `pub fn structure_lock(index, wait: bool) -> Option<StructureGuard>`: a heavyweight lock on the index; the exact tag is the builder's choice. A debug assertion checks that it is never called while a buffer lock is held.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] claims_never_collide`: two claims back to back share no page.
  - `#[pg_test] swap_keeps_concurrent_additions`: start from manifest M with segment A. Prepare `ReplaceSegments{inputs:[A]}`, swap in `AddSegment(B)` meanwhile, then apply the replacement. The result holds the merged segment and B.
  - `#[pg_test] swap_never_moves_tail`: pending entries appended after an `AddSegment` delta is prepared stay after the swap.
  - `#[pg_test] reclaim_in_flight`: a claim whose owner xid aborted goes back to `free` on `ReclaimInFlight`.
  - `t/003_recycle.pl`: a retired chain whose horizon is newer than an open snapshot (a `background_psql` session in `REPEATABLE READ`) stays retired until that snapshot closes, and is freed by the next `Recycle` after.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Take the horizon with `ReadNextFullTransactionId()` at retirement, and recycle with `GlobalVisCheckRemovableFullXid`.
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: copy-on-write manifest with delta swaps, claimed allocation, horizon-gated free list"`

### Task 15: CREATE INDEX, REINDEX, verify

**Files:**
- Create: `pg/src/build.rs`
- Modify: `pg/src/am.rs` (`ambuild`, `ambuildempty`), `pg/src/sql.rs` (`bitbm25.verify(regclass) -> void`), `pg/src/testing.rs`

**Interfaces:**
- Consumes: `IndexOptions`, `pack`, `ChainWriter` (`Bulk` mode), `swap`, and the engine's `Builder`, `BuildOptions`, `merge_plan`, `Merge`, `Segment`, `Part`.
- Produces:
  - A built index with a new random `incarnation` and the built-with options in the metapage: analyzer text form, `ANALYSIS_VERSION`, k1, b and tuning.
  - `bitbm25.verify(regclass)` checks every chain's stamps, segment bytes (`Segment::verify`), exclusion CRCs and pending CRCs, and that cache files equal page bytes. On failure it raises `ERRCODE_DATA_CORRUPTED` naming the chain.
  - In `testing.rs` (pg_test only):
    - `pub fn parts_from_pages(index) -> Vec<Part>`, which reads segments and exclusions straight from pages;
    - `pub fn assert_matches_oracle(table, column, query_text, k)`, which runs a `Search` over those parts and compares it with `bitbm25::oracle::score` over `SELECT ctid, col FROM table` (physical rows, excluded ones marked) with `check_ranking`;
    - `bitbm25.test_segments(regclass) -> SETOF (chain_id bigint, rows bigint)`.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `build_matches_oracle`: 20,000 rows of `oracle::corpus`; 50 random TIN-syntax queries match the oracle.
  - `build_cuts_segments_at_memory`: with `maintenance_work_mem = '1MB'` and 50,000 rows, the build writes more than one segment before merging, and the final segment count obeys `merge_plan` (applying it again yields no groups).
  - `rows_added_in_any_order`: a table filled in random ctid order (inserts, deletes, VACUUM, inserts), then CREATE INDEX, matches the oracle. The build adds rows in heap-scan order and relies on no order.
  - `broken_hot_chain`: CREATE INDEX after a HOT update sets `indcheckxmin`, and results still match.
  - `empty_and_null_rows` (Review Focus 1): rows `''`, `'!!!'`, `NULL` and normal rows. The build succeeds, only the normal rows match, and the empty texts count toward N, so the scores equal the oracle's with them included.
  - `unicode_round_trip` (Review Focus 5): rows `Café`, `東京タワー`, `I ❤️ pizza`, `MiXeD`. The queries `cafe`, `CAFÉ`, `東京`, `❤️` and `mixed` each find exactly their row.
  - `huge_row_in_build` (Review Focus 2): one 50 MB row among 1,000 builds within `maintenance_work_mem = '64MB'`, and its rarest term finds it.
  - `verify_detects_corruption`: after flipping one byte in a segment page via a pg_test-only `bitbm25.test_corrupt(regclass, block)`, `verify` raises.
  - `unlogged_index`: the init fork holds an empty, valid metapage. The restart half of this test is in `t/004_unlogged.pl`: after `stop('immediate')` and start, the index is empty and valid.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement `ambuild`.**
  - Use `table_index_build_scan`, with a callback calling `Builder::add(pack(tid), text)`.
  - When `memory_bytes() > maintenance_work_mem`, `write_to` a `ChainWriter` and start a new builder.
  - At the end, apply `merge_plan` with `Merge`, giving it `memory(maintenance_work_mem)` and `scratch(scratch_dir(..))`. Repeat until the plan is empty.
  - `pub fn scratch_dir(tablespace: Oid) -> TempDir`, in `build.rs`, is a directory named `pgsql_tmp<pid>.bitbm25.<n>` inside `TempTablespacePath`'s directory, so Postgres's startup cleanup removes it after a crash. It is removed on drop.
  - Finish the bulk writer before returning.
  - `ambuildempty` writes the metapage to the init fork and WAL-logs it.
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: CREATE INDEX through the engine Builder and Merge into page chains; bitbm25.verify"`

### Task 16: Cache files and the per-backend view

**Files:**
- Create: `pg/src/cache.rs`, `pg/src/view.rs`, `pg/t/005_cache.pl`

**Interfaces:**
- Consumes: `read_meta`, `read_manifest`, `copy_chain`, `read_chain`, and the engine's `Segment::open`, `Segment::verify`, `Segment::exclusion_from_bytes`, `Part`.
- Produces:
  - `pub struct View { pub generation: u64, pub incarnation: u64, pub options: IndexOptions, pub entries: Vec<SegmentEntry>, pub parts: Vec<Part>, pub pending: Option<Segment> }`, with `fn all_parts(&self) -> Vec<Part>` (segments, then the pending segment with no exclusion).
  - `pub fn open_view(index: &PgRelation) -> View`.
    - It reads the metapage once, and raises the REINDEX error when the stored `analysis_version` differs from `bitbm25::ANALYSIS_VERSION`, or a segment's `format_version` is outside `bitbm25::SEGMENT_FORMATS`.
    - Segments and exclusions come from a backend cache keyed by `(RelFileLocator, incarnation, chain_id)`. The pending segment is keyed by `(head, tail, generation)`, and stays `None` until Task 21.
  - `cache::segment_path(locator, incarnation, chain_id, header_crc) -> PathBuf`, under `$PGDATA/bitbm25_cache/`.
  - `cache::ensure(index, entry) -> Segment`:
    1. copy the pages to `<path>.tmp.<pid>.<rand>`;
    2. `Segment::open` it and `verify`;
    3. fsync, rename, and open the final path.

    A "not found" on rename or open rebuilds.
  - `cache::check_stamp_file()` wipes the cache root when the system identifier or timeline differs.
  - `cache::sweep(index)` runs at most once a minute per backend. It removes final files absent from a fresh manifest, temp files whose pid isn't running, and directories of dropped relations or old incarnations.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] view_equals_pages`: a `Search` over `view.all_parts()` equals one over `parts_from_pages`.
  - `#[pg_test] truncate_same_transaction`: `BEGIN; CREATE TABLE; CREATE INDEX; insert, then rewrite the table; TRUNCATE; insert other rows; query` serves no old segment.
  - `#[pg_test] reindex_needed_on_version_change`: patching the metapage's `analysis_version` (pg_test helper) makes a query fail with `the index was built by another version of pg_bitbm25; run REINDEX`.
  - `t/005_cache.pl`:
    - deleting the cache directory leaves results unchanged;
    - corrupting a cache file makes `bitbm25.verify` report it;
    - rewriting the stamp file's timeline makes the next open delete the old files;
    - eight `background_psql` sessions query while one runs `bitbm25.test_sweep()` in a loop, and every query succeeds and matches.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: verified, fsynced cache files; per-backend view as engine parts"`

### Task 17: Planner hook: eligibility, errors, paths

**Files:**
- Create: `pg/src/scan/mod.rs`, `pg/src/scan/plan.rs`
- Modify: `pg/src/sql.rs` (`bitbm25.score(tid) -> real`, STABLE and parallel-unsafe; its body reads scan state from Task 18, and errors when there is none)

**Interfaces:**
- Consumes: `IndexOptions` and the metapage options, for the REINDEX checks.
- Produces:
  - `struct ScanPlanInfo { index_oid: Oid, query_expr: Expr, key_expr: Expr, ordered: bool, score_used_above: bool }`, serialized into `custom_private` and `custom_exprs`. Planning adds `index_oid` to `glob->relationOids`, so cached plans are invalidated.
  - `CustomScanMethods` named `bitbm25`. `EXPLAIN` shows `Index: <name>` and `Query: <expr>`.
  - The exact plan-time errors, from the spec's "Planning":
    - `==> on <table>.<column> needs a bitbm25 index on that column`, with the hint `the partial index <name> does not cover this query` when one exists;
    - `bitbm25 indexes <a> and <b> on <column> have different settings; drop one`;
    - `more than one ==> on one table is not supported yet`;
    - `==> under OR or NOT is not supported yet`;
    - `==> in INSERT ... ON CONFLICT is not supported yet`;
    - `bitbm25.score with two bitbm25 scans in one query is not supported yet`;
    - `query text from another table is not supported yet`.

- [ ] **Step 1: Write the failing `#[pg_test]`s** (assertions on `EXPLAIN (FORMAT JSON)`):
  - `custom_scan_chosen`: `WHERE body ==> 'a'` plans `Custom Scan (bitbm25)` even with `enable_seqscan = on` and a 10-row table.
  - `ordered_path_has_no_sort`: `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` has no Sort node.
  - `partial_index`: a partial index `WHERE published` is used for `WHERE published AND body ==> 'a'`. The same query without `published` raises the partial-index hint.
  - `two_indexes`: with the same settings the smaller index is used; with different settings the error is raised.
  - Each error above, triggered by its query.
  - `plan_invalidated_on_drop`: a prepared statement, then `DROP INDEX`, then `EXECUTE` re-plans and raises "needs a bitbm25 index".
  - `options_changed_needs_reindex`: after `ALTER INDEX ... SET (k1 = 2)`, a query raises `run REINDEX after changing k1, b or analysis options`.
  - `previous_hooks_still_called` (from Task 1) still passes.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
  - **Eligibility:** indexes come from `rel->indexlist`, as `IndexOptInfo` with `relam` of bitbm25 and `predOK` true for partial indexes. Match the key with `match_index_to_operand`.
  - **Paths:** replace `rel->pathlist` with the custom paths. The ordered path takes its pathkeys from `root->query_pathkeys` when the first key's expression is `bitbm25.score(<this rel>.ctid)` DESC. Paths are `parallel_safe = false`.
  - **Execution stub:** the scan errors with "not implemented" until Task 18.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: planner hook picks eligible bitbm25 indexes and plans the custom scan"`

### Task 18: Custom scan execution, scores, error mapping

**Files:**
- Create: `pg/src/scan/exec.rs`, `pg/src/errors.rs`
- Modify: `pg/src/sql.rs` (the `score` body)

**Interfaces:**
- Consumes: `open_view`, `ScanPlanInfo`, `unpack`, and the engine's `Query::parse_tin`, `Search`, `Cursor`.
- Produces:
  - `struct ScanState { view: View, search: Search, mode: Mode, cursor: Option<Cursor>, last: Option<(ItemPointerData, f32)>, above: Option<HashMap<u64 /*returned tid*/, Option<f32>>> }`, where `Mode` is `Ordered | UnorderedScored | Unordered`. It is stored per plan node and registered in a backend-local slot for `score()`.
  - The `Search` carries `.interrupt(|| pg_sys::InterruptPending != 0)`. The closure reads the flag only and makes no Postgres call.
  - `bitbm25.score(tid)` returns `last` when the tid equals it, else looks it up in `above`. With no scan state it errors `bitbm25.score requires a bitbm25 index scan in the same query`.
  - `pub fn raise(e: io::Error, context: ErrorContext /* QueryText | Other */) -> !` in `errors.rs`, implementing the spec's "Engine errors":
    - `InvalidInput` raises `syntax_error` for query text and `invalid_parameter_value` otherwise;
    - `Unsupported` raises `feature_not_supported`;
    - `InvalidData` with an `Incompatible` payload raises the REINDEX error, and other `InvalidData` raises `index_corrupted`;
    - `Interrupted` calls `CHECK_FOR_INTERRUPTS()`, then raises `query_canceled` if it returns.
    - Task 24 handles `OutOfMemory` itself.

- [ ] **Step 1: Write the failing `#[pg_test]`s** with `assert_matches_oracle`:
  - `ordered_top_k`: 30 random queries with `LIMIT 10`. Ids and scores equal the oracle.
  - `ordered_with_filter`: `AND id % 7 = 0 ORDER BY score DESC LIMIT 10` equals oracle-then-filter, since the cursor keeps pulling.
  - `unordered_all_matches`: `SELECT ctid FROM t WHERE body ==> q` equals the oracle's match set.
  - `score_above_join_and_sort`: `SELECT p.id, bitbm25.score(p.ctid) FROM t p JOIN other o USING (id) ORDER BY 2 DESC` equals the oracle. After a HOT update of a matching row, its score is still found.
  - `score_without_scan_errors`.
  - `param_and_generic_plan` (Review Focus 3): a constant, `$1`, and `plan_cache_mode = force_generic_plan` give identical results.
  - `rescan`: in a nested loop with the bitbm25 scan as the inner side over a 3-row outer, results are right for each outer row.
  - `statement_timeout_cancels`: `SET statement_timeout = '1ms'` on a 200,000-row OR query raises `query_canceled` (57014), not an engine error.
  - `error_mapping`: bad query text gives SQLSTATE 42601; a phrase gives 0A000 (`not supported yet`, from `parse_tin`).
  - `serializable_predicate_lock`: under SERIALIZABLE, `pg_locks` shows a relation-level `SIReadLock` on the heap after the scan.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement the modes:**
  - **Ordered:** keep the cursor in `ScanState`. Fetch each id with `table_index_fetch_tuple` under the query snapshot, skip invisible rows, and apply quals with `ExecQual`.
  - **Unordered:** `for_each` collects ids; sort them and fetch.
  - **UnorderedScored:** drain the cursor, sort by id, fetch.
  - **SERIALIZABLE:** `PredicateLockRelation(heap, snapshot)` before `open_view`.
  - **Rescan:** reset everything.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: custom scan over the engine Search; bitbm25.score anywhere above it; engine errors as SQLSTATEs"`

### Task 19: Count pushdown

**Files:**
- Create: `pg/src/scan/count.rs`

**Interfaces:**
- Consumes: `open_view`, `page_ids`, `unpack`, and the engine's `Search::count` and `Visibility`.
- Produces:
  - `create_upper_paths_hook`, handling `UPPERREL_GROUP_AGG` for exactly `count(*)` with one base rel, one `==>`, and no other quals, GROUP BY, HAVING, DISTINCT or joins. It adds a custom path returning one `int8` row, cheaper than the Agg over the scan.
  - `struct HeapVisibility<'a> { heap, snapshot, vm_buffer, true_ranges: Vec<RangeInclusive<u64>>, fetches: u64 }`, implementing `Visibility`:
    - `all_visible(ids)` is true when `visibilitymap_get_status` marks every block from `unpack(start).block` to `unpack(end).block` all-visible. It reads the VM bytes directly when the range spans many blocks, and pushes each range it says true to into `true_ranges`.
    - `count_visible(ids)` fetches each tid with `table_index_fetch_tuple` under the snapshot.
  - `fn count_view(view: &View, search: &Search, snapshot, heap) -> (u64, Vec<RangeInclusive<u64>>)`, which returns the count and the recorded true ranges. Task 25 uses both.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `count_plan_shape`: `EXPLAIN SELECT count(*) ... WHERE body ==> q` shows `Custom Scan (bitbm25 count)` and no Aggregate. With `AND id > 5`, it shows the Aggregate over the scan.
  - `count_matches_oracle_vacuumed`: after `VACUUM`, 30 queries equal the oracle count, and a pg_test-only `bitbm25.test_heap_fetches()` stays 0.
  - `count_matches_oracle_unvacuumed`: before VACUUM, and with 10% of rows updated, counts are exact and heap fetches are positive.
  - `count_any_engine_order`: with `engine_tuning = 'order=added'` and with `'order=length'`, the counts agree and are exact. This shows the extension doesn't depend on row order.
  - `count_serializable`: the predicate lock is taken as in Task 18.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** This includes the primary form of the spec's stale-view check: on the same generation the count stands; if anything changed, it is recomputed up to three times, then every candidate is checked against the heap. The exclusion-only subtraction and the replica cancel come in Task 25.
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: count(*) in the index through the engine's Visibility, backed by the visibility map"`

### Task 20: Benchmark engine and the early gate

**Files** (in `open-search-bench`, branch `pg-bitbm25-engine`):
- Create: `docker/pg_bitbm25.Dockerfile`, `tests/test_bitbm25_pg.py`
- Modify: `docker-compose.yml`, `bench/engines/postgres.py`, `bench/engines/__init__.py`, `bench/run.py`, `README.md`

**Interfaces:**
- Consumes: the extension at its Task 19 state.
- Produces:
  - Engine `bitbm25-pg`, the class `BitBm25Pg(_Postgres)` with `table, index = "docs_bb", "docs_bb_idx"`. `create_index` runs `CREATE EXTENSION IF NOT EXISTS pg_bitbm25` and `CREATE INDEX docs_bb_idx ON docs_bb USING bitbm25 (body) WITH (tokenizer = 'whitespace')`.
  - Queries:
    - `top10` builds the text as `" OR ".join(terms)` or `" ".join(terms)`, then runs `SELECT id FROM docs_bb WHERE body ==> %s ORDER BY bitbm25.score(ctid) DESC LIMIT 10`;
    - `count` is `SELECT count(*) FROM docs_bb WHERE body ==> %s`;
    - phrase workloads report unsupported.
  - `size_bytes` is index pages plus cache: `pg_relation_size` plus `bitbm25.cache_bytes(regclass)`, a non-test SQL function added in this task.

- [ ] **Step 1: Pin the image.** Find the paradedb tag that ran 18.6 with pg_search 0.26.6 (from the 2026-11-19 results, or `docker image ls`), and make it the compose default `PARADEDB_TAG`.
- [ ] **Step 2: Write the Dockerfile.**
  - A build stage, `FROM paradedb/paradedb:<tag>` as root, installs build tools, `postgresql-server-dev-18`, rustup and `cargo-pgrx` at the pinned version.
  - It runs `cargo pgrx init --pg18 $(which pg_config)` and `cargo pgrx package` on `pg/`, with `../bitbm25-pg` copied in as the build context (engine included).
  - A final stage, on the same base, copies the package files. The compose service builds this image.
- [ ] **Step 3: Write the failing harness tests:**
  - `test_synthetic_correct`: run the engine on `synthetic-50000`, with correctness 1.000 on every workload except phrase and zero errors.
  - `test_errors_fail_run`: change `bench/run.py` so a run with errors, or with fewer completed queries than the workload has, is reported as failed (spec "Gate").
  - `test_pg_search_still_planned_after_bitbm25`: in one connection, a `bitbm25-pg` query, then a ParadeDB query whose `EXPLAIN` still shows pg_search's custom scan.
- [ ] **Step 4: Run.**
  ```bash
  docker compose build && docker compose up -d
  uv run pytest tests/test_bitbm25_pg.py -v
  ```
  Expected: FAIL first (no engine), then PASS once the engine is added.
- [ ] **Step 5: Run the gate.**
  ```bash
  uv run bench run paradedb-wikipedia --engines paradedb,bitbm25-pg --clients 1,8
  ```
  - Expected: every top-10 and count workload for `bitbm25-pg` shows at least 2x pg_search's qps, with correctness 1.000 and 0 errors. Save the log as `data/pw-bitbm25-pg-v1.log`.
  - **If it misses,** profile the backend pid with `samply` (`/Volumes/ExternalData/XDG/cargo/bin/samply`). Fix the top cause before Milestone D. Engine-side causes (cursor refills, `all_visible` grouping) go back to the engine branch as contract-preserving changes, and a better tuning becomes the engine's default there.
  - Record the numbers and the cause in the commit message.
- [ ] **Step 6: Commit** in the bench repo: `git commit -m "Add bitbm25-pg engine (pg_bitbm25 in the ParadeDB image); runs with errors fail"`

---

## Milestone D: Writes

### Task 21: Pending list

**Files:**
- Create: `pg/src/pending.rs`
- Modify: `pg/src/am.rs` (`aminsert`), `pg/src/view.rs` (pending segment)

**Interfaces:**
- Consumes: `claim`, `update_meta`, and the engine's `Builder::finish`.
- Produces (`PendingRef` and `PendingPos` are from Task 13):
  - `pub fn append(index, tid: ItemPointerData, text: &str)`. Entries are `(ctid, len, bytes, crc32)`, with the text detoasted. An entry that fits the tail page is one Generic WAL record. A longer one claims overflow pages, writes and stamps them, then links them with one record.
  - `pub fn read_pending(index, r: &PendingRef) -> Vec<(u64, String)>`, which checks stamps and CRCs.
  - In `view.rs`, the pending segment is a `Builder` with the index's options, fed `read_pending` in list order, then `finish()`. It is cached by `(head, tail, generation)`.

- [ ] **Step 1: Write the failing `#[pg_test]`s:**
  - `inserted_rows_found`: 500 rows inserted after CREATE INDEX. Ordered, unordered and count results equal the oracle over all rows.
  - `pending_any_ctid_order`: ctids arrive out of order (updates to rows on early pages after later inserts). Counts are exact with the VM shortcut on.
  - `huge_document` (Review Focus 2): a 50 MB text inserts, is found by a term only it contains, and `verify` passes.
  - `empty_index_and_pending_only` (Review Focus 4): an empty table gives 0 rows and count 0. A table whose only rows are pending gives correct results and scores.
  - `aborted_insert_hidden`: after `BEGIN; INSERT; ROLLBACK`, the row isn't returned, and the score's IDF follows the physical-set oracle.
  - `insert_while_cancelled`: a `statement_timeout` during a pending-list read raises 57014, and the next query works.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both versions. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: inserts go to a WAL-logged pending list, searched as one more engine segment"`

### Task 22: Flush, structure lock, backpressure

**Files:**
- Modify: `pg/src/pending.rs` (`maybe_flush`, `flush_all`)
- Create: `pg/specs/flush.spec`, `pg/expected/flush.out`, `pg/t/006_concurrent_inserts.pl`

**Interfaces:**
- Produces:
  - `pub fn flush_all(index, guard: &StructureGuard)` flushes every entry up to the current tail. Tasks 23 and 24 use it.
  - `pub fn maybe_flush(index)` is called at the end of `aminsert`.
    - Over `max_mutable_segment_size` bytes or 16,384 rows, it calls `structure_lock(index, false)`. At four times the limit, it releases buffer locks and waits with `structure_lock(index, true)`.
    - With the lock, it builds a `Builder` from the entries up to the observed tail, `write_to`s a `ChainWriter`, and applies `swap(AddSegment)` with the writer's claims.
  - Injection points `bitbm25-flush-after-claim` and `bitbm25-flush-after-write`.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] flush_at_threshold`: with `max_mutable_segment_size = 131072`, insert until a flush happens. The segment count goes up by one, pending shrinks, and results still equal the oracle.
  - `t/006_concurrent_inserts.pl`: 8 `background_psql` sessions insert 20,000 rows each while flushes happen. Afterwards every inserted id is found exactly once.
  - `specs/flush.spec`, `backpressure_no_deadlock`:
    - s1 attaches `bitbm25-flush-after-claim` as `wait` and inserts past the limit, so it is paused holding the structure lock;
    - s2 inserts past the hard limit and blocks;
    - s3 wakes s1;
    - both finish, there is no deadlock error under `deadlock_timeout = 100ms`, and both rows are found.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the pg tests and `make installcheck`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: inserters flush the pending list under the structure lock, with backpressure"`

---

## Milestone E: VACUUM

### Task 23: ambulkdelete and CREATE INDEX CONCURRENTLY

**Files:**
- Create: `pg/src/vacuum.rs`, `pg/specs/vacuum.spec`, `pg/expected/vacuum.out`
- Modify: `pg/src/am.rs` (`ambulkdelete`)

**Interfaces:**
- Consumes: `structure_lock`, `flush_all`, `swap(ReplaceExclusions)`, and the engine's `Segment::exclude`, `Exclusion::write_to`.
- Produces:
  - `ambulkdelete` holds the structure lock throughout. It flushes, then for each segment calls `segment.exclude(current.as_ref(), |id| callback(unpack(id)))`.
  - Only exclusions whose `excluded()` grew are written as new chains, so CIC's validation pass (whose callback collects tids and returns false) publishes nothing. They are all published in one swap before returning.
  - `IndexBulkDeleteResult` has `num_index_tuples` (rows minus excluded) and `tuples_removed`.
  - Injection point `bitbm25-bulkdelete-after-flush`.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] deletes_hidden_after_vacuum`: delete 30% of rows and VACUUM. Results equal the oracle, with the deleted rows still in the statistics.
  - `#[pg_test] repeated_rounds_idempotent`: `maintenance_work_mem` minimal, so there are several bulk-delete rounds. Counts are exact.
  - `specs/vacuum.spec`:
    - `insert_during_bulkdelete`: VACUUM paused at `bitbm25-bulkdelete-after-flush`; another session inserts and commits a matching row; after VACUUM, it is found.
    - `cic_keeps_rows`: `CREATE INDEX CONCURRENTLY` with an insert committed during validation (paused at the same point). Every committed row is found exactly once, and `bitbm25.verify` passes.
    - `cursor_across_vacuum`: a cursor fetches 5 rows; delete and VACUUM; insert rows that reuse those ctids; fetch the rest. No row with non-matching text appears, and no row appears twice.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: VACUUM excludes dead rows through the engine's Exclusion under the structure lock"`

### Task 24: amvacuumcleanup: merges and recycling

**Files:**
- Modify: `pg/src/vacuum.rs`, `pg/src/am.rs` (`amvacuumcleanup`), `pg/src/cache.rs` (delete retired files), `pg/specs/vacuum.spec`

**Interfaces:**
- Consumes: `scratch_dir` (Task 15), and the engine's `merge_plan`, `Merge`, `SegmentStats`.
- Produces:
  - Cleanup returns early for `analyze_only`. Otherwise:
    1. flush;
    2. `merge_plan(stats oldest first, dead_percent_threshold)`;
    3. for each group: `Merge::new(parts)`, skipping the group if `memory_needed()` exceeds the budget (`maintenance_work_mem`, or `autovacuum_work_mem` under autovacuum) or `write_to` returns `OutOfMemory`;
    4. `.memory(budget).scratch(scratch_dir(..)).interrupt(..)`, then `write_to` a `ChainWriter` without the structure lock;
    5. `swap(ReplaceSegments)` under the lock;
    6. then `Recycle` and `ReclaimInFlight`.
  - Injection point `bitbm25-merge-before-swap`.

- [ ] **Step 1: Write the failing tests:**
  - `#[pg_test] merges_keep_results`: 20 rounds of insert, delete and VACUUM. After each, results equal the oracle, and applying `merge_plan` again gives no groups.
  - `specs/vacuum.spec`, `insert_during_merge`: the merge is paused at `bitbm25-merge-before-swap`, inserts flush meanwhile, and after the swap all rows are found.
  - `#[pg_test] index_size_stable`: 50 rounds of updating 10% of rows and VACUUMing keep `pg_relation_size` within 2x of its size after round 5, so pages are reused.
  - `#[pg_test] over_budget_merge_skipped`: with `maintenance_work_mem = '64kB'`, VACUUM completes without error, the group stays, and results are exact.
  - `#[pg_test] analyze_only_noop` and `index_cleanup_off`: neither merges nor errors.
  - `#[pg_test] retired_cache_files_deleted`, and `scratch_dir_empty_after`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: VACUUM merges by the engine's merge_plan within maintenance_work_mem; pages recycled past their horizon"`

### Task 25: Count stale-view check, complete

**Files:**
- Modify: `pg/src/scan/count.rs`
- Create: `pg/specs/count_stale.spec`, `pg/expected/count_stale.out`

**Interfaces:**
- Consumes: `count_view`'s true ranges, and the engine's `Segment::exclude` and `live_ids`.
- Produces: the spec's "Count" step 2, in full:
  - **Same generation:** the count stands.
  - **Only exclusions changed:** for each segment whose exclusion changed, build `delta = segment.exclude(None, |id| !newly_excluded(id))`, where `newly_excluded` is the new exclusion's `live_ids` set subtracted from the old one's. Run a second `count` over parts `(segment, delta)`, with a `Visibility` whose `all_visible` is always false and whose `count_visible` counts the ids lying in a recorded true range. Subtract that.
  - **Anything else changed, on a primary:** recompute, at most three tries, then check every candidate against the heap.
  - **Anything else changed, during recovery** (`RecoveryInProgress()`): cancel with 40001.
  - Injection point `bitbm25-count-after-vm`.

- [ ] **Step 1: Write the failing isolation tests** in `specs/count_stale.spec`. Each pauses a count at `bitbm25-count-after-vm`:
  - `exclusions_only`: delete matching rows, then VACUUM through bulk-delete and heap removal, with no merge (`dead_percent_threshold = 1`). The resumed count equals the snapshot's true count.
  - `merge_during_count`: VACUUM rewrites the segment, which disappears. The count is exact.
  - `flush_by_vacuum`: the dead rows were pending, and VACUUM flushed them. The count is exact.
- [ ] **Step 2: Run** `make installcheck`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: counts stay exact when VACUUM changes the index mid-count"`

---

## Milestone F: Semantics, durability, replicas, compatibility

### Task 26: EvalPlanQual and SERIALIZABLE

**Files:**
- Modify: `pg/src/scan/exec.rs` (the `ExecScan` recheck callback)
- Create: `pg/specs/epq.spec`, `pg/specs/serializable.spec`, and their `expected/*.out`

**Interfaces:**
- The recheck callback:
  1. evaluates `key_expr` on the replacement slot (NULL never matches);
  2. tests it with the scan's `Matcher` (from `query.matcher()`, built once per scan) and the index's analyzer;
  3. applies the quals;
  4. sets `above[tid] = None` and `last = None` for that row.

- [ ] **Step 1: Write the failing isolation tests:**
  - `epq.spec`:
    - `update_still_matches`: s1's `UPDATE t SET n = n + 1 WHERE body ==> 'apple'` blocks on a row that s2 updated to text still containing apple. After s2 commits, s1 updates it.
    - `update_no_longer_matches`: the same, with s2's text lacking apple. s1 skips it.
    - `expression_index`: the same with an index on `lower(body)` and `WHERE lower(body) ==> 'apple'`.
    - `returning_score_null`: `UPDATE ... RETURNING bitbm25.score(ctid)` gives NULL for the rechecked row and the true score for the others.
    - `for_update`: `SELECT ... FOR UPDATE` behaves like the UPDATE cases.
  - `serializable.spec`, `write_skew`, for both the row scan and the count plan: s1 and s2 each read zero matches, then each inserts a match, and exactly one fails with 40001. isolationtester runs the permutations listed, including s2's insert committing before s1's scan reads.
- [ ] **Step 2: Run** `make installcheck`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "pg: EvalPlanQual rechecks with the engine's Matcher; SERIALIZABLE predicate locks"`

### Task 27: Crash tests

**Files:**
- Create: `pg/t/010_crash.pl`
- Modify: `pg/src/testing.rs` (`bitbm25.test_page_accounting`), and the code paths gaining injection points `bitbm25-merge-after-write`, `bitbm25-overflow-after-write` and `bitbm25-bulkdelete-before-swap`

**Interfaces:**
- `bitbm25.test_page_accounting(regclass) -> TABLE(reachable bigint, free bigint, retired bigint, in_flight bigint, unaccounted bigint)`, pg_test only. It walks every block's stamp and classifies it against the manifest, free list, retired list and in-flight claims.

- [ ] **Step 1: Write the test.** For each injection point (flush after claim, flush after write, merge after write, merge before swap, overflow after write, bulk-delete before swap):
  1. attach it as `wait` in a `background_psql` session and start the operation;
  2. wait with `$node->wait_for_event('client backend', '<point>')`;
  3. `$node->stop('immediate'); $node->start`.

  Then assert: results equal the oracle over committed rows; `bitbm25.verify` passes; and after one VACUUM, `test_page_accounting` reports zero unaccounted pages.
- [ ] **Step 2: Run** `make installcheck`. Expected: PASS, or a failure that points at a bug, which is fixed here with a regression test.
- [ ] **Step 3: Commit.** `git commit -m "pg: crash tests at every allocation and publication point"`

### Task 28: Replicas

**Files:**
- Create: `pg/t/020_replica.pl` (`$primary->backup`, `$standby->init_from_backup(..., has_streaming => 1)`)

- [ ] **Step 1: Write the tests:**
  - `standby exact`: the primary runs inserts, deletes and VACUUM in a loop. After `$primary->wait_for_replay_catchup($standby)`, the standby's results and counts equal the oracle.
  - `reuse cancels`: with `hot_standby_feedback = off`, a standby scan paused at `bitbm25-cache-after-first-page` (the cache build); the primary merges, VACUUMs twice and reuses the pages. The standby query fails with SQLSTATE 40001, not a wrong result.
  - `feedback prevents cancel`: the same with `hot_standby_feedback = on` doesn't cancel.
  - `count on standby`: Task 25's three cases on a standby. Exclusions-only stays exact, and a merge cancels with 40001.
  - `promotion wipes cache`: after `$standby->promote`, the cache stamp's timeline changes, the cache is rebuilt, and results are exact.
- [ ] **Step 2: Run** `make installcheck`. Expected: PASS after fixes.
- [ ] **Step 3: Commit.** `git commit -m "pg: replica tests: exact or 40001, never wrong"`

### Task 29: TIN compatibility against Lead

**Files:**
- Create: `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`

The engine's fixtures (engine Task 3) already pin analysis. This task checks whole query match sets end to end.

- [ ] **Step 1: Start Lead** with the engine's `scripts/lead-fixtures.sh` setup (Docker, AGPL; run, never copied), and expose its port to the TAP test via `LEAD_PORT`. The test skips with a clear message if the variable is unset.
- [ ] **Step 2: Write the test.**
  - Load the same 20,000 texts into both: the engine fixture corpus plus `oracle::corpus` rows, exported once to a file.
  - Index with default options and with `tokenizer = 'whitespace'`.
  - For every query in `lead_queries.txt` that `parse_tin` accepts, the match sets are equal. The queries cover alternatives with and without commas, `CONTAINS`, `AND NOT`, nesting and keyword case.
  - For every query `parse_tin` refuses, our error says `not supported yet`.
- [ ] **Step 3: Run.** Expected: PASS. A mismatch is fixed in the engine's analyzer or `parse_tin`, with an engine regression test and, if analysis changed, an `ANALYSIS_VERSION` bump.
- [ ] **Step 4: Commit.** `git commit -m "pg: match sets equal Lead's on TIN's supported subset"`

### Task 30: Final benchmark, churned run, docs

**Files:**
- Modify: `open-search-bench/bench/run.py` (`--churn 0.1` updates 10% of rows, then VACUUMs, before timing), `open-search-bench/README.md` (engine row), `pg/README.md` (install, SQL, options, limits, the spec's parity list)
- Create: `open-search-bench/tests/test_churn.py`

- [ ] **Step 1: Write the failing test.** `test_churn_updates_and_vacuums`: after `--churn 0.1` on `synthetic-50000`, 10% of rows have a new xmin, and `pg_stat_user_tables.n_dead_tup` is 0.
- [ ] **Step 2: Implement the option.**
- [ ] **Step 3: Run the gate on the clean heap,** with the engine's default tuning.
  ```bash
  uv run bench run paradedb-wikipedia --engines paradedb,bitbm25-pg --clients 1,8
  ```
  Expected: at least 2x on every top-10 and count workload, correctness 1.000, 0 errors. Then run it with `--churn 0.1` and report that. Runs with other `engine_tuning` values are reported, not gated.
- [ ] **Step 4: Write the docs.** Put the numbers in both READMEs, with the machine and settings.
- [ ] **Step 5: Commit** in each repo: `git commit -m "Benchmark pg_bitbm25 against pg_search: clean and churned heaps"`
