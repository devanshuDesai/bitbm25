# row-positions-over-limit

## Message

a field's positions reach at most 2^32 - 2

or

a row holds at most 2^32 - 1 terms

## SQLSTATE

54000

## Causes

The index numbers each term's position in its field with 32 bits, and sorts a row's terms with
32-bit indexes. A row whose positions in one field pass 2^32 - 2, or whose terms over all its
fields pass 2^32 - 1, can't be indexed exactly, so it is refused rather than stored with wrapped
positions. Positions count dropped tokens under `position_gaps = 'preserve'`, and 100 more between
array elements, so a large array can reach the limit with fewer terms.

An index built by an earlier pg_bitbm25, which narrowed such positions silently, may still hold
a row past the limit: reading it (a recheck, a highlight, a phrase) raises this error instead of
matching on wrong positions.

## Diagnose

Find the row with the most terms or array elements in the indexed columns. A message naming the
positions points at one field; one naming terms, at the whole row.

## Fix

Shorten the value or split it over several rows. For a row an earlier version indexed, delete or
shorten it, then run `REINDEX INDEX <index>` (`REINDEX` refuses the row by this same error while it
is still in the table).

## Example

```
ERROR:  a field's positions reach at most 2^32 - 2
HINT:  Shorten or split the row; a row an earlier version indexed past the limit needs deleting or shortening, then REINDEX INDEX on the index.  See bitbm25 error row-positions-over-limit.
```
