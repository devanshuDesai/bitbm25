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
| 8 ICU, Jieba, OpenCC | | in progress | |

## Findings and rulings during execution

- **query.rs `parses_patterns`** hard-codes the old final-sigma fold; piece 1+2 fixed it on its branch (520e04f) to compare against `normalize`. Fails on this branch only until merge.
- **Security review of d8695f1 (MEDIUM, resource amplification):** `highlight::words` rebuilt `by_pos` per phrase and read every gram of a long text. Fixed: `by_pos` built once; a stacking analyzer's text is read only up to a prefix yielding at most 2^20 tokens (`STACKED_TOKENS / stack_width`), so time and memory are bounded for any text and query; words past it aren't highlighted (`highlight` has no truncation flag in its contract, so the doc comment of `words` states it). Test `stacked_highlights_are_bounded` (1.1 MB text, `ngram=1,255`, 50 phrases).
