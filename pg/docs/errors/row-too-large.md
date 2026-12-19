# row-too-large

## Message

a row's analyzed section passes its <n> bytes

## SQLSTATE

54000

## Causes

pg_bitbm25 analyzes a row once, when it is inserted, into a compact record of its terms, their
frequencies and positions. The record has a fixed room; a row whose terms take more than that is
refused, and nothing of it is written.

## Diagnose

The message gives the room. Count the row's terms with
`SELECT count(*) FROM bitbm25.tokenize(<text>, '<index>', '<field>')`: a long text with many
distinct terms, or an n-gram analyzer, fills it fastest.

## Fix

Shorten the text or split it over several rows, or index it with an analyzer that emits fewer
terms (for example without `ngram`).

## Example

```
ERROR:  a row's analyzed section passes its ... bytes
HINT:  The row's analyzed terms pass the room of one record: shorten or split it.  See bitbm25 error row-too-large.
```
