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
- **Task 12 (pg/) waits for 0b.**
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
