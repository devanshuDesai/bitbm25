# synonym-rule-invalid

## Message

synonym rule <i> doesn't parse at byte <offset>: <why>; expected `a, b, c` or `x, y => p, q r` (`\,` for a comma in a term)

or: synonym rule <i> uses "<term>", but <why>: remove that word from the rule, or use a field whose search analyzer keeps it

## SQLSTATE

22023

## Causes

A rule passed to `bitbm25.expand_synonyms` or `bitbm25.check_synonym_rule` isn't in Solr's
format (an empty term, a second `=>`, a backslash at the end, more than 256 terms on a side), or
one of its terms has a word the field's search analyzer drops (a stopword), or no word at all, or
its left side has more than 256 words.

## Diagnose

The DETAIL gives the rule's index in the array (from 1) and the byte offset, or the term.

## Fix

Rewrite the rule (`a, b, c` for equivalent terms, `x, y => p, q r` for a directed one, `\,` for a
comma inside a term), or drop the term. A `CHECK (bitbm25.check_synonym_rule(rule))` constraint on
a rules table refuses bad rules at `INSERT`.

## Example

```
ERROR:  synonym rule 1 doesn't parse at byte 4: an empty term; expected `a, b, c` or `x, y => p, q r` (`\,` for a comma in a term)
DETAIL:  rule = 1, offset = 4
HINT:  Fix rule 1 at byte 4: write a, b, c or x, y => p, q r, with \, for a comma in a term.  See bitbm25 error synonym-rule-invalid.
```
