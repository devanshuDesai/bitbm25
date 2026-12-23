# index-settings-conflict

## Message

bitbm25 indexes <a> and <b> on <table>.<column> have different settings; drop one

## SQLSTATE

42P08

## Causes

Two live bitbm25 indexes cover the same field with different analysis, k1 or b, so the planner can't pick one without changing scores. For a highlight or a snippet bound to the field, `positions` and `position_gaps` count too.

## Diagnose

\d <table> lists the indexes; compare their WITH options.

## Fix

DROP INDEX the one you don't want, or ALTER INDEX <index> SET (retired = true) to take it out of planning without dropping it.

## Example

```
ERROR:  bitbm25 indexes t_a and t_b on t.body have different settings; drop one
HINT:  Drop one, or take one out of planning: ALTER INDEX t_b SET (retired = true).  See bitbm25 error index-settings-conflict.
```
