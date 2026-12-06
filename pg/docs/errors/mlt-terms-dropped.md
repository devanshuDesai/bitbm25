# mlt-terms-dropped

## Message

more_like_this dropped <n> of its selected terms

(a NOTICE, not an error)

## SQLSTATE

01000 (NOTICE)

## Causes

`bitbm25.more_like_this` writes each selected term as the first word of the document that produced it, and keeps it only if the field's search analyzer turns that word back into exactly that one term. TINQL has no scored form for a pre-analyzed term (`MATCHES` is unscored), so a term no source word reproduces is dropped rather than replaced by a term the ranking rejected. It happens on a field whose search analyzer differs from its index analyzer, or with n-grams of variable length.

## Diagnose

The DETAIL gives how many terms were dropped and why. `bitbm25.tokenize(word, index, field => ...)` shows what the analyzers make of a word.

## Fix

Nothing, if the query still has enough terms. Otherwise run `more_like_this` on a field whose index and search analyzers agree (for example an alias field `bitbm25.alias(body, 'plain')` with plain analysis), or raise `max_query_terms`.

## Example

```
NOTICE:  more_like_this dropped 2 of its selected terms
DETAIL:  2 of 25 selected terms have no word in the document that the field's search analyzer turns back into that term.
HINT:  Use a field whose index and search analyzers agree, or raise max_query_terms.  See bitbm25 error mlt-terms-dropped.
```
