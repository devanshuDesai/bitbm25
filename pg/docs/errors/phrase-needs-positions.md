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

The HINT is the switchover for that field, written from the catalog: the index built again concurrently with positions on that field (`WITH (..., retired = true)`), a `DO` block that finds the old index by its OID, checks the new index, swaps `retired` and renames the old index to `<name>_retired_<oid>`, then `DROP INDEX CONCURRENTLY IF EXISTS` of that name. The `DO` block checks the new index's table, access method, key columns and expressions, validity, `retired` setting and positions. It doesn't compare the predicate, operator classes, other options or tablespace, which the `CREATE` copies as they were when the error was raised. Run the HINT soon after the error, in the same database, and keep other sessions from changing either index or the generated names until it finishes. Save it to a file and run it with `psql -X -v ON_ERROR_STOP=1 -f <file>`, outside a transaction block. A failed `CREATE` or `DO` block then stops the script and leaves the old index serving. Once the `DO` block commits, the new index serves queries, even if the `DROP` fails. Don't paste the HINT into `psql` without `ON_ERROR_STOP`. After a failed `DO` block, the `DROP` would then remove another index that already has the retired name. [docs/operations.md](../../../docs/operations.md#rebuild-without-downtime) says what to check after a failed step before you drop anything. For an index attached to a partitioned index, the HINT names the partitioned index to build again instead.

## Example

```
ERROR:  phrase queries need segments that store positions
LINE 1: SELECT id FROM pt WHERE id > 0 AND body ==> '"a b"';
                                                    ^
HINT:  CREATE INDEX CONCURRENTLY pt_idx_positions_16458 ON public.pt USING bitbm25 (title public.bitbm25_text_ops, body public.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); DO $swap$ DECLARE old_idx oid := 16458; new_idx regclass := pg_catalog.to_regclass('public.pt_idx_positions_16458'); BEGIN IF NOT EXISTS (...) THEN RAISE EXCEPTION 'the old index (OID 16458) is gone: nothing was swapped'; END IF; IF NOT EXISTS (...) THEN RAISE EXCEPTION '...'; END IF; EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = false)', new_idx); EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = true)', old_idx::regclass); EXECUTE pg_catalog.format('ALTER INDEX %s RENAME TO %s', old_idx::regclass, 'pt_idx_retired_16458'); END $swap$; DROP INDEX CONCURRENTLY IF EXISTS public.pt_idx_retired_16458; -- a copy of the index with positions on this field, built beside it and swapped in; run it as one file: psql -X -v ON_ERROR_STOP=1 -f <file>.  See bitbm25 error phrase-needs-positions.
CONTEXT:  bitbm25 query text, character 1: "a b"
```
