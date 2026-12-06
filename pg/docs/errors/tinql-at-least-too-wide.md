# tinql-at-least-too-wide

## Message

AT LEAST <min> OF <k> items needs <C> span combinations here, at most 64

## SQLSTATE

42601

## Causes

An `AT LEAST n OF [..]` inside a positional construct (a `NEAR`, `THEN` or `WITHIN` operand, a phrase slot, a positional filter or a relation) is evaluated as the OR of every `n`-combination of its items, each an unordered group; more than 64 combinations are refused (`AT LEAST 4 OF` nine items is 126). The copies of the items' patterns also count toward the query's 64 patterns: then DETAIL gives `patterns` too.

## Diagnose

The caret shows the `AT LEAST`; DETAIL gives `combinations = <C>` (and `patterns = <P>` when the patterns are the limit).

## Fix

Move the `AT LEAST` outside the span, as its own boolean condition (`(AT LEAST 4 OF [a b c d e f g h i]) AND (a NEAR/20 b)`), or shorten the list.

## Example

```
ERROR:  AT LEAST 4 OF 9 items needs 126 span combinations here, at most 64
DETAIL:  combinations = 126
HINT:  Move the AT LEAST outside the span, or shorten the list.  See bitbm25 error tinql-at-least-too-wide.
```
