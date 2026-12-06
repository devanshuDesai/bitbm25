# Piece 4: Functions (highlights, snippets, tokenize, scoring controls, inspection)

Date: 2026-12-04. Revision 6 (after Grok rounds 1 to 3 and 5 and Codex round 4; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation"), the wave-2 specs `2026-12-03-query-language-design.md` ("QL"),
`2026-12-03-analysis-design.md` ("Analysis") and `2026-12-03-covering-design.md`, and on its wave-3
sibling `2026-12-04-query-shape-design.md` ("Query shape"). Names come from the built branches where
they exist: `found-engine-0a` (0a), `found-ext-0b` (0b, plan
`docs/superpowers/plans/2026-12-03-foundation-extension.md`), `piece-query-language`,
`piece-analysis`. Wave 3, beside Query shape, in two parts: **part A** runs in parallel with Query
shape; **part B** (scoring controls bound to a scan) starts after Query shape merges and merges
before piece 5 (Execution and scale) starts, because it edits named functions of files Query shape
owns (listed under "File ownership").

Sources. TIN: [ps-hl] `planetscale.com/docs/postgres/search/highlighting`, [ps-functions]
`.../search/reference/functions`, [ps-scoring] `.../search/scoring`, [ps-indexes]
`.../search/reference/indexes` (`score_stop_words`). Lead (behavioural reference, no code copied):
`postgres/src/score.rs` (`ScoreMode`, `build_group`, `score_inspect`), `postgres/src/bm25.rs`
(`compile_scoring_terms`, `TermSetEdit`, `DenseRatio`), `tinql/src/runtime/eval.rs`
(`collect_highlight_matches`). ParadeDB: [pdb-hl] `reference/full-text/highlight`, [pdb-score]
`reference/full-text/score` (`pdb.explain_score`), [pdb-mlt] `reference/full-text/more-like-this`,
[pdb-sqlfn] `reference/sql-functions`; Tantivy `src/snippet/mod.rs` (fragment scoring),
`src/query/more_like_this/more_like_this.rs`, `src/query/bm25.rs` (`idf`). Agent diagnostics:
`open-search-bench/research/fts/agent-diagnostics.md` §5. Local copies: `.reviews/ref/`.

## Intent

pg_bitbm25 answers queries; its competitors also explain and present them. TIN highlights exactly
the text that produced a match, tokenizes, quotes, reports the best score, inspects and tunes scoring
per query ([ps-functions], [ps-scoring]). ParadeDB adds snippets with byte offsets, score
explanation and more-like-this ([pdb-hl], [pdb-score], [pdb-mlt]). The foundation adds functions
that let an agent diagnose a query or an index without a human. This piece adds all of them as plain
SQL functions, with TIN's and ParadeDB's argument names, over the engine's own analysis and
statistics.

## Goals

1. TIN's functions (`highlight`, `highlight_ansi`, `tokenize`, `maybe_quote`, `max_score`,
   `score_inspect`, `score` with `dense_ratio`, `k1`, `b`, `term_add`, `term_replace`) and the
   `score_stop_words` option exist under `bitbm25.` with TIN's arguments and meaning, and agree with
   Lead on Lead's corpus.
2. ParadeDB's `snippet`, `snippets`, `snippet_positions`, `explain_score` and `more_like_this` have
   equivalents with ParadeDB's argument names.
3. The foundation's inspection surface: `explain_query`, `index_info`, `verify` and `cache_bytes` on
   `regclass`, `explain_error`, an `llms.txt` and an agent skill.
4. Highlights know when they stopped early (Analysis's follow-up) and say so.
5. Nothing costs anything unless called; the default `bitbm25.score` keeps its pruned path.
6. Every refusal carries a stable id and the fix.

## Non-goals

- `ALTER INDEX .. SET (k1, b)` at full speed (foundation non-goal); query-time k1/b is offered,
  unpruned.
- TIN's default elision as our default: `bitbm25.score(ctid)` keeps `tin.full_score`'s rule
  (foundation); elision is opt-in by argument.
- ParadeDB's `pdb.agg` JSON, its query builders, its tokenizer JSON configs (one language; the
  analysis options are the index's).
- More-like-this over non-text columns (ParadeDB turns `rating = 5` into a term): a covered column's
  similarity is plain SQL here (`rating = $1`), which the scan already pushes down.

## Anti-goals

- A highlight that marks text which did not produce the match, or misses text that did.
- A scoring control that changes the default score or slows a query that doesn't use it.
- Diagnostics that dump row contents or secrets, or grow without bound (foundation "Never").

## Part A (in parallel with Query shape)

### Highlighting

```sql
bitbm25.highlight(document text, begin_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                  query text DEFAULT NULL, <analysis options>) RETURNS text
bitbm25.highlight(document text[], ...same...) RETURNS text[]
bitbm25.highlight_ansi(document text, wrap_to integer DEFAULT NULL, query text DEFAULT NULL,
                       <analysis options>) RETURNS text
```

TIN's signatures ([ps-hl]); `text[]` returns each element highlighted. Semantics:

- **Which text is marked.** In a row the query matches, the words its positive parts produced
  ([ps-hl]: "For `a BEFORE b`, only the `b` occurrences that satisfy the relation are wrapped"),
  following Lead's `collect_highlight_matches` (`eval.rs`) and 0a's and QL's `highlight` (its test
  `t0 OR (t1 AND t9)` on `t0 t1` marks both words): a term marks its occurrences; a pattern, fuzzy
  term or range marks the occurrences of the terms it expanded to (TIN marks `email*`); `AND`, `OR`,
  lists, `ALL OF` and `AtLeast` mark what each of their children marks, whether or not that child
  matches by itself; `NOT` and the excluded side of a negated relation mark nothing. A span marks
  what Lead's `collect_span_marks` marks (`eval.rs`): descending through gap, width and positional
  filters to the node they wrap while carrying the whole filtered expression as the *participating*
  query, it marks, at a term, an `AllAt` (stacked tokens at one position), `Ordered`, `Unordered`
  (and its disjoint form) or `Or`, every interval
  `span::intervals` yields for the participating query, **as a whole interval** (`"a _ b"` on `a x b`
  marks `a x b`, Lead's `[0, 2]`); at a relation it marks the kept (left) side under the same
  participating query and the other side under the witness query Lead builds, the other side first
  and the participating query second: for `a BEFORE b`, `b` under `After(b, participating)`; for `a
  AFTER b`, `Before(b, participating)`; for `big ENCLOSES little`, `ContainedBy(little,
  participating)`; for `little ENCLOSED BY big`, `Containing(big, participating)`; for `a
  OVERLAPPING b`, `Overlapping(b, participating)`. So only the other side's intervals that satisfy
  the relation are marked: [ps-hl]'s `highlight('b a b', query => 'a BEFORE b')` marks `a` and the
  last `b`; at the negated relations, the kept side only;
  `*` marks nothing. QL's `Span` has every one of those relation nodes, so this needs only
  `span::intervals` (QL's, unused until now) over Span trees `highlight.rs` builds; `src/span.rs` is
  not edited. An interval `[s, e]` of inclusive positions marks the bytes from the start of the
  first token at position `s` to the end of the last token at position `e` (Lead's
  `match_positions.rs` spans; where several tokens share a position, the smallest start and the
  largest end among them, so a stacked or stemmed word is wrapped whole), so the text between is
  inside the mark. A row that doesn't match gets
  no marks. Marks are ranges of the document's bytes from the analyzer's tokens (0a's
  `for_each_token`), so a stemmed match wraps the whole original word (TIN's `runs` highlights
  `running`). `highlight::brute` (below) computes the same by enumeration and checks it.
- **Which query.** `query` when given. When NULL, the statement's `==>` predicates on the same
  expression, each parsed on its own and combined with `OR` at the query level (Lead parses each text
  and ORs the trees, `operator.rs`; a `^=c` text is parsed whole, its constant ignored for marks);
  see "Binding the statement's query". With no such predicate and no `query`, it raises
  `highlight-no-query`.
- **Which analysis.** For a document bound to an index field: that field's index analyzer for the
  document and its search analyzer for the query (as the scan parses it), its `position_gaps`, and
  for `text[]` its array placement (0a's `field_tokens`). Standalone: the named analysis options,
  with TIN's defaults ([ps-functions] `tin.tokenize`'s options, extended with Analysis's options).
  Options given on a bound call must equal the field's (TIN: "Supplied options must match the
  selected index"), else `highlight-options-conflict`.
- **Tags and placeholders.** `begin_tag` may hold `$QUERY_PART` (the matched query part,
  HTML-escaped: a term's analyzed text, a phrase or span in TINQL as `explain_query` renders it,
  a pattern as `MATCHES <regex>` as TIN writes it, a fuzzy term as `t~N`) and `$QUERY_LABEL` (the
  same, lower-cased, every run of characters outside `[a-z0-9]` collapsed to `-`). Overlapping or
  touching marks merge into one, whose placeholders list every part involved, space-separated, so
  tags never nest ([ps-hl]). The document text itself is not escaped (TIN doesn't); the docs say to
  escape before display.
- `highlight_ansi` takes the analysis options too (a superset of TIN's signature, for standalone
  calls), and wraps marks in `ESC[1m`/`ESC[22m` (bold on, off) and, with `wrap_to > 0`,
  rewraps the text at whitespace to that many characters (Unicode scalar values) before marking;
  marks never split.

**Truncation.** Analysis caps a stacking analyzer's highlight input to a prefix yielding at most
`2^20` tokens (`STACKED_TOKENS` in `highlight::words` on `piece-analysis`) and marks nothing past it.
The engine now says so: `highlight::highlights(..) -> Highlights { marks: Vec<Mark>, truncated:
bool, read_bytes: usize }` (`read_bytes` is the length of the prefix Analysis's `words` reads,
`STACKED_TOKENS / stack_width()` bytes cut back to a character boundary) (`Mark { range: Range<usize>, parts: Vec<u16> }`). At SQL level:

- `bitbm25.highlight_info(document text, query text DEFAULT NULL, <analysis options>) RETURNS
  jsonb` returns `{"marks": [[start, end, ["part", ..]], ..], "parts": [..], "truncated": bool,
  "read_bytes": n, "document_bytes": n}` (byte offsets into the document, half-open);
- every text-returning highlight and snippet function, when a call truncated, raises one NOTICE per
  top-level statement (a per-backend flag cleared when the top-level `ExecutorEnd` runs, nesting
  level 0, so SPI inside the statement doesn't clear it), id `highlight-truncated`: DETAIL "only
  the first <read_bytes> of <document_bytes> bytes of a document were highlighted (the field's
  analyzer stacks tokens)", HINT "use `bitbm25.highlight_info` to see where; highlight an
  expression column with a non-stacking analysis, e.g. `bitbm25.alias(body, 'plain')`".

### Snippets (ParadeDB)

```sql
bitbm25.snippet(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                max_num_chars int DEFAULT 150, query text DEFAULT NULL) RETURNS text
bitbm25.snippets(document text, start_tag, end_tag, max_num_chars int DEFAULT 150,
                 "limit" int DEFAULT 5, "offset" int DEFAULT 0, sort_by text DEFAULT 'score',
                 query text DEFAULT NULL) RETURNS text[]
bitbm25.snippet_positions(document text, "limit" int DEFAULT NULL, "offset" int DEFAULT NULL,
                          query text DEFAULT NULL) RETURNS int[][]
```

ParadeDB's names; the defaults of `snippets` are its highlighting page's ([pdb-hl]: `limit` 5,
`offset` 0), which its function table lists as NULL; `snippet`'s `limit`/`offset` columns in that
table have no documented meaning and are left out. The query and analysis rules are `highlight`'s.
Snippets follow pg_search's actual behaviour, Tantivy's `snippet/mod.rs`, where it differs from
TIN's highlight rules:

- **Marks** are the highlight's marks before TIN's merge: only overlapping marks merge, summing
  their scores (`merge_highlighted`: `last.end > range.start`), so adjacent matches stay two marks.
  Each mark scores `1 / (1 + df)`, `df` its term's document frequency in the bound field (Tantivy's
  `terms_text` weight), or 1 when the call is standalone.
- **Fragments** are Tantivy's, computed and rendered exactly as `snippet/mod.rs` does, so the text
  returned is pg_search's: `FragmentAccumulator` opens the first fragment at byte 0 and each later one
  at the start of the token that opened it, extends a fragment to the end of the last token it took,
  admits a token while `token.end − fragment.start ≤ max_num_chars` in **bytes** (ParadeDB's page
  says characters; pg_search compares byte offsets), and gives a token longer than the window a
  fragment of its own; a fragment's score is the sum of its marks' scores; the best fragment is
  Tantivy's choice (`select_best_fragment_combination`), rendered from those offsets with the tags
  around its marks. 0a's `snippet` rules (word-boundary trimming, whole text when it fits) are not
  used here.
  `snippets` returns non-overlapping fragments, best first (`sort_by => 'score'`) or in document
  order (`'position'`), then `"offset"` and `"limit"`. `snippet_positions` returns the marks'
  byte ranges `{start, end}` (half-open, as [pdb-hl]'s `{{14,19}}`), in document order, after
  `"offset"` and `"limit"`.
- ParadeDB does not highlight fuzzy matches ([pdb-hl]); this piece does (TIN's rule), a superset.

### Binding the statement's query

A highlight or snippet call with `query` NULL finds its query through a planner support function
(`SUPPORT bitbm25_highlight_support`, `SupportRequestSimplify`, the mechanism Lead's `score_support`
uses to bind `tin.score`), run when the planner simplifies the call. It returns the call unchanged
when `req->root` is NULL. With `query` given, it only binds the analysis: when the document is an
index field (steps 1 and 4), the call becomes the `_bound` form with `ARRAY[query]`, so an explicit
query is analyzed as the field's search analyzer does (TIN: calls on a searched column use that
index's analysis); a document that is no index field keeps the standalone options. With `query`
NULL:

1. **The document's identity.** `strip_implicit_coercions(document)`, then `varnullingrels`
   cleared on every Var in it (Lead's `same_operand` and its expression case do both). A plain `Var`
   is identified by its row source: its range-table entry and query level (`varno`, `varattno`,
   `varlevelsup`), as Postgres and Lead's `score_support` identify it, so two aliases of one table
   (or of one CTE) are two documents. A join-alias Var (a `USING` column) is first expanded to its
   base Var (`flatten_join_alias_vars`). Identity always stays the outer range-table entry: a `==>`
   inside a subquery or CTE counts only when the search reached that query **through the
   document's own range-table entry** (the entry's `subquery`, or the CTE it names), and there the
   document's column is translated through that query's target list to the expression it stands for;
   a `==>` reached through another entry (another alias of the same CTE) never counts. Any other expression by `equal()`
   after the same normalization (Postgres's `equal` ignores parse locations). A jsonb sub-field
   (`meta->>'k'`, `meta #>> '{a,b}'`, a `->` chain of constant keys) is identified by its column and
   path, recognized by this piece's own catalog-time parser of those shapes (the same rule as 0b's
   `leaf_matches`, which needs an `IndexOptInfo` and so can't be called here).
2. **Where the `==>` may be.** In the whole statement, as TIN does ("found anywhere in the same
   statement, including subqueries, CTEs, and DML"): starting at the call's query (`root->parse`,
   then up through `root->parent_root` to the top), every query level's `WHERE` and `HAVING` quals,
   every inner join's `ON` quals, the `ON` quals of an outer join on its nullable side only (a `FULL
   JOIN`'s on neither side), and the quals of a semi-join (`JOIN_SEMI`, which `pull_up_sublinks`
   makes of an `EXISTS` or `IN` before any support function runs) for its preserved side, as Lead's
   `collect_restrictions` keeps them; `MERGE`'s action quals
   (`mergeActionList`, and `mergeJoinCondition` on Postgres 17+); `ON CONFLICT .. WHERE`
   (`onConflict->onConflictWhere`); and, recursively, every subquery reachable from those: subquery
   range-table entries, CTEs (`cteList` of the level that defines them, found by `ctename` and
   `ctelevelsup`), and `SubLink`s (`EXISTS`, `IN`, scalar subqueries) inside the quals.
3. **Which `==>`.** Every `==>` (either operator of 0b) whose left side matches the document and
   that is not under a `NOT` (Lead: such predicates "contribute neither scoring terms nor highlight
   marks"), and whose right side can be evaluated at the call's level: a Const, a Param, or an
   expression whose Vars all belong to the call's level or an enclosing one (copied with
   `varlevelsup` adjusted, `IncrementVarSublevelsUp`); a right side with Vars of a level below the
   call's can't be lifted, so that predicate is skipped, and if none is left the call raises
   `highlight-no-query`, whose HINT says to pass `query =>`.
4. **The rewrite.** The call becomes `bitbm25.highlight_bound(document, begin_tag, end_tag,
   ARRAY[q1, q2, ..], index oid, field int2, ..)` (and the snippet functions' `_bound` forms): the
   right sides as an array, each parsed by itself and ORed (step "Which query"), so Params and stable
   expressions stay Postgres's to evaluate. The index is found from the catalog, since the
   planner's `RelOptInfo` and `indexlist` don't exist yet when expressions are simplified: from the
   document's table, its bitbm25 indexes (`RelationGetIndexList`), skipping `retired` ones, the
   first whose index column, expression or jsonb column holds the document, as Lead's
   `find_matching_tin_index` does: a plain column by attribute number; an expression after
   renumbering its Vars to varno 1 (`ChangeVarNodes`) and the normalization of step 1, compared with
   the index's expression (`RelationGetIndexExpressions`); a jsonb sub-field by its column. A partial
   index counts only when its predicate is implied by the collected quals, tested as Lead does:
   the quals through `eval_const_expressions` and `canonicalize_qual` with nulling removed, the
   predicate renumbered from varno 1 to the document's (`ChangeVarNodes(predicate, 1, varno)`), then
   `predicate_implied_by`. Two candidate indexes with different field settings raise 0b's
   `index-settings-conflict`.

`RETURNING` lists are planned with the statement's `root`, so a `RETURNING tin.highlight(body)`
finds the `UPDATE`'s `WHERE`. A call that finds nothing is left alone and raises
`highlight-no-query` when run. This needs no edit to `pg/src/scan/plan.rs`. Tests cover each place
in step 2.

### `tokenize` and `maybe_quote` (TIN)

```sql
bitbm25.tokenize(document text, index regclass DEFAULT NULL, field text DEFAULT NULL,
                 path text[] DEFAULT NULL, search boolean DEFAULT false, <analysis options>)
  RETURNS TABLE (token text, position int4, start_byte int4, end_byte int4)
bitbm25.maybe_quote(term text) RETURNS text
```

- `tokenize` returns the analyzer's tokens in order with their positions (`field_tokens`, so
  increments of 0 for stacked tokens and preserved gaps show) and byte ranges (Analysis's source
  map). With `index`, the named field's index analyzer (its search analyzer with `search => true`);
  `field` names an index column or a `bitbm25.alias` name, and `path` a jsonb sub-field; `field` is
  required when the index has several text fields (`field-ambiguous`, whose HINT lists them; the
  same rule and id apply to `explain_query`, `score_inspect` and `more_like_this`). With no index, TIN's named options and defaults (`tokenizer`, `case_folding`,
  `accent_folding`, `long_tokens`, `max_token_bytes`, `graphemes`, `position_gaps`, `stemmer`
  unset) plus Analysis's options, resolved by 0b's and Analysis's text-field option resolution in
  `pg/src/options.rs`; options beside `index` raise `tokenize-options-with-index`. TIN returns
  `setof text`; the first column here is the token, so `SELECT token FROM bitbm25.tokenize(..)`
  gives TIN's output.
- `maybe_quote` returns `''` for `''` (which matches nothing, as TIN says of empty input), and
  otherwise returns `term` unchanged when QL's parser reads it as one plain term with the same
  text, and otherwise `"..."` with `\` before every `"`, `\`, `_`, `[`, `]` (QL's phrase escapes),
  so `bitbm25.maybe_quote('AND')` is `"AND"` as in TIN ([ps-functions]).

### Inspection (the foundation's "Diagnostics")

All take `regclass` (a non-bitbm25 relation raises 0b's `not-a-bitbm25-index`), require `SELECT`
on the index's table (as Lead's `score_inspect` checks), and return `jsonb`, with a `_text` twin
returning the same content as indented text for people:

- **`bitbm25.explain_query(index, query text, field text DEFAULT NULL, path text[] DEFAULT NULL)`**:
  the analyzer settings in force (index and search analyzer texts, gaps, k1, b); the parsed TINQL
  tree (node kind, its byte span in `query`); for each written word its tokens and terms after the
  search analyzer, and whether it became a term, a phrase or match-nothing (QL's rules), with the
  reason; for each pattern, fuzzy term and range its expansion (the first 100 terms and the count),
  computed by 0a's `expand` against the index's current parts; for every scored term `df` per field,
  `N_f` and `avglen_f` (`Search::stats`); each term's weight by Query shape's weight rule (`positive_weighted`: additive once foundation
revision 5 carries it, first-occurrence until then) and
  whether it is pinned (part B; part A reports weights as `positive_weighted` returns them). A query
  that fails to parse returns `{"error": {"id", "span", "message", "hint"}}` instead of raising, so an
  agent can call it on any text.
- **`bitbm25.index_info(index)`**: the options as stored and as built (0b's descriptor and
  metapage: per field its analyzers, k1, b, positions, gaps; per column its kind, type, typmod,
  collation; the order field), the extension version that built it,
  `retired`, the discovered jsonb paths (the first 1,000 and their count; piece 7's discovery
  limits bound them), the generation, segments (count; per segment rows, excluded rows, bytes and schema
  identity, the first 64 listed and totals for the rest), the pending list (rows, bytes, against
  `max_mutable_segment_size`), merge debt (excluded fraction against `dead_percent_threshold`),
  metapage claims against capacity, and the cache files (bytes, count). 0b's `test_*` counters it
  reads are promoted to this function.
- **`bitbm25.verify(index regclass, deep boolean DEFAULT true)`** and **`bitbm25.cache_bytes(index
  regclass)`** replace 0b's `oid` forms (nothing is released, so the `oid` forms are dropped).
  `deep` runs 0a's `Segment::verify_deep` (every term re-encoded, about a tenth of a build); false
  runs `Segment::verify` (checksums and layout).
- **`bitbm25.explain_error(id text) RETURNS text`**: the catalog page for an id, compiled in with
  `include_str!` from `pg/docs/errors/<id>.md`, so it matches the installed version (rustc's
  `--explain`); an unknown id returns the list of ids.

### Docs for agents

`pg/docs/llms.txt` indexes every docs page (README sections, one line per error page, one per
function) as ParadeDB's `llms.txt` does; `pg/docs/agent-skill/SKILL.md` teaches TINQL (with the
tsquery table), the switches, the error catalog and the inspection functions, with "when results
look wrong, run `explain_query`; when a query is slow, run `EXPLAIN (ANALYZE)` and `index_info`".
A regression test checks every function in the extension has a docs page and every page is listed.

## Part B (after Query shape merges)

The foundation puts query-time k1/b, elision and `max_score` in this piece and says Functions "only
adds SQL functions and highlight", so that it can run beside Query shape, which owns
`pg/src/scan/exec.rs`. These controls need the scan (a score is bound to it), so part B runs after
Query shape merges and before piece 5 starts: the reason for the rule (no two pieces editing
`exec.rs` at once) holds, and part B edits only the named functions listed under "File ownership".

### Scoring controls (TIN)

`bitbm25.score` gains TIN's named arguments ([ps-scoring]); the declaration in `pg/src/sql.rs`
(part A's file) is replaced by the one below, and 0b's lookup of it, `score_function()` in
`pg/src/scan/mod.rs`, which `is_score_of` and `bind_scores` call, looks up the new argument list:

```sql
bitbm25.score(tid, dense_ratio real DEFAULT NULL, k1 real DEFAULT NULL, b real DEFAULT NULL,
              term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL) RETURNS real
bitbm25.max_score(tid) RETURNS real
bitbm25.explain_score(tid) RETURNS jsonb
bitbm25.score_inspect(index regclass, query text, dense_ratio real DEFAULT NULL,
                      term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL,
                      field text DEFAULT NULL, path text[] DEFAULT NULL)
  RETURNS TABLE (term text, weight real)
```

**The relation's scoring policy.** TIN keeps `dense_ratio`, `term_add` and `term_replace`
identical across the `tin.score` calls on one relation and lets only `k1` and `b` differ
([ps-scoring]: "must be written identically in every call"), refuses `tin.score` beside
`tin.full_score` on one relation, and gives `tin.max_score(tid)` the relation's policy with the
index's `k1` and `b` (Lead's `score_support`). Here likewise: every `score` call bound to one scan
has the same `dense_ratio`, `term_add` and `term_replace` (all NULL is the default policy, TIN's
`full_score` rule), else `score-options-differ`; `k1` and `b` may differ per call; `max_score` and
`explain_score` follow the policy with the fields' own `k1` and `b`.

- `dense_ratio` (finite, `≥ 0`): a term is dense when `df_f ≥ dense_ratio × N_f` in its field
  (statistics over every part, as the score uses); a dense term contributes nothing unless pinned
  (Query shape's `Query::pinned_terms`: an explicit `^`, "`^1.0` counts") or named by `term_add`.
  With `dense_ratio` given, the index's `score_stop_words` also apply (below); `dense_ratio > 1`
  disables elision but keeps stop words, as TIN's does. `bitbm25.score(ctid, dense_ratio => 0.1)`
  is TIN's default `tin.score`. A row with no scored term scores exactly 0.
- `k1`, `b`: the BM25 parameters for this call (TIN's domains: `k1 ∈ [0, 10000]`, `b ∈ [0, 1]`),
  applied to every field the call scores; NULL inherits the field's.
- `term_add`, `term_replace` follow Lead's `compile_scoring_terms` once per scoring group, which here
  is a field (Lead's group is an index, and its `==>` predicates share one term set): each listed
  text is analyzed with the field's index analyzer; a term in `score_stop_words` (when the policy
  applies them) is skipped; with `term_add`, a term already scored by a leaf on that field keeps its
  weight and is pinned, and an absent one is added with weight 1, pinned; with `term_replace`, the
  field's leaves contribute nothing of their own and the replacement terms, weight 1, pinned, are
  the field's scored set. The added (absent) or replacing terms of field `f` are scored by one
  pseudo-leaf per field, added at the root of the sum, TRUE where some leaf on `f` is TRUE, so they
  count once per row however many leaves on `f` hold; terms a leaf already scores stay in that leaf
  and are never in the pseudo-leaf, so nothing counts twice. Term edits are refused
  (`score-option-conflict`) when the scan's predicate holds a `DisMax`, where adding after the
  maximum and adding inside a child would give different winners. Matching is unchanged. The two
  together raise `score-option-conflict`.
- Out-of-domain values raise `score-option-out-of-range`. Options are Consts or external
  parameters (`PARAM_EXTERN`, as Lead requires; TIN: "statement-constant"), evaluated once per
  execution; anything else raises `score-option-not-constant`. At binding, a constant `k1` (or
  `b`) equal to the own value of **every** field the call scores is dropped, so the call is bound as
  the plain score (and `is_score_of`, which runs after `bind_scores`, sees a plain score pathkey); a
  parameter, or a value that differs from some field's, makes a variant that rescores every field. `rescore` validates `k1` against TIN's
  domain itself (0a's `Params::valid` stops at 1000).

**How it runs.** `bind_scores` (0b, `plan.rs`) binds every call as it binds `score` today; a call
with any option non-NULL is bound to `bitbm25.score_variant_bound(tid, K, V)`, `V` indexing a new
`Private.variants: Vec<Variant>` (each option a `custom_exprs` index), and `max_score(tid)` to
`bitbm25.max_score_bound(tid, K)`. Two cases:

- *The policy drives the scan* when it has `dense_ratio` and neither `term_add` nor `term_replace`.
  The scan's `Search` is built with the dense and stop-word terms' weights set to 0 by a new
  `Search::without_scoring(self, drop: impl Fn(u16, &str) -> bool) -> Search` (`src/lib.rs`):
  matching is unchanged and every bound is recomputed with the dropped terms at 0, so pruning stays
  exact and the scan gets the speed TIN's elision is for. `is_score_of` accepts that variant's bound
  call as the score pathkey. Calls of that policy with the fields' own `k1`/`b` read the scan's
  score; calls with other `k1`/`b` are rescored.
- *Otherwise* (term edits, or `k1`/`b` overrides) each variant is **rescored** per returned row and
  stored by TID beside the score (0b's `above` map), so a call above a Sort or Limit reads it as
  `score_bound` reads scores; ordering by it sorts above the scan (unpruned, execution class).

`src/rescore.rs` (new) rescores a row: it walks the scan's engine `Pred` as 0a's oracle scores
(`Eval::score` in `src/oracle.rs`): a TRUE leaf adds its contributions, `And`, `Or` and `Not` recurse,
a `DisMax` adds only its best child holding a TRUE leaf, scored apart; leaf truths are the scan's for
the row. A leaf's contributions are, over its weighted terms after the policy, `w·idf·tf·(k1+1)/(tf
+ k1·(1 − b + b·len/avglen))` from the row's text in that field (the indexed expression evaluated on
the returned slot: `text` as is, `text[]` as its elements, a jsonb sub-field as `#>>` of its path,
each analyzed by `field_tokens` with the field's index analyzer, giving `tf` and the length), the
index's `CollectionStats` for the union of the scored terms and every field's edit terms, taken
once at scan start from a statistics-only `Search` over the scan's parts whose predicate adds each
field's edit terms as an `Or` leaf on that field (`Search::stats` reports `df` only for a
predicate's own terms, so the scan's search alone can't give `df` of an added term), and the call's
`k1`/`b`; a
constant leaf adds its constant; the per-field pseudo-leaf adds its terms. All go into one `f64`,
rounded once to `f32`, in the oracle's order.

**`max_score`** ([ps-scoring]): the highest score of the relation's policy (fields' own `k1`/`b`)
among rows the snapshot sees where the scan's candidate predicate (its leaves and pushed filters,
residuals as `True`) is TRUE (Lead takes it over the
documents its `==>` searches match, not other quals). Computed once per execution, on first call:
when the scan's `Search` computes that score (the default policy, or a policy that drives the scan),
by a best-first `cursor()` over a clone of the scan's `Search` (`Search` is `Clone`) reordered by
score (`.order(vec![SortKey::Score])`, since the scan's own may be column-ordered), fetching each
row under the snapshot until the first visible one; otherwise, or in Query shape's multi-source
plans, by scoring every candidate. NULL when there is no candidate.

**`explain_score`** ([pdb-score] `pdb.explain_score`): bound like `score`; returns, for the row,
`{"value": <the score>, "leaves": [{"field", "query", "weighting", "truth", "terms": [{"term",
"weight", "tf", "length", "avglen", "n", "df", "idf", "k1", "b", "contribution"}], "sum"}], "sum":
.., "arithmetic": "f64 reference"}` from `rescore`'s numbers, dis-max children marked as taken or
not, and the term-edit pseudo-leaves listed as leaves of their own (`"field", "pseudo": true`), so
`sum` is the sum of what is shown. Keys are documented and may grow, as ParadeDB says of its own.

**`score_inspect`** ([ps-scoring] `tin.score_inspect`): the terms a `score` call with this policy
would score for `query` on that field and their weights (`positive_weighted`, whichever rule it implements; minus stop
words and dense terms when `dense_ratio` is given; then `term_add`/`term_replace` as above, which
never re-add a stop word), without scanning, in term order. TIN's default `dense_ratio` is 0.10
because `tin.score` elides by default; here it is NULL, matching `bitbm25.score`'s default (call 4),
and the docs page says so.

**`score_stop_words`** ([ps-indexes]): an index-level option (`WITH (score_stop_words = 'the,a')`),
comma-separated stored terms, never analyzed, applied when the policy has `dense_ratio` (TIN applies
them in `tin.score`, not `tin.full_score`). Matching, counting and phrases are unaffected. It is
parsed in `pg/src/options.rs` and read from the index's reloptions at query time; it is never written
into 0b's descriptor (`descriptor.rs`'s `encode` writes only what it lists, as it leaves out
`retired`), so the fingerprint `check_built_with` compares doesn't change and `ALTER INDEX .. SET
(score_stop_words = ..)` takes effect on the next statement without a rebuild.

### Function markers

| Functions | Volatility | Parallel |
|---|---|---|
| `maybe_quote` | `IMMUTABLE` | `SAFE` |
| `highlight`, `highlight_ansi`, `highlight_info` (`STABLE`, not `IMMUTABLE`, so a constant call isn't folded at planning, where its truncation NOTICE would fire once for a prepared statement) | `STABLE` | `SAFE` |
| `highlight_bound` and the snippet `_bound` forms, `snippet*` (they read `df`), `tokenize` (one signature, which may read an index), `explain_query*`, `index_info*`, `more_like_this`, `score_inspect`, `explain_error` | `STABLE` | `SAFE` (read-only reads of the index; `index_info` `RESTRICTED`, it reads the cache directory of the leader's data directory view) |
| `score`, `score_bound`, `score_variant_bound`, `max_score`, `max_score_bound`, `explain_score` | `STABLE` | `UNSAFE` (they read the scan's state in this backend; piece 5 revisits them when it moves scores into the scan's output columns) |
| `verify`, `cache_bytes` | `VOLATILE` | `UNSAFE` |

The support function is `IMMUTABLE PARALLEL UNSAFE` (as Lead's `score_support`; it reads the
catalog while planning and is never run in a worker), attached with
`SUPPORT`, and never called at execution.

### More like this (ParadeDB; part B, since its text uses Query shape's boosts)

```sql
bitbm25.more_like_this(index regclass, document text, field text DEFAULT NULL,
                       path text[] DEFAULT NULL, min_term_frequency int DEFAULT 1,
                       min_doc_frequency int DEFAULT 1, max_doc_frequency int DEFAULT NULL,
                       max_query_terms int DEFAULT 25, min_word_length int DEFAULT 0,
                       max_word_length int DEFAULT NULL, boost_factor real DEFAULT 1.0,
                       stopwords text[] DEFAULT NULL) RETURNS text
```

It returns TINQL, so the search is an ordinary `==>`, as TINQL is the only query language:

```sql
SELECT id FROM items
WHERE description ==> bitbm25.more_like_this('items_idx', (SELECT description FROM items WHERE id = 3))
ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

- Terms: the document is analyzed with the field's index analyzer; each distinct term is kept if its
  frequency in the document is at least `min_term_frequency`, its `df` in the index (`Search::stats`)
  is between `min_doc_frequency` and `max_doc_frequency` and above 0, its length in bytes (the
  analyzed term's, as Tantivy's `is_noise_word` uses `word.len()`) is within the word-length bounds,
  and the term is not in `stopwords` (compared with the analyzed term, as Tantivy does); each is scored `tf × idf`, `idf` BM25's (Tantivy's `idf` in `bm25.rs`, which its
  `MoreLikeThis` uses); the best `max_query_terms` (ties: the term's bytes ascending) are kept.
  ParadeDB's defaults ([pdb-mlt]: no frequency or length exclusions, 25 terms).
- Text: a list `[w1^b1 w2^b2 ..]` (any of, ParadeDB's matching rule "at least one term") of the
  selected terms that can be written: each `w` the first source word in the document that produced
  the term, quoted with `maybe_quote`, written only if the field's search analyzer turns it back into
  exactly that one term (checked). TINQL has no scored form for a pre-analyzed term (`MATCHES` is
  unscored), so a selected term no source word reproduces (a field with a different search analyzer,
  or variable n-grams) is dropped, never replaced by a term the ranking rejected, and the call raises
  one NOTICE, `mlt-terms-dropped`, with the count and the reason (call 11). Each written term is
  boosted `bi = score_i × boost_factor / best`, `best` the best score among the **written** terms
  (Tantivy's `create_query` normalization over the terms it queries), as Query shape's `^` with the
  shortest decimal that parses back to the same `f32`; `boost_factor => NULL` writes no boosts. No
  written term: `''`, which matches nothing.
- Scores differ from pg_search's: Tantivy's `MoreLikeThis` builds its term queries with
  `IndexRecordOption::Basic`, which scores every matching row as if `tf = 1`; here the leaf scores
  the foundation's BM25 with each row's real `tf`. Rows are the same for the same terms (call 11).
- Several fields, selected together as Tantivy selects across fields:
  `bitbm25.more_like_this(index regclass, document jsonb, <the same options>) RETURNS jsonb` takes
  `{"field": "text", ..}` (field names as for `field`), analyzes each with its field's index
  analyzer into one term-frequency map keyed by `(field, term)`, selects the best `max_query_terms`
  over all of them, normalizes boosts by the one best score, and returns `{"field": "<tinql>", ..}`
  for the fields that kept a term, to be used as `title ==> m->>'title' OR body ==> m->>'body'`.
- `field` is required when the index has several text fields (`field-ambiguous`).
- ParadeDB's form by key (`pdb.more_like_this(3)`) maps to a subquery giving the document (or a
  `jsonb_build_object` of its fields for the several-field form). It is `STABLE` (it reads the index's statistics), so
  the planner evaluates it once per execution as a stable right side (0b).

## Storage and format

None. `score_stop_words` is a catalog option read at query time, not stored in index pages.

## Feature class and switches

- Highlights, snippets, `tokenize`, `maybe_quote`, inspection, `more_like_this`, `max_score`,
  `explain_score`, `score_inspect`: **query-only** (no cost unless called; the highlight support
  function runs only on calls to highlight functions).
- Variants (`dense_ratio`, `k1`, `b`, `term_add`, `term_replace`): **execution class**. The switch
  is the argument itself, per call (TIN's surface), rather than a GUC: a variant costs nothing unless
  written, and a GUC would change scores of statements that don't ask (call 3). Unpruned variants
  cost an analysis per returned row and a Sort; a policy with `dense_ratio` and no term edits
  drives the scan and is pruned.
- `score_stop_words`: an index option with no stored bytes and no cost unless a variant uses it.

## Exactness

- Highlights: the marks are a function of the row's text, the field's analysis and the query, and
  equal a brute reference (`highlight::brute`, behind `oracle` and `cfg(test)`, which enumerates
  every chain of every node over the row's positions, keeps the minimal intervals as QL's table
  says, and marks as Lead's rules above say, through QL's `span::brute`, never `span::intervals`); a row that the scan
  returns always has its match marked, because the highlight evaluates the query with the same
  `Matcher` the recheck uses.
- Variants: `rescore` equals 0a's oracle (`Eval::score`, dis-max included) bit for bit given the
  same leaf truths and weights, for variants without term edits (term edits add the per-field
  pseudo-leaf, which the oracle has no form for; those are checked against the SQL oracle within the
  contract). The bit-exact test passes a `k1`/`b` override to the oracle as the schema field's
  params, which is where `Eval::leaf` reads them (same formula, same accumulation order; tested on random predicates
  and options); a policy that drives the scan is pruned equal to unpruned (0a's rule) and equal to
  `rescore` within the score contract (`max(1e-5·max(|s|, 1), GAMMA·mass)`, 0a's
  `check_ranking_mass`).
- `max_score` equals the maximum of the same score over the candidate rows visible to the snapshot.
- `explain_query` and `score_inspect` report what the scan does: they parse with the same search
  analyzer, expand with the same `expand`, weigh with the same functions.

## Errors

Ids with a page each in `pg/docs/errors/<id>.md`:

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `highlight-no-query` | 42601 | a highlight or snippet call with no `query` and no `==>` on the same expression | pass `query => '<tinql>'`, or call it on the column the `==>` searches |
| `highlight-options-conflict` | 22023 | analysis options on a bound call differ from the field's | drop the options; the field's analysis applies |
| `highlight-truncated` | (NOTICE) | a stacking analyzer's input was cut | see "Truncation" |
| `field-ambiguous` | 42702 | `index` with several text fields and no `field` (`tokenize`, `explain_query`, `score_inspect`, `more_like_this`) | DETAIL lists the fields; pass `field => '<name>'` |
| `tokenize-options-with-index` | 22023 | analysis options beside `index` | drop the options or the index |
| `score-option-out-of-range` | 22023 | `k1`, `b` or `dense_ratio` outside its domain | DETAIL: the domain |
| `score-option-conflict` | 22023 | `term_add` with `term_replace`, or either beside a `DisMax` in the scan's predicate | keep one; term edits can't be combined with `bitbm25.disjunction_max` |
| `score-option-not-constant` | 42601 | a score option that is not a constant or an external parameter | pass a literal or a `$n` parameter |
| `score-options-differ` | 42601 | two `score` calls on one relation with different `dense_ratio`, `term_add` or `term_replace` | DETAIL: the two calls' options; write them identically (only `k1` and `b` may differ) |
| `snippet-option-invalid` | 22023 | `max_num_chars < 1`, negative `limit`/`offset`, `sort_by` not `score` or `position` | DETAIL: the valid values |
| `mlt-terms-dropped` | (NOTICE) | selected terms no source word reproduces through the search analyzer | DETAIL: how many and why; the docs page explains the analyzer cases |
| `mlt-option-invalid` | 22023 | a negative count or `min_doc_frequency > max_doc_frequency` | DETAIL: the values |

`score-unbound` (0b) covers `max_score`, variants and `explain_score` outside a scan. Every HINT
ends with `See bitbm25 error <id>.`, which 0b's `Diag` appends.

## Speed risks and gate workloads

Risks: none on default paths (every function is called explicitly; part B's `bind_scores` change
adds one comparison per bound call at planning, and the scan computes variants only when a plan has
some). Per-piece gate: as piece 5's spec (`2026-12-04-execution-scale-design.md`, section 1)
defines it for every piece from wave 3 on (instructions retired, each foundation workload within
1.005× of `main` at the branch point); the wave's wall-clock gate is piece 5's per-wave run. Added
workloads (top 10, 1 and 8 clients, Wikipedia) against pg_search where it has the feature:

| Ours | pg_search |
|---|---|
| top 10 with `bitbm25.snippet(body)` | `pdb.snippet(body)` |
| top 10 with `bitbm25.snippets(body, max_num_chars => 50)` | `pdb.snippets(body, max_num_chars => 50)` |
| top 10 with `bitbm25.highlight(body)` (whole text) | none (TIN only) |
| top 10 with `bitbm25.explain_score(ctid)` | `pdb.explain_score(id)` |
| `more_like_this` then top 10 | `pdb.more_like_this(id)` top 10 |
| `ORDER BY bitbm25.score(ctid, dense_ratio => 0.1) LIMIT 10` (pruned) and `k1 => 2` (unpruned) | none; reported against our default score |
| `bitbm25.tokenize` of a 10 kB text | `paradedb.tokenize` |
| top 10 with `bitbm25.score(ctid) / bitbm25.max_score(ctid)` | none (TIN only) |
| `bitbm25.score_inspect` of a 20-term query; `highlight_ansi(body, 80)` on top 10 | none (TIN only) |

## Tests

- `tests/functions.rs` (engine): highlight marks against `highlight::brute` on random TINQL over
  random rows (both gap modes, arrays, stacked tokens); `$QUERY_PART` rendering; truncation flags
  past `2^20` stacked tokens; fragments and their scores against a direct implementation of
  Tantivy's rule (byte limits, overlap-only merges, multibyte text); `rescore` against the oracle
  bit for bit with and without options, dis-max included; `without_scoring`
  pruned equal to exhaustive and equal to `rescore` within the contract.
- `pg/src/functions_tests.rs` (new): every function's SQL surface; bound and standalone highlights
  (subquery, CTE, two aliases of one CTE kept apart, `EXISTS` and `IN` pulled up into semi-joins,
  `HAVING`, a `JOIN .. USING` column, `RETURNING`, `MERGE` actions, `ON CONFLICT .. WHERE`, inner
  `JOIN .. ON`, the nullable side of an outer join, `a BEFORE b` on `b a b`, a stacked one-position
  phrase, `NOT` excluded, several `==>` on one column, a `^=c` text,
  `text[]`, jsonb sub-field, `bitbm25.alias` field, `t0 OR (t1 AND t9)` marking both words); `highlight-no-query`; snippets' `limit`, `offset`, `sort_by`;
  `explain_query` on every node kind and on a syntax error; `index_info` against `test_*` counters;
  `verify(deep => false)`; `explain_error` for every id in the catalog; `more_like_this` returning
  text that re-parses to the chosen terms and boosts; variants (each option, NULL options, two
  `k1`/`b` variants of one policy in one statement, `score-options-differ`, term edits on two TRUE
  leaves of one field counted once, a stop word in `term_add` not re-added, above a Sort and a Limit,
  a policy driving the scan and EXPLAIN showing its pathkey), `max_score` (default policy, elided
  policy, multi-source), `explain_score`, `score_inspect`,
  `score_stop_words` changed by `ALTER INDEX` without REINDEX.
- **SQL oracle** (open-search-bench): variant scores (k1/b overrides, dense elision, stop words,
  `term_add`, `term_replace`) from its own BM25 over the heap's texts, compared within the contract;
  `max_score` against `max()` of the oracle's scores over visible matches.
- **Lead** (`pg/t/033_lead_functions.pl`, new, run with `LEAD_PORT`): on Lead's corpus and the
  `t/030` table pairs, equal output for `tin.highlight` / `bitbm25.highlight` (default tags, both
  placeholders, `a BEFORE b`, stemmed words, wildcards, phrases, `NOT`), `tin.tokenize` /
  `bitbm25.tokenize` (`token` column, every option), `tin.maybe_quote`, `tin.score_inspect` /
  `score_inspect` (with `dense_ratio`), and scores within relative `1e-4` for `tin.full_score(ctid,
  k1, b)` / `score(ctid, k1 =>, b =>)`, `tin.score(ctid)` / `score(ctid, dense_ratio => 0.1)` with
  `score_stop_words`, and `tin.max_score`.

## Interfaces consumed

- From 0a: `Analyzer::for_each_token`, `field_tokens`, `TextValue`, `PositionGaps`, `Query`,
  `Matcher`, `expand`, `Search::stats`/`cursor`/`in_schema`, `CollectionStats`, `Segment::verify`,
  `Segment::verify_deep`, the oracle's `Eval::score` (the formula and order `rescore` follows),
  `highlight::{highlight, snippet}`.
- From QL: `span::intervals`, `span::brute`, QL's escapes and keyword table (for `maybe_quote`),
  `Query::parse_tin_field`, `pg/src/tinql.rs`'s `parse`.
- From Analysis: `highlight::words` and its `STACKED_TOKENS` cap, token byte ranges, the analysis
  options and their resolution in `pg/src/options.rs`.
- From Query shape (part B): `Query::positive_weighted` (additive after foundation revision 5), `Query::pinned_terms`,
  `Query::parse_tin_leaf`, multi-source plans (for `max_score`).
- From 0b: `bind_scores`, `Private`, `is_score_of`, `score_function` (`pg/src/scan/mod.rs`),
  `descriptor.rs`'s `encode` (which `score_stop_words` stays out of), `Inner` (`above`, `last`,
  `slot`, `evaluate_leaf`), `score_bound`, `view::open_view`, the descriptor and metapage readers,
  `verify::verify`, `cache::index_dir`, `am::open_bitbm25_index`, `diag::Diag`, `raise_engine`.

## File ownership (wave 3)

Part A owns: `src/highlight.rs` (QL and Analysis edited it in wave 2; this piece now owns it; Query
shape adds only an arm for `AtLeast`, marking every child as `OR` does, which is the rule this piece
wants and stays),
`src/explain.rs` (new: `explain_query`'s engine half over `expand` and `Search::stats`),
`tests/functions.rs`, and one `mod` line each in `src/lib.rs` and `pg/src/lib.rs` per new module
(trivial merges, as wave 2's pieces added theirs); in `pg/`: `src/sql.rs` (0b's declarations of `verify`,
`cache_bytes` change here; part B replaces `score`'s), `src/functions.rs` (new: highlights,
snippets, `tokenize`, `maybe_quote`, the support function, and in part B `more_like_this`; one `mod`
line in
`src/lib.rs`), `src/inspect.rs` (new: `explain_query`, `index_info`, `explain_error`),
`src/functions_tests.rs` (new), `t/033_lead_functions.pl` (new), `docs/llms.txt`,
`docs/agent-skill/`, the pages of its ids, its rows in `src/diag.rs`; in open-search-bench, a new
`bench/sql_oracle_scores.py` and its workload files.

Part B owns: `src/rescore.rs` (new, one `mod` line); in its own files, the part-B declarations in
`pg/src/sql.rs` (`score`'s new arguments, `max_score`, `explain_score`, `score_inspect`, the bound
forms), the weights in `src/explain.rs` and `pg/src/inspect.rs` (`positive_weighted`'s rule and
pinning), and `more_like_this` in `pg/src/functions.rs`; and edits only these in other pieces' files:
in `src/lib.rs`, the new `Search::without_scoring`; in
`pg/src/scan/mod.rs`, `score_function`'s argument list; in `pg/src/scan/plan.rs`, `bind_scores`,
`is_score_of`, and `Private`'s new `variants` field with its `encode`/`decode` (the hand-written
`bytea` codec); in `pg/src/scan/exec.rs`, the per-row variant
store beside `above`, `max_score` and the `Search` the scan builds when a policy drives it; in
`pg/src/options.rs`, the `score_stop_words` option (parsed, never encoded into the descriptor; 0b
refuses it today, `options.rs`'s list of unsupported TIN options and its check, which part B
removes).

Query shape edits none of part A's files except one arm in `highlight.rs`'s `leaves()` for its new
`Query::AtLeast` (walking the kids as an `OR`), which stays; part B starts from Query shape's merged `plan.rs` and
`exec.rs`, and piece 5 starts after part B merges.

## Left to the builder

How the payload is represented inside `span.rs`'s evaluation; fragment-building details beyond Tantivy's rule;
`highlight_ansi`'s wrapping algorithm; the layout of the `_text` twins; the order of keys in the
`jsonb` outputs; message wording.

## Calls made without the user

1. **Highlights follow Lead and 0a** (every positive part marks, matched or not, inside a matching
   row; spans mark Lead's intervals); fuzzy matches are marked, which ParadeDB doesn't do.
2. **Snippets follow what pg_search does, Tantivy's code**: windows in bytes (ParadeDB's docs say
   characters), overlap-only merges, `1/(1+df)` per mark; standalone calls count marks.
3. **Scoring variants are per-call arguments, not GUCs**: the foundation's table names a GUC as the
   execution-class switch; here the argument is the switch, because it is per statement in TIN and a
   GUC would change the scores of statements that don't ask.
4. **`score_inspect`'s default `dense_ratio` is NULL** (our `score`'s default), not TIN's 0.10.
5. **One scoring policy per relation**, as TIN: `dense_ratio`, `term_add`, `term_replace` equal in
   every `score` call on a relation (only `k1`/`b` vary); term edits apply once per field, where
   Lead's group is an index.
6. **Variants are unpruned except a policy with `dense_ratio` and no term edits**, which drives the
   scan pruned with dense and stop-word terms weighted 0.
7. **`max_score` ignores heap-only quals**: it is the best among the index predicate's visible
   matches (leaves and pushed filters), as Lead computes it over its `==>` matches, so `score /
   max_score` can stay below 1 when a heap-only qual drops the best row.
8. **`more_like_this` returns TINQL** (a boosted list of surface words, Tantivy's boosts), not a
   query object, per text field or jointly over several (its `jsonb` form); non-text columns are
   left to SQL; it lands in part B
   because its text uses Query shape's `^`.
9. **The highlight's statement query comes from a planner support function**, which binds `==>`
   predicates found by the search in "Binding the statement's query" (Lead's identity rule); a
   highlight whose `==>` lies outside the places listed there needs `query =>`.
10. **Inspection functions return `jsonb` and a `_text` twin**, and `explain_query` returns parse
   errors as data rather than raising.
11. **`more_like_this` writes surface words**, so a selected term that no word reproduces through a
    different search analyzer is dropped with a NOTICE (boosts normalized over the written terms),
    and its scores use real `tf` where pg_search's use `tf = 1`; rows match for the same terms.
12. **Span highlights mark Lead's whole intervals** (the gap words of `"a _ b"` included), not only
    the matched words.

## Revision history

The sections below record each round's changes; where a later revision replaced a mechanism (the
witness payload in `span.rs`, replaced by Lead's interval marks in revision 5), the body above is
current.

## Revision 2: what changed and why

Grok round 1 (NOT ALIGNED, 10 blocking): highlights mark every positive part, as Lead's
`collect_highlight_matches` and 0a do; term edits follow Lead's `compile_scoring_terms` once per
field, keep existing weights and skip stop words; one scoring policy per relation and
`max_score(tid)` with TIN's signature, following the policy; `rescore` walks the `Pred` as the
oracle's `Eval::score` does (dis-max included), with the contract's real tolerance; the statement
query's search is specified (identity by `varno`/`varattno` after `strip_implicit_coercions`, `JOIN
.. ON`, outer-join sides, `MERGE`, `ON CONFLICT`, texts kept as an array, NULL `root`); snippets
follow Tantivy's code (byte windows, overlap-only merges); `more_like_this` gets Tantivy's boosts and
moves to part B; part B's edits named in full (`score_function` in `scan/mod.rs`; `score_stop_words`
kept out of the descriptor, so `check_built_with` needs no change) and justified against the
foundation's wave rule; volatility and parallel markers for every function; SQLSTATEs `42601` and
`42702`. Minors: `dense_ratio`'s domain, HINT suffix, `snippets` defaults, jsonb paths capped in
`index_info`, `field-ambiguous` for every function, `maybe_quote('')`, more workloads, the NOTICE flag
at nesting level 0, `span::witnesses` built on `span::intervals`.

## Revision 3: what changed and why

Grok round 2 (NOT ALIGNED, 4 blocking): `span::witnesses` carries a payload through QL's per-node
evaluation (generic, so `span::eval` is unchanged) instead of reading `(start, end)` pairs, with the
relation rules written out; the support function finds the index from the catalog as Lead does
(`RelationGetIndexList`, expressions renumbered to varno 1), since `RelOptInfo` doesn't exist during
simplification; the term-edit pseudo-leaf counts only fields whose TRUE leaf the score takes, and
the bit-exact oracle test excludes term edits; ownership lists `mod` lines, part B's own files
(`sql.rs`, `explain.rs`, `inspect.rs`, `functions.rs`) and the `AtLeast` arm's owner (part B).
Minors: `more_like_this` word length in bytes on the analyzed term; `k1` up to 10000 in `rescore`;
the support function's markers; options equal to the field's read the scan; `max_score` over the
candidate predicate with pushed filters; `Private`'s codec; non-constant options refused; highlight
functions `STABLE` so their NOTICE fires at execution.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 5 blocking): `span.rs` is this piece's in wave 3 (the payload refactor
and `span::witnesses`), with payload rules for the disjoint form, `AllAt` and `*`, and a brute
reference of its own; Query shape's `AtLeast` arm (every child marks) is the rule and stays; term
edits never count twice (leaves keep the terms they score, the pseudo-leaf scores only the added or
replacing ones) and are refused beside a `DisMax`; the statement-query search covers jsonb
sub-fields (0b's path rule), Lead's normalization, CTEs through `cteList`, `SubLink`s, and outer
joins as Lead keeps them (a `FULL JOIN`'s on neither side), with Lead's partial-index test; a `k1`/`b`
reads the scan only when it equals every scored field's, decided at binding. Minors: the support
function's markers, the oracle test's overrides through field params, 0b's refusal of
`score_stop_words` removed, `score-option-not-constant` as 42601, `read_bytes` as Analysis's prefix,
pseudo-leaves listed in `explain_score`.

## Revision 5: what changed and why

Codex round 4 (NOT ALIGNED, 8 blocking): an explicit `query` on an index field is bound to the
field's analysis too; a document is identified by its row source (range-table entry and level),
references follow subquery and CTE outputs, and a right side is used only when it can be evaluated at
the call's level; span marks are Lead's `collect_span_marks` (whole participating intervals, witness
queries for relations, built from `span::intervals`, so `src/span.rs` isn't edited); `rescore` takes
statistics for the edit terms from a statistics-only search; `more_like_this` gets a several-field
form with joint selection, a NOTICE for terms it can't write, and its `tf` difference from pg_search
stated (calls 11 and 12); snippets are Tantivy's fragments exactly. Minors: `tokenize`'s one marker,
`max_score`'s cursor reordered by score, a catalog-time jsonb path parser, `score-option-conflict`'s
`DisMax` case.

## Revision 6: what changed and why

Grok round 5 (NOT ALIGNED, 4 blocking; the round cap): semi-join quals (pulled-up `EXISTS` and
`IN`) and `HAVING` are searched, and a document's identity stays its own range-table entry (a
subquery or CTE is entered only through it, so two aliases of one CTE stay apart; `USING` columns
expanded); relation witness queries put the other side first (`a BEFORE b` marks `b` under `After(b,
participating)`); `AllAt` is a marking point; `more_like_this` drops unwritable selected terms
without replacing them and normalizes boosts over the written ones. Minors: Lead's partial-index
predicate direction and constant folding, stacked positions' byte ranges.
