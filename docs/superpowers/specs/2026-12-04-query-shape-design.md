# Piece 3: Query shape (boosts, AT LEAST, several indexes, arrays, joins)

Date: 2026-12-04. Revision 1. Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation" below) and the wave-2 specs `2026-12-03-query-language-design.md` (revision 8, "QL"),
`2026-12-03-analysis-design.md` and `2026-12-03-covering-design.md`, whose names it uses. Where the
built branches differ from their specs, the code wins for names: `found-engine-0a` (0a, head
`7b39232`), `found-ext-0b` (0b; its plan `docs/superpowers/plans/2026-12-03-foundation-extension.md`
and rulings R1-R7), `piece-query-language` (QL's code and plan
`docs/superpowers/plans/2026-12-04-query-language.md`), `piece-analysis`. Wave 3, built beside
piece 4 (Functions); piece 5 (Execution and scale) follows it.

Sources. TIN: [ps-tinql] `planetscale.com/docs/postgres/search/tinql`, [ps-operator]
`.../search/reference/operator`, [ps-shapes] `.../search/reference/sql-shapes`, [ps-settings]
`.../search/reference/settings`, [ps-ops] `.../search/operations`, [ps-scoring]
`.../search/scoring`. Lead (TIN's open AGPL stand-in, behavioural reference only, no code copied):
its book [lead-book] `tinql/docs/src/{boost,alternatives}.md`; its scoring walk
`postgres/src/score.rs` (`collect_score_terms`) and `postgres/src/bm25.rs`
(`compile_scoring_terms`); its lowering `tinql/src/runtime/lower.rs` (`resolve_threshold`) and
`span_expr.rs` (`at_least_query`). ParadeDB: [pdb-relevance] `reference/full-text/relevance-tuning`
(`pdb.boost`, `pdb.const`), [pdb-src-builders] `pg_search/src/api/builder_fns/paradedb.rs`
(`boolean(.., minimum_should_match)`, `disjunction_max`), [pdb-multi]
`reference/tokenizers/multiple-per-field` (`alias`), [pdb-config] `reference/configuration`. Local
copies for reviewers: `.reviews/ref/{ps,pdb,lead,tinql-book}`.

## Intent

After wave 2, `==>` speaks all of TINQL but `^N` and `AT LEAST`, and a table's `==>` predicates
must all be answered by one bitbm25 index. TIN's documented SQL shapes ([ps-shapes]) put one TIN
index on each column and combine `title ==> .. AND/OR body ==> ..`, mix `==>` with btree lookups
under `OR`, take the query text from another table, and use `==> ANY (ARRAY[..])`. ParadeDB adds
per-query boosts (negative too), constant scores and, in its source, minimum-should-match and
disjunction-max. This piece closes every one of those gaps, so that every TIN query text and every
TIN SQL shape works here with TIN's rows, and every ParadeDB relevance control has a form.

## Goals

1. TINQL is complete: `^N` and `AT LEAST n OF` / `AT LEAST n% OF` parse and match as in TIN and
   Lead; with QL, every TIN query text is accepted with TIN's rows or refused where TIN refuses it.
2. Every shape on [ps-shapes] and [ps-operator] runs: several `==>` on separate indexes of one
   table under `AND`/`OR`; `==>` beside other Postgres indexes under `AND` and `OR`; query text
   from another relation (joins and `LATERAL`); `==> ANY (..)`; a score per side of a join.
3. ParadeDB's relevance controls have a form: boosts including negative, constant scores,
   disjunction-max with a tie-breaker, minimum-should-match, and several analyses of one column.
4. Exact: pruned equals unpruned bit for bit inside every plan this piece adds; scores follow the
   foundation's leaf rule; leaf values seen by Postgres's recheck are SQL's three-valued values.
5. No cost on queries that don't use these features; single-index plans unchanged.
6. Every refusal carries a stable id, the byte span when it is in query text, and the fix.

## Non-goals

- Highlighting, `max_score`, query-time k1/b, elision, score explanation (piece 4).
- Parallel scans, partitions, top-k pushed below joins, read streams (piece 5). Joins here are
  Postgres's nested loops over this piece's parameterized scans.
- ParadeDB's builder functions and query-string syntax (foundation anti-goal: one language). Each
  of its relevance controls gets a TINQL form or one plain SQL marker function, listed at the end.
- Matching TIN's scores bit for bit (foundation non-goal); rows match TIN and Lead.

## Anti-goals

- A second meaning for valid TIN text. New syntax uses only text TIN rejects (`^-2`, `^=1`).
- A single-index query that plans or runs differently from today because this piece exists.
- A multi-index or probed plan whose rows or leaf values differ from SQL's evaluation of the
  original `WHERE` clause.

## TINQL additions

Parsing is in `src/tin.rs` (QL's parser; this piece adds two productions), lowering in
`src/tin.rs` and `src/query.rs`.

### Boosts `^N`

Grammar (QL's `primary := base [ "^" number ]`, now accepted). Lexical rules from [lead-book]
boost.md and QL: `^` touches the expression before it (`beer ^2` is `tinql-syntax`) and its number
(`beer^ 2` is `tinql-syntax`); `number` is digits with an optional `.digits` and an optional
`e[+-]digits`, or (this piece's only extension of TIN's number) a leading `-` (`^-2`). Placement
follows [lead-book] boost.md: terms, phrases, fuzzy terms (`beer~2^3`, fuzzy first), sloppy phrases
(`"big bad"~2^1.5`), lists, parentheses, operands inside phrases and spans (`"craft [beer^2 ale]"`,
`ipa^3 NEAR/5 hoppy`), and split words (`wi-fi^2` boosts the phrase it becomes). Precedence: level
8 of [ps-tinql]'s table, tighter than `WITHIN`, looser than a primary; postfix modifiers compose on
the primary as `apple~2^3`.

- **Range.** The factor is parsed as `f32` (Rust's `str::parse::<f32>`, round to nearest) and must
  be finite with `|N| ≤ 10000`. TIN's range is `[0, 10000]` ([ps-tinql]); a factor above 10000
  (including `^1e5`) is `tinql-boost-out-of-range`, as TIN and Lead refuse it ([lead-book]: "must
  be a finite value of at most 10000"). A negative factor down to `-10000` is accepted: TIN rejects
  `^-2` as a syntax error, so accepting it is a superset (QL's call 4), and it is ParadeDB's
  negative boost ([pdb-relevance], range ±2048). `^0` matches and contributes 0, as in TIN.
- **Lowering.** `x^N` is `Query::Boost(Box<x>, N)` (0a's variant). A boost on an operand inside a
  span or phrase slot wraps that slot's query (`Span::Slot(Query::Boost(..))`); `Span` gets no new
  variant. The slot compiler in `Node::new` (`src/lib.rs`) and the oracle's `expand_in` look
  through `Boost` for positions and expansion. A boost over a whole span, `(A NEAR/0 B)^3`, is
  `Boost(Span(..))` and multiplies every positive operand ([lead-book]). A boost on the excluded
  side of `NOT ENCLOSES`, `NOT ENCLOSED BY`, `NOT OVERLAPPING` or `AND NOT` weighs nothing, since
  that side never scores (QL's "Which terms score").

### Weights: TIN's additive rule

[lead-book] boost.md: "TIN collects scoring terms from the whole query and adds their weights when
a term occurs in multiple branches", and Lead's `collect_score_terms` pushes one entry per scoring
occurrence with the product of the boosts above it, which `compile_scoring_terms` sums per term.
This piece makes that the engine's rule for every leaf:

> A leaf's weight for a distinct positive term `t` is the sum, over the positive scoring
> occurrences of `t` in the leaf's query (QL's scoring list: plain terms and phrase words wherever
> they sit, a fuzzy term's literal, never patterns, ranges, `MATCHES`, `*`, `Unscored` or the
> excluded side of a negation), of the product of the `Boost` factors above that occurrence (1
> with none).

So `"craft beer"^3 OR (craft NEAR/5 beer)` weighs `craft` and `beer` 4 in every row of the leaf
([lead-book]'s example), `"to be or not to be"^2` weighs `to` and `be` 4, and `apple apple` weighs
`apple` 2. The leaf's score stays the foundation's: the sum over its distinct positive terms present
in the row of `w·BM25(t)`, one f64 accumulator rounded once. This replaces 0a's first-occurrence
rule in `Query::positive_weighted` (0a's doc on `Query::Boost`: "A term scores once, with the weight
of its first scoring occurrence"); the oracle scores through the same function, so it follows.
Queries that write each term once score exactly as before. See call 1.

`Query::pinned_terms(&self) -> HashSet<&str>` (new, `src/query.rs`) returns the positive terms with
at least one occurrence under an explicit `Boost` (TIN's `explicitly_boosted`, "`^1.0` counts"):
piece 4's elision keeps them.

### Constant score `^=c`

`(q)^=c` scores the leaf `c` wherever `q` matches, whatever the row holds (ParadeDB's
`'q'::pdb.const(c)`; Lucene's query-parser syntax for a constant-score clause). It is accepted only
as the whole query text (`body ==> '(shoes boots)^=1'`, `body ==> 'shoes^=1'`, `body ==> '*^=0.5'`):
the foundation puts constant scoring on the leaf (`Weighting::Constant`), and ParadeDB's cast also
applies to a whole query string. Anywhere else it is `tinql-constant-not-whole-query`. `c` follows
the boost range. TIN rejects `^=` (not a number), so this is a superset.

API: `Query::parse_tin_leaf(analyzer, gaps, text, &TinqlOptions) -> io::Result<(Query, Weighting)>`
(new, `src/query.rs`); QL's `parse_tin_field` stays and refuses `^=` with
`tinql-constant-not-whole-query` (its callers have no weighting to return). 0b's `to_engine` and QL's
`pg/src/tinql.rs` `parse` switch to `parse_tin_leaf` and put the weighting in `Pred::Leaf`.

### `AT LEAST n OF [..]`, `AT LEAST n% OF [..]`

Grammar (QL's `base`, now accepted): `"AT" "LEAST" N ["%"] "OF" list`, keywords upper case, `%`
touching its number, `list` QL's list grammar (items are full expressions; commas separate items).
Semantics from [lead-book] alternatives.md and Lead's `resolve_threshold`:

- The required count is `n` for `AT LEAST n OF`, and `ceil(p·len/100)` for `AT LEAST p% OF`, with
  `len` the number of list items as written (repeats count, `AT LEAST 2 OF [beer beer wine]`
  matches a row with only `beer`), computed in `u64`. A count above the list's length matches
  nothing (also when the `u64` count exceeds `u32`; Lead truncates it with `as u32`, a difference no
  `t/030` line exercises). `AT LEAST 0 OF [..]` matches every row whose field is not NULL, empty
  text included (Lead's boolean evaluation counts zero matched children as enough).
- Items dropped by QL's rules (a stopword-only word drops out; an item emptied by a separator
  comma is dropped) leave the list before `len` is counted, as Lead lowers the list it parsed.
- **Boolean context** lowers to `Query::AtLeast { min: u32, kids: Vec<Query> }` (new variant,
  `#[non_exhaustive]` kept): TRUE where at least `min` kids match. Every positive term of every
  kid scores where present (the foundation's leaf rule; Lead's `collect_score_terms` walks every
  child of `AtLeast`), weighted by the additive rule. `min = 1` lowers to `Or`, `min = len` to
  `And`, `min = 0` stays `AtLeast` (no `Query::All`, which 0a allows only as a whole leaf).
- **Span context** (an `AT LEAST` operand of a proximity, relation, positional filter or phrase
  slot) lowers as Lead's `at_least_query`: `min = 0` or `min > len` is `Span::Empty`; `min = 1` is
  `Or`; `min = len` is `Unordered`; otherwise `Or` over the `Unordered` of every `min`-combination
  of the kids, in Lead's order. At most 64 combinations, and under a gap filter each `Unordered` is
  bounded by QL's ruling 5 (at most 6 children in its disjoint form); past either limit it is
  `tinql-at-least-too-wide`, which names the count and suggests the boolean form outside the span.

### `src/msm.rs`: the pruned iterator for `AtLeast`

The foundation asks for `AT LEAST` "its own pruned iterator". Inside 0a's general path
(`rank_tree`, `Node::eval`), an `AtLeast` node is evaluated by three functions in `src/msm.rs`:

- `msm::block_may_match(present: &[bool], min: u32) -> bool`: a block is read only when at least
  `min` kids have a plan term occurring in it (0a's per-term block presence, already read for
  candidate blocks); any other block cannot hold a matching row, so skipping it is exact.
- `msm::rows(masks: &[u64], min: u32) -> u64`: the rows of a 64-row word where at least `min` kid
  masks are set, by a bit-sliced counter (`⌈log2(len+1)⌉` adders over the masks, then one compare),
  so the cost per word is `O(len · log len)` word operations, independent of how many rows match.
- `msm::needs_term(kids_need: &[bool], min: u32) -> bool`: `min > ` the number of kids that need no
  term (0a's `Node::needs_term` rule, QL's arm pattern).

Bounds stay the foundation's composed bounds (`Σ max(0, w)·bound(term)` over the leaf's positive
terms per block); `AtLeast` adds no bound rule, so pruning stays exact. `Query::leaf_path` answers
false for `AtLeast`, so such leaves run 0a's general path, never the one-leaf fast shapes.
`Matcher` (the per-row recheck and the oracle's leaf truth) counts matching kids directly.

### Lead's other `^` and `AT LEAST` cases

QL refused every `^` and `AT LEAST` with `tinql-unsupported-construct`; that id no longer fires for
them. `beer^` stays `tinql-syntax`.

## SQL forms

### Several analyses of one column

ParadeDB indexes one column several ways with `alias=` and queries one with
`col::pdb.alias('name')` ([pdb-multi]). Here an index column is already any expression, and
Postgres matches a restriction to an index column by equal expressions (0b's
`match_index_to_operand`). So the form is an identity function used in the index definition and
the query alike, with no planner code of its own:

```sql
CREATE INDEX ON items USING bitbm25 (
  description,                                                        -- default analysis
  (bitbm25.alias(description, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', min_gram = 3, max_gram = 3)
);
SELECT id FROM items WHERE bitbm25.alias(description, 'grams') ==> 'sho';
```

`bitbm25.alias(value anyelement, name text) RETURNS anyelement`: `IMMUTABLE STRICT PARALLEL
SAFE`, returns `value`. Each alias is its own text field (its own analyzer, statistics and
positions); `description ==> ..` never reaches it. Recheck, the matcher scan and piece 4's
highlights evaluate the indexed expression on the row, which is the column's value. This closes the
Analysis spec's deferral (its call 7).

### `==> ANY (..)`

[ps-operator]: "The right-hand side may also be an array via `==> ANY (…)`, which matches if any
element matches." A `ScalarArrayOpExpr` with `useOr` over either `==>` operator is one leaf (0b's
`LeafEntry`, now with `array: bool`): its query is `Or` of the parsed elements. Scoring follows TIN's
group: Lead binds every search on one index to one scoring group, so `ANY (ARRAY['apple', 'apple
pie'])` weighs `apple` 2 by the additive rule wherever the leaf is TRUE. Three-valued as SQL's
`= ANY`:

- a NULL array makes the leaf UNKNOWN on every row (0b's `unknown` leaves); a NULL field makes it
  UNKNOWN on that row (the foundation's leaf rule), when the array is not empty;
- a NULL element is dropped from the engine's query, and then every FALSE becomes UNKNOWN (no
  element was TRUE and one was NULL). The host applies this in `Inner::store` (0b) and in
  `candidate()`: such a leaf is never FALSE, so `Not(leaf)` is `False` in the candidate tree;
- an empty array is FALSE on every row, NULL fields included (SQL never calls the operator). A
  constant empty array is folded at planning (the atom is `FALSE`). One that arrives through a
  parameter makes the leaf FALSE everywhere; where a `NOT` above it would then admit rows the index
  does not hold (a text-only index skips rows whose text fields are all NULL), the scan raises
  `query-empty-array-negated`, whose HINT adds `cardinality($n) > 0 AND` to the statement.

`ALL (..)` is not a TIN form and stays a residual atom (its `==>` calls are `in_tree = false`
leaves, evaluated by `Matcher`). The array is evaluated once per execution like any query text (a
Const, a Param, or a stable expression); its element count is limited only by `query-too-many-terms`
and `query-too-many-patterns` after expansion.

### Disjunction-max

ParadeDB's `disjunction_max(disjuncts, tie_breaker)` exists in its source only
([pdb-src-builders]); TIN has none. The foundation freezes `Pred::DisMax` (execution in 0a). Its SQL
form is one marker function over an array of predicates:

```sql
SELECT id, bitbm25.score(ctid) FROM docs
WHERE bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'], 0.1)
ORDER BY 2 DESC LIMIT 10;
```

`bitbm25.disjunction_max(preds boolean[], tie_breaker real DEFAULT 0) RETURNS boolean`: `IMMUTABLE
PARALLEL SAFE`, not `STRICT`; it returns SQL's `OR` of the elements (TRUE if any is TRUE, else
NULL if any is NULL or the array is NULL, else FALSE), so Postgres's recheck of it is the `OR`
the tree evaluates. The planner (0b's tree builder, `pg/src/scan/pred.rs`) reads a call whose first
argument is an `ArrayExpr` as `Pred::DisMax` over the elements' subtrees, each element put in
negation normal form on its own; any other first argument is a residual atom. Under `NOT` it is
negated as an `OR` (`NOT dismax(a, b)` is `NOT a AND NOT b`), since negation leaves no score to
take a maximum of. `tie_breaker` must be a constant in `[0, 1]`
(`dismax-tie-breaker-out-of-range`). With `t = 0` the node is `Pred::DisMax(children)`. With
`0 < t ≤ 1` it is `Or([DisMax(children with every leaf weighted 1 − t), children with every leaf
weighted t])`, which matches the same rows and scores `(1 − t)·max + t·Σ` (Elasticsearch's and
ParadeDB's tie-breaker); a leaf's weight is applied as `Boost(query, w)` or `Constant(c·w)`, and a
leaf's value for `bitbm25.leaf` comes from its first copy (`engine_leaf_indexes` maps the
ordinal to the first). With `t = 1` it is the plain `Or`.

### Minimum-should-match and the rest of ParadeDB's controls

| ParadeDB | Here |
|---|---|
| `'shoes'::pdb.boost(2)`, negative boosts | `body ==> '(shoes)^2'`, `'(shoes)^-0.5'` |
| `'shoes'::pdb.const(1)` | `body ==> 'shoes^=1'` |
| `paradedb.boolean(must, should, must_not, minimum_should_match => n)` | `m1 AND m2 AND AT LEAST n OF [s1 s2 s3] AND NOT x` |
| `paradedb.disjunction_max(ARRAY[..], tie_breaker)` | `bitbm25.disjunction_max(ARRAY[..], t)` |
| `col::pdb.alias('a') ||| ..` | `bitbm25.alias(col, 'a') ==> ..` |
| several fields boosted in one search | `title ==> 'x^2' OR body ==> 'x'` (TIN's way, [ps-shapes]) |

## Several indexes and other Postgres indexes in one scan

### Index choice

0b's rule stands when one eligible index covers every leaf: that index wins, and the plan is
today's. Otherwise (0b raised `leaves-on-several-indexes`) the planner chooses a **cover**: each
leaf is assigned to one eligible bitbm25 index (0b's per-leaf eligibility: `match_index_to_operand`,
`retired` skipped, `predOK` for partial indexes, `index-settings-conflict` for disagreeing
analyzers of the same expression), choosing the fewest indexes (greedy: the index covering the most
unassigned leaves, ties by most covered filters, then fewest pages, then lowest oid, as 0b orders
candidates). Each pushed filter goes to an index of the cover that covers its column, preferring
the index that holds leaves of the same top-level conjunct; a filter no cover index covers stays a
residual. `leaves-on-several-indexes` is retired.

**Bitmap sources.** A residual atom (0b's `Residual`) that is a top-level conjunct, or an atom of
an `OR` in a union plan (below), becomes a *bitmap source* when Postgres can answer it with a
bitmap index path: the planner calls Postgres's own `create_index_paths` on a copy of the base
relation whose `baserestrictinfo` is that atom alone (and whose `joininfo` and `pathlist` are
empty), and takes the cheapest `BitmapHeapPath` it adds. That path's plan becomes a child of the
custom scan (`custom_paths`; at execution only its `bitmapqual` subtree is initialized and run with
`MultiExecProcNode`, giving a `TIDBitmap`). This is TIN's "index probe" ([ps-settings]
`tin.debug_disable_index_probe`; [ps-ops]: `work_mem` dedups row identifiers "when a query combines
several predicates, for example an `OR` between a text predicate and a btree lookup"). The atom
stays in the qual list, so lossy bitmap pages and every bitmap row are rechecked by Postgres.

### Sources and the two plan forms

A plan's **sources** are the cover's indexes and its bitmap sources. A tree is **homogeneous** in
a source when every atom under it belongs to that source; leaves and filters belong to their
index, a bitmap atom to its bitmap. The planner keeps 0b's single-index plan when there is one
source. With several, it plans one of two forms, decided from the logical tree in negation normal
form (0b's `PlanPred`):

**Intersect** (the tree is an `AND` with at least one top-level conjunct homogeneous in a source).
The planner picks a non-empty **driving set** `D` of sources that own top-level conjuncts. Each
bitbm25 source `i ∈ D` searches `Pred_i = And(T_i ∪ {Or(R_i ∪ {True})})`, where `T_i` is its
top-level conjuncts and `R_i` its other leaves (each kept as a reporter, 0b's `Or(x, True)` pattern,
so `Cursor::leaves` reports it); the `Or` is omitted when `R_i` is empty. A bitmap source in `D`
yields its TIDs. Candidates are the intersection of the driving sources' rows. A bitbm25 source not
in `D` is **probed**: its leaves are evaluated per candidate row by 0b's `Inner::evaluate_leaf`
(`Matcher::matches_value` on the indexed expression) and scored through a batch segment searched
with that source's statistics (0b's matcher-scan machinery, `Search::with_stats`); its filters are
just Postgres quals. A bitmap source not in `D` is not used (its atom stays a qual).

*Why it is exact.* A row the whole `WHERE` clause accepts satisfies every top-level conjunct, so it
is in every driving source's rows; there, `Cursor::leaves` gives every leaf of that source its
engine value (all of them are in `Pred_i`), and probes give the probed sources' leaves their
`Matcher` value, which equals the index's (QL: one evaluator). A row outside the intersection fails
some top-level conjunct and is never returned. So every row Postgres rechecks has exact values for
every leaf, and every accepted row has exact scores.

**Union** (otherwise). The tree must be *union-narrowing*: a positive atom (a leaf, a filter, a
bitmap atom) narrows; `Not(atom)` and `True` don't; `And` narrows if a child does; `Or` if all do.
Each bitbm25 source searches `Pred_i = Or(every leaf of i, every positive filter atom of i)`, each
leaf a separate `Pred::Leaf`; each bitmap source yields its TIDs; candidates are the union. Leaf
values: a row in source `i`'s rows takes `Cursor::leaves`; a row not in them has every leaf of `i`
not TRUE, and its value is UNKNOWN where the leaf's indexed expression is NULL on the row (or the
leaf is in 0b's `unknown` set), else FALSE, read from the heap row without analysis.

*Why it is exact.* Union-narrowing means every accepted row has a TRUE positive atom (induction over
`And`/`Or`), and that atom's source returns the row. A source's rows are exactly the rows where one
of its atoms is TRUE, so a row it doesn't return has no TRUE leaf of that source, and FALSE versus
UNKNOWN is the field's NULL test. Scores: a source contributes the score of its TRUE leaves, 0 where
it returns nothing.

A tree that is neither (for example `body ==> 'x' OR note = 'y'` with no index on `note`) keeps
0b's matcher scan, now with one batch search per bitbm25 source.

**Scores across sources.** A row's score is the sum of its sources' scores, each the source's
`f32` from `Cursor`, added in source order in `f64` and rounded once to `f32`: Lead's
`sum_group_scores` ("Sums per-index scores ... exactly, rounding once"). It can differ from the
same query on one multi-field index by one `f32` rounding (call 7). Probed sources contribute their
batch search's `f32` the same way.

**Top-k.** With pathkeys `score DESC` and every scored source streaming (in `D` for intersect), the
scan reads the sources' cursors best first, round-robin, and outputs rows by Fagin's threshold
rules:

- *Intersect* uses NRA ("no random access"). A row seen in some driving sources has a lower bound
  (its seen scores) and an upper bound (plus, per driving source not yet seen, that source's last
  yielded score, which bounds anything it yields later); it is complete once seen in every driving
  source. A row never seen is bounded by the sum of the sources' last scores. A row absent from one
  driving source is never accepted, and its upper bound falls below the threshold as that source
  advances, so no probe is needed.
- *Union* uses TA (with random access). A row may be absent from a source, so when a source first
  yields a row, every other source is probed for it (the probe of intersect: `Matcher` values and
  a batch search with that source's statistics, which scores the row exactly as that source's
  cursor would, since 0a scores a `Pred` alike on every path), so every seen row is complete. A row
  never seen is bounded by the sum over sources of `max(last yielded score, 0)`.

The best complete row is output once its full tuple `(score, id)` is strictly better than every
bound (rows never seen, and incomplete rows); a tie at a bound waits, since a row with a lower id
may still appear. Every row output is the one the exhaustive merge returns at that place, bit for
bit (the same per-source `f32`s, summed in the same order). With a probed scored source in
intersect form, or column keys whose columns don't all belong to one driving source, the scan
collects every candidate and Postgres sorts above it (no pathkeys). With column keys all in one
driving bitbm25 source `s` (intersect only), `s` streams in key order (0b's ordered cursor) and the
other driving sources are read first into id sets.

**Bounded.** 0b's `bounded(k)` is used only in a single-index plan. Multi-source plans use
exhaustive cursors (`cursor()`), which stop lazily when the scan stops.

**Counts and aggregates.** 0b's count and aggregate modes stay single-index. A multi-source
`count(*)` runs Postgres's Aggregate over the scan's rows (the candidates' ids from the sources,
heap fetched only where a qual or visibility needs it, as 0b's row scan does).

**Cost and choice.** For each form and each driving set, the cost is the sum of each streamed
source's 0b `Estimate` (segments, blocks, matches), each bitmap source's own path cost, the
candidates' heap fetches (`index_pages_fetched` over the estimated candidate count), and for each
probed source `candidates × C_PROBE`, `C_PROBE = 200 × cpu_operator_cost` per probed leaf (an
analysis of the row's field; piece 5 calibrates it, as it does 0b's `C_SEGMENT`, `C_BLOCK`,
`C_ROW`). Candidate counts multiply selectivities (independence, 0b's answer (b)) for intersect and
add them (capped at the table's rows) for union. The cheapest plan wins; the matcher scan competes
only where neither form applies (0b's rule).

**EXPLAIN** names each source (`Source: docs_title_idx (leaves 0, 2)`, `Source: docs_author_btree
(bitmap: author_id = 42)`), the form (`Combine: intersect` / `union`), the driving set, probed
sources, and, under `ANALYZE`, rows read per source and probes run. `bitbm25.planner_warnings`
names a residual that had no bitmap source.

**Execution order.** Candidates are produced in heap order (sorted ids) for unordered plans, as 0b's
`Mode::Sorted` does. The TID bitmaps are intersected or united with the sources' id lists before any
heap fetch, so a selective btree conjunct saves heap reads (TIN's "narrows the text search rather
than filtering its results afterwards", [ps-shapes]).

### Query text from another relation

[ps-shapes]: "The right-hand side of `==>` can be a column from the outer query." Two forms:

- **`LATERAL` subquery** (`CROSS JOIN LATERAL (SELECT .. WHERE body ==> a.topics ORDER BY score
  DESC LIMIT 3)`): the subquery is planned on its own and `a.topics` reaches it as a `PARAM_EXEC`
  parameter, which 0b already evaluates as query text; each new outer row is a rescan
  (`ReScanCustomScan`) that evaluates it again. This piece makes the rescan keep the view and parts
  it opened (`view::open_view` once per execution, refreshed only when the generation changed) and
  re-parse only the query, and tests it.
- **Join clause** (`FROM authors a, posts p WHERE p.body ==> a.topics`): a `==>` whose right side
  holds Vars of other relations is a join clause (in `rel->joininfo`). 0b refuses it
  (`query-unsupported`, "query text from another table"). Now the planner builds the tree from
  `baserestrictinfo` plus those join clauses and adds **parameterized** paths
  (`get_baserel_parampathinfo` with the referenced relations as `required_outer`, the join clauses
  as `ppi_clauses`); Postgres's `create_customscan_plan` replaces the outer Vars in `custom_exprs`
  and quals with nestloop parameters, and each outer row rescans. The `==>` operator function errors
  when Postgres evaluates it outside a scan (0b's `operator-without-index`), so when such a join
  clause exists the relation gets only parameterized paths (a relation with only parameterized
  paths is planned like a `LATERAL` reference). A join clause whose other side is on the nullable
  side of a `FULL JOIN` cannot be parameterized: `query-join-unsupported`, whose HINT gives the
  `LATERAL` form.

Leaves with an outer reference are never implied (0b's `implied`), and their selectivity is
`DEFAULT_MATCH_SEL` (0b's `bitbm25_match_sel` for a non-constant right side).

### Scores across joined tables

0b binds each `bitbm25.score(x.ctid)` to its relation's scan, so `score(p.ctid) + score(a.ctid)`
already sums two scans (TIN's "Joins with a score on each side", [ps-shapes]). This piece adds the
tests and docs; ordering by the sum sorts above the join (pushing it down is piece 5's).

## Storage and format

None. No section, encoding tag, descriptor field or option is added. `bitbm25.alias` is a function;
the field it defines is an ordinary expression column (0b).

## Feature class and switches

Every construct here is **query-only** in the foundation's table: no stored bytes, no branch on any
path a query without it takes. The single-index planner path is unchanged: the cover and bitmap
source search run only when 0b would have raised `leaves-on-several-indexes` or when a residual
atom exists in a multi-source tree. Two GUCs (`PGC_USERSET`, as 0b's):

- `bitbm25.enable_index_probe` (bool, on): when off, residual atoms never become bitmap sources
  (TIN's `tin.debug_disable_index_probe`).
- `bitbm25.debug_multi_index` (enum `auto | intersect | union | matcher`, `auto`): forces a form
  where it applies, for tests and comparisons (TIN's `tin.debug_force_boolean_family`); a forced
  form that does not apply is ignored with a NOTICE.

The additive weight rule changes scores only for queries that repeat a term (call 1); its cost is
nil (weights are computed once per leaf at plan time).

## Exactness

- Pruned equals unpruned bit for bit: boosts, constants and dis-max use 0a's frozen bound rules
  (`max(0, w)`, `max(c, 0)`, a dis-max's max of children once); `AtLeast` adds only exact block
  skips (`block_may_match`); NRA stops only on strict tuple comparison.
- The engine, `Matcher` and oracle compute weights through one function (`positive_weighted`) and
  `AtLeast` through `msm` (engine) and `Matcher` (recheck, oracle); `msm::rows` is property-tested
  against counting.
- Multi-source plans: every leaf value Postgres reads equals SQL's evaluation of that `==>` on the
  row (the two proofs above); every accepted row's score is the sum of its sources' scores.
- Arrays follow SQL's `= ANY` three-valued rules; a parameterized scan returns, per outer
  row, what the same statement with that row's value as a constant returns.

## Errors

New ids, each with its page in `pg/docs/errors/<id>.md` and a row in 0b's `ENGINE_IDS`
(`pg/src/diag.rs`) where the engine raises it:

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `tinql-boost-out-of-range` | 42601 | `^N` with `|N| > 10000` or not finite | TIN's range is 0 to 10000 (negative down to -10000 here); write a smaller factor. DETAIL: the factor as written |
| `tinql-constant-not-whole-query` | 42601 | `^=c` anywhere but around the whole query | wrap the whole query: `'(..)^=c'`; for a constant part, split it into its own `==>` |
| `tinql-at-least-too-wide` | 54000 | span-context `AT LEAST` past 64 combinations or the disjoint-form limit | DETAIL: the combination count; move the `AT LEAST` outside the span, or shorten the list |
| `dismax-tie-breaker-out-of-range` | 22023 | `tie_breaker` not a constant in `[0, 1]` | give a constant between 0 and 1 |
| `query-join-unsupported` | 0A000 | a `==>` join clause that can't be parameterized (`FULL JOIN`) | rewrite with `CROSS JOIN LATERAL (SELECT .. WHERE col ==> outer.q ..)` |
| `query-empty-array-negated` | 0A000 | a parameter's empty array under `NOT` on an index that skips rows | add `cardinality($n) > 0 AND` before the predicate, or cover a column so the index holds every row |

`tinql-unsupported-construct` keeps its page (other refusals may use it later); `leaves-on-several-
indexes` and `query-unsupported`'s "query text from another table" case are retired, and their pages
say since which version they are no longer raised.

## Speed risks and gate workloads

Risks: the additive rule (none: one walk at plan time); `AtLeast` row counting on wide lists; NRA
bookkeeping; probe analysis per candidate; bitmap source discovery at planning (one
`create_index_paths` call per residual atom in a multi-source tree); a rescan per outer row.

Per-piece gate: the foundation's workloads on the instruction-count instrument QL and Analysis used
(`bench_v2` in-process instruction counts, open and verify left out), every one within 0.5% of
`main` at this piece's branch point; the decisive wall-clock container gate for wave 3 is piece 5's
(see its spec). Added workloads, top 10 and count, 1 and 8 clients, on the Wikipedia corpus, against
pg_search where it has the feature (ratios below 1.0 go to the README and the user with this spec's
recommendation: ship, since each is query-only):

| Ours | pg_search |
|---|---|
| `t ==> 'a^2 b'`, `'(a b)^-0.5'`, `'a^=1'` | `'a'::pdb.boost(2)`, `::pdb.const(1)` |
| `AT LEAST 2 OF [a b c d]`, `AT LEAST 3 OF [8 terms]` | `paradedb.boolean(should, minimum_should_match)` |
| `title ==> 'x' OR body ==> 'x'` on two indexes, and on one `(title, body)` index | one index, `title ||| 'x' OR body ||| 'x'` |
| `title ==> 'x' AND body ==> 'y'` on two indexes | one index, `&&&` per field |
| `body ==> 'x' AND author_id = 42` (btree, 0.01%), `body ==> 'x' OR id = 7` | same SQL |
| `body ==> ANY (ARRAY[5 queries])` | `body ||| ARRAY[..]` (`pdb.match_disjunction(text[])`) |
| `LATERAL` top 3 for 1,000 outer rows | same SQL |
| `bitbm25.disjunction_max(ARRAY[title, body], 0.1)` | `paradedb.disjunction_max` |

Single-index workloads must show no planning-time change (planning instructions within 0.5%).

## Tests

- `tests/query_shape.rs` (engine):
  - parser: every boost placement of [lead-book] boost.md, number forms (`^2`, `^1.5`, `^1e3`,
    `^-2`, `^0`, `^10000`), refusals (`^10001`, `^1e5`, `beer ^2`, `beer^`), `^=` placements, every
    `AT LEAST` form and edge of [lead-book] alternatives.md (repeats, `0`, `> len`, percentages
    rounding up, `u32::MAX%`), each error id with its span;
  - weights: `positive_weighted` equals a direct reimplementation of Lead's walk on 10,000 random
    TINQL trees (boosts, repeats, spans, negated relations, fuzzy literals); `pinned_terms`;
  - `msm`: `rows` against per-row counting on random masks; `block_may_match` never skips a block
    with a matching row; engine vs oracle on random `AtLeast` leaves, pruned equal to exhaustive;
  - span-context `AtLeast` equal to the brute `Or`-of-`Unordered` through `span::brute`;
  - dis-max with tie-breakers: engine vs oracle, pruned equal to exhaustive.
- `pg/src/shape_tests.rs` (new): every SQL shape of [ps-shapes] and [ps-operator] against plain SQL
  with leaves from `bitbm25::oracle`; every multi-source plan (forced with
  `bitbm25.debug_multi_index` and through cost) equal to the matcher scan and to the single-index
  plan on an equivalent multi-field index (rows equal, scores within one `f32` ulp); NRA top-k equal
  to the exhaustive merge bit for bit, including ties at the cut and negative boosts; arrays with
  NULL elements and empty arrays under `NOT`; a join clause and a `LATERAL` subquery equal to the per-row constant
  queries; `FULL JOIN` raising `query-join-unsupported`; bitmap sources with lossy pages (tiny
  `work_mem`); partial-index sources.
- Isolation (`pg/specs/epq.spec`): EvalPlanQual on a two-index intersect plan and a union plan with a
  bitmap source.
- **SQL oracle** (open-search-bench `bench/sql_oracle.py`): `leaf_rows` learns `^N`, `^=` and
  `AT LEAST` (its TINQL module, written from this spec), the additive rule, and arrays; `random_stmt`
  generates tables with several single-column indexes plus btree indexes, and statements mixing
  them under `AND`/`OR`/`NOT`, `ANY` with NULL elements and empty arrays, and joins.
- **Lead** (`pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`): every refused `^` and `AT LEAST`
  line moves to `same`, plus `t1^2`, `"t1 t2"~2^1.5`, `t1~2^3`, `[t1 t2]^2`, `(t1 NEAR/0 t2)^3`,
  `t1^3 NEAR/5 t2`, `"t1 [t2^2 t3]"`, `wi-fi^2`, `t1^0`, `t1^10000`, `t1^1e3`,
  `AT LEAST 2 OF [t1 t2 t3]`, `AT LEAST 50% OF [t1 t2 t3 t4]`, `AT LEAST 50% OF [t1 t2 t3 t4 t5]`,
  `AT LEAST 2 OF [t1 t1 t2]`, `AT LEAST 0 OF [t1 t2]`, `AT LEAST 4 OF [t1 t2 t3]`,
  `AT LEAST 1 OF ["t1 t2" t3 THEN/0 t4 t5~2]`, `(AT LEAST 2 OF [t1 t2 t3]) NEAR/5 t4`,
  `t1 AND NOT AT LEAST 2 OF [t2 t3 t4]`; `error` lines `t1^10001`, `t1^1e5`, `t1 ^2`; `superset`
  lines `t1^-1`, `t1^=2`. A new `pg/t/032_lead_shapes.pl` runs [ps-shapes]'s statements on a Lead
  database and on pg_bitbm25 with the same single-column indexes (and on one multi-field index):
  several `==>` under `AND`/`OR`, `ANY`, the join with a score per side, the `LATERAL` top 3, and
  `==>` with a btree lookup under `AND` and `OR`; rows equal, top-10 ids equal up to ties.

## Interfaces consumed

- From 0a: `Query` (`Boost`, `All`), `Pred`, `Weighting`, `Pred::DisMax`, `PredPlan`, `LeafPlan`,
  `pred::collapse`, `pred::simplify`, `Query::positive_weighted`, `Query::leaf_path`,
  `Query::check`, `Node::new`/`Node::eval`/`Node::needs_term`, `expand`, `rank_tree`,
  `Search::in_schema`/`with_stats`/`stats`/`cursor`/`order`, `Cursor::leaves`, `Cursor::tuple`,
  `CollectionStats`, `Matcher::matches_value`, `oracle::search`, `Diagnostic::Refused`.
- From QL: `src/tin.rs`'s parser (`unsupported`, the boost recognizer at `^`), `TinqlOptions`,
  `Query::parse_tin_field`, `Query::Span`/`Unscored`/`Range`/`AnyTerm`, `Span::Slot`,
  `Span::each_positive`, `span::eval`/`brute`, its ruling 5 (disjoint-form limit), `expand_in`,
  `pg/src/tinql.rs`'s `parse`, the Lead manifest kinds (`same`, `error`, `superset`).
- From 0b: `PlanPred`, `LeafEntry`, `LeafTarget`, `Rule` (`OtherIndex`), `Tree`
  (`candidate`, `narrows`, `admits_every_row`, `engine_leaf_indexes`, `to_engine`, `implied`),
  `choose_index`, `set_rel_pathlist`, `filter_only_paths`, `bind_scores`, `plan_custom_path`,
  `rewrite_leaves`, `Private`, `Mode`, `Inner` (`evaluate_leaf`, `store`, `values`, `unknown`),
  the matcher scan (`pg/src/scan/matcher.rs`), `cost.rs` (`Estimate`, `estimate`, `C_SEGMENT`,
  `C_BLOCK`, `C_ROW`, `bitbm25_match_sel`), `raise_engine`, `ENGINE_IDS`, `view::open_view`.

## File ownership (wave 3)

Owns: `src/query.rs` (after QL merged; foundation "Waves"), `src/tin.rs` (the two productions and
their lowering), `src/msm.rs` (new, one `mod` line in `src/lib.rs`), `tests/query_shape.rs` (new);
in `pg/`: `src/scan/pred.rs`, `src/scan/plan.rs`, `src/scan/exec.rs`, `src/scan/matcher.rs`,
`src/scan/cost.rs`, `src/tinql.rs`, `src/scan/shape.rs` (new: `bitbm25.alias`,
`bitbm25.disjunction_max`, the two GUCs, registered from one line in `src/lib.rs`),
`src/shape_tests.rs` (new), `t/030_lead_compat.pl`, `t/lead_queries.txt`, `t/032_lead_shapes.pl`
(new), `specs/epq.spec`, the docs pages of its ids, its rows in `src/diag.rs`'s `ENGINE_IDS`; in
open-search-bench, `bench/sql_oracle.py`'s `leaf_rows` and `random_stmt`, and its workload files.
Edits only these elsewhere: in `src/lib.rs`, the `Node` arms (`Node::new` looks through `Boost` in
slots, `AtLeast` arms in `Node::new`, `Node::eval`, `Node::needs_term`) and `expand`'s `AtLeast`
arm; in `src/scan.rs`, `rank_tree`'s block selection calls `msm::block_may_match`; in
`src/oracle.rs`, `expand_in`'s `AtLeast` and `Boost`-in-slot arms.

Piece 4 (Functions, same wave) edits none of these, except two named functions in `plan.rs` and
`exec.rs` in its part B, which runs after this piece merges (piece 4's spec). Piece 4's
`src/highlight.rs` gets this piece's new `Query` variant only as a compile arm, which this piece
adds (`AtLeast` highlights what its kids do; piece 4 owns the behaviour).

## Left to the builder

The NRA scheduling (round-robin step sizes, refill sizes); the bit-sliced counter's layout; how
bitmap TIDs and id lists are merged (sorted merge or hash); the probe batch size; EXPLAIN wording;
which `BitmapHeapPath` to take when several tie; the greedy cover's tie handling beyond the order
given.

## Calls made without the user

1. **TIN's additive weights replace first-occurrence weights** for every leaf, including the
   Python host's `Query::parse`: a term written twice weighs twice. This follows TIN and Lead (and
   Lucene's summing of clauses) and leaves every query that names each term once unchanged. It
   changes today's scores for queries that repeat a term.
2. **Negative boosts are TINQL `^-N`** (down to -10000), a superset of TIN; factors above 10000
   stay an error, as in TIN.
3. **Constant score is TINQL `^=c` around the whole query**, Lucene's syntax, a superset of TIN;
   nested constants are refused rather than given a new engine rule.
4. **Disjunction-max is one SQL marker function over an array of predicates**, the only function
   this piece adds to the query surface; its tie-breaker is a rewrite into frozen `Pred` nodes.
5. **`ANY` arrays are one leaf** whose terms weigh by the additive rule (TIN's grouping), not
   one leaf per element; scores therefore differ from writing the elements as separate `==>`.
6. **Several analyses of one column are expression columns over `bitbm25.alias(col, name)`**, not a
   cast type and not planner rules.
7. **Scores across indexes are summed from per-index `f32` scores** (Lead's `sum_group_scores`),
   which can differ by one `f32` rounding from one multi-field index's score.
8. **`AT LEAST` inside a span is limited** to 64 combinations (and QL's disjoint-form limit), where
   Lead has none; past it the query is refused with a rewrite.
9. **`AT LEAST 0 OF [..]` matches empty text** (Lead's boolean rule), unlike `*`.
10. **Probing other Postgres indexes is on by default** (`bitbm25.enable_index_probe`), as in TIN.
11. **Multi-source plans don't use bounded cursors or count/aggregate modes**; they stop lazily and
    leave aggregates to Postgres.
