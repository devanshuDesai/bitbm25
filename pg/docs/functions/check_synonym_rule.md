# bitbm25.check_synonym_rule

## Signature

```sql
bitbm25.check_synonym_rule(rule text) RETURNS boolean
```

IMMUTABLE, PARALLEL SAFE, STRICT.

## Arguments

- `rule`: one synonym rule in Solr's format.

## Returns

True for a valid rule; otherwise raises `synonym-rule-invalid` saying where (for a `CHECK` constraint on a rules table).

## Example

```sql
CREATE TABLE rules (rule text CHECK (bitbm25.check_synonym_rule(rule)));
```

## Errors

`synonym-rule-invalid`.
