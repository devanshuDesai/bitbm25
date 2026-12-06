# highlight-no-query

## Message

no query to highlight: query is NULL and no ==> of the statement searches this document

## SQLSTATE

42601

## Causes

A highlight or snippet function (`bitbm25.highlight`, `highlight_ansi`, `highlight_info`, `snippet`, `snippets`, `snippet_positions`) was called without `query`, and the planner found no `==>` in the statement on the same document. A call finds its statement's query only when its document is the very expression a `==>` searches (the same column of the same table alias, or the same indexed expression) and that `==>` stands where the scan uses it: a `WHERE` or `HAVING` clause, an inner join's `ON`, the nullable side's `ON` of an outer join, a pulled-up `EXISTS`/`IN`, a subquery or CTE reached through the document's own row source, `MERGE`'s actions, or `ON CONFLICT .. WHERE`. A `==>` under `NOT`, in a `CASE`, in a function argument or in a scalar subquery's target list doesn't count, and a right side whose columns aren't available where the call is evaluated is skipped.

## Diagnose

`EXPLAIN (VERBOSE)` shows the call: a bound call reads `bitbm25.highlight_bound(...)` with the query texts; an unbound one still reads `bitbm25.highlight(...)`.

## Fix

Pass the query: `bitbm25.highlight(body, query => 'apple pie')`, or call the function on the column the `==>` searches.

## Example

```
ERROR:  no query to highlight: query is NULL and no ==> of the statement searches this document
HINT:  pass query => '<tinql>', or call it on the column the ==> searches.  See bitbm25 error highlight-no-query.
```
