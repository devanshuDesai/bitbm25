# pending-record-too-large

## Message

bitbm25 index <index>: the row at <ctid> takes more than one pending record holds

## SQLSTATE

54000

## Causes

An inserted row waits in the index's pending list as one record until the next flush. A record's
body (the row's text and covered values, or with `pending_analyzed` its analyzed terms and covered
values) holds at most 2^31 - 1 bytes. A row whose body would be longer is refused before anything
of it is written, and the statement fails.

## Diagnose

The DETAIL gives the body's length, or the room left. With `pending_analyzed = true` an analyzed
body is usually larger than the text: an n-gram analyzer, or positions over a long text, adds the
most.

## Fix

Shorten the row or split it over several rows. With `pending_analyzed = true`, setting it to
`false` (`ALTER INDEX <index> SET (pending_analyzed = false)`, no rebuild) stores the row's text
instead, which is smaller under n-gram analyzers.

## Example

```
ERROR:  bitbm25 index docs_idx: the row at (0,1) takes more than one pending record holds
DETAIL:  Its record body takes 2147483900 bytes of the 2147483647 it may hold.
HINT:  Shorten or split the row's text and covered values.  See bitbm25 error pending-record-too-large.
```
