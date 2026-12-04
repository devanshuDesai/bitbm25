# Piece 4: Functions (highlights, snippets, tokenize, scoring controls, inspection)

Date: 2026-12-04. Revision 1. Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation"), the wave-2 specs `2026-12-03-query-language-design.md` ("QL"),
`2026-12-03-analysis-design.md` ("Analysis") and `2026-12-03-covering-design.md`, and on its wave-3
sibling `2026-12-04-query-shape-design.md` ("Query shape"). Names come from the built branches where
they exist: `found-engine-0a` (0a), `found-ext-0b` (0b, plan
`docs/superpowers/plans/2026-12-03-foundation-extension.md`), `piece-query-language`,
`piece-analysis`. Wave 3, beside Query shape, in two parts: **part A** runs in parallel with Query
shape; **part B** (scoring controls bound to a scan) starts after Query shape merges and merges
before piece 5 (Execution and scale) starts, because it edits two named functions of files Query
shape owns.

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

- **Which text is marked.** Exactly the words that produced the match ([ps-hl]: "For `a BEFORE
  b`, only the `b` occurrences that satisfy the relation are wrapped"), following Lead's
  `collect_highlight_matches`: a term marks its occurrences; a pattern, fuzzy term or range marks the
  occurrences of the terms it expanded to (TIN marks `email*`); `AND`, `ALL OF` and `AtLeast` mark
  what their matching children mark, `OR` and lists only their matching children; `NOT` and the
  excluded side of a negated relation mark nothing; a span marks its **witnesses**, the slot
  occurrences of every chain that makes one of its minimal intervals (QL's table: the chain
  Boldi-Vigna's AND< reports for `Ordered`, the chosen intervals for `Unordered`, the interval of
  the kept side and the witnessing intervals of the other side for `ENCLOSES`, `ENCLOSED BY`,
  `OVERLAPPING`, `BEFORE`, `AFTER`, only the kept side for their negations, the inner witnesses for
  `WITHIN`, gap filters and positional filters). A row that doesn't match gets no marks. Marks are
  ranges of the document's bytes from the analyzer's tokens (0a's `for_each_token`), so a stemmed
  match wraps the whole original word (TIN's `runs` highlights `running`).
- **Which query.** `query` when given. When NULL, the statement's `==>` predicates on the same
  expression (see "Binding the statement's query"). Standalone, with no such predicate and no
  `query`, it raises `highlight-no-query`.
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
- `highlight_ansi` wraps marks in `ESC[1m`/`ESC[22m` (bold on, off) and, with `wrap_to > 0`,
  rewraps the text at whitespace to that many characters (Unicode scalar values) before marking;
  marks never split.

**Truncation.** Analysis caps a stacking analyzer's highlight input to a prefix yielding at most
`2^20` tokens (`STACKED_TOKENS` in `highlight::words` on `piece-analysis`) and marks nothing past it.
The engine now says so: `highlight::highlights(..) -> Highlights { marks: Vec<Mark>, truncated:
bool, read_bytes: usize }` (`Mark { range: Range<usize>, parts: Vec<u16> }`). At SQL level:

- `bitbm25.highlight_info(document text, query text DEFAULT NULL, <analysis options>) RETURNS
  jsonb` returns `{"marks": [[start, end, ["part", ..]], ..], "parts": [..], "truncated": bool,
  "read_bytes": n, "document_bytes": n}` (byte offsets into the document, half-open);
- every text-returning highlight and snippet function, when a call truncated, raises one NOTICE per
  statement (a per-backend flag cleared at `ExecutorEnd`), id `highlight-truncated`: DETAIL "only
  the first <read_bytes> of <document_bytes> bytes of a document were highlighted (the field's
  analyzer stacks tokens)", HINT "use `bitbm25.highlight_info` to see where; highlight an
  expression column with a non-stacking analysis, e.g. `bitbm25.alias(body, 'plain')`".

### Snippets (ParadeDB)

```sql
bitbm25.snippet(document text, start_tag text DEFAULT '<b>', end_tag text DEFAULT '</b>',
                max_num_chars int DEFAULT 150, "limit" int DEFAULT NULL, "offset" int DEFAULT NULL,
                query text DEFAULT NULL) RETURNS text
bitbm25.snippets(document text, start_tag, end_tag, max_num_chars int DEFAULT 150,
                 "limit" int DEFAULT 5, "offset" int DEFAULT 0, sort_by text DEFAULT 'score',
                 query text DEFAULT NULL) RETURNS text[]
bitbm25.snippet_positions(document text, "limit" int DEFAULT NULL, "offset" int DEFAULT NULL,
                          query text DEFAULT NULL) RETURNS int[][]
```

ParadeDB's names and defaults ([pdb-sqlfn]); the query and analysis rules are `highlight`'s.

- **Fragments** follow Tantivy's `FragmentAccumulator`: a fragment runs from the start of one
  token to the end of another and spans at most `max_num_chars` characters (not bytes); a
  fragment's score is the sum over its marks of `1 / (1 + df)`, `df` the marked term's document
  frequency in the bound field (Tantivy's `terms_text` weight), or 1 per mark when the call is
  standalone. `snippet` returns the best fragment (ties: the earliest), with the marks it holds
  tagged; text that fits whole is returned whole; a document with no mark returns `''` (0a's
  `snippet`). `snippets` returns non-overlapping fragments, best first (`sort_by => 'score'`) or in
  document order (`'position'`), then `"offset"` and `"limit"`. `snippet_positions` returns the
  marks' byte ranges `{start, end}` (half-open, as ParadeDB's example `{{14,19}}`), in document
  order, after `"offset"` and `"limit"`.
- ParadeDB does not highlight fuzzy matches ([pdb-hl]); this piece does (TIN's rule above), a
  superset.

### Binding the statement's query

A highlight or snippet call with `query` NULL finds its query through a planner support function
(`SUPPORT bitbm25_highlight_support`, `SupportRequestSimplify`, as Lead's `tin_text_support`
does for `==>`): during planning, when `document` is an expression of one relation, the function
reads `root->parse`'s `WHERE` quals and collects every `==>` whose left side is `equal()` to
`document` after `RelabelType`s are stripped, and that does not sit under a `NOT` (Lead: search
expressions under a `NOT` "contribute neither scoring terms nor highlight marks"). When `document`
is a Var of a subquery or CTE range-table entry, it follows the Var into that query's target list
and searches that query's quals the same way (a highlight over a subquery's output finds the `==>`
inside it); when nothing is found it tries the enclosing levels through `root->parent_root`, with
outer Vars (`varlevelsup`) matched against their own level. It rewrites the call in place,
setting `query` to their right sides joined as `(q1) OR (q2)` (a text concatenation expression, so
Params and stable expressions stay evaluated by Postgres) and appending the index and field as two
internal arguments (`bitbm25.highlight_bound(document, .., query, index oid, field int2)`), so the
call's analysis is the field's. DML `RETURNING` is covered because its target list is planned with
the same `root` ([ps-hl] lists `RETURNING`, `MERGE`, `ON CONFLICT`); a call with no such predicate is
left alone and raises `highlight-no-query` when run. The index is the one 0b's index choice would
pick for that leaf (the same eligibility and `retired` rules); `index-settings-conflict` applies as
there. This needs no edit to `pg/src/scan/plan.rs`.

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
  required when the index has several text fields (`tokenize-field-ambiguous`, whose HINT lists
  them). With no index, TIN's named options and defaults (`tokenizer`, `case_folding`,
  `accent_folding`, `long_tokens`, `max_token_bytes`, `graphemes`, `position_gaps`, `stemmer`
  unset) plus Analysis's options, resolved by 0b's and Analysis's text-field option resolution in
  `pg/src/options.rs`; options beside `index` raise `tokenize-options-with-index`. TIN returns
  `setof text`; the first column here is the token, so `SELECT token FROM bitbm25.tokenize(..)`
  gives TIN's output.
- `maybe_quote` returns `term` unchanged when QL's parser reads it as one plain term with the same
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
  `N_f` and `avglen_f` (`Search::stats`); each term's weight by Query shape's additive rule and
  whether it is pinned (part B; part A reports weights as `positive_weighted` returns them). A query
  that fails to parse returns `{"error": {"id", "span", "message", "hint"}}` instead of raising, so an
  agent can call it on any text.
- **`bitbm25.index_info(index)`**: the options as stored and as built (0b's descriptor and
  metapage: per field its analyzers, k1, b, positions, gaps; per column its kind, type, typmod,
  collation; the order field; discovered jsonb paths), the extension version that built it,
  `retired`, the generation, segments (count; per segment rows, excluded rows, bytes and schema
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

### More like this (ParadeDB)

```sql
bitbm25.more_like_this(index regclass, document text, field text DEFAULT NULL,
                       path text[] DEFAULT NULL, min_term_frequency int DEFAULT 1,
                       min_doc_frequency int DEFAULT 1, max_doc_frequency int DEFAULT NULL,
                       max_query_terms int DEFAULT 25, min_word_length int DEFAULT 0,
                       max_word_length int DEFAULT NULL, stopwords text[] DEFAULT NULL) RETURNS text
```

It returns TINQL, so the search is an ordinary `==>`, as TINQL is the only query language:

```sql
SELECT id FROM items
WHERE description ==> bitbm25.more_like_this('items_idx', (SELECT description FROM items WHERE id = 3))
ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

- Terms: the document is analyzed with the field's index analyzer; each distinct term is kept if its
  frequency in the document is at least `min_term_frequency`, its `df` in the index (`Search::stats`)
  is between `min_doc_frequency` and `max_doc_frequency` and above 0, its source word's length in
  characters is within the word-length bounds, and neither the term nor its source word is in
  `stopwords`; each is scored `tf × idf`, `idf` BM25's (Tantivy's `idf` in `bm25.rs`, which its
  `MoreLikeThis` uses); the best `max_query_terms` (ties: the term's bytes ascending) are kept.
  ParadeDB's defaults ([pdb-mlt]: no frequency or length exclusions, 25 terms).
- Text: a list `[w1 w2 ..]` (any of, ParadeDB's matching rule "at least one term"), each `w` the
  first source word in the document that produced the term, quoted with `maybe_quote`, kept only if
  the search analyzer turns it back into exactly that one term (checked; a word that doesn't, as
  under n-grams, is replaced by the next candidate). So the `==>` matches the rows holding any kept
  term and scores them by BM25. No terms: `''`, which matches nothing.
- ParadeDB's form by key (`pdb.more_like_this(3)`) and its JSON document map to a subquery and to one
  call per field joined by `OR` (documented). It is `STABLE` (it reads the index's statistics), so
  the planner evaluates it once per execution as a stable right side (0b).

### Docs for agents

`pg/docs/llms.txt` indexes every docs page (README sections, one line per error page, one per
function) as ParadeDB's `llms.txt` does; `pg/docs/agent-skill/SKILL.md` teaches TINQL (with the
tsquery table), the switches, the error catalog and the inspection functions, with "when results
look wrong, run `explain_query`; when a query is slow, run `EXPLAIN (ANALYZE)` and `index_info`".
A regression test checks every function in the extension has a docs page and every page is listed.

## Part B (after Query shape merges)

### Scoring controls (TIN)

`bitbm25.score` gains TIN's named arguments ([ps-scoring]), replacing 0b's one-argument
declaration in `pg/src/sql.rs`:

```sql
bitbm25.score(tid, dense_ratio real DEFAULT NULL, k1 real DEFAULT NULL, b real DEFAULT NULL,
              term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL) RETURNS real
bitbm25.max_score(tid, ...the same arguments...) RETURNS real
bitbm25.explain_score(tid) RETURNS jsonb
bitbm25.score_inspect(index regclass, query text, dense_ratio real DEFAULT NULL,
                      term_add text[] DEFAULT NULL, term_replace text[] DEFAULT NULL,
                      field text DEFAULT NULL, path text[] DEFAULT NULL)
  RETURNS TABLE (term text, weight real)
```

With every option NULL, `score` is today's: the scan's pruned score, `tin.full_score`'s rule. A
non-NULL option makes a **variant**; TIN's arguments and meaning:

- `dense_ratio`: a term is dense when its `df_f ≥ dense_ratio × N_f` in its field (statistics over
  every part, as the score uses), and a dense term contributes nothing unless pinned (Query shape's
  `Query::pinned_terms`: an explicit `^`, "`^1.0` counts") or added by `term_add`; with
  `dense_ratio` given, the index's `score_stop_words` also apply (below). `dense_ratio > 1` disables
  elision but keeps stop words, as TIN's does. `bitbm25.score(ctid, dense_ratio => 0.1)` is TIN's
  default `tin.score`. A row with no scored term scores exactly 0.
- `k1`, `b`: the BM25 parameters for this call (TIN's domains: `k1 ∈ [0, 10000]`, `b ∈ [0, 1]`,
  else `score-option-out-of-range`), applied to every field the call scores; NULL inherits the
  field's.
- `term_add`: terms added to each TRUE leaf's scored set, analyzed with that leaf's field's index
  analyzer (Lead's `TermSetEdit::analyzed_with`), pinned, weight 1 (added to a term already
  present). `term_replace`: the scored set becomes these terms, pinned, weight 1. Both are TIN's;
  together they raise `score-option-conflict`. Matching is unchanged by either.
- Options must be constants or parameters (TIN: "statement-constant"), evaluated once per
  execution; different calls in one statement may differ (TIN: "`k1` and `b` may differ between
  `tin.score` calls").

**How variants run.** `bind_scores` (0b, `pg/src/scan/plan.rs`) binds a variant call to its scan as
it binds `score`, to `bitbm25.score_variant_bound(tid, K, V)`, `V` indexing a new
`Private.variants: Vec<Variant>` (each option a `custom_exprs` index). The scan computes each
variant for every row it returns and stores it by TID beside the score (0b's `above` map), so a
call above a Sort or Limit reads it as `score_bound` reads scores. A variant is computed by
`src/rescore.rs` (new): for each leaf TRUE on the row (the scan's leaf values), the row's text in
that field (the indexed expression on the returned slot, analyzed by `field_tokens` with the field's
index analyzer, giving `tf` and the length), the index's `CollectionStats` taken once at scan start
(`Search::stats`), the leaf's weights (`positive_weighted`, then elision, stop words, `term_add`,
`term_replace`), and the variant's k1 and b. Each contribution is `w·idf·tf·(k1+1)/(tf +
k1·(1 − b + b·len/avglen))`, added depth-first to one `f64` accumulator, rounded once to `f32`:
0a's oracle formula and order (`oracle::Searcher::score`). A constant leaf contributes its constant.
Variants are unpruned: ordering by one sorts above the scan, so its cost grows with the matches
(execution class, reported).

**One variant can drive the scan.** When the statement orders by `score_variant_bound(ctid, K, V)`
(the pathkey test `is_score_of` in `plan.rs` accepts it), and `V` has only `dense_ratio` (and so stop
words) with the fields' own k1 and b and neither `term_add` nor `term_replace`, the scan's `Search`
is built with those terms' weights set to 0, by a new `Search::without_scoring(self, drop:
impl Fn(u16, &str) -> bool) -> Search` (`src/lib.rs`): matching is unchanged and every bound is
recomputed with the dropped terms at 0, so pruning stays exact and gets the speed TIN's elision is
for. The default `score` in the same statement is then computed by `rescore` with no options.
Pruned equals unpruned: the variant's order is the engine's order over the same weights.

**`max_score`** ([ps-scoring]): the highest score of the call's kind (default or variant) among rows
the snapshot sees where the scan's candidate predicate is TRUE (Lead takes it over the documents its
`==>` searches match, not other quals). It is computed once per execution, on first call: for the
default score, by a best-first `cursor()` over a clone of the scan's `Search` (the same parts and
predicate), fetching each row under the snapshot until the first visible one, whose score it is
(usually one fetch); for a variant, or in a multi-source plan (Query shape), by scoring every
candidate. NULL when there is no candidate.

**`explain_score`** ([pdb-score] `pdb.explain_score`): bound like `score`; returns, for the row,
`{"value": <the scan's score>, "leaves": [{"field", "query", "weighting", "truth", "terms": [{"term",
"weight", "tf", "length", "avglen", "n", "df", "idf", "k1", "b", "contribution"}], "sum"}]}`, the
same numbers `rescore` uses (so its `sum` may differ from `value` in the last bits; it says
`"arithmetic": "f64 reference"`). Keys are documented and may grow, as ParadeDB says of its own.

**`score_inspect`** ([ps-scoring] `tin.score_inspect`): the terms a `score` call with these options
would score for `query` on that field and their weights (Query shape's additive rule; minus stop
words and dense terms when `dense_ratio` is given; plus pinned and added terms), without scanning,
in term order. TIN's default `dense_ratio` is 0.10 because TIN's `tin.score` elides by default; here
it is NULL, matching `bitbm25.score`'s default (call 4).

**`score_stop_words`** ([ps-indexes]): an index-level option (`WITH (score_stop_words = 'the,a')`),
comma-separated stored terms, never analyzed, left out of a variant's sum when `dense_ratio` is given
(TIN applies them in `tin.score`, not `tin.full_score`). Matching, counting and phrases are
unaffected. It is read at query time, so `ALTER INDEX .. SET (score_stop_words = ..)` takes effect on
the next statement without a rebuild; 0b's `check_built_with` (`plan.rs`) skips it as it skips
`retired`, and it is outside the schema fingerprint.

## Storage and format

None. `score_stop_words` is a catalog option read at query time, not stored in index pages.

## Feature class and switches

- Highlights, snippets, `tokenize`, `maybe_quote`, inspection, `more_like_this`, `max_score`,
  `explain_score`, `score_inspect`: **query-only** (no cost unless called; the highlight support
  function runs only on calls to highlight functions).
- Variants (`dense_ratio`, `k1`, `b`, `term_add`, `term_replace`): **execution class**. The switch
  is the argument itself, per call (TIN's surface), rather than a GUC: a variant costs nothing unless
  written, and a GUC would change scores of statements that don't ask (call 3). Unpruned variants
  cost an analysis per returned row and a Sort; a `dense_ratio` variant that drives the scan is
  pruned.
- `score_stop_words`: an index option with no stored bytes and no cost unless a variant uses it.

## Exactness

- Highlights: the marks are a function of the row's text, the field's analysis and the query, and
  equal a brute reference (`highlight::brute`, behind `oracle` and `cfg(test)`, which enumerates
  each node's witnesses from QL's `span::brute` and the boolean rules above); a row that the scan
  returns always has its match marked, because the highlight evaluates the query with the same
  `Matcher` the recheck uses.
- Variants: `rescore` equals the oracle's arithmetic bit for bit (same formula, same accumulation
  order, tested on random leaves and options); a `dense_ratio` variant that drives the scan is
  pruned equal to unpruned (0a's rule) and equal to `rescore` within the score contract's tolerance
  (`max(1e-5·|s|, GAMMA·Σ|contributions|)`, 0a's `check_ranking_mass`).
- `max_score` equals the maximum of the same score over the candidate rows visible to the snapshot.
- `explain_query` and `score_inspect` report what the scan does: they parse with the same search
  analyzer, expand with the same `expand`, weigh with the same functions.

## Errors

Ids with a page each in `pg/docs/errors/<id>.md`:

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `highlight-no-query` | 42P10 | a highlight or snippet call with no `query` and no `==>` on the same expression | pass `query => '<tinql>'`, or call it on the column the `==>` searches |
| `highlight-options-conflict` | 22023 | analysis options on a bound call differ from the field's | drop the options; the field's analysis applies |
| `highlight-truncated` | (NOTICE) | a stacking analyzer's input was cut | see "Truncation" |
| `tokenize-field-ambiguous` | 42P10 | `index` with several text fields and no `field` | DETAIL lists the fields; pass `field => '<name>'` |
| `tokenize-options-with-index` | 22023 | analysis options beside `index` | drop the options or the index |
| `score-option-out-of-range` | 22023 | `k1`, `b` or `dense_ratio` outside its domain | DETAIL: the domain |
| `score-option-conflict` | 22023 | `term_add` with `term_replace` | keep one |
| `snippet-option-invalid` | 22023 | `max_num_chars < 1`, negative `limit`/`offset`, `sort_by` not `score` or `position` | DETAIL: the valid values |
| `mlt-option-invalid` | 22023 | a negative count or `min_doc_frequency > max_doc_frequency` | DETAIL: the values |

`score-unbound` (0b) covers `max_score`, variants and `explain_score` outside a scan.

## Speed risks and gate workloads

Risks: none on default paths (every function is called explicitly; part B's `bind_scores` change
adds one comparison per bound call at planning, and the scan computes variants only when a plan has
some). Per-piece gate: the foundation's workloads on the instruction-count instrument, each within
0.5% of `main` at the branch point; the wave's wall-clock container gate is piece 5's. Added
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

## Tests

- `tests/functions.rs` (engine): highlight marks against `highlight::brute` on random TINQL over
  random rows (both gap modes, arrays, stacked tokens); `$QUERY_PART` rendering; truncation flags
  past `2^20` stacked tokens; fragments and their scores against a direct implementation of
  Tantivy's rule; `rescore` against the oracle bit for bit with and without options; `without_scoring`
  pruned equal to exhaustive and equal to `rescore` within the contract.
- `pg/src/functions_tests.rs` (new): every function's SQL surface; bound and standalone highlights
  (subquery, CTE, `RETURNING`, `NOT` excluded, several `==>` on one column, `text[]`, jsonb
  sub-field, `bitbm25.alias` field); `highlight-no-query`; snippets' `limit`, `offset`, `sort_by`;
  `explain_query` on every node kind and on a syntax error; `index_info` against `test_*` counters;
  `verify(deep => false)`; `explain_error` for every id in the catalog; `more_like_this` returning
  text that re-parses to the chosen terms; variants (each option, NULL options, two variants and the
  default in one statement, above a Sort and a Limit, a variant driving the scan and EXPLAIN showing
  its pathkey), `max_score` (default, variant, multi-source), `explain_score`, `score_inspect`,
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
  `Segment::verify_deep`, `oracle::Searcher::score` (the formula and order `rescore` follows),
  `highlight::{highlight, snippet}`.
- From QL: `span::intervals`, `span::brute`, QL's escapes and keyword table (for `maybe_quote`),
  `Query::parse_tin_field`, `pg/src/tinql.rs`'s `parse`.
- From Analysis: `highlight::words` and its `STACKED_TOKENS` cap, token byte ranges, the analysis
  options and their resolution in `pg/src/options.rs`.
- From Query shape (part B): `Query::positive_weighted` (additive), `Query::pinned_terms`,
  `Query::parse_tin_leaf`, multi-source plans (for `max_score`).
- From 0b: `bind_scores`, `Private`, `is_score_of`, `check_built_with`, `Inner` (`above`, `last`,
  `slot`, `evaluate_leaf`), `score_bound`, `view::open_view`, the descriptor and metapage readers,
  `verify::verify`, `cache::index_dir`, `am::open_bitbm25_index`, `diag::Diag`, `raise_engine`.

## File ownership (wave 3)

Part A owns: `src/highlight.rs` (QL and Analysis edited it in wave 2; this piece now owns it; Query
shape adds only a compile arm for `AtLeast`), `src/span.rs`'s new `span::witnesses` function only,
`src/explain.rs` (new: `explain_query`'s engine half over `expand` and `Search::stats`, one `mod`
line in `src/lib.rs`), `tests/functions.rs`; in `pg/`: `src/sql.rs` (0b's declarations of `verify`,
`cache_bytes`, `score` move or change here), `src/functions.rs` (new: highlights, snippets,
`tokenize`, `maybe_quote`, `more_like_this`, the support function; one `mod` line in
`src/lib.rs`), `src/inspect.rs` (new: `explain_query`, `index_info`, `explain_error`),
`src/functions_tests.rs` (new), `t/033_lead_functions.pl` (new), `docs/llms.txt`,
`docs/agent-skill/`, the pages of its ids, its rows in `src/diag.rs`; in open-search-bench, a new
`bench/sql_oracle_scores.py` and its workload files.

Part B owns: `src/rescore.rs` (new, one `mod` line), and edits only these in other pieces' files:
in `src/lib.rs`, the new `Search::without_scoring`; in `pg/src/scan/plan.rs`, `bind_scores`,
`is_score_of`, `check_built_with` and `Private`'s new `variants` field; in `pg/src/scan/exec.rs`,
the per-row variant store beside `above`, `max_score` and the `Search` the scan builds when a
variant drives it; in `pg/src/options.rs`, the `score_stop_words` option.

Query shape edits none of part A's files; part B starts from Query shape's merged `plan.rs` and
`exec.rs`, and piece 5 starts after part B merges.

## Left to the builder

The witness extraction inside `span::witnesses`; fragment-building details beyond Tantivy's rule;
`highlight_ansi`'s wrapping algorithm; the layout of the `_text` twins; the order of keys in the
`jsonb` outputs; how the support function walks enclosing query levels; message wording.

## Calls made without the user

1. **Highlights mark only children that matched** (Lead's `collect_highlight_matches`), where 0a's
   `highlight` marks every positive term of an `OR` part; and fuzzy matches are marked, which
   ParadeDB doesn't do.
2. **Snippet fragments are scored as Tantivy scores them** (`1/(1+df)` per mark), so ParadeDB users
   see the same best fragment; standalone calls count marks.
3. **Scoring variants are per-call arguments, not GUCs**: the foundation's table names a GUC as the
   execution-class switch; here the argument is the switch, because it is per statement in TIN and a
   GUC would change the scores of statements that don't ask.
4. **`score_inspect`'s default `dense_ratio` is NULL** (our `score`'s default), not TIN's 0.10.
5. **Variants are unpruned except a `dense_ratio`-only variant that orders the scan**, which runs
   pruned with dense terms weighted 0.
6. **`max_score` ignores heap-only quals**: it is the best among the index predicate's visible
   matches, as Lead computes it, so `score / max_score` can stay below 1 when a residual drops the
   best row.
7. **`more_like_this` returns TINQL** (a list of surface words), not a query object, and works per
   text field; non-text columns are left to SQL.
8. **The highlight's statement query comes from a planner support function**, which binds `==>`
   predicates at the same or an enclosing query level by equal expressions; a highlight in a query
   level that cannot see the `==>` needs `query =>`.
9. **Inspection functions return `jsonb` and a `_text` twin**, and `explain_query` returns parse
   errors as data rather than raising.
