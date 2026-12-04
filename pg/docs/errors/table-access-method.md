# table-access-method

## Message

bitbm25 indexes are only supported on tables that use the heap access method

## SQLSTATE

0A000

## Causes

The table uses another table access method.

## Diagnose

SELECT amname FROM pg_class c JOIN pg_am a ON a.oid = c.relam WHERE c.oid = '<table>'::regclass;

## Fix

Index a heap table.

## Example

```
ERROR:  bitbm25 indexes are only supported on tables that use the heap access method
HINT:  Index a heap table (the default table access method).  See bitbm25 error table-access-method.
```
