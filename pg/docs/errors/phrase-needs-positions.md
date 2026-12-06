# phrase-needs-positions

## Message

phrase queries need segments that store positions

## SQLSTATE

55000

## Causes

A phrase, split word (`wi-fi`), proximity (`NEAR`, `THEN`, `WITHIN`), relation or positional filter (`IN FIRST ...`) on a field the index stores without positions. `positions` defaults to `false`; it is set for the index (`WITH (positions = true)`) or for one text column (`bitbm25_text_ops (positions = true)`), and a jsonb column's paths take the index's setting. A `==>` evaluated row by row (its query text from the same row or a volatile function, `==> ANY`, `bitbm25.match_bound`) is refused alike, though it reads the row's own text, so the answer doesn't depend on the plan.

## Diagnose

The caret and CONTEXT show the leaf. `SELECT reloptions FROM pg_class WHERE oid = '<index>'::regclass;` and `SELECT attoptions FROM pg_attribute WHERE attrelid = '<index>'::regclass;` show the settings.

## Fix

The HINT is the switchover for that field, written from the catalog, which runs as given in psql: the index built again concurrently with positions on that field (`WITH (..., retired = true)`), a `DO` block that checks the new index is there, valid and retired before it swaps `retired` and renames the old index aside, then `DROP INDEX CONCURRENTLY` of the old one under its new name. If any step fails, the old index keeps serving and the drop finds nothing. For an index on a partition, the HINT names the partitioned index to build again instead.

## Example

```
ERROR:  phrase queries need segments that store positions
LINE 1: SELECT id FROM pt WHERE id > 0 AND body ==> '"a b"';
                                                    ^
HINT:  CREATE INDEX CONCURRENTLY pt_idx_positions_16458 ON public.pt USING bitbm25 (title public.bitbm25_text_ops, body public.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); DO $swap$ BEGIN IF NOT EXISTS (...) THEN RAISE EXCEPTION '...'; END IF; ALTER INDEX public.pt_idx_positions_16458 SET (retired = false); ALTER INDEX public.pt_idx SET (retired = true); ALTER INDEX public.pt_idx RENAME TO pt_idx_retired_16458; END $swap$; DROP INDEX CONCURRENTLY public.pt_idx_retired_16458; -- a copy of the index with positions on this field, built beside it and swapped in.  See bitbm25 error phrase-needs-positions.
CONTEXT:  bitbm25 query text, character 1: "a b"
```
