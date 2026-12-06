# bitbm25.maybe_quote

## Signature

```sql
bitbm25.maybe_quote(term text) RETURNS text
```

IMMUTABLE, PARALLEL SAFE, STRICT.

## Arguments

- `term`: a word to put in TINQL.

## Returns

`term` unchanged when TINQL reads it as one plain term of the same text; otherwise a quoted phrase with `\` before `" \ _ [ ]` (TIN's `tin.maybe_quote`). `''` stays `''` (it matches nothing).

## Example

```sql
SELECT bitbm25.maybe_quote('AND');   -- "AND"
SELECT bitbm25.maybe_quote('apple'); -- apple
```

## Errors

None.
