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

The HINT is the switchover for that field, written from the catalog: a `DO` block that refuses unless it runs in the database and cluster (system identifier) the HINT was made in and the old index, found by its OID, is valid and not retired; the index built again concurrently with positions on that field (`WITH (..., retired = true)`); a `DO` block that checks the old index again and the new index, swaps `retired` and renames the old index to `<name>_retired_<oid>`; then `DROP INDEX CONCURRENTLY IF EXISTS` of that name. The second block checks that the new index is valid, retired and stores positions on the field, and that the rest of its definition, apart from `positions` and `retired`, matches the old index as it is then. A refusal names every check that failed and says to run the query again for a fresh HINT. Keep other sessions from changing either index, their table's definition or the generated names until the `DROP` finishes. A standby can raise the HINT but can't run it, and shares the primary's system identifier, so get the HINT on the writable primary and run it there. Save it to a file and run it with the line the HINT ends with, `env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of the writable primary>' -f <file>`, once you fill in the placeholders, outside a transaction block. The line clears `PGSERVICE` and `PGHOSTADDR` so that they can't send it to another server. A failed `DO` block or `CREATE` then stops the script before the swap. Once the second `DO` block commits, the new index serves queries, even if the `DROP` fails. Don't paste the HINT into `psql` without `ON_ERROR_STOP`. After a failed second block, the `DROP` would then remove another index that already has the retired name. [docs/operations.md](../../../docs/operations.md#rebuild-without-downtime) says what to do after a failed step. For an index attached to a partitioned index, the HINT names the partitioned index to build again instead.

## Example

```
ERROR:  phrase queries need segments that store positions
LINE 1: SELECT id FROM pt WHERE id > 0 AND body ==> '"a b"';
                                                    ^
HINT:  DO $swap$ DECLARE old_idx oid := 16458; differs text; BEGIN IF pg_catalog.current_database() <> 'app' OR (SELECT system_identifier FROM pg_catalog.pg_control_system()) <> 7000000000000000000 THEN RAISE EXCEPTION '...'; END IF; ... END $swap$; CREATE INDEX CONCURRENTLY pt_idx_positions_16458 ON public.pt USING bitbm25 (title public.bitbm25_text_ops, body public.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); DO $swap$ DECLARE old_idx oid := 16458; new_idx regclass := pg_catalog.to_regclass('public.pt_idx_positions_16458'); differs text; BEGIN ... IF differs <> '' THEN RAISE EXCEPTION 'the new index is not the copy the HINT builds (%): nothing was swapped; drop it, then run the query again for a fresh HINT from the current index', differs; END IF; EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = false)', new_idx); EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = true)', old_idx::regclass); EXECUTE pg_catalog.format('ALTER INDEX %s RENAME TO %s', old_idx::regclass, 'pt_idx_retired_16458'); END $swap$; DROP INDEX CONCURRENTLY IF EXISTS public.pt_idx_retired_16458; -- a copy of the index with positions on this field, built beside it and swapped in; run it as one file: env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of the writable primary>' -f <file>.  See bitbm25 error phrase-needs-positions.
CONTEXT:  bitbm25 query text, character 1: "a b"
```
