# Internal functions

These functions of schema `bitbm25` are written by the planner or used by tests; calling them directly is not supported.

## Signature

- `bitbm25.score_bound(tid, bigint)`: `bitbm25.score(ctid)` bound to one scan (`EXPLAIN VERBOSE` shows it).
- `bitbm25.score_variant_bound(tid, bigint, int)`: `bitbm25.score(ctid, <options>)` bound to one scan, the last argument its variant (the call's options, kept by the scan).
- `bitbm25.max_score_bound(tid, bigint)`: `bitbm25.max_score(ctid)` bound to one scan.
- `bitbm25.explain_score_bound(tid, bigint, int)`: `bitbm25.explain_score(ctid)` bound to one scan; the last argument is the relation's policy's variant, `-1` for the default policy.
- `bitbm25.score_bound_part` (tid, oid, bigint), `bitbm25.score_variant_bound_part` (tid, oid, bigint, int), `bitbm25.explain_score_bound_part` (tid, oid, bigint, int): the same three over a partitioned table or an inheritance parent, bound to its partitions' scans (one key for all of them); the `oid` argument is the row's `tableoid`, which picks the scan of that row's partition, so equal ctids in two partitions never mix.
- `bitbm25.leaf(bigint, int)`: a `==>`'s value for the scan's current row, where it stays in the scan's quals.
- `bitbm25.highlight_bound`, `bitbm25.highlight_ansi_bound`, `bitbm25.highlight_info_bound`, `bitbm25.snippet_bound`, `bitbm25.snippets_bound`, `bitbm25.snippet_positions_bound`: a highlight or snippet call bound by the planner support function to the statement's `==>` texts (`queries text[]`), the index (`index oid`), its column (`attno int2`) and a jsonb path (`path text[]`).
- `bitbm25.facet_transfn`, `bitbm25.facet_finalfn`: `bitbm25.facet`'s transition and final functions.
- `bitbm25.window_value`: a window aggregate of a count scan beside a top-k, written by the planner into the scan's output.
- `bitbm25.match_bound(document, query text, index oid, column int2)` (`document` text or text[]): a `==>` whose query text comes from another relation or the same row, evaluated as the index's key column `column` analyzes it, so a join node or a filter can evaluate it (`EXPLAIN` shows it); such a row has no score. `bitbm25.match_bound_support` is its planner support function (selectivity and cost). Callable by anyone: the index is opened and checked first, and only its analysis is read.
- `bitbm25.match_bound_part` (document, query text, tableoid oid, index oid, column int2; `document` text or text[]): `match_bound` over a partitioned table, for a `==>` a join evaluates above the partitions (a hash or merge join, an outer, semi- or anti-join): the row's `tableoid` picks its partition's index under the partitioned index `index` (looked up once per partition per statement), which analyzes the row and the query text as that partition's own scan would. `match_bound_support` supports it too. Callable by anyone, as `match_bound`; a table with no index under `index` raises `query-unsupported` naming it.
- `bitbm25.check_create_index` (no arguments): the function of the extension's event trigger `bitbm25_check_create_index` on `ddl_command_start` (`CREATE INDEX`, `CREATE SCHEMA`): refuses a bitbm25 index whose opclass parameters pass 1,536 bytes before Postgres stores them, or whose columns' analysis options (over the `WITH` clause's) don't resolve, before `CREATE INDEX CONCURRENTLY` commits its catalog entry (`option-invalid`), on the statement that loads the library too.
- `bitbm25.test_*`: present only in test builds (`pg_test`, `injection_points`).

The `_bound` twins can be called by anyone, with any index: they read only the index's definition and field settings (public, as `pg_get_indexdef` shows them). Anything derived from the rows (each term's document frequency, the list of discovered jsonb paths) is used only for a caller who may `SELECT` the field's column (or the table) and whom row-level security doesn't restrict. Anyone else, whether calling a twin directly or reading through a view the planner looked through, gets the standalone function's scoring (each term counting as `df = 1`). That changes only which snippet fragment ranks first, never what is marked. A jsonb path written in the query still resolves, through the index-level settings every jsonb sub-field shares.

## Arguments

The planner fills them in; see the public function each one stands for.

## Returns

What the public function returns.

## Example

```sql
EXPLAIN (VERBOSE, COSTS OFF) SELECT bitbm25.highlight(body) FROM posts WHERE body ==> 'apple';
-- Output: bitbm25.highlight_bound(body, '<b>', '</b>', ARRAY['apple'], ...)
```

## Errors

`score-unbound` (the score twins), `leaf-unbound` when called outside the plan the planner wrote them into. `index-not-found` when `match_bound` or `match_bound_part` gets an oid that names nothing; `not-a-bitbm25-index` when it names another relation (`match_bound_part` takes a partitioned bitbm25 index too); `query-unsupported` when `match_bound_part` gets a table with no index under its index.
