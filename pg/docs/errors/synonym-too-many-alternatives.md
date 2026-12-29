# synonym-too-many-alternatives

## Message

"<run>" has <n> synonym alternatives, more than max_alternatives (<m>): call again with max_alternatives => <n>

## SQLSTATE

54000

## Causes

The rules give one run of the words more distinct alternatives than `max_alternatives` (default
32). ParadeDB cuts the list silently; pg_winnow refuses, so no alternative is dropped unseen.

## Diagnose

The DETAIL gives the run, the number needed and the limit.

## Fix

Call `winnow.expand_synonyms` again with `max_alternatives` set to the number needed (at most
4096), or split the rules.

## Example

```
ERROR:  "w" has 33 synonym alternatives, more than max_alternatives (32): call again with max_alternatives => 33
DETAIL:  run = w, needed = 33, max_alternatives = 32
HINT:  Call it again with max_alternatives => 33: winnow.expand_synonyms('d_idx', 'body', ..., max_alternatives => 33).  See winnow error synonym-too-many-alternatives.
```
