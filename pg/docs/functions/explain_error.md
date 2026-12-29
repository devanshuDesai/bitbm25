# winnow.explain_error

## Signature

```sql
winnow.explain_error(id text) RETURNS text
```

STABLE, PARALLEL SAFE, STRICT.

## Arguments

- `id`: an error id, the word after `See winnow error` in a HINT.

## Returns

The catalog page of that error (`docs/errors/<id>.md`, compiled in, so it matches the installed version); for an unknown id, every id, one per line, sorted.

## Example

```sql
SELECT winnow.explain_error('highlight-no-query');
```

## Errors

None.
