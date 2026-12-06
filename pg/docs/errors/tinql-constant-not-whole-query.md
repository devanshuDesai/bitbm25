# tinql-constant-not-whole-query

## Message

a constant score ^=c must enclose the whole query

## SQLSTATE

42601

## Causes

A constant score `^=c` (ParadeDB's `pdb.const`) anywhere but around the whole query text: `a OR b^=1`, or inside an element of `==> ANY (ARRAY[..])`. A `==>` has one way to score its rows, so a constant applies to all of it: `body ==> '(shoes boots)^=1'` scores every matching row 1.

## Diagnose

The caret shows the operand the `^=` follows.

## Fix

Wrap the whole query: `body ==> '(a OR b)^=1'`. For a constant on one part only, give that part its own `==>`: `body ==> 'a' OR body ==> 'b^=1'`.

## Example

```
ERROR:  a constant score ^=c must enclose the whole query
HINT:  Wrap the whole query: '(..)^=c'; for a constant part, split it into its own ==>.  See bitbm25 error tinql-constant-not-whole-query.
CONTEXT:  bitbm25 query text, character 6: a OR b^=1
```
