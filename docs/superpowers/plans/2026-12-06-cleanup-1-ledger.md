# Cleanup 1 ledger — deferred correctness items

Branch `cleanup-1` cut from `wave3` b84d73a (with 7f005f1 from query shape). pgrx home
`/Volumes/ExternalData/XDG/pgrx-cv` (pg17 17.12 on 29117, pg18 18.7 on 29118).
Method: every item test-first (RED for the right reason, fix, GREEN, full suite). Each entry:
cause, fix, test, cost if wrong; a non-bug is a `Ruling:` with its evidence.

## Item 1 — first statement with > 2 KB of opclass parameters

Cause (Postgres, upstream; 17.12 and 18.7 have the same code): `index_create` writes the index's
`pg_attribute` rows (opclass parameters are `attoptions`) through `AppendAttributeTuples` →
`CatalogTuplesMultiInsertWithInfo` → `heap_multi_insert`. `pg_attribute` has no TOAST table, so a row
past `TOAST_TUPLE_THRESHOLD` (about 2 KB) is compressed in place by `heap_prepare_insert`, which
returns a new tuple; `heap_multi_insert` sets that tuple's `t_self` and the slot's `tts_tid`, but
`CatalogTuplesMultiInsertWithInfo` then fetches the slot's own (uncompressed) tuple and indexes it
with its `t_self`, never set. The catalog indexes get an entry with an invalid TID; the
`CommandCounterIncrement` right after rebuilds the index's relcache entry through
`pg_attribute_relid_attnum_index` and an assert build traps (`ItemPointerIsValid(&scan->xs_heaptid)`,
indexam.c:652); a release build reads a bad TID. (The single-row path, `heap_insert`, copies `t_self`
back to the caller's tuple: `tup->t_self = heaptup->t_self`.) The opclass validator runs only after
that (`index_opclass_options`, index.c:1254), so no validator can stop it; the extension's
`ProcessUtility` hook refuses it first, but the hook exists only once the library is loaded, and a
backend's first `CREATE INDEX ... USING bitbm25` is the statement that loads it (in `DefineIndex`'s
`GetIndexAmRoutine`, after `ProcessUtility` was entered).

Upstream repro (core only, no extension; assert build 18.7, crashes the backend):

```sql
CREATE TABLE t (a tsvector);
CREATE INDEX ON t USING gist (a tsvector_ops (siglen = '<2,600 characters of "1">'));
-- TRAP: failed Assert("ItemPointerIsValid(&scan->xs_heaptid)"), File: "indexam.c", Line: 652
```

Also confirmed on assert build 17.12: the same trap at indexam.c:605.

(`siglen`'s value is checked only by the validator, after the row is written.) Suggested fix:
`tuple->t_self = slot[i]->tts_tid;` before `CatalogIndexInsert` in
`CatalogTuplesMultiInsertWithInfo` (src/backend/catalog/indexing.c).

Fix: the extension owns an event trigger, `bitbm25_check_create_index` on `ddl_command_start`
`WHEN TAG IN ('CREATE INDEX', 'CREATE SCHEMA')`, whose C function (`bitbm25.check_create_index`)
runs the hook's `check_index_stmt` on the statement. Calling it loads the library, so the
statement that loads it is checked before `DefineIndex`; `CREATE SCHEMA` fires it so the hook is
installed before the schema's elements run (as subcommands, which fire no trigger). The
`ProcessUtility` hook stays for everything after. Postgres's own mechanism, no preload needed.
Limit (README): event triggers don't fire with `event_triggers = off` or in single-user mode.
Cost: every `CREATE INDEX` (any access method) and `CREATE SCHEMA` in a database with the extension
loads the library once per backend and walks the statement's index parameters.

Test: `t/016_create_index_refusals.pl`: two new connections each run the long `CREATE INDEX`
twice (both refused with `option-invalid`, no index), and a new connection's `CREATE SCHEMA ...
CREATE INDEX` element is refused. RED: the first statement crashed the server (TRAP
`ItemPointerIsValid(&scan->xs_heaptid)`), both before and in `CREATE SCHEMA`. GREEN after.

Cost if wrong: a backend crash (assert builds) or a catalog index entry with a bad TID (release
builds) from one `CREATE INDEX`.

## Item 2 — row-by-row positional `==>` on a field without positions

Cause: the index scan refuses a phrase on a field without positions (`phrase-needs-positions`,
`validate` in the engine), but the row-by-row matchers (`==>` with a volatile or row-dependent
query, `==> ANY`, `bitbm25.match_bound`) built a `Matcher` straight from the query, which matches
phrases on the row's own text. So one statement answered by plan: refused on one, rows on the
other (`body ==> q`, `(body ==> np_w(id, ..)) IS TRUE`, a direct `match_bound`).

Fix: the engine's positional test is public, `Query::is_positional` (what `Plan::new` used
inline); the extension's `tinql::matcher(field, q)` refuses a positional query on a field without
positions with the engine's own `Diagnostic::Refused` (`phrase-needs-positions`, 55000), and every
row-by-row site builds through it (exec.rs leaf and `ANY` matchers, shape.rs `match_bound`).

Test: engine `is_positional_is_the_positions_refusal`; pg `row_by_row_phrase_needs_positions`
(five row-by-row forms give the index scan's SQLSTATE and message). RED: no error from `np_w` and
`body ==> q`; GREEN after.

Cost if wrong: rows for a query another plan of the same statement refuses.

## Item 3 — `Builder::memory_bytes` and covered values

Cause: `memory_bytes` counted term names, postings and field lengths but not the covered column
values (`columns`), so a build over wide covered columns never cut by `maintenance_work_mem`.

Fix: `memory_bytes` adds each column's `Vec<Value>` capacity, and `held` the values' heap bytes
(`agg::heap`) as they are pushed.

Test: engine `builder_memory_bytes_counts_columns` (RED: 14,684 counted against 247,821 held);
pg `build_cuts_by_covered_values` (20,000 rows of a 200-byte keyword at 1 MB cut at least 4
times; RED: 0 cuts).

`json_path_cap_at_build` now sets `maintenance_work_mem = '256MB'` for its build: 2,000 rows each
with its own jsonb key make 1,000 path columns (the cap) of 2,000 values, a `Value` per row per
path (about 32 bytes even where the row lacks the path), about 64 MB that the count now sees; at
the default 64 MB the build cut and wrote two files where the test pins one.

Cost if wrong: a build holds every covered value in memory regardless of `maintenance_work_mem`.

Open: sparse jsonb path columns cost about 32 bytes a row per path a segment knows, present or not.

## Item 4 — `long_tokens` and `max_token_bytes` on n-gram fields

Cause: `takes()` let n-gram tokenizers take both, and the engine took `long=` beside `ngram=`,
though grams are never words to cut (the TIN rule the other token filters follow).

Fix: `takes()` refuses `max_token_bytes` and `long_tokens` for `ngram` and `edge_ngram` (README's
"Applies to" says so); the engine refuses `long=` other than `split` on an n-gram tokenizer with
the other dropping filters. The engine keeps reading `maxtoken=` there: the canonical form
always writes it (256).

Test: engine `every_filter_on_every_tokenizer` (RED: `ngram ngram=1,3 case=fold long=truncate`
parsed); pg `ngram_long_tokens`, `edge_ngram_max_token_bytes` (RED: no error),
`takes_matches_the_engine` still pins `takes()` to the engine.

Cost if wrong: an option accepted and silently meaningless, or a gram cut.

## Item 5 — CREATE INDEX CONCURRENTLY leaves an INVALID index

Cause: a field's opclass parameters were checked value by value in the validator, but resolved
(tokenizer rules, engine parse) only at build, after CIC's first transaction committed the
catalog entry: a mistake left an INVALID index behind.

Fix: `check_index_stmt` (the `ProcessUtility` hook, and the item 1 event trigger for a backend's
first statement) resolves every bitbm25 field before `DefineIndex` runs, from the statement's own
`DefElem`s: the `WITH` options and the field's opclass parameters, by the four levels
`field_options` uses (index side; search side when there are `search_` options), so a mistake
that only shows in combination (a regex tokenizer with no pattern anywhere, a `WITH`
`case_folding = 'preserve'` beside a field stemmer) is refused too, with the column and opclass
in the HINT. The validator still checks each value.

Test: `t/016_create_index_refusals.pl`, eight parameter sets under CIC: refused with
`option-invalid` and no `NOT indisvalid` index; then a field `tokenizer = 'regex'` completed by
`WITH (tokenizer = 'regex', regex_pattern = ...)` builds and answers. RED: INVALID index left for
ngram 3 > 2, whitespace with graphemes, regex `(`, search regex `[`; `long_tokens` on ngram not
refused (item 4). The two combined cases (a regex field with no pattern, `WITH` `case_folding =
'preserve'` beside a field stemmer) were the first fix's stated gap (left to the build), not rerun
RED. `option_errors_have_fields` pins the HINT's column.

Cost if wrong: an INVALID index to drop by hand after every mistyped CIC.

## Item 6 — `expand_synonyms` can't be cancelled

Cause: the expansion loops (rules loaded, left-side lengths tried at each word) never asked for
interrupts: a large rule set or text ran to the end past `statement_timeout`.

Fix: `expand_synonyms` takes an `interrupt` callback asked every 4,096 steps (each rule loaded,
each left-side length tried at a word) and fails with `interrupted`; the extension passes
`engine_interrupt` (CHECK_FOR_INTERRUPTS).

Test: engine `interrupt_stops_an_expansion` (the callback is asked 24..=100 times for 100k rules
and for 100k words; a true answer stops at the first ask); `t/007_cancel.pl` (60,000 words,
rules of 1..256 words, `statement_timeout = 500ms`: cancelled in under 5 s; RED: ran 41 s).

Cost if wrong: an uncancellable backend for as long as the expansion runs.

## Item 7 — float `avg` overflow

Cause: Postgres's `avg(float8)` (and float4) accumulates `N`, `Sx` and `Sxx` (`float8_accum`,
Youngs-Cramer) and raises `22003 value out of range: overflow` when any turns infinite from finite
inputs, even when the mean is finite (`avg` of 1e200 and -1e200). The aggregate scan divided the
exact sum and returned 0. Also found: `checked_float`, which raises for a float sum past
`f64::MAX` from finite inputs (`float8pl`'s rule), read the state's `min` and `max`, which the
engine never filled for sums: `sum` of 1e308 and 1e308 returned Infinity.

Fix: the engine's float sums (`Sum`, `Avg` and their `DISTINCT`) carry the inputs' min and max in
`AggState`, in Postgres's order (-Infinity < finite < Infinity < NaN), tracked as each float is
folded (two comparisons a value). `checked_float` now sees them; `checked_avg` raises where some
input order overflows: n·max|x| past `f64::MAX` (`N * x`, `Sx`), or (n-1)·(max-min) past its
square root (a step's `N * x - Sx` squared; `Sxx`'s own growth stays under that bound).

Ruling (the gray band): Postgres's outcome depends on the order it reads rows; between "every
order overflows" and "no order does" this raises, as Postgres does for some plan of the same
query. An infinite or NaN input never raises (Postgres's `isinf` checks).

Test: engine `float_sums_carry_their_range`; pg `float_avg_overflow_as_postgres` (`avg` and
`avg(DISTINCT)` give 22003 with the aggregate scan on and off, 1e150/-1e150 gives 0; `sum` past
`f64::MAX` gives 22003). RED: no error with the scan on; GREEN after.

Cost if wrong: a value where Postgres raises.

Open: `sum(float8)` whose partial sums overflow in some order but whose total doesn't (1e308,
1e308, -1e308) returns the total; Postgres raises or not by order.

## Item 8 — `ORDER BY bitbm25.score(ctid)` with no `==>`

Cause: a relation with no `==>` gets no scored scan, so its score is unbound; whether that showed
as an error depended on what ran (the call raises only when a row reaches it: an empty table, or
`EXPLAIN`, says nothing; a filter-only scan binds no score, plan.rs `filter_only_paths`).

Fix: `set_rel_pathlist`, on a relation with no `==>` of its own and no `match_bound` join clause,
raises `score-unbound` at planning when the query's `ORDER BY` sorts by that relation's score.

Test: `score_order_without_search_refused` (`EXPLAIN ... WHERE id > 3 ORDER BY
bitbm25.score(ctid) DESC LIMIT 5` over a covered `id`). RED: no error; GREEN after.

Cost if wrong: a plan-dependent error, or none, for a query that can't be answered.

## Item 9 — `Batches::fill` and `recheck` under row-level security

Cause (`recheck`): an implied leaf (a whole top-level `==>`) leaves the quals, and EvalPlanQual's
`recheck` answers it on the new row version before `ExecScan` runs the quals, the policy's
among them. On an expression index, the indexed expression (user code) ran on a version the
policy hides (`NOTICE: indexed w secret` from a non-leakproof function).

Fix: a top-level `==>` is implied only when Postgres would promote it to an index qual
(`restriction_is_securely_promotable`: no lower-level security qual, or the clause is leakproof
by `contain_leaked_vars`); otherwise it stays in the quals as a `leaf()` call, evaluated after
the policy.

Ruling (`Batches::fill`): the matcher scan computes index values (`FormIndexDatum`, a partial
index's predicate) for every heap row before the quals; planning refuses a matcher scan over an
expression or partial index under row-level security (plan.rs, one index and several), so only
plain columns are read there, with no user code; a row's score is kept only once it passed every
qual. No leak.

Test: `specs/rls_recheck.spec` permutation `s2_begin s2_hide_x s1_update_x s2_commit s2_show_x`
over `bitbm25_leak_i(body)`. RED: `s1: NOTICE: indexed w secret`; GREEN: no notice.

Cost if wrong: hidden rows' text in notices or errors of user functions.

## Item 10 — `cache.rs` `ensure` retry

Ruling (first pass): bounded and loud, 8 rounds, `io-error`.

Follow-up (coordinator: a diagnostics bug). Cause: an open that failed for any reason but
NotFound was taken for a damaged copy: the file was removed (when it could be) and rebuilt, the
open's own error dropped. A file the file system refused (permissions, open files) ended with
whatever the build met next (an unreadable directory: "could not build", DETAIL `create:
Permission denied`), or was silently replaced, or, opening badly after every rebuild, with "it
kept disappearing" and no error at all.

Fix (`ensure`): only NotFound is retried (a file not built yet, or a directory gone: `vanished`
now also reads `create_dir_all`'s AlreadyExists-then-gone race, and the open's EINVAL, as
NotFound). An OS error opening raises at once: `io-error`, "could not open bitbm25 cache file
<path>", DETAIL `open: <OS error>` (SQLSTATE by kind, 42501 for EACCES, as Postgres's
`errcode_for_file_access`); one removing a damaged copy, "could not remove ...". A file whose
bytes are damaged (an engine error, no OS error) is removed and rebuilt from the pages, with a LOG
line: the cache is a copy, rebuilt as Postgres rebuilds its relcache init file. After 8 rounds,
DETAIL "8 attempts failed, the last: <step>: <error>".

Test: `t/005_cache.pl`: the index's cache directory `chmod 0` (restored at once and in an `END`
block); a new connection's query fails with "could not open bitbm25 cache file", DETAIL `open:
Permission denied (os error 13)`, not "kept disappearing", and the file is left; readable again,
it answers; a cache file with a damaged header is rebuilt and verifies. RED: "could not build
...", DETAIL `create: Permission denied (os error 13)` (the open's error dropped; the code had
tried to remove the file). "It kept disappearing" itself took a file that opens badly after each
good rebuild, which this test doesn't stage; the same `Err(_) => remove` arm made it.

Cost if wrong: an error that names the wrong cause, or a cache file someone else's permissions
protect removed and rewritten.

## Item 11 — the sweep removes a live transaction's cache directory ("it kept disappearing")

Evidence: wave-3 merge, first full pg18 run (`/Volumes/ExternalData/w3-logs/qs-check18.log`):
`covering_tests::no_statistics_groups` failed with `could not build bitbm25 cache file
.../3-eae9a302.seg`, DETAIL "it kept disappearing: map: No such file or directory"; it passed
alone and on rerun.

Cause: `cache::sweep` removed any cache directory whose relfilenumber `RelidByRelfilenumber`
couldn't resolve. That lookup reads `pg_class` under an MVCC catalog snapshot, which doesn't see
a relation another transaction created (or gave a new relfilenumber: `REINDEX`, `TRUNCATE`) and
hasn't committed: every pgrx test runs in such a transaction, and in production a `CREATE TABLE`
+ `CREATE INDEX` + query in one transaction met every other backend's sweep. The builder's
bounded retry (`ensure`, 8 rounds) could lose every round.

Fix (Postgres's model: a relation's files go with the transaction that drops them or aborts its
creation, never under a live one): the sweep asks `relfilenumber_in_use`, a scan of `pg_class` by
its `(reltablespace, relfilenode)` index under a dirty snapshot (`SNAPSHOT_DIRTY`), which also sees
rows of transactions still in progress. A directory is removed only when no row has the
relfilenumber: its creator aborted (the row is dead), or its drop committed; an uncommitted
drop still shows the row. No marker or recorded xid is needed: the catalog row exists before any
backend can build the directory (it must open the relation), and it is the row Postgres's own
commit or abort settles. Chosen over the xid-marker design, which needs the marker written
atomically with the directory and a fresh catalog snapshot ordered after the xid check (the
creator's invalidations are sent after it leaves the proc array). `ensure`'s retry stays bounded
and fails as `io-error`; it now covers only a wiped cache (a new cluster history's stamp, or
someone deleting the files).

Test: `t/005_cache.pl`: a backend creates a table and a bitbm25 index in an open transaction and
searches it (its cache directory exists); another backend's forced sweep leaves the directory and
the creator still answers; after `ROLLBACK` a sweep removes it; a committed index's directory
survives a sweep until `DROP TABLE`, then a sweep removes it. RED: "another backend's sweep
leaves an uncommitted relation's directory" failed (the directory was gone); GREEN after.

Cost if wrong: a query in a transaction that created its index fails with `io-error` under
concurrent load (or rebuilds its cache files over and over).

## Suites

- engine (`cargo test`): 459 passed, 0 failed, 1 ignored.
- pg18 (18.7): pgrx 514 passed, 2 failed; isolation 9 of 9; TAP 23 files, 411 tests, PASS.
- pg17 (17.12): pgrx 513 passed, 2 failed; isolation 9 of 9; TAP 23 files, 411 tests, PASS.
- The 2 failures (`covering_tests::window_rescanned_per_outer_row`,
  `covering_tests::wide_numeric_filters_and_sorts`) are the base's: both fail at `b84d73a` alone
  in this worktree (cleanup-1's changes stashed). `b84d73a` merged 7f005f1 without 9e5ab4d, which
  pins `enable_sort = off` in both; wave3 has it (coordinator).
