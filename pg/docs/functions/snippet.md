# bitbm25.snippet

## Signature

```sql
bitbm25.snippet(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>', max_num_chars int DEFAULT 150, query text DEFAULT NULL) RETURNS text
```

STABLE, PARALLEL SAFE.

## Arguments

- `document`, `query`: as `highlight` (NULL `query` binds the statement's `==>`).
- `start_tag`, `end_tag`: around each mark.
- `max_num_chars`: the fragment's length in **bytes** (pg_search compares byte offsets; ParadeDB's docs say characters).

## Returns

The best fragment of the document, as pg_search's `pdb.snippet` (Tantivy's fragments): each mark scores `1/(1+df)` of its terms in the bound field (each term 1 in a standalone call, or under row-level security), fragments open where a token overflows the window, the highest score wins (ties to the earlier). The fragment's text is HTML-escaped (`& < > " '`) and only overlapping marks merge. NULL when nothing matches or the text is blank. Fuzzy matches are marked, unlike pg_search.

## Example

```sql
SELECT bitbm25.snippet(body, max_num_chars => 100) FROM posts WHERE body ==> 'apple';
```

## Errors

`snippet-option-invalid`, `highlight-no-query`, `highlight-memory-limit`, the query errors; the `highlight-truncated` NOTICE.
