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
| 10 fix (security review) | 21b1361, ba5a650 | done | synonym alternatives deduplicated with a set on load; oversized runs refused before building; 4097-alternative cap per left side |

## Findings and rulings during execution

- **query.rs `parses_patterns`** hard-codes the old final-sigma fold; piece 1+2 fixed it on its branch (520e04f) to compare against `normalize`. Fails on this branch only until merge.
- **Security review of d8695f1 (MEDIUM, resource amplification):** `highlight::words` rebuilt `by_pos` per phrase and read every gram of a long text. Fixed: `by_pos` built once; a stacking analyzer's text is read only up to a prefix yielding at most 2^20 tokens (`STACKED_TOKENS / stack_width`), so time and memory are bounded for any text and query; words past it aren't highlighted (`highlight` has no truncation flag in its contract, so the doc comment of `words` states it). Test `stacked_highlights_are_bounded` (1.1 MB text, `ngram=1,255`, 50 phrases).
- **ParadeDB's binary, not its source, fixes crate versions:** the 0.26.6 image ships jieba-rs 0.10.3, lindera 6.2.0, icu_segmenter 2.3.0 (`grep` of `pg_search.so`); `_ext/paradedb`'s lock says jieba-rs 0.11, whose non-Chinese splitting differs (`hello-world`, `y+1`). We pin the shipped versions.
- **Jieba emits spaces and punctuation as tokens** in ParadeDB; we keep them (filters such as `trim` can drop them), so tokens match.
- **OpenCC conversion runs phrase by phrase** in chunks under the crate's 5,000-byte parallel threshold, so no rayon thread starts inside a host; each converted character's range is its phrase's source bytes (the spec's "a converted phrase remembers the source byte range").
- **Security review of the synonym union (MEDIUM, quadratic dedup):** fixed in 21b1361. Rules and alternatives per left side are not capped by count, since the spec applies every rule passed. Each side's stored distinct alternatives are capped at 4097: past that no `max_alternatives` (at most 4096) could take the run, so it is refused as `synonym-too-many-alternatives` with needed "more than 4096".
- **CC-CEDICT:** `licenses/analysis/cc-cedict-CC-BY-SA-4.0.txt` is the dictionary's own notice (attribution, and the CC BY-SA 4.0 link). The licence's full legal code is not checked in. A package that enables `lindera-zh` must add it. That's a call for the user (spec "Calls" 9).
