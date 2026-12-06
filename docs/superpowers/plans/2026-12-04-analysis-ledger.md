# Piece 6 (Analysis): execution ledger

| Task | Commit | State | Notes |
|---|---|---|---|
| 1 Pipeline restructure | cf6e32b | done | standard build 50k docs 2.1-3.5 s vs 3.0-3.4 s baseline; identical bytes |
| 2 Lead fixtures | 0fb1419 | done | 76 option sets x 220 lines; positions by `IN FIRST k WORDS` |
| 3 Lead alignment (v2) | af517cb | done | all 76 sets match terms and first positions |
| 4 Filters, text form | af517cb | done | built with 3 (one commit); build 1.7-2.0 s vs 3.2-4.3 s (ASCII/Latin-1 fast paths) |
| 5 Word tokenizers | 1ff0793 | done | |
| 6 ParadeDB fixtures | 59b8246 | done | 71 cases; rulings `empty-token`, `emoji-set` beyond the spec's list |
| 7 n-grams, highlights | d8695f1 | done | |
| 7 fix (security review) | see below | done | stacked highlights bounded |
| 8 ICU, Jieba, OpenCC | a3d72d0 | done | jieba-rs pinned to 0.10.3 (ParadeDB 0.26.6's, found in its binary); all ParadeDB cases match |
| 10 Synonyms | 6402a38 | done | brute-force check on 500 random rule sets |
| 9 Lindera | (this commit) | done | lindera 6.2.0 (ParadeDB 0.26.6's); OpenCC moved to ParadeDB's fork (rev 9dd99ec): crates.io 0.9.0 pins rayon =1.10, Lindera needs ^1.12. With every feature all 71 ParadeDB cases run and match but for listed differences |
| 11 Speed | (this commit) | done | instruction-count gate PASSED (below); analysis_bench numbers in README |
| 10 fix (security review) | 21b1361, ba5a650 | done | synonym alternatives deduplicated with a set on load; oversized runs refused before building; 4097-alternative cap per left side |
| 12 pg options, synonyms | 64153e3..ece40c9 | done | rebased onto found-ext-0b 348c6ff; addendum `2026-12-05-analysis-task12.md`; details below |

## Findings and rulings during execution

- **query.rs `parses_patterns`** hard-codes the old final-sigma fold; piece 1+2 fixed it on its branch (520e04f) to compare against `normalize`. Fails on this branch only until merge.
- **Security review of d8695f1 (MEDIUM, resource amplification):** `highlight::words` rebuilt `by_pos` per phrase and read every gram of a long text. Fixed: `by_pos` built once; a stacking analyzer's text is read only up to a prefix yielding at most 2^20 tokens (`STACKED_TOKENS / stack_width`), so time and memory are bounded for any text and query; words past it aren't highlighted (`highlight` has no truncation flag in its contract, so the doc comment of `words` states it). Test `stacked_highlights_are_bounded` (1.1 MB text, `ngram=1,255`, 50 phrases).
- **ParadeDB's binary, not its source, fixes crate versions:** the 0.26.6 image ships jieba-rs 0.10.3, lindera 6.2.0, icu_segmenter 2.3.0 (`grep` of `pg_search.so`); `_ext/paradedb`'s lock says jieba-rs 0.11, whose non-Chinese splitting differs (`hello-world`, `y+1`). We pin the shipped versions.
- **Jieba emits spaces and punctuation as tokens** in ParadeDB; we keep them (filters such as `trim` can drop them), so tokens match.
- **OpenCC conversion runs phrase by phrase** in chunks under the crate's 5,000-byte parallel threshold, so no rayon thread starts inside a host; each converted character's range is its phrase's source bytes (the spec's "a converted phrase remembers the source byte range").
- **Security review of the synonym union (MEDIUM, quadratic dedup):** fixed in 21b1361. Rules and alternatives per left side are not capped by count, since the spec applies every rule passed. Each side's stored distinct alternatives are capped at 4097: past that no `max_alternatives` (at most 4096) could take the run, so it is refused as `synonym-too-many-alternatives` with needed "more than 4096".
- **CC-CEDICT:** `licenses/analysis/cc-cedict-CC-BY-SA-4.0.txt` is the dictionary's own notice (attribution, and the CC BY-SA 4.0 link). The licence's full legal code is not checked in. A package that enables `lindera-zh` must add it. That's a call for the user (spec "Calls" 9).

## Whole-branch review (Claude Opus, fresh context) and the fix pass

Verdict NOT READY (3 blocking); all fixed in the fix-pass commit:
1. **Overlapping ranges at increment 1** (`ngram` min = max, `convert=` phrases, NFKC) reached `snippet` unpartitioned and could panic: `words` now partitions whenever ranges overlap, not only when tokens stack. Tests: `bc OR cd` on `ngram=2,2`, `漢字` under `convert=t2s`, snippets at every size.
2. **Regex tokenizer quadratic** for crafted patterns (`.*[^A-Z]|[A-Z]`): searches run in windows of 1024 bytes (regex-automata's `Input::range`, whole text as look-around context); a match reaching a window's end is searched again from its start. Ruling: a match longer than half a window can be cut. 1 MB of `A` under that pattern: linear.
3. **Synonym matching O(n·L²)**: a left side is capped at 256 analyzed words (`synonym-rule-invalid`); lookups borrow slices of the words' terms; only lengths some left side has are tried.
4. Major: `stoplist=` cap now on the canonical form, so whatever parses writes a form that parses back.
5. Major: unmatched tokens of one word (`wi-fi`, `東京`) stay one quoted word, which TINQL reads as a phrase as it reads the typed word.
Minors fixed: `convert=` is `analyzer-not-built` only on the tokenizers that take it; Lindera dictionaries are checked at parse; `trim=on` shrinks ranges; README table; `SourceMap::fold` via `rewrite`; tighter round-trip test; Lindera forms in the degenerate-text test with a no-overlap property for the word tokenizers. Merge order: piece 1+2 (520e04f) before this piece, or `main` gets `parses_patterns` red.
Rulings recorded: `stoplist=` caps (64 KiB canonical, 10,000 words), regex window, synonym left side 256 words.

## Parent rulings

- **Per-piece speed gate by instruction counts** (parent, 2026-12-04, as for piece 1+2): `scripts/engine-instr.py` compares `7b39232` with this head, five alternating runs, medians, for whitespace (today's gate configuration) and `standard case=fold accents=fold maxtoken=256`: the build (`/usr/bin/time -l` instructions retired) and the gate's query workloads (or, and, phrase x top10, count; counted in process, open and verify left out, `examples/bench.rs` from piece 1+2's 80a21c4). Pass: queries <= +1.0%, build <= +3%. The wall-clock paired gate runs once per wave on the stacked branches.
- **No dataset downloads**: CJK and Thai numbers use the multilingual fixture corpus repeated; Wikipedia samples are a follow-up for the user.
- **Merge order**: piece 1+2 before this piece (`parses_patterns`).
- **Task 12 (pg/) waits for 0b.** Given the word on 2026-12-05 (0b final at 348c6ff).
- **CC-CEDICT stays out of release packages** (user decision, 2026-12-05): spec "Calls" 9 and README updated; `lindera-zh` remains an opt-in feature.
- **For piece 5 (packaging):** release feature set = default + `icu` + `jieba` + `chinese-convert` + `lindera-ja` + `lindera-ko`, not `lindera-zh`.

## Task 11 results

Instruction-count gate (`/Volumes/ExternalData/gate-an/instr.log`), 250k docs, 5 alternating runs, medians, candidate / 7b39232 (spread is the min..max of the per-run ratios):

| Config | build | and/count | and/top10 | or/count | or/top10 | phrase/count | phrase/top10 |
|---|---|---|---|---|---|---|---|
| whitespace | 1.0167 (1.0147..1.0177) | 0.9985 | 0.9985 | 0.9993 | 0.9996 | 0.9997 | 0.9996 |
| standard | 0.4059 (0.4056..0.4059) | 1.0030 | 0.9977 | 0.9997 | 0.9857 | 1.0003 | 1.0019 |

Every workload passes (queries <= 1.010, build <= 1.03); segments are byte-identical for both configurations. The whitespace build's +1.7% is the pipeline's per-token bookkeeping (increments, the plain-path checks) over a no-copy word.

bench_v2 (wall clock, one pass each, two pairs in opposite order): per-workload ratios swing 0.85..1.25 with run order, so they are noise: the query code is unchanged by this piece. Files: `/Volumes/ExternalData/gate-an/v2-*.txt`.

Binary size: `examples/bench` 3.58 MB against 3.13 MB at 7b39232 (+0.44 MB: the stopwords-iso lists, Lucene's folding table, general-category tables, tantivy-stemmers); with every analysis feature the analysis example is 170 MB (debuginfo included), almost all dictionaries.

## Task 12 (pg text options and SQL synonyms), on the parent's word

### Rebase onto found-ext-0b (348c6ff)

- `git rebase 348c6ff`: all 18 commits replayed with no conflict (only `src/lib.rs` was touched by
  both sides, in different hunks), so no merge was needed. Backup ref
  `backup/piece-analysis-pre-rebase` at the old head 1af38c7.
- After the rebase: `cargo test --no-fail-fast`: lib 122/123 (`query::tests::parses_patterns`,
  the known red fixed by piece 1+2's 520e04f), analysis 35, contract 50, foundation 62, golden 2,
  memory 3, stats 2. `PGPORT=29218 ./check.sh 18` (PGRX_HOME pgrx-an): pgrx 249/249, isolation
  8/8, TAP 330 tests PASS (030 skipped without LEAD_PORT).
- `ANALYSIS_VERSION 2` changed no 0b pg test's expected output: none depends on the old
  tokenization (they use ASCII words, where v1 and v2 agree). Nothing to update.
- `pg/check.sh`: `PGPORT=${PGPORT:-288$v}` (5793de4).

### The plan addendum

`2026-12-05-analysis-task12.md`. Review round 1 (Claude Opus, fresh): NOT READY, 3 blocking;
round 2: NOT READY, 2 blocking; both rounds' blocking findings fixed; stopped at 2 rounds (blocking
count falling, only minors left). The review log is in the addendum.

### Built (test first, a commit each)

| Sub-task | Commit | Tests |
|---|---|---|
| 12.1 options | 64153e3 | `cargo pgrx test pg18`: 291/291 (options_tests 72: RED by construction, the new symbols absent) |
| 12.3 synonyms | 3886882 | pg18 313/313; engine `no_run_is_empty_in_both_modes` RED (`[]`) → GREEN |
| 12.4 t/031 | 50850c4 | `perl -c` OK; CIC part runs in check.sh |
| 12.2 features | 1abebc0 | one build each, `cargo pgrx test pg18 --features <f> options_tests`: icu 73, jieba 72, chinese-convert 73, lindera-ja 73, lindera-ko 73 (each `<f>_field` passed); lindera-zh `cargo check` only |
| 12.5 docs | 34a4751 | |
| 12.6 SQL oracle | open-search-bench `an-bench` 6baed0d, 5b0a001 | 6 passed against the pgrx pg18 server (database sqloracle); a wrong model (stopwords off) is caught |

Findings during the build:
- **A 2,000-byte opclass parameter crashed an assert build** (`TRAP: ItemPointerIsValid(&scan->xs_heaptid)`, `index_fetch_heap`, from `CommandCounterIncrement` → `RelationBuildDesc` inside `index_create`); 1,800 bytes were fine, and `WITH` (pg_class) compressed fine. Postgres writes the index's `pg_attribute` rows, then rebuilds its relcache entry, and only then validates opclass options, so no validator of ours can prevent it. Hypothesis (no Postgres source here to confirm): a catalog multi-insert of a tuple that needed inline compression indexes it with the pre-compression tuple's invalid `t_self`. Cap: a clause's options may take 1,536 bytes as Postgres stores them; checked by a `ProcessUtility` hook before `DefineIndex` (fix pass), and again by the validator.
- Lead isn't on this machine and Docker is off limits: t/031's Lead part skips, like t/030.
- `==>` over `expand_synonyms`' output waits for piece 1+2's phrases (TINQL refuses `"` today); `synonyms_search_waits_for_phrases` pins the refusal and flips at that merge.

### Whole-branch review (Claude Opus, fresh context) and the fix pass

Verdict NOT READY, 3 IMPORTANT, all fixed in ece40c9, each with a test that failed first:
1. `expand_synonyms` named jsonb keys from rows row-level security hides: refused (42501,
   `synonym-argument-invalid`) on an index with jsonb columns when RLS is on for the caller
   (`expand_refused_under_row_security`: no error before).
2. An index with no `WITH` clause re-parsed its (now 57) options at every scan, plan and estimate
   (`amoptions(0)` per call): decoded once per backend; `is_retired` reads nothing
   (`default_options_not_reparsed`: 40 parses in 10 rounds before, 0 after).
3. The 1,536-byte cap counted only analysis `name=value` text: it now counts what Postgres stores
   (text[] header, each element's header and padding) over every option of the clause; per-field
   `k1`/`b` became string options we check (`cap_counts_every_option`: a padded `k1 = '<1900
   spaces>1.2'` crashed the backend before; `negative_k1`, `b_over_one`: no error / Postgres's
   id-less one before). Since `index_create` stores `pg_attribute` and rebuilds the relcache entry
   before it validates opclass options, the cap is checked by a `ProcessUtility` hook before
   `DefineIndex` (installed with the library).
Minors fixed in the same pass: the error page's 4096 text; field options read before
`rd_options` (an invalidation could free it); `\v` quoted in path names; `<not UTF-8>` in
messages; the oracle's docstring says what its synonym half checks.

### Checks at ece40c9

- `PGPORT=29218 ./check.sh 18` (PGRX_HOME pgrx-an): pgrx 318/318, isolation 8/8, TAP 333 tests
  PASS (031's CIC check ran; 030 and 031's Lead part skipped, no LEAD_PORT). An earlier run had
  one flake, `plan_tests::count_cheaper_than_scan_plus_agg` failing with `could not build bitbm25
  cache file ... Os { code: 22, Invalid argument }` (0b's cache code, untouched here); it passed
  alone and in four other full runs.
- `cargo pgrx test pg17`: 317/317 (pg18's one extra is the pg18-only collation test).
- `cargo test --no-fail-fast` (engine): lib 122/123 (`query::tests::parses_patterns`, red until
  piece 1+2's 520e04f), analysis 36, contract 50, foundation 62, golden 2, memory 3, stats 2.
- Feature builds (one at a time, options_tests each): icu 73, jieba 72, chinese-convert 73,
  lindera-ja 73, lindera-ko 73; lindera-zh `cargo check` clean.
- SQL oracle (open-search-bench `an-bench` 5b0a001): 6 passed against the pgrx pg18 server.

### Gate

Instruction counts, `bench/det` (`ab.py 6`, fixed seeds, no ASLR), base `348c6ff` with this
branch's `examples/bench.rs`, candidate this head, 250k docs of the gate corpus, positions on.
Builds: whitespace 1.0150 (per pair 1.0148..1.0152; Task 11 read 1.0167 against 7b39232),
standard 0.4012 (the ASCII fast paths). Whitespace segments byte-identical. Queries with the
setup-only run subtracted were noisy at one pass (0.968..1.044: the setup's ±1.5% of 2G dwarfed
70M-instruction workloads), so they ran again with `REPS` passes (5.8G..7.1G instructions each,
`/Volumes/ExternalData/gate-an12/gate-q.log`):

| Config | or/top10 | or/count | and/top10 | and/count | phrase/top10 | phrase/count |
|---|---|---|---|---|---|---|
| whitespace | 1.0007 | 1.0006 | 1.0005 | 0.9997 | 1.0001 | 1.0002 |
| standard | 1.0000 | 1.0007 | 1.0006 | 0.9998 | 0.9996 | 1.0000 |

Every query <= 1.010 and both builds <= 1.03: PASS.

pgbench smoke (measured, not judged): release builds installed in turn into pg-bench 18.7 (lock
held, server stopped after; the candidate's files are what is installed there now), default
analysis, 100k gate-corpus rows, 1 client, 10 s, A B A B A B, 20 two-word queries each: top-10
OR 17,842 → 19,019 tps (1.066), count AND 19,257 → 21,075 tps (1.094), medians of 3. The
candidate no longer parses the analyzer per scan, and an index without WITH options no longer
re-parses its options per scan, plan and estimate.

`.so` (release, default features): 4.41 MB at 348c6ff, 5.14 MB here (+0.73 MB: stopword lists,
folding tables, regex, the synonym code).

### Rulings (Task 12; with cost if wrong)

The addendum's rulings 1-17, plus:
- Index-level WITH options other than analysis ones with defaults (engine_tuning,
  position_gaps) aren't counted in the WITH cap: defaults aren't stored. Cost: none.
- The cap is 1,536 bytes per clause (not the spec's 64 KiB stopword list): Postgres keeps opclass
  parameters where about 2 KB is the safe limit. Cost: long custom stopword lists must be split
  into languages or shortened.
- Per-field `k1`/`b` are string options checked by us (range errors are option-invalid with an
  id, not Postgres's `out of bounds`); index-level ones stay real reloptions. Cost: none.

### Deferred minors (review and own)

- The ProcessUtility hook is installed when the library loads, so a fresh backend whose first
  pg_bitbm25 statement is `CREATE INDEX` with >2 KB of opclass parameters still meets Postgres's
  own failure (assert build: crash; release: an internal error). Root cause in Postgres not
  pinned (no source here); worth reporting upstream with a repro.
- `long_tokens`/`max_token_bytes` written on an n-gram field are accepted and do nothing (grams
  are never cut): refuse at the tokenizer's level (review minor 5).
- `CREATE INDEX CONCURRENTLY` still leaves an INVALID index for mistakes only resolution sees
  (`(tokenizer = 'whitespace', graphemes = 'retain')`, a bad `regex_pattern`): resolve a field's
  own options in the validator when it names its tokenizer (review minor 6).
- `expand_synonyms` can't be cancelled mid-expansion (the engine takes no interrupt; review 9).
- HINTs name the index unqualified and unquoted (review 10).
- The SQL oracle's synonym half follows the engine's algorithm closely (docstring now says so).

### Follow-ups (not this run)

- The spec's pg_search side-by-side workloads (`expand_synonyms` with 1,000 rules against
  `pdb.expand`, the edge_ngram autocomplete, ngram(3,3), source_code, English Wikipedia with
  stemmer and stopwords) and the CJK/Thai workloads on Wikipedia samples: the samples are a
  download only the user can approve.
- Lead runs of t/030 and t/031 (no Lead server here; Docker off limits).
- At the merge with piece 1+2: `synonyms_search_waits_for_phrases` becomes a row check (==> over
  the quoted synonym output), and `parses_patterns` goes green.
- An every-feature release `.so` and the foundation's cold workload with every feature (the
  outline's Task 11 Step 3): one all-features release build, heavier than one-at-a-time.
