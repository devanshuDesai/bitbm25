# snippet-option-invalid

## Message

max_num_chars is <n> (or "limit" / "offset" is <n>, or sort_by is "<value>")

## SQLSTATE

22023

## Causes

A snippet function (`bitbm25.snippet`, `snippets`, `snippet_positions`) got `max_num_chars` below 1, a negative `limit` or `offset`, or a `sort_by` other than `score` and `position`.

## Diagnose

The DETAIL gives the valid values.

## Fix

Pass `max_num_chars` of 1 or more (the fragment's length in bytes, as pg_search compares byte offsets), `limit` and `offset` of 0 or more (`limit => 0` returns every fragment after `offset`), and `sort_by => 'score'` (best first) or `'position'` (document order).

## Example

```
ERROR:  sort_by is "x"
DETAIL:  sort_by is 'score' (best first) or 'position' (document order).
HINT:  Pass a value the detail allows.  See bitbm25 error snippet-option-invalid.
```
