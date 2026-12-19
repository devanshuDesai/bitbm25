# analyzed-row-invalid

## Message

<what the analyzed row breaks>, for example: a row holds at most 2^32 - 1 terms

## SQLSTATE

54000

## Causes

pg_bitbm25 analyzes a row once, when it is inserted, into a compact record that the index's
builder later reads without analyzing the text again. The record's reader checks every count,
length and order in it, and the writer checks the same rules as it encodes, so a record the
reader would refuse is never written. This error is either side refusing:

- At `INSERT` or `UPDATE`: the row passes a limit of that record, such as more than 2^32 - 1
  terms over all its indexed fields (an n-gram analyzer emits many terms per character).
- Reading a stored record: the record breaks a rule it was written under, which means storage
  corruption or a bug.

## Diagnose

The message names the rule. At `INSERT`, compare the row's text with the index's analyzers: a
long text under `ngram` or `edge_ngram` emits several terms per character. Reading, run
`SELECT bitbm25.verify('<index>')`, which checks every record.

## Fix

At `INSERT`: shorten the text, or index it with an analyzer that emits fewer terms. Reading: run
`REINDEX INDEX <index>`, which rebuilds every record from the table.

## Example

```
ERROR:  a row holds at most 2^32 - 1 terms
HINT:  The row passes a limit of its analyzed record: shorten it, or use an analyzer that emits fewer terms. A stored record refused this way is corrupt: run REINDEX INDEX on the index.  See bitbm25 error analyzed-row-invalid.
```
