# option-invalid

## Message

invalid value for index option "<name>": "<value>"

## SQLSTATE

22023

## Causes

An index option was given a value outside its set, or options that don't combine (a stemmer with case_folding = 'preserve').

## Diagnose

The DETAIL lists the valid values.

## Fix

Use a valid value in CREATE INDEX ... WITH (...) or the opclass parameters.

## Example

```
ERROR:  invalid value for index option "stemmer": "englsh"
DETAIL:  The valid values are ar, da, nl, en, ...
HINT:  Use one of the valid values: CREATE INDEX ... WITH (stemmer = '<value>').  See bitbm25 error option-invalid.
```
