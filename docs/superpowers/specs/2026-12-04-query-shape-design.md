# Piece 3: Query shape (boosts, AT LEAST, several indexes, arrays, joins)

Date: 2026-12-04. Revision 6 (after Grok rounds 1 and 3, Claude stand-in rounds 2 and 4, Codex round 5; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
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
2. Every shape on [ps-shapes] and [ps-operator] runs (the relative-score shape's `max_score` is
   piece 4's): several `==>` on separate indexes of one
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
- A query with neither leaves on several indexes nor a bitmap-source residual that plans or runs
  differently from today because this piece exists.
- A multi-index or probed plan whose rows or leaf values differ from SQL's evaluation of the
  original `WHERE` clause.

## TINQL additions

Parsing is in `src/tin.rs` (QL's parser; this piece adds two productions), lowering in
`src/tin.rs` and `src/query.rs`.

### Boosts `^N`

Grammar (QL's `primary := base [ "^" number ]`, now accepted). Lexical rules from [lead-book]
boost.md and QL: `^` touches the expression before it (`beer ^2` is `tinql-syntax`) and its number
(`beer^ 2` is `tinql-syntax`); `number` is digits with an optional `.digits` and an optional
`e[+-]digits`, or (this piece's only extension of TIN's number) the same with a leading `-` (`^-2`,
`^-0.5`); `^+2` and `^-.5` are `tinql-syntax`, as `^.5` is in Lead's grammar. Placement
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
  through `Boost` for positions and expansion, and a boost never changes what matches: QL's
  structural grouping of repeated `Unordered` operands (`span::shape`, which already ignores
  `Unscored` sources) also ignores `Boost` wrappers, so `(a^2 AND a) WITHIN 2` needs two `a`s as
  `(a AND a) WITHIN 2` does (Lead strips boosts from its matching tree, `lower.rs`), and QL's
  `slot_like` (`src/query.rs`) accepts a boosted slot. A boost over a whole span, `(A NEAR/0 B)^3`, is
  `Boost(Span(..))` and multiplies every positive operand ([lead-book]). A boost on the excluded
  side of `NOT ENCLOSES`, `NOT ENCLOSED BY`, `NOT OVERLAPPING` or `AND NOT` weighs nothing, since
  that side never scores (QL's "Which terms score").

### Weights: TIN's additive rule

[lead-book] boost.md: "TIN collects scoring terms from the whole query and adds their weights when
a term occurs in multiple branches", and Lead's `collect_score_terms` pushes one entry per scoring
occurrence with the product of the boosts above it, which `compile_scoring_terms` sums per term.
This piece makes that the engine's rule for every leaf **once foundation revision 5 carries it**
(see "Foundation amendment requested"; until then 0a's first-occurrence rule stays, and every use of
"the additive rule" below, in the tests and the SQL oracle, reads as the first-occurrence rule):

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
  `t/030` line exercises). `AT LEAST 0 OF [..]` matches every row whose field holds at least one
  term: Lead's `evaluate` returns a miss for a document with no tokens before any node runs
  (`eval.rs`), so empty text never matches, as for `*` (QL's `AnyTerm`).
- `len` counts the items as Lead's parser yields them: an item that analyzes to no token (`,`,
  `...`, a discarded long token) is match-nothing and **counts** (Lead lowers it to `MatchNone`,
  then drops it after `min` is set: `lower.rs`, `simplify.rs`'s `normalize_disjunction`,
  `span_expr.rs`), so `AT LEAST 100% OF [... beer]` needs two and matches nothing; an item emptied
  by a separator comma is not an item (Lead's parser drops it); an item whose words were all removed
  by stopwords drops out before counting (QL's rule: as if not written; TIN has no index
  stopwords, so Lead never sees one).
- **Boolean context** lowers to `Query::AtLeast { min: u32, kids: Vec<Query> }` (new variant,
  `#[non_exhaustive]` kept): TRUE where at least `min` kids match. Every positive term of every
  kid scores where present (the foundation's leaf rule; Lead's `collect_score_terms` walks every
  child of `AtLeast`), weighted by the additive rule. `min = 1` lowers to `Or`, `min = len` to
  `And`, `min = 0` stays `AtLeast` (TRUE where the row's length is above 0, read through 0a's
  `positional` and `field_len` as QL's `AnyTerm` is; no `Query::All`, which also admits empty text).
- **Span context** (an `AT LEAST` operand of a proximity, relation, positional filter or phrase
  slot) lowers as Lead's `at_least_query`: `min = 0` or `min > len` is `Span::Empty`; `min = 1` is
  `Or`; `min = len` is `Unordered`; otherwise `Or` over the `Unordered` of every `min`-combination
  of the kids, in Lead's order. At most 64 combinations, and under a gap filter each `Unordered` is
  bounded by QL's ruling 5 (at most 6 children in its disjoint form); past either limit it is
  `tinql-at-least-too-wide`, which names the count and suggests the boolean form outside the span.

### `src/msm.rs`: the pruned iterator for `AtLeast`

The foundation asks for `AT LEAST` "its own pruned iterator". Inside 0a's general path
(`rank_tree`, `Node::eval`), an `AtLeast` node is evaluated by three functions in `src/msm.rs`:

- `msm::block_may_match(present: &[bool], free: u32, min: u32) -> bool`: a block is read only when
  the kids with a plan term occurring in it (0a's per-term block presence, already read for
  candidate blocks), plus `free`, the kids that need no term (`Node::needs_term` false: `*`,
  `AT LEAST 0`, a kid whose own `AtLeast` needs none), number at least `min`. A row matches only if
  `min` kids match, and a kid that needs a term matches only in a block holding one of its terms, so
  any other block holds no matching row and skipping it is exact.
- `msm::rows(masks: &[u64], min: u32) -> u64`: the rows of a 64-row word where at least `min` kid
  masks are set, by a bit-sliced counter (`⌈log2(len+1)⌉` adders over the masks, then one compare),
  so the cost per word is `O(len · log len)` word operations, independent of how many rows match.
- `msm::needs_term(kids_need: &[bool], min: u32) -> bool`: `min > ` the number of kids that need no
  term (0a's `Node::needs_term` rule, QL's arm pattern); for `min = 0` it is false.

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

- a NULL array makes the leaf UNKNOWN on every row (0b's `unknown` leaves);
- an empty array makes it FALSE on every row, NULL fields included (SQL never calls the operator);
- otherwise its value on a row is TRUE where the engine's query (the `Or` of the non-NULL elements)
  is TRUE; where not TRUE, UNKNOWN if the row's field is NULL or the array holds a NULL element, else
  FALSE. This is `ArrayLeaf::value(not_true_on_row, field_is_null) -> Truth`, the one rule every path
  applies to a not-TRUE answer: `Inner::store` to the engine's FALSE, `Inner::evaluate_leaf` (EvalPlanQual,
  residual atoms, probes) to the `Matcher`'s false, and the multi-source union rule below to a row a
  source did not return. It is per row (the field's NULL test is the row's), never 0b's row-independent
  `unknown` set.
- In `candidate()`, an empty array's leaf is `False` and `Not` of it `True`; a leaf whose array holds
  a NULL element stays a narrowing `Leaf` (its TRUE rows are the engine's), and `Not` of it is
  `False` (never TRUE).

Planning is conservative where the array is not known: on an index that does not hold every row (a
text-only index skips rows whose text fields are all NULL), a `Not` over an array leaf whose array is
not a non-empty constant counts as admitting every row in 0b's `narrows()`, because an empty array
would make it TRUE on rows the index doesn't hold. Such a tree plans 0b's matcher scan (heap scan,
exact for every array), so no chosen plan (ordered, bounded, count, aggregate, multi-source) can
miss them. On an index that holds every row (any keyword, typed or jsonb column), the rows exist in
the index, so no plan change is needed: at execution an empty array makes the leaf constant FALSE,
and `candidate()` replaces it with `False` (so `Not` of it is `True`) for that execution, as 0b
replaces a NULL-query leaf; the engine then returns the NULL-field rows too. A constant array is
known at planning: empty folds to `FALSE`, non-empty plans normally.
A `^=c` inside an element is `tinql-constant-not-whole-query` (the leaf has one weighting).

`ALL (..)` is not a TIN form, and an `ANY` whose array references a relation column (another
relation's, a join clause, or this row's) can't be a scan-level leaf. Postgres's
`SupportRequestSimplify` never sees a `ScalarArrayOpExpr` (`eval_const_expressions` handles it
without calling the support function), so neither can become `match_bound` below; the tree builder
refuses both at planning with `query-array-form-unsupported`, whose page gives the forms that work:
`EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE col ==> q.t)` for `ANY` (exactly `= ANY`'s TRUE
rows) and the `NOT EXISTS (.. WHERE NOT (col ==> q.t))` form for `ALL`, with its NULL-element
difference stated. A scan-level `ANY` array is evaluated once per execution like any query text (a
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
take a maximum of. `tie_breaker` must be a Const in `[0, 1]` (`dismax-tie-breaker-out-of-range`;
a parameter is refused too, as its page says). A non-`ArrayExpr` argument is shown under EXPLAIN's
`Not Pushed Down` and in a `bitbm25.planner_warnings` NOTICE (no dis-max scoring).

0b's `PlanPred` gains `DisMax(Vec<PlanPred>)`, and `LeafEntry` a per-occurrence `weight: f32`
(default 1) that `to_engine` applies to the leaf: `Weighting::Constant(c·w)` for a constant leaf,
else the leaf's weights scaled by `w` through a `Pred::Leaf` built with `Query::Boost(query, w)`.
Pinning is decided on the query as parsed, before `to_engine` wraps it (piece 4 calls
`Query::pinned_terms` on the leaf's parsed query, not on the engine's `Pred`), so the rewrite's
boosts never pin a term. With `t = 0` the node is `Pred::DisMax(children)`. With
`0 < t ≤ 1` it is `Or([DisMax(children with every leaf weighted 1 − t), children with every leaf
weighted t])` (the copies are separate registry entries with weights `1 − t` and `t`), which
matches the same rows and scores `(1 − t)·max + t·Σ` (Elasticsearch's and
ParadeDB's tie-breaker when some child scores at least 0; Tantivy's combiner starts its maximum at
0, so when every matching child scores below 0 it gives `max(0, ..)`-based values where this gives
the true maximum, a documented difference); a leaf's value for `bitbm25.leaf` comes from its first
copy (`engine_leaf_indexes` maps the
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

0b's rule stands when one eligible index covers every leaf: that index wins, and that index's
plan (0b's row, ordered, count, aggregate or matcher plan) is offered as today. When the tree also
has residual atoms that other Postgres indexes can answer (the bitmap-source shapes below), the
multi-source plans are offered **beside** it, and the cheaper wins; a tree with neither leaves on
several indexes nor such an atom plans exactly as today, with no added planning work. Otherwise
(0b raised `leaves-on-several-indexes`) the planner chooses a **cover**: each
leaf is assigned to one eligible bitbm25 index (0b's per-leaf eligibility: `match_index_to_operand`,
`retired` skipped, `predOK` for partial indexes, `index-settings-conflict` for disagreeing
analyzers of the same expression), choosing the fewest indexes (greedy: the index covering the most
unassigned leaves, ties by most covered filters, then fewest pages, then lowest oid, as 0b orders
candidates). Each pushed filter goes to an index of the cover that covers its column, preferring
the index that holds leaves of the same top-level conjunct; a filter no cover index covers stays a
residual unless another bitbm25 index covers it: then that index joins the sources as a
**filter source** (no leaves; its search is the filter subtree, unscored), which is the
foundation's "covering without rebuilding the text index" ("Feature cost and switches": a second
bitbm25 index over only the covered columns, combined with the text index by id).
The same filter source is also offered **beside** the single-index plan when one index covers every
leaf but another bitbm25 index covers a top-level filter the leaf index doesn't (the foundation's
own example: a text-only index plus a filter-only index over `price`), so that case doesn't depend
on a bitmap scan bitbm25 doesn't offer. `leaves-on-several-indexes` is retired.

**Bitmap sources.** A residual atom (0b's `Residual`) that is a top-level conjunct, or a positive
atom under an `OR` (union form, below), becomes a *bitmap source* when it has one of these shapes
over a plain index column of a non-bitbm25 index of the relation whose access method has
`amgetbitmap`: `col op c` or `c op col` with `op` a member of that column's operator family
(`get_op_opfamily_strategy`), `c` a Const, a Param or a stable expression without Vars of the
relation (Postgres's own rules for an index qual); `col = ANY (array)` where the access method has
`amsearcharray`; `col IS [NOT] NULL` where it has `amsearchnulls`; or an `OR` of such atoms. For each
such atom the planner builds an `IndexClause` itself and asks Postgres's exported constructors for
the paths: `create_index_path` (bitmap scan of that index, no ordering), `create_bitmap_or_path`
for an `OR`, then `create_bitmap_heap_path`, and keeps the cheapest per atom; it never edits the
relation's `IndexOptInfo` or restriction lists. Partial indexes need `predOK`. The
`BitmapHeapPath` goes in the custom path's `custom_paths`, so `create_customscan_plan` plans it
(`create_plan_recurse`) and hands it to `PlanCustomPath` in `custom_plans`; at execution only the
child's `bitmapqual` subtree (its `lefttree`) is initialized and run with `MultiExecProcNode`,
giving a `TIDBitmap`. A lossy page of it stands for every tuple on that page: the scan reads the
heap page and takes each line pointer's tuple as a candidate (as a bitmap heap scan does), and
Postgres's recheck of the atom decides. This is TIN's "index probe" ([ps-settings]
`tin.debug_disable_index_probe`; [ps-ops]: `work_mem` dedups row identifiers "when a query combines
several predicates, for example an `OR` between a text predicate and a btree lookup"). The atom
stays in the qual list, so lossy bitmap pages and every bitmap row are rechecked by Postgres.

### Sources and the two plan forms

A plan's **sources** are the cover's indexes and its bitmap sources. A tree is **homogeneous** in
a source when every atom under it belongs to that source; leaves and filters belong to their
index, a bitmap atom to its bitmap. With one source the plan is 0b's. With several, the planner
offers one of two forms (beside 0b's plan when one bitbm25 index covers every leaf), decided from the logical tree in negation normal
form (0b's `PlanPred`):

**Intersect** (the tree is an `AND` with at least one top-level conjunct homogeneous in a source).
The planner picks a non-empty **driving set** `D` of sources that own top-level conjuncts; a
bitbm25 source whose index does not hold every row (text-only) may join `D` only if every one of
its top-level conjuncts still narrows by 0b's recursive `narrows()` after each array leaf whose
array is not a non-empty constant is replaced by "may be TRUE on any row" (its `Not` by `True`,
anywhere in the conjunct, under `And` or `Or`), since an empty array would make such a part TRUE on
rows the index doesn't hold (`(NOT (title ==> ANY($1)) OR title ==> 'x')` doesn't narrow under this
rule, so `title` can't drive). Each
bitbm25 source `i ∈ D` searches `Pred_i = And(T_i ∪ {Or(R_i ∪ {True})})`, where `T_i` is its
top-level conjuncts and `R_i` its other leaves (each kept as a reporter, 0b's `Or(x, True)` pattern,
so `Cursor::leaves` reports it); the `Or` is omitted when `R_i` is empty. A bitmap source in `D`
yields its TIDs. Candidates are the intersection of the driving sources' rows. A bitbm25 source not
in `D` is **probed**: its leaves are evaluated per candidate row by 0b's `Inner::evaluate_leaf`
(`Matcher::matches_value` on the indexed expression) and scored through a batch segment searched
with that source's statistics (0b's matcher-scan machinery, `Search::with_stats`); its filters are
just Postgres quals. A bitmap source not in `D` is not used (its atom stays a qual).

**Implied leaves per plan.** 0b drops an implied leaf (a top-level restriction that is exactly one
`==>`) from the qual list because its index enforces it. In a multi-source plan only the engine
enforces a conjunct, so `implied` becomes a property of the plan: the implied leaves are exactly the
top-level leaves in `T_i` of a **driving bitbm25** source; every other `==>` (a probed source's, a
union plan's) stays in the quals as `bitbm25.leaf(S, i)`, and `recheck` (EvalPlanQual) uses the
same set.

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
values: a row in source `i`'s rows takes `Cursor::leaves` (an array leaf's through
`ArrayLeaf::value`); a row not in them has every leaf of `i` not TRUE, and its value is the
not-TRUE value of the leaf on that row: UNKNOWN if the leaf is in 0b's `unknown` set or its indexed
expression is NULL on the row, else FALSE, and for an array leaf `ArrayLeaf::value` (so an empty
array gives FALSE on a NULL field and a NULL element gives UNKNOWN), all read from the heap row
without analysis.

*Why it is exact.* Union-narrowing means every accepted row has a TRUE positive atom (induction over
`And`/`Or`), and that atom's source returns the row. A source's rows are exactly the rows where one
of its atoms is TRUE, so a row it doesn't return has no TRUE leaf of that source, and FALSE versus
UNKNOWN is the field's NULL test. Scores: a source contributes the score of its TRUE leaves, 0 where
it returns nothing.

A tree that is neither (for example `body ==> 'x' OR note = 'y'` with no index on `note`) keeps
0b's matcher scan, now with one batch search per bitbm25 source.

**Scores across sources.** The foundation's arithmetic holds exactly: a row's score is its
contributions added one by one, depth-first, into one `f64` and rounded to `f32` once, and dis-max
takes the best child. A per-leaf subtotal can't reproduce that (with negative weights `L + (−L + s)`
loses `s` that `(L − L) + s` keeps), so each source reports, for the row it last yielded, every
contribution of each of its `Pred::Leaf`s in the engine's order (each term's `f32` contribution, a
constant leaf's constant; empty for a leaf not TRUE) through a new `Cursor::contributions(&self)
-> &[&[f32]]` (`src/lib.rs`, one slice per leaf, depth-first), which a `Search` keeps only when
asked (`Search::with_contributions(self)`, new), so default searches keep 0a's hit lists unchanged.
The host replays the oracle's walk (`Eval::score`) over the logical tree: each TRUE leaf's
contributions added in order to one accumulator, `And`, `Or`, `Not` recursing, a `DisMax` adding
only its best child holding a TRUE leaf (each child accumulated apart, as `Eval::score` does), then
one rounding. The walk runs over the **rewritten** `PlanPred` (the tie-breaker's weighted copies are
its leaves, weights already in their contributions), so it yields `(1 − t)·max + t·Σ` without
applying `t` again. That is 0a's oracle order for the same `Pred`, so a multi-source score equals the
oracle's, and the engine's on one multi-field index wherever 0a's paths equal its oracle (0a: "every
path scores a query alike, bit for bit"); tests compare bit for bit and report any difference.
Lead sums per-index `f32` scores instead (`sum_group_scores`), rounding twice; this piece does not.
Probed sources contribute their batch search's contributions the same way. Ordering and thresholds
compare these rounded totals, so pruned equals unpruned bit for bit within a plan.

**Top-k.** With pathkeys `score DESC` and every scored source streaming (in `D` for intersect), the
scan reads the sources' cursors best first, round-robin, and outputs rows by Fagin's threshold
rules:

NRA and TA are used when the logical tree has no `DisMax` whose children lie in different sources
and every leaf weight and constant score is non-negative (so a row's total is monotone in each source's score and at
most their sum); otherwise the scan collects every candidate and Postgres sorts above it. Before any
row is output, every streaming source yields its first row (or is exhausted), so each has a *last*
score (its last row's `f32` score). A cursor orders by `(f32 score, id)`, so a later row can tie the
last one in `f32` with a larger `f64` sum; a source's contribution to a bound is therefore the
`f64` value of `next_up(last)`, the top of that `f32` rounding interval. A bound adds those, then
multiplies by
`1 + (n + 1)·2^-52` (`n` the plan's leaf count; the walk associates the same non-negative terms
differently, which moves an `f64` sum by less than that) and is rounded toward `+∞` to `f32`, so a
bound is never below the rounded score of any row it bounds; a loose bound only delays output. Only upper bounds are used (a seen score is exact, and
no lower bound is needed, so negative weights cannot make one wrong):

- *Intersect* uses NRA ("no random access"). A row seen in some driving sources is complete once
  seen in every driving source; its exact score is then known. An incomplete row's upper bound is
  its seen sum plus, per driving source that hasn't yielded it, that source's contribution above
  (a cursor is best first, so it yields nothing above that later); if such a source is exhausted, the row cannot
  be accepted (it is in every driving source or rejected) and is dropped. A row never seen is
  bounded by the sum of the driving sources' contributions, or excluded entirely once any driving
  source is exhausted. No probe is needed.
- *Union* uses TA (with random access). A row may be absent from a source, so when a source first
  yields a row, every other bitbm25 source is probed for it (the probe of intersect: `Matcher`
  values and a batch search with that source's statistics, which scores the row exactly as that
  source's cursor would, since 0a scores a `Pred` alike on every path), so every seen row is
  complete. A row never seen is bounded by the sum over non-exhausted sources of their contributions
  (all non-negative here; a row a source never yields contributes 0 from it).

Bitmap sources have no order: in intersect form a bitmap in `D` is read first and filters the
bitbm25 sources' rows before they count; in union form its rows are probed when read (it is read
whole once the bound of unseen rows reaches 0, since a bitmap row with no TRUE leaf scores exactly
0 and any row with one appears in that leaf's source).

The best complete row is output once its full tuple `(score, id)` is strictly better than every
bound (rows never seen, and incomplete rows' upper bounds, compared after rounding to `f32`); a tie
at a bound waits, since a row with a lower id may still appear. Every row output is the one the
exhaustive merge returns at that place, bit for bit (the same contributions, replayed in the same
order, rounded once). With a probed scored source in
intersect form, or column keys whose columns don't all belong to one driving source, the scan
collects every candidate and Postgres sorts above it (no pathkeys). With column keys all in one
driving bitbm25 source `s` (intersect only), `s` streams in key order (0b's ordered cursor), the
other driving sources are read first into id sets, and the scan advertises only those column keys:
a later `score` key is the combined score, which `s`'s own order doesn't follow, so Postgres's
Incremental Sort orders each group of equal column values by it.

**Bounded.** 0b's `bounded(k)` is used only in a single-index plan. Multi-source plans use
exhaustive cursors (`cursor()`), which stop lazily when the scan stops.

**Counts and aggregates.** 0b's count and aggregate modes stay single-index. A multi-source
`count(*)` runs Postgres's Aggregate over the scan's rows (each candidate's heap tuple fetched, as
0b's row scan fetches every row it returns). Multi-source paths carry their own
`CustomPathMethods` (`bitbm25 multi`) and `Private.mode = Multi`, so 0b's count and aggregate hooks,
which take `Mode::Row` paths built with 0b's methods, never read one as a single-index plan.

**Cost and choice.** For each form and each driving set, the cost is the sum of each streamed
source's 0b `Estimate` (segments, blocks, matches), each bitmap source's bitmap cost (its
index path's `indextotalcost` only, not the heap part), the candidates' heap fetches
(`index_pages_fetched` over the estimated candidate count, counted once), and for each
probed source `candidates × C_PROBE`, `C_PROBE = 200 × cpu_operator_cost` per probed leaf (an
analysis of the row's field; piece 5 calibrates it, as it does 0b's `c_segment()`, `c_block()`,
`c_row()`). Candidate counts multiply selectivities (independence, 0b's answer (b)) for intersect and
add them (capped at the table's rows) for union. The cheapest plan wins; the matcher scan competes
only where neither form applies (0b's rule).

**Join clauses and outer references** (below) may be leaves of any of these trees: a `==>` with an
outer reference under an `OR` with a local clause is a leaf like any other, in a parameterized path.
**`msm` inside the plan.** `rank_tree`'s block selection skips a block only where the whole plan's
*may-match* test is false, composed over the tree: a leaf's test is its query's (for `AtLeast`,
`msm::block_may_match`; for other nodes, 0a's term presence), `And` is all of its children's, `Or`
and `DisMax` any, and `Not`, `Filter` and `True` always may. So `AT LEAST 2 OF [a b c] OR d` reads a
block holding only `d`. The property test runs whole random trees against exhaustive evaluation.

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
- **Join clause** (`FROM authors a, posts p WHERE p.body ==> a.topics`, or in `JOIN .. ON`): a
  `==>` whose right side holds Vars of other relations is a join clause (in `rel->joininfo`). 0b
  refuses it (`query-unsupported`, "query text from another table"). Two mechanisms make every such
  join plannable and exact:
  - **An operator that evaluates anywhere.** A planner support function on `==>`'s functions
    (`SupportRequestSimplify`, attached by `ALTER FUNCTION .. SUPPORT` in this piece's
    `pg/src/scan/shape.rs`, as Lead's `tin_text_support` binds analysis to `==>`) rewrites a `==>`
    whose right side holds a Var of this query level (`varlevelsup = 0`, by `pull_varnos`, as 0b's
    `leaf()` tests; an outer-level Var is a `LATERAL` reference, which becomes a `PARAM_EXEC` and
    stays an ordinary leaf) of another relation or of its own, into
    `bitbm25.match_bound(left, right, index oid, field int2)` when an eligible index matches the left
    side (decided from the catalog, as piece 4's highlight support function finds its index: the
    relation's bitbm25 indexes, `retired` skipped, partial indexes only when `root` is set and their
    predicate is implied by the query's quals) (0b's eligibility rules; with none, `==>` keeps raising `operator-without-index`, the
    foundation's rule). `match_bound` (`STABLE`) evaluates with the field's analyzers through
    `Matcher::matches_value`, exactly as 0b's per-row leaf evaluation does. So a join node or a
    seqscan filter evaluates it with the index's analysis, and Postgres can plan every join shape it
    supports for a non-equality condition (nested loop with the `match_bound` join filter, over the
    relation's other paths: 0b's when local leaves exist, else Postgres's own); such a row has no
    score. A `FULL JOIN` whose only join condition is a `==>` has no merge- or hash-joinable
    condition, which Postgres refuses for any operator ("FULL JOIN is only supported with
    merge-joinable or hash-joinable join conditions", `joinrels.c`), so it stays Postgres's error and
    the docs give the `LEFT JOIN .. UNION ALL` rewrite.
  - **Parameterized paths for speed and scores.** The tree also takes those join clauses (in their
    `match_bound` form) as leaves, and the hook adds **parameterized** paths
    (`get_baserel_parampathinfo(root, rel, required_outer)` with `required_outer` the referenced
    relations united with `rel->lateral_relids`, which it requires; it fills `ppi_clauses` from
    `joininfo` itself). 0b's refusal of a relation with `lateral_relids` (`plan.rs`) goes. Every leaf
    query expression of a parameterized path is placed in the plan's `custom_exprs` by
    `plan_custom_path` (0b already moves the path's expressions there), never left in
    `custom_private`, because `create_customscan_plan` replaces outer Vars with nestloop parameters
    only in `custom_exprs` and the quals; each outer row rescans. Postgres uses them where its join search allows (a nested loop with the
    referenced relations outside, as for any parameterized index path); where it doesn't (an outer
    join with the searched relation on the preserved side, a join order it rejects), the unparameterized
    plan above runs. A `bitbm25.score` on the relation then needs the parameterized scan: if the plan
    chose another, it raises 0b's `score-unbound`, whose page gives the `LATERAL` form.
  - Selectivity and cost: `match_bound` has a support function answering
    `SupportRequestSelectivity` with `DEFAULT_MATCH_SEL` (0.005, 0b's constant) and
    `SupportRequestCost` with the cost of an analysis per call (`C_PROBE`), so the parameterized scan
    wins on cost where it applies and `score-unbound` doesn't hinge on a default cost. Both live in
    `shape.rs`, so no edit to piece 4's `pg/src/sql.rs`.
  - A relation with `lateral_relids` gets every path parameterized by at least them, its local-leaf
    paths included (Postgres requires it of every path of such a relation).
- **Query text from the same relation** (`body ==> q_col`): the same `match_bound` form, a residual
  atom evaluated per row (0b's `in_tree = false` treatment); no index narrowing, as the text differs
  per row.

Leaves with an outer reference are never implied (0b's `implied`).

### Scores across joined tables

0b binds each `bitbm25.score(x.ctid)` to its relation's scan, so `score(p.ctid) + score(a.ctid)`
already sums two scans (TIN's "Joins with a score on each side", [ps-shapes]). This piece adds the
tests and docs; ordering by the sum sorts above the join (pushing it down is piece 5's).

## Storage and format

None. No section, encoding tag, descriptor field or option is added. `bitbm25.alias` is a function;
the field it defines is an ordinary expression column (0b).

## Feature class and switches

The TINQL constructs, arrays, aliases, dis-max, `match_bound` and parameterized scans are
**query-only** in the foundation's table: no stored bytes, no branch on any path a query without them
takes (the support function returns at once for a `==>` whose right side has no Var). The
multi-source plans are **execution class**: plan choices that cost something when chosen and
compete on cost. Planning work is added only for a tree with leaves on several indexes, or with a
residual atom of a bitmap-source shape (one `create_index_path` per index column it names); a
query with neither plans exactly as today. Two GUCs (`PGC_USERSET`, as 0b's):

- `bitbm25.enable_index_probe` (bool, on): the execution-class switch for bitmap sources; when off,
  residual atoms never become bitmap sources (TIN's `tin.debug_disable_index_probe`) and the plans
  are 0b's. On by default because they only compete on cost; the gate's planning-time workloads
  decide (a default that fails ships off).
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
  row (the two proofs above); every accepted row's score is the oracle's walk over its sources'
  leaf scores over the rewritten tree (sums, dis-max's best child), rounded once.
- Arrays follow SQL's `= ANY` three-valued rules; a parameterized scan returns, per outer
  row, what the same statement with that row's value as a constant returns.

## Errors

New ids, each with its page in `pg/docs/errors/<id>.md` and a row in 0b's `ENGINE_IDS`
(`pg/src/diag.rs`) where the engine raises it:

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `tinql-boost-out-of-range` | 42601 | `^N` with `|N| > 10000` or not finite | TIN's range is 0 to 10000 (negative down to -10000 here); write a smaller factor. DETAIL: the factor as written |
| `tinql-constant-not-whole-query` | 42601 | `^=c` anywhere but around the whole query | wrap the whole query: `'(..)^=c'`; for a constant part, split it into its own `==>` |
| `tinql-at-least-too-wide` | 42601 | span-context `AT LEAST` past 64 combinations or the disjoint-form limit | DETAIL: the combination count; move the `AT LEAST` outside the span, or shorten the list |
| `query-array-form-unsupported` | 0A000 | `==> ALL (..)`, or `==> ANY (..)` whose array references a relation column | rewrite with `unnest`: the page gives the `EXISTS` form for `ANY` and the `ALL` form with its NULL-element caveat |
| `dismax-tie-breaker-out-of-range` | 22023 | `tie_breaker` not a constant in `[0, 1]` | give a constant between 0 and 1 |

(The engine's id for a TINQL syntax error is QL's `tinql-syntax-error`, which 0b maps to
`query-syntax`; "`tinql-syntax`" in this spec means that id.) `tinql-unsupported-construct` keeps its page (other refusals may use it later); `leaves-on-several-
indexes` and `query-unsupported`'s "query text from another table" case are retired (the
`match_bound` form evaluates every join and same-relation query text), and their pages
say since which version they are no longer raised.

## Speed risks and gate workloads

Risks: the additive rule (none: one walk at plan time); `AtLeast` row counting on wide lists; NRA
bookkeeping; probe analysis per candidate; bitmap source discovery at planning (one
`create_index_path` per index column a bitmap-source atom names); a rescan per outer row.

Per-piece gate: as piece 5's spec (`2026-12-04-execution-scale-design.md`, section 1) defines it
for every piece from wave 3 on, a dependency of this spec: the foundation's workloads by instructions
retired (engine: `examples/bench.rs`, `examples/bench_v2.rs`, `scripts/engine-instr.py`; extension:
`bench/gate.py --instr`), each within 1.005× of `main` at this piece's branch point; the decisive
wall-clock gate for wave 3 is piece 5's per-wave run. Added workloads, top 10 and count, 1 and 8 clients, on the Wikipedia corpus, against
pg_search where it has the feature (ratios below 1.0 go to the README and the user with this spec's
recommendation: ship the query-only constructs as they are; the multi-source plans compete on cost,
and their default switch is the gate's to decide):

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

Queries with neither leaves on several indexes nor a bitmap-source residual must show no
planning-time change (planning instructions within 0.5%); a single index plus a btree conjunct is
measured and reported (it now plans the beside-it multi-source paths).

## Tests

- `tests/query_shape.rs` (engine):
  - parser: every boost placement of [lead-book] boost.md, number forms (`^2`, `^1.5`, `^1e3`,
    `^-2`, `^0`, `^10000`), refusals (`^10001`, `^1e5`, `beer ^2`, `beer^`), `^=` placements, every
    `AT LEAST` form and edge of [lead-book] alternatives.md (repeats, `0`, `> len`, percentages
    rounding up, `u32::MAX%`), each error id with its span;
  - weights: `positive_weighted` equals a direct reimplementation of Lead's walk on 10,000 random
    TINQL trees (boosts, repeats, spans, negated relations, fuzzy literals); `pinned_terms`;
  - `msm`: `rows` against per-row counting on random masks; the composed may-match test over whole
    random trees (`AtLeast` under `OR`, `DisMax`, `NOT`, with `*` and `AT LEAST 0` kids) never skips a
    block with a matching row; engine vs oracle on random `AtLeast` leaves, pruned equal to exhaustive;
  - span-context `AtLeast` equal to the brute `Or`-of-`Unordered` through `span::brute`;
  - dis-max with tie-breakers: engine vs oracle, pruned equal to exhaustive.
- `pg/src/shape_tests.rs` (new): every SQL shape of [ps-shapes] and [ps-operator] against plain SQL
  with leaves from `bitbm25::oracle`; every multi-source plan (forced with
  `bitbm25.debug_multi_index` and through cost) equal to the matcher scan and to the single-index
  plan on an equivalent multi-field index (rows equal, scores within one `f32` ulp); NRA top-k equal
  to the exhaustive merge bit for bit, including ties at the cut and negative boosts; arrays with
  NULL elements and empty arrays under `NOT`, `IS FALSE` and `IS UNKNOWN`, on every path (row scan,
  union, intersect probes, EvalPlanQual), including an empty parameter array (matcher plan on a
  text-only index; `False` leaf at execution on an index holding every row, NULL-field rows
  returned); a join clause and a `LATERAL` subquery equal to the per-row constant
  queries, for two- and three-relation joins, `posts p LEFT JOIN authors a ON p.body ==> a.topics`
  (posts preserved: unparameterized, exact rows, `score-unbound` for its score) and `authors a LEFT
  JOIN posts p ON ..` (posts nullable: the parameterized inner scan), never "could not devise a
  query plan", and a `FULL JOIN` on `==>` alone giving Postgres's own refusal;
  `body ==> q_col` from the same row; bitmap sources with lossy pages (tiny `work_mem`); partial-index
  sources; a filter-only bitbm25 index as a filter source; dis-max across two indexes, with and without
  a tie-breaker (scores the oracle's walk over the rewritten tree, plan without NRA); a text-only
  source with `NOT .. ANY($1)` kept out of the driving set; `query-array-form-unsupported`; implied leaves only in driving sources (a probed source's
  leaf stays in the quals and filters rows; EvalPlanQual agrees); the conservative array rule (a
  `NOT .. ANY($1)` on a text-only index plans the matcher; with `$1 = '{}'` it returns NULL-text
  rows).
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
  `AT LEAST 2 OF [t1 t1 t2]`, `AT LEAST 0 OF [t1 t2]` (with an empty-text row), `AT LEAST 100% OF [,
  t1]` and `AT LEAST 67% OF [, t1 t2]` (no rows: the empty item counts), `AT LEAST 4 OF [t1 t2 t3]`,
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
  the matcher scan (`pg/src/scan/matcher.rs`), `cost.rs` (`Estimate`, `estimate`, `c_segment()`,
  `c_block()`, `c_row()`, `bitbm25_match_sel`), `raise_engine`, `ENGINE_IDS`, `view::open_view`.

## File ownership (wave 3)

Owns: `src/query.rs` (after QL merged; foundation "Waves"), `src/tin.rs` (the two productions and
their lowering), `src/msm.rs` (new, one `mod` line in `src/lib.rs`), `tests/query_shape.rs` (new);
in `pg/`: `src/scan/pred.rs`, `src/scan/plan.rs`, `src/scan/exec.rs`, `src/scan/matcher.rs`,
`src/scan/cost.rs`, `src/tinql.rs`, `src/scan/shape.rs` (new: `bitbm25.alias`,
`bitbm25.disjunction_max`, `bitbm25.match_bound`, the support function on `==>` and its
`ALTER FUNCTION .. SUPPORT`, `match_bound`'s selectivity and cost support function, the two GUCs, registered
from one line in `src/lib.rs`),
`src/shape_tests.rs` (new), `t/030_lead_compat.pl`, `t/lead_queries.txt`, `t/032_lead_shapes.pl`
(new), `specs/epq.spec`, the docs pages of its ids, its rows in `src/diag.rs`'s `ENGINE_IDS`; in
open-search-bench, `bench/sql_oracle.py`'s `leaf_rows` and `random_stmt`, and its workload files.
Edits only these elsewhere: in `src/lib.rs`, the `Node` arms (`Node::new` looks through `Boost` in
slots, `AtLeast` arms in `Node::new` and `Node::needs_term`) and `expand`'s `AtLeast`
arm, and `Cursor::contributions` with `Search::with_contributions` (kept only when asked); in
`src/scan.rs`, `Node::eval`'s `AtLeast` arm, `rank_tree`'s block selection (the composed may-match
test) and its recording of contributions; in `src/span.rs` (piece 4's in wave 3), `shape` only
(ignoring `Boost`); in
`src/oracle.rs`, `expand_in`'s `AtLeast` and `Boost`-in-slot arms.

Piece 4 (Functions, same wave) edits none of these, except its `mod` lines in `src/lib.rs` and
`pg/src/lib.rs` and named functions in `plan.rs`,
`exec.rs` and `src/lib.rs` in its part B, which runs after this piece merges (piece 4's spec). In
piece 4's `src/highlight.rs` this piece adds one arm for its new `Query` variant in `leaves()`,
walking `AtLeast`'s kids as an `OR` (so it is never taken for a pattern by the catch-all); piece 4
owns the file, and keeps this arm (every child marks, Lead's rule). In `src/span.rs`, which piece 4
owns in wave 3, this piece edits only `span::shape`.

## Left to the builder

The NRA scheduling (round-robin step sizes, refill sizes); the bit-sliced counter's layout; how
bitmap TIDs and id lists are merged (sorted merge or hash); the probe batch size; EXPLAIN wording;
which `BitmapHeapPath` to take when several tie; the greedy cover's tie handling beyond the order
given.

## Foundation amendment requested

The additive weight rule changes one outcome the foundation states: "One `==>` on a one-field index
scores exactly as today" ("Statistics and scoring", Consequences) holds for every query that names
each term once, but not for one that repeats a term (`apple apple` scores twice today's value). The
foundation says a piece that must change what it freezes "comes back here first", so this spec asks
for revision 5 of the foundation to add, under "Weights and constant scores": *a leaf's weight for a
term is the sum over its positive scoring occurrences of the product of the boosts above each (TIN's
rule, Lead's `compile_scoring_terms`); a query that names each term once scores as today.* The
builder implements the additive rule only once revision 5 carries it; until then, and if the user
declines, `positive_weighted` keeps 0a's first-occurrence rule (the frozen one), everything else in
this spec is unchanged, and these differences from TIN go to the README: `"craft beer"^3 OR (craft NEAR/5 beer)` weighs 3, not 4;
`"to be or not to be"^2` weighs `to` 2, not 4; `ANY (ARRAY['apple', 'apple pie'])` weighs `apple` 1.

## Calls made without the user

1. **TIN's additive weights replace first-occurrence weights** for every leaf, including the
   Python host's `Query::parse`: a term written twice weighs twice. This follows TIN and Lead (and
   Lucene's summing of clauses) and leaves every query that names each term once unchanged. It
   changes today's scores for queries that repeat a term, so it waits for the foundation amendment
   above (the user's decision); until then 0a's first-occurrence rule stays.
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
7. **Scores across indexes are combined from per-leaf unrounded `f64` scores and rounded once**
   (the foundation's rule, dis-max included), not Lead's per-index `f32` sum; they can still differ
   from one multi-field index's score in the last bit when `f64` association moves a sum across an
   `f32` boundary.
8. **`AT LEAST` inside a span is limited** to 64 combinations (and QL's disjoint-form limit), where
   Lead has none; past it the query is refused with a rewrite.
9. **`AT LEAST 0 OF [..]` matches every row with at least one term**, as Lead's `evaluate` does
   (it never matches empty text), though Lead's book says "every document".
10. **Probing other Postgres indexes is on by default** (`bitbm25.enable_index_probe`), as in TIN,
    and only for atoms of the plain index-qual shapes listed; other residuals stay quals.
11. **Multi-source plans don't use bounded cursors or count/aggregate modes**; they stop lazily and
    leave aggregates to Postgres; NRA/TA top-k only without cross-source dis-max and negative weights.
12. **`==>` evaluates anywhere once an index matches its left side** (`match_bound`), so joins and
    per-row query text work as Postgres filters; only the parameterized scan scores; `ALL (..)` and
    relation-dependent `ANY` arrays are refused with an `unnest` rewrite.
13. **Arrays not known at planning, negated on a text-only index, plan the matcher scan.**

## Revision history

The sections below record each round's changes; where a later revision replaced a mechanism
(`Cursor::raw_score`, then `leaf_scores`, then `contributions`; the execution-time matcher switch,
then the planning rule), the body above is current.

## Revision 2: what changed and why

Grok round 1 (NOT ALIGNED, 7 blocking): scores across sources are now the sources' unrounded `f64`
sums (new `Cursor::raw_score`) added and rounded once, the foundation's arithmetic, instead of
Lead's per-index `f32` sum; an empty parameter array under `NOT` switches that execution to the
matcher mode instead of raising (the hint was wrong); array leaves get one per-row not-TRUE rule
(`ArrayLeaf::value`) applied on every path, never 0b's row-independent `unknown` set;
`msm::block_may_match` counts kids that need no term as present; NRA and TA use only upper bounds,
start after every source's first yield and treat exhausted sources; bitmap sources are built from
`IndexClause`s through Postgres's exported path constructors (not `create_index_paths` on a copied
relation), offered beside the single-index plan, and classed execution with their GUC; `AT LEAST 0`
matches only rows with a term, as Lead's `evaluate`. Minors: the all-negative dis-max edge against
Tantivy, the `highlight.rs` arm, `^+2`/`^-.5`, bitmap cost counted once, join leaves under `OR`, the
relative-score shape left to piece 4, the gate cited from piece 5's spec.

## Revision 3: what changed and why

Claude stand-in round 2 (NOT ALIGNED, 7 blocking): dis-max across sources is scored by the host
walking the logical tree over per-leaf `f64` scores (`Cursor::leaf_scores`, opt-in per `Search`, so
default hit lists are unchanged), and `PlanPred` gains `DisMax` and a per-occurrence leaf weight;
implied leaves are per plan (only driving bitbm25 sources' top-level leaves leave the quals); join
clauses and same-relation query text get `match_bound`, an analysis-bound operator that evaluates
anywhere, beside parameterized paths, so no join can fail to plan (and `query-join-unsupported` is
gone); arrays not known at planning, negated on a text-only index, plan the matcher scan; `msm`'s
block test is composed over the whole tree; `AT LEAST p%` counts items with no token, as Lead; the
additive rule is put to the foundation as an amendment with a stated fallback. Minors: NRA/TA only
without cross-source dis-max or negative weights, bounds in the final sum's order, filter-only
bitbm25 indexes as filter sources (the foundation's covering-without-rebuild), lossy pages, `^=` in
`ANY` elements, rewrite boosts not pinned, dis-max warnings, `implied` and row-scan wording, 0b's
cost function names, id→score maps for column keys, multi-source path methods.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 5 blocking): the host's dis-max walk applies the tie-breaker
(`(1 − t)·max + t·Σ`), so a cross-source dis-max scores as the single-source rewrite does; the
additive rule waits for foundation revision 5 and 0a's first-occurrence rule stays until then; an
empty parameter array on an index holding every row becomes a `False` leaf at execution (the
text-only case keeps the matcher plan); parameterized paths unite `rel->lateral_relids` into
`required_outer`, drop 0b's lateral refusal and keep leaf queries in `custom_exprs`; NRA/TA bounds get
a relative margin and round toward `+∞`. Minors: pinning decided on the parsed query, the
unparameterized fallback described, `create_index_path`, `tinql-at-least-too-wide` as 42601, the
test list's empty-array wording.

## Revision 5: what changed and why

Claude stand-in round 4 (NOT ALIGNED, 4 blocking): a source's contribution to an NRA/TA bound is
`next_up` of its last `f32` score (a tied later row can hold a larger `f64`), and NRA also needs
non-negative constants; a text-only source joins the driving set only without a negated non-constant
array conjunct; the host's dis-max walk is 0a's `Eval::score` over the rewritten tree, so the
tie-breaker applies once; `ALL (..)` and relation-dependent `ANY` arrays are refused with
`query-array-form-unsupported` and an `unnest` rewrite, since `SupportRequestSimplify` never sees a
`ScalarArrayOpExpr`. Minors: filter sources beside the single-index plan (the foundation's
covering-without-rebuild case), the additive rule marked conditional throughout, `match_bound` only
for Vars of the query's own level (so `LATERAL` stays a leaf) with its selectivity and cost from its
support function (the dead `JOIN` estimator dropped), every path of a `lateral_relids` relation
parameterized, index eligibility at simplify time, the syntax id, the `LEFT JOIN` tests.

## Revision 6: what changed and why

Codex round 5 (NOT ALIGNED, 5 blocking; the round cap): sources report each leaf's ordered
contributions (`Cursor::contributions`), which the host replays in the oracle's order, so negative
weights can't lose a term to a per-leaf subtotal; a boost never changes span matching (`span::shape`
ignores `Boost`, `slot_like` accepts it); a text-only source drives only if each of its conjuncts
narrows with unknown arrays treated as possibly TRUE, recursively; a combined-score key after
column keys is left to Incremental Sort; a `FULL JOIN` on `==>` alone is Postgres's own refusal, with
a documented rewrite. Minors: stale `ALL` claims removed, revision history marked.
