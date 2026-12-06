# query-too-many-leaves

## Message

a table's restrictions may hold 4096 ==> leaves (dis-max tie-breaker copies included), not <n>

a dis-max with a tie-breaker may nest inside at most one other

## SQLSTATE

54000

## Causes

One table's restrictions hold more than 4,096 `==>` leaves, counting the copies a
`bitbm25.disjunction_max(.., t)` with `0 < t < 1` makes (each of its leaves twice); or such a
dis-max nests inside two others (each level copies everything below it, so nesting is limited
before any copy is made). Several words inside one `==>` are one leaf.

## Diagnose

The message gives the count, or names the nesting.

## Fix

Put words in one `==>` (`body ==> 'a OR b OR c'`) rather than many; flatten nested dis-max into one
over all the predicates; use `tie_breaker` 0 (or 1) inside, which copies nothing.

## Example

```
ERROR:  a dis-max with a tie-breaker may nest inside at most one other
HINT:  Flatten the nesting: list the inner predicates in the outer dis-max, or use tie_breaker 0 (or 1) inside.  See bitbm25 error query-too-many-leaves.
```
