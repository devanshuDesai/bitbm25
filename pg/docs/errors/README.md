# pg_bitbm25 error catalog

An error raised through pg_bitbm25's diagnostic catalog ends its HINT with `See bitbm25 error <id>.`; each id has a page here. Some errors the extension raises directly, and Postgres's own, have no id. Run `\set VERBOSITY verbose` in psql to see the SQLSTATE and the object fields.

| Id | SQLSTATE | Summary |
|---|---|---|
| [column-type-not-yet-supported](column-type-not-yet-supported.md) | 0A000 | The index declares a column kind or several columns this build can't read yet |
| [builder-limit](builder-limit.md) | 54000 | A row or segment exceeds one of the engine's fixed limits (the detail names the limit and the value) |
| [analyzed-row-invalid](analyzed-row-invalid.md) | 54000 | A row passes a limit of the record it is analyzed into at INSERT, or a stored record breaks the rules it was written under (corruption) |
| [row-too-large](row-too-large.md) | 54000 | A row's analyzed terms take more than the room of one record |
| [row-positions-over-limit](row-positions-over-limit.md) | 54000 | A row's positions in a field pass 2^32 - 2, or its terms pass 2^32 - 1; refused rather than wrapped |
| [pending-record-too-large](pending-record-too-large.md) | 54000 | An inserted row's pending record body would pass 2^31 - 1 bytes; refused before anything is written |
| [index-corrupted](index-corrupted.md) | XX001 / XX002 | A page of the index does not hold what its reference says, or a cache file differs from its segment's pages: storage corruption, or a bug |
| [index-settings-conflict](index-settings-conflict.md) | 42P08 | Two live bitbm25 indexes cover the same field with different analysis, k1 or b, so the planner can't pick one without changing scores |
| [internal](internal.md) | XX000 | A state the extension never expects: a bug in pg_bitbm25 |
| [values-without-locations](values-without-locations.md) | XX000 (reported as `internal`) | Covered values asked of a cursor whose search keeps no row locations: a bug in pg_bitbm25 |
| [invalid-input](invalid-input.md) | 22023 | A value given to the engine is outside what it accepts, outside query text (for example engine_tuning) |
| [io-error](io-error.md) | 58030 / 58P01 / 42501 / 53100 | A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath |
| [metapage-full](metapage-full.md) | 54000 | The metapage has no room for another page claim; running writers, the pending list and writers that died all hold claims |
| [not-a-bitbm25-index](not-a-bitbm25-index.md) | 42809 | A bitbm25 function was given a relation that is not a bitbm25 index |
| [operator-without-index](operator-without-index.md) | 42704 / 0A000 | no bitbm25 index says how to read the left side of a `==>`: the column has none, a partial index doesn't cover the query, two indexes read it differently, or the planner can't tell whose column it is |
| [index-not-found](index-not-found.md) | 42704 | `bitbm25.match_bound` called with an oid that names nothing |
| [option-invalid](option-invalid.md) | 22023 | An index option was given a value outside its set, or options that don't combine (a stemmer with case_folding = 'preserve') |
| [option-unsupported](option-unsupported.md) | 0A000 | A TIN index option or value that pg_bitbm25 doesn't support yet |
| [parallel-build-restarted](parallel-build-restarted.md) | 00000 | Informational (LOG): a parallel build met jsonb paths its pre-pass hadn't seen and ran again serially |
| [partition-by-invalid](partition-by-invalid.md) | 22023 | `partition_by` names something that can't be a key: an unknown or repeated column, a text field, jsonb, an array or range column, or a keyword not under `COLLATE "C"` |
| [partition-statistics-mismatch](partition-statistics-mismatch.md) | 22023 | Under `bitbm25.partition_statistics = global`, the partitions' indexes score a field with different settings, so their statistics can't be summed |
| [phrase-needs-positions](phrase-needs-positions.md) | 55000 | A phrase or proximity query on an index built without positions |
| [query-canceled](query-canceled.md) | 57014 | The statement was canceled or timed out while the engine ran |
| [query-syntax](query-syntax.md) | 42601 | The TINQL query text doesn't parse |
| [query-too-deep](query-too-deep.md) | 54000 | The query nests parentheses deeper than the engine allows |
| [query-too-many-patterns](query-too-many-patterns.md) | 54000 | Too many wildcard or fuzzy patterns in one query |
| [query-too-many-terms](query-too-many-terms.md) | 54000 | The query expands to more terms than the engine allows |
| [query-unsupported](query-unsupported.md) | 0A000 | A query shape pg_bitbm25 doesn't plan yet (TABLESAMPLE, ON CONFLICT, `max_score` over a partitioned table, global partition statistics over an inheritance parent or a partition outside the partitioned index) |
| [query-array-form-unsupported](query-array-form-unsupported.md) | 0A000 | `==> ALL`, or `==> ANY` over a column's array or in a join's `ON` |
| [dismax-tie-breaker-out-of-range](dismax-tie-breaker-out-of-range.md) | 22023 | `bitbm25.disjunction_max`'s tie-breaker outside [0, 1], NULL, or varying by row |
| [query-too-many-leaves](query-too-many-leaves.md) | 54000 | More than 4,096 `==>` leaves on one table, a tie-breaking dis-max nested three deep, or more than 256 indexes for one scan |
| [reindex-required](reindex-required.md) | 55000 | The index's stored format or options differ from what this version or its current options need |
| [replica-page-reused](replica-page-reused.md) | 40001 | On a standby, replay reused index pages under each of a query's three tries to read them, under a parallel query's shared view, or under `bitbm25.verify` |
| [restart-required](restart-required.md) | 55006 | A write while a live backend of another build of pg_bitbm25 may write, or a parallel worker of another build than its leader: new files were installed and Postgres was not restarted |
| [score-without-search](score-without-search.md) | 0A000 | `bitbm25.score`, `max_score` or `explain_score` in a query with no `==>` at all |
| [table-access-method](table-access-method.md) | 0A000 | The table uses another table access method |
| [tinql-unsupported-construct](tinql-unsupported-construct.md) | 0A000 | A TINQL construct this version doesn't support (none since query shape) |
| [tinql-boost-out-of-range](tinql-boost-out-of-range.md) | 42601 | A boost `^N` above 10000 either way, or not finite |
| [tinql-constant-not-whole-query](tinql-constant-not-whole-query.md) | 42601 | A constant score `^=c` not around the whole query |
| [tinql-at-least-too-wide](tinql-at-least-too-wide.md) | 42601 | An `AT LEAST` inside a span past 64 combinations |
| [tinql-empty](tinql-empty.md) | 42601 | An empty phrase `""` or list `[]` in the query |
| [tinql-number-out-of-range](tinql-number-out-of-range.md) | 22003 | A number in the query (a distance, slop, window or fuzzy prefix) past 4294967295 |
| [tinql-wildcard-in-range](tinql-wildcard-in-range.md) | 42601 | A wildcard in a bound of `A TO B` |
| [tinql-bad-range-bound](tinql-bad-range-bound.md) | 42601 | A bound of `A TO B` analyzes to no term or to several |
| [tinql-bad-regex](tinql-bad-regex.md) | 2201B | The regex after `MATCHES` (or a wildcard's) doesn't compile |
| [tinql-literal-split](tinql-literal-split.md) | 42601 | A pattern, fuzzy or range literal longer than the index keeps a term (`max_token_bytes`) |
| [tinql-match-all-in-span](tinql-match-all-in-span.md) | 42601 | `*` inside a positional construct |
| [value-out-of-range](value-out-of-range.md) | 22003 | A value is outside the range its kind holds |
| [weight-out-of-range](weight-out-of-range.md) | 22003 | A query weight is not finite or out of range |
| [score-unbound](score-unbound.md) | 0A000 | A `bitbm25.score`, `max_score` or `explain_score` call the planner couldn't bind to its table's searching scan, or an `ORDER BY` of one on a table with no `==>` |
| [matcher-scan-disabled](matcher-scan-disabled.md) | 0A000 | `bitbm25.enable_matcher_scan` is off, and the query would run as a matcher scan: a ==> under OR beside a restriction the index doesn't evaluate, or ==> predicates on several indexes in a tree that neither intersects nor unites them |
| [leaves-on-several-indexes](leaves-on-several-indexes.md) | 0A000 | Retired: a query over several indexes now plans one scan over them |
| [not-supported-yet](not-supported-yet.md) | 0A000 | A construct a later version of pg_bitbm25 adds |
| [merge-memory-budget](merge-memory-budget.md) | 53200 | A segment merge needs more memory than maintenance_work_mem |
| [merge-scratch-limit](merge-scratch-limit.md) | 53100 | A merge's output or scratch passes its limit (max_merged_segment_size) |
| [merge-batch-bound](merge-batch-bound.md) | XX000 | A merge batch's encoding passes the bound its sizing pass gave (a bug) |
| [exclusions-refused](exclusions-refused.md) | XX000 | A bulk delete's exclusions were refused: a segment or its exclusion changed outside the locks |
| [array-shape-unsupported](array-shape-unsupported.md) | 22023 | A covered array value with more than one dimension or a lower bound other than 1 |
| [json-path-not-indexed](json-path-not-indexed.md) | 54000 | `==>` on a jsonb path past the index's discovery limits (depth 20, 1,000 paths) |
| [agg-memory-exceeded](agg-memory-exceeded.md) | 54000 | Retired: an aggregate computed in the index that needs more memory than 4 × work_mem now writes temporary files |
| [temp-file-limit](temp-file-limit.md) | 53400 | Postgres's own: a process's temporary files, a build's and an aggregate's included, would take more than temp_file_limit |
| [pushed-expression-error](pushed-expression-error.md) | 22012 / 2201G / 22008 / 22003 / 22000 | A key expression or aggregate argument computed in the index raised an error on a stored value |
| [column-type-unsupported](column-type-unsupported.md) | 22023 | A column type the index can't cover |
| [keyword-citext](keyword-citext.md) | 22023 | A citext column under bitbm25_keyword_ops |
| [leaf-unbound](leaf-unbound.md) | 0A000 | bitbm25.leaf called outside the quals of the scan the planner wrote it into |
| [analyzer-not-built](analyzer-not-built.md) | 0A000 | The index names a tokenizer whose cargo feature this build lacks |
| [synonym-rule-invalid](synonym-rule-invalid.md) | 22023 | A synonym rule doesn't parse, or a term has a word the field's search analyzer drops |
| [synonym-argument-invalid](synonym-argument-invalid.md) | 22023 / 42501 | bitbm25.expand_synonyms got a field, mode, max_alternatives or index it can't use |
| [synonym-too-many-alternatives](synonym-too-many-alternatives.md) | 54000 | A run has more synonym alternatives than max_alternatives |
| [field-ambiguous](field-ambiguous.md) | 42702 | A function reading one text field of an index got an index with several and no `field` |
| [field-unknown](field-unknown.md) | 42703 | `field` or `path` names no text field of the index |
| [permission-denied](permission-denied.md) | 42501 | The caller lacks `SELECT` on the index's table (or the columns read), or names a jsonb path under row-level security |
| [tokenize-options-with-index](tokenize-options-with-index.md) | 22023 | `bitbm25.tokenize` got an index and analysis options together |
| [highlight-no-query](highlight-no-query.md) | 42601 | A highlight or snippet call with no `query` and no `==>` of the statement on the same document |
| [highlight-truncated](highlight-truncated.md) | 01000 (NOTICE) | A stacking analyzer's input was read only in part by a highlight, snippet or `tokenize` |
| [highlight-memory-limit](highlight-memory-limit.md) | 53400 | A highlight, snippet or `highlight_info` call would need more memory than `bitbm25.highlight_memory_limit` |
| [highlight-options-conflict](highlight-options-conflict.md) | 22023 | Analysis options on a highlight bound to an index field differ from the field's |
| [snippet-option-invalid](snippet-option-invalid.md) | 22023 | A snippet function got max_num_chars below 1, a negative limit or offset, or an unknown sort_by |
| [score-option-out-of-range](score-option-out-of-range.md) | 22023 | A `score` call's `k1` outside [0, 10000], `b` outside [0, 1], or `dense_ratio` negative or not finite |
| [score-option-conflict](score-option-conflict.md) | 22023 | `term_add` with `term_replace`, or either while the scan's predicate holds `bitbm25.disjunction_max` |
| [score-option-not-constant](score-option-not-constant.md) | 42601 | A `score` option that varies by row (a column, a volatile function, a SubPlan) |
| [score-options-differ](score-options-differ.md) | 42601 | Two `score` calls on one relation differ in `dense_ratio`, `term_add` or `term_replace` (only `k1` and `b` may differ) |
| [mlt-terms-dropped](mlt-terms-dropped.md) | 01000 (NOTICE) | `more_like_this` dropped selected terms that no word of the document reproduces through the field's search analyzer |
| [mlt-option-invalid](mlt-option-invalid.md) | 22023 | A `more_like_this` count is negative, a minimum is above its maximum, or `boost_factor` isn't a finite number of 0 or more |
| [facet-top-invalid](facet-top-invalid.md) | 22023 | `bitbm25.facet`'s `top` is negative, or differs between rows |
| [facet-type-unsupported](facet-type-unsupported.md) | 0A000 | `bitbm25.facet` over a type it doesn't count (floats, numeric, ranges, jsonb, ...) |
