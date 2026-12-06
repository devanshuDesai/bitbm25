# Query shape (piece 3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** TINQL gains `^N` (negative too), `^=c` and `AT LEAST n[%] OF`; `==>` works under any SQL
shape TIN documents: several `==>` on separate indexes of one table under `AND`/`OR`, beside
btree and other Postgres indexes, with query text from another relation (joins, `LATERAL`, the same
row), over `ANY (..)` arrays; ParadeDB's relevance controls get forms (`bitbm25.alias`,
`bitbm25.disjunction_max`). Exact everywhere: pruned equals unpruned bit for bit, leaf values are
SQL's three-valued values, scores follow the foundation's one-accumulator rule.

**Architecture:**
- *Engine (`src/`).* The parser gains two productions; lowering produces `Query::Boost` (0a's) and a
  new `Query::AtLeast`, which the general path evaluates through `src/msm.rs` (bit-sliced row
  counting, an exact block skip). Searches can report each leaf's ordered score contributions
  (`Search::with_contributions`, off by default) so a host can replay a score across indexes in
  the oracle's order.
- *Extension (`pg/`).* The logical tree (`PlanPred`) gains `DisMax`, array leaves and per-occurrence
  leaf weights. Leaves may sit on several bitbm25 indexes (a *cover*); residual atoms of plain
  index-qual shapes become *bitmap sources* planned through Postgres's own path constructors. A
  multi-source scan (`bitbm25 multi`) intersects or unites its sources' rows by id in heap order,
  probes the rest, replays scores, and streams top-k by Fagin's NRA/TA. The planner hook
  binds each `==>` that a join node or a filter may evaluate (query text from another relation or
  the same row, or any `==>` in a join clause) to its index as `bitbm25.match_bound`, which
  evaluates anywhere; parameterized paths make the join's inner scan score.

**Tech Stack:** Rust 2021, pgrx `=0.20.1`, Postgres 17 and 18, no new crates; Python 3 (open-search-bench).

**Spec:** `docs/superpowers/specs/2026-12-04-query-shape-design.md` (revision 6, in the
`specs-wave34` worktree), with the foundation amendment (revision 5, additive term weights,
approved by the user 2026-12-05). Read it whole before any task; section names in quotes below are
its sections. Gates and piece rules: `2026-12-03-parity-foundation-design.md` ("Gates", "The
pieces", "Waves") and `2026-12-04-execution-scale-design.md` section 1. Code it builds on:
`found-engine-0a` `1cb418b`, `found-ext-0b` `348c6ff`, and wave 2 (query language, analysis,
covering) as merged to `main`. Where code and spec differ, the code wins for names.

## Global Constraints

- **Branches.** bitbm25: `piece-query-shape`, cut from `main` once wave 2 has merged (Task 0), in
  `/Volumes/ExternalData/repos/bitbm25-qs`. open-search-bench: `qs-bench`, cut from `main` after
  wave 2's bench branches merged, in `/Volumes/ExternalData/repos/open-search-bench-qs`. Never
  commit to `main` of either repository; never push.
- **Environment.** Every command below runs with
  `export CARGO_HOME=/Volumes/ExternalData/XDG/cargo PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-qs PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5;`
  at the start of the same command line (tool calls keep no shell state; a variable holding
  `VAR=value` words doesn't word-split in zsh). pg commands run in `pg/`.
  `pgrx-qs` is a copy of a pgrx home no running session uses (ask the parent which wave-2 home is
  idle; `/bin/cp -R` it and rewrite the paths in its `config.toml`); servers on `PGPORT=292$v`
  (29217/29218). Shell: `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls`, `/bin/df`. Downloads and caches
  stay on `/Volumes/ExternalData`.
- **Machine.** 16 GB, falls over under swap: at most three code-running sessions machine-wide; one
  cargo build or `cargo pgrx test` at a time in this session; `memory_pressure | tail -1` before
  heavy steps; test tables ≤ 50k rows, engine corpora ≤ 250k docs; the gate runs (Tasks 9 and 22)
  only on the parent's go.
- **File ownership** (spec "File ownership (wave 3)" plus rulings R3, R4):
  - Owned: `src/query.rs`, `src/tin.rs`, `src/msm.rs` (new), `tests/query_shape.rs` (new);
    `pg/src/scan/{pred,plan,exec,matcher,cost}.rs`, `pg/src/tinql.rs`, `pg/src/scan/shape.rs`
    (new), `pg/src/scan/multi.rs` (new), `pg/src/scan/multi_exec.rs` (new),
    `pg/src/query_shape_tests.rs` (new), `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`,
    `pg/t/032_lead_shapes.pl` (new), `pg/specs/epq.spec` and `pg/expected/epq.out`, the docs pages
    of its ids, its rows in `pg/src/diag.rs`'s `ENGINE_IDS`; open-search-bench's
    `bench/sql_oracle.py` (`leaf_rows`/`leaf_scores`, `random_stmt`), `bench/tinql.py`, their
    tests, and this piece's workload files.
  - Edits only, elsewhere: `src/lib.rs` (`mod msm;`, the `Node` arms, `expand`'s `AtLeast` arm,
    `Plan::new`'s `positional`, `Search::with_contributions`, `Cursor::contributions`, the test
    helper `expanded_by_hand`); `src/scan.rs` (`Node::eval`'s `AtLeast` arm, `Node::may_match`,
    `rank_tree`'s block selection and its recording of contributions); `src/span.rs` (`shape`
    only); `src/oracle.rs` (`expand_in`'s `AtLeast` arm); `src/highlight.rs` (`leaves()`'s
    `AtLeast` arm, piece 4's file); `pg/src/lib.rs` (`mod` lines, one `register_gucs` call),
    `pg/src/scan/mod.rs` (`mod` lines), `pg/src/scan/count.rs` (the leaf-parse and `candidate`
    call sites, `exact_filters`), `pg/src/scan/agg.rs` (Covering's: `exact_filters` and the
    `candidate` call sites only),
    `pg/src/diag_tests.rs` (`engine_ids_mapped`), `pg/src/tinql_tests.rs` (`lead_manifest_here`'s
    counts, `tinql_errors_have_ids`' `a^2` row), `pg/README.md`, `pg/docs/errors/README.md`,
    `bench/det/ab.py` (`STDIN=`, ruling R2).
  - Existing tests that assert what this piece retires, each changed in the task named:
    `tests/contract.rs:117`, `tests/foundation.rs:1409,1450,1473` and `src/query.rs`'s
    `tin_unsupported_constructs` (Task 5),
    `pg/src/tinql_tests.rs:140` (Task 10), `pg/src/plan_tests.rs`'s `query_from_another_table`
    (Task 14) and `lateral_placeholder_refused` (Task 15), `pg/src/plan7_tests.rs`'s
    `leaves_on_two_indexes_refused` (Task 16); `pg/src/tree_tests.rs`'s `node_round_trip` and
    `pg/src/testing.rs`'s `test_tree_round_trip` take the new tree fields (Tasks 12, 13, 15, 16).
- **Contract.** `pg/` calls only the engine's public API. A missing engine capability is added in
  `src/` by this piece's engine tasks, never worked around in `pg/`.
- **Diagnostics.** Every refusal goes through `diag::Diag` (pg) or `crate::refused` (engine): a
  stable id, a real SQLSTATE (never `XX000` for a user error), a byte span when it is in query
  text, a HINT that ends `See bitbm25 error <id>.`, and a page `pg/docs/errors/<id>.md`.
- **Exactness.** Pruned equals unpruned bit for bit; scores equal the oracle's walk (one `f64`
  accumulator, depth-first, dis-max adds its best child, one rounding); every leaf value Postgres
  reads equals SQL's evaluation of that `==>` on the row; Postgres rechecks every restriction.
- **Speed.** A query with neither leaves on several indexes nor a bitmap-source residual plans and
  runs as on the branch point: no new work in planning (`==>` has no support function; the hook binds only
  `==>`s in join clauses or with same-row query text, ruling 26), nothing new per row on the
  single-index execution paths beyond the array-leaf test in `Inner::store` (one predictable
  branch per stored leaf, measured by the gate), no
  change to default searches (`with_contributions` off), the composed block test only for plans
  holding an `AtLeast`. Judged by Task 22's planning instructions (≤ 1.005) and Tasks 9/22's
  workload instructions (≤ 1.010).
- **Storage.** No format change: no section, tag, descriptor field or option.
- **Plan encoding.** Every field this piece adds to `Tree`, `LeafEntry`, `PlanPred` or `Private`
  is carried by their `encode`/`decode` (and `display` where EXPLAIN shows it); 0b's round-trip
  test (`tree_tests.rs`'s `node_round_trip` through `testing.rs`'s `test_tree_round_trip`) gains a
  query exercising the field in the task that adds it.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Interfaces assumed from wave 2

Written against wave-2 specs, plans and branches as of 2026-12-05; Task 0 checks each against
merged `main` and ledgers every rename (the plan's refresh pass).

1. **Query language, engine half** (`piece-query-language`, rebased onto 0b `348c6ff`):
   `Query::{Span, Unscored, Range, AnyTerm}`, `Span` and its variants, `Span::{each_positive,
   slot_queries, compile, each_query}`, `span::{shape, keep_groups, brute}` and `Prog::eval`,
   `Query::{slot_like, each_pattern, each_span, pattern_count, clear_src}`,
   `TinqlOptions::for_field`, `Query::parse_tin_field(analyzer, gaps, text, &opts)`; in `src/tin.rs`
   the `Lexer` (`boost()`, `T::Comma`), `Ast`, `Parser::{base, list}`, `Lower::{boolean, span}`,
   `unsupported()`; its ruling 5 (disjoint-form `Unordered` ≤ 6 children); `positive_weighted`
   **additive** (0a's revision-5 rule) and walking spans through `Span::each_positive` after the
   rebase (the coordinator's order to QL).
2. **Query language, pg half** (addendum Tasks 10-17, being built): `crate::tinql::parse(field:
   &FieldSpec, text) -> io::Result<Query>` and `tinql::register_gucs()`; `pred::Inputs { values,
   desc, field_of, fields }` (ruling 19); `exec::engine_pred(..) -> (Pred, BTreeSet<u16>,
   Vec<Option<usize>>, LeafTexts)` and `LeafTexts::raise`; one parse path in
   `Inner::evaluate_leaf` (ruling 28); `_PG_init` calling `MarkGUCPrefixReserved("bitbm25")` after
   every bitbm25 GUC is defined (ruling 32); `pg/src/tinql_tests.rs` with `lead_manifest_here`
   (its `same`/`superset`/`refused`/`error` minimum counts) and the manifest's `only=` field
   (ruling 29); `pg/t/031_positions_hint.pl`; open-search-bench `bench/tinql.py` (`parse`, `lower`,
   `matches`, `scoring_terms`) and `bench/sql_oracle.py`'s `leaf_scores(values, query, gaps,
   transpositions)`.
3. **Analysis** (`piece-analysis`): per-column opclass options `tokenizer = 'ngram', min_gram,
   max_gram` and `FieldSpec.search_analyzer` (used by Task 11's alias test).
4. **Covering** (`piece-covering`): owns `pg/src/scan/pred.rs` in wave 2 (new filter kinds may be
   added to `FilterKind`/`PlanPred::Filter`); `pg/src/scan/count.rs` and `agg.rs` take a path only
   when `methods == plan::PATH_METHODS && mode == Mode::Row` (0b's test, kept); open-search-bench
   `random_stmt`/`compare`/`make_table` after its changes.
5. **Gate tooling.** `examples/bench.rs` with `MODE`, `WARM`, `REPS` and in-process
   `instructions\t` lines (Analysis's version); `examples/bench_v2.rs` with `ONLY`, `LOOP`, `SEG`;
   `bench/det/` (0a's); open-search-bench `bench/gate.py`'s `_setup` tables (`two_field`,
   `sparse_t`, the clean and churned tables). If piece 5's `bench/gate.py --instr` lands first in
   wave 3, Task 22 also reports its numbers; the judged ones stay Task 22's.

## Rulings (decisions the spec leaves open, or departures from its wording)

1. **Gate thresholds** (the parent's instruction for this run, matching Analysis's
   `engine-instr.py`): workload instructions ≤ 1.010 of the branch point, builds ≤ 1.03, planning
   instructions of queries this piece must not touch ≤ 1.005 (spec "Speed risks"). Judged: the
   engine's six `bench.rs` workloads and build, `bench_v2`'s workloads present at both revisions;
   the extension's deterministic workloads (today's eight at one client: top 10 and count × OR and
   AND × clean and churned; two-field; sparse) and its build. The spec's added workloads are
   measured and reported (instructions at head, the branch point's equivalent where one exists);
   8-client runs and pg_search ratios belong to the parent's per-wave wall-clock gate.
2. **The extension gate counts single-user backends.** `bench/det` measures whole processes, and a
   server's backend is not the measured child, so each workload runs in `postgres --single` (one
   process, no autovacuum or background writer) under `bench/det/measure` with fixed seeds. The
   SQL goes on stdin: `bench/det/ab.py` gains a leading `STDIN=<file>` word (popped like
   `VAR=value`, opened as the command's stdin), backward compatible.
3. **Tests go in `pg/src/query_shape_tests.rs`.** 0b already has `pg/src/shape_tests.rs` (index
   shapes), the name the spec gives as new.
4. **Two new pg files, `scan/multi.rs` (cover, sources, forms, paths, costs) and
   `scan/multi_exec.rs` (the merge, probes, replay, NRA/TA).** They fall under the spec's
   ownership of `plan.rs`/`exec.rs` and keep piece 4 part B's and piece 5's named-function edits in
   those files from colliding with this piece's additions. The multi-source scan reuses 0b's scan
   state (`exec::Inner`) through a new `exec::Mode::Multi`, so `bitbm25.leaf`, `bitbm25.score`,
   EvalPlanQual and rescans work unchanged.
5. **`bitbm25.alias` is a pgrx (C-language) function**, not `LANGUAGE sql`: Postgres inlines SQL
   functions, which would turn `bitbm25.alias(description, 'grams')` back into `description` in
   both the index definition and the query.
6. **Contributions are `f64`** (`Cursor::contributions(&self) -> &[Vec<f64>]`): 0a's `term_score`
   adds `w · (f32 term score)` in `f64` for a weight that doesn't fold into idf (negative, 0, or
   outside [2^-20, 2^20]), which no `f32` holds; the spec's "`f32` contribution" would lose bits.
7. **`with_contributions` runs the general path** (`rank_tree` with leaf results), the one place
   contributions are recorded; the one-leaf fast shapes and `union_weights` are skipped for such
   searches (only multi-source plans ask). Recording is a separate pass over the kept row's leaves
   (`Scan::contributions_of`), so `score_node` and default searches don't change.
8. **A boost on a non-slot span operand distributes into its slots** (`("big bad")^2 NEAR/5 x`:
   each `Slot(q)` becomes `Slot(Boost(q, 2))`, `AllAt` members likewise). `Span` gets no variant
   (spec), and the additive rule gives the same weights (a product of the boosts above each
   occurrence).
9. **Span-context `AT LEAST` weighs each written item once** (Lead: `SpanExpr::for_each_term`
   visits an `AtLeast`'s children once; its tests pin `(AT LEAST 2 OF [be be or]) NEAR/3 to` →
   `be, be, or, to`). In the lowered combinations, every copy of an item after its first is wrapped
   in `Unscored` (its `src` the item's span, so an expansion limit hit in a copy points at the
   item), so `positive_weighted` and `pinned_terms` see each written item
   exactly once; `span::shape` strips `Unscored` and `Boost` wrappers (neither changes which
   positions a slot matches), so a scored item and an unscored copy of an equal item still group
   as structurally equal (`[a b a]`'s combination {0, 2} needs two distinct `a`s).
10. **A whitespace-delimited run of only commas inside an `AT LEAST` list is an item that matches
    nothing and counts** (Lead's `split_comma_separated_alternatives` gives `MatchNone`; the spec's
    `[, t1]` and `[, t1 t2]` lines); commas inside or touching a word separate (`[a,b]`, `[a,,b]`,
    `[beer,]`). The lexer marks `T::Comma { alone }`. Other lists keep QL's lexing (an OR list's
    rows don't change; `ALL OF [t1 , t2]` stays as QL lowers it, reported to the parent as a QL
    difference from Lead).
11. **An `AT LEAST` whose every item dropped out (stopwords) drops out itself**, as a QL list does.
12. **Only the 64-combination limit refuses a span-context `AT LEAST`.** The spec's second limit
    (QL's disjoint form, ≤ 6 children under a gap filter) never applies: QL's `Prog::add` compiles
    an `Ordered`'s children and a gap-read `Unordered`'s children with `gap_read = false`, `NEAR`/
    `THEN` lower to a two-child `Gaps{..}`, and phrase slots sit in an `Ordered` chain, so no gap
    filter reads a combination's `Unordered` (`ALL OF [7 items] NEAR/3 x` compiles in QL too).
    The copies' patterns do count toward QL's 64 patterns a query, refused with this id and its
    span (Task 6). `Query::check` stays the backstop.
13. **The weights test uses 0a's arithmetic** (each `f32` factor widened, products and sums in `f64`
    in occurrence order), not Lead's `f32` products: TIN's scores are a non-goal.
14. **`match_bound(document, query, index oid, column int2)`: `column` is the index key column
    (1-based)**, not an engine field number: a jsonb path's field number can change as paths are
    discovered. At call time the column resolves to its text field, or for a jsonb path expression
    to the index-level settings, as 0b's leaves do. Two overloads (`text`, `text[]`). It is
    callable by anyone with any oid, so it opens the index with `try_relation_open` (a missing oid
    → 42704 `index-not-found`, a new id with its page) then 0b's `am::open_bitbm25_index` checks
    (a non-bitbm25 oid → 0b's `not-a-bitbm25-index`, never read as a metapage), under
    `AccessShareLock`; a `column` that is not a key column or not a text field → 22023
    `invalid-input` naming it; which it
    holds to the statement's end (a cached generic plan takes no index lock of its own). Each call
    site caches (in `fn_extra`) the index's field settings for the statement (REINDEX, the only
    thing that changes them, conflicts with that lock) and the matchers of the last 16 query texts
    it saw (an outer relation's text changes on every call).
15. **The dis-max tie-breaker is rewritten in the tree builder** (registry copies with
    `LeafEntry.copy_of`), not in `to_engine`: the host's score walk and `engine_leaf_indexes` need
    the copies in the logical tree.
16. **Sources are recorded on the tree's atoms**: `LeafEntry.source: u8` and `PlanPred::Filter.src:
    u8` (0 in single-index trees); bitmap atoms stay `PlanPred::Residual` and are named by their
    clause in `MultiPlan.sources`.
17. **Query text from the same row** is a `match_bound` residual that Postgres evaluates; no
    `bitbm25.leaf` is involved.
18. **`tinql-unsupported-construct`'s HINT returns to 0b's generic one**: no construct fires it now.
19. **NRA/TA are chosen at planning from what is known** (no cross-source `DisMax`, every
    `LeafEntry.weight ≥ 0`); if at execution a parsed query holds a negative weight or constant
    (`'x^-1'` from a parameter), the scan collects every candidate and sorts them itself by
    `(score, id)`: the advertised order holds, exactly.
20. **`Descriptor` holds every row iff it has a keyword, typed or jsonb column**
    (`pred::holds_every_row`), the spec's "(any keyword, typed or jsonb column)".
21. **Retired ids' pages** (`leaves-on-several-indexes`, `query-unsupported`'s join case) say
    "not raised since query shape (piece 3)"; the release number is packaging's (piece 5).
22. **TIDBitmap iteration is version-specific**: Postgres 17's `tbm_begin_iterate`/`tbm_iterate`
    and 18's `tbm_begin_private_iterate`/`tbm_private_iterate` with `tbm_extract_page_tuple`
    (`#[cfg(feature = "pg17")]`/`"pg18"`).
23. **`bitbm25.enable_index_probe` ships on** unless Task 22's probe workloads (`body ==> 'x' AND
    author_id = 42` at 0.01% and `body ==> 'x' AND author_id < N` at 50%, top 10 and count,
    planning plus execution) cost more than 1.010× with it on than off; then it ships off and the
    README states the cost.
24. **The dis-max tie-breaker may be any value the scan evaluates once** (a `Const`, a `Param`, a
    stable expression without Vars), checked at execution start (22023
    `dismax-tie-breaker-out-of-range` outside `[0, 1]` or NULL). The spec refuses a parameter at
    planning, but a custom plan turns `$1` into a `Const`, so a prepared statement would work five
    times and fail on the sixth (the generic plan). A `Const` is folded at planning (`t = 0` →
    `DisMax`, `t = 1` → `Or`); otherwise the general rewrite is planned with each copy's factor
    (`1 − t` or `t`) applied by `to_engine` (`LeafEntry.tie`).
25. **`tinql::parse` returns the weighting** (`parse_tin_leaf`, as the spec says of QL's `parse`):
    every parse site takes it, sites that only match drop it, so a `^=c` query text never depends
    on the plan (a `match_bound` filter, a recheck, an estimate). Only `ANY` elements use
    `tinql::parse_element` (`parse_tin_field`), which refuses `^=`.
26. **`==>` is bound to its index by the planner hook, not by a support function on `==>`.** The
    spec attaches a `SupportRequestSimplify` function to `==>`'s functions. Postgres would then
    call it (a syscache lookup, `fmgr_info`, a pgrx guard) for every `==>` in every query, a
    planning cost on the very queries Goal 5 says must not pay (judged at ≤ 1.005 by Task 22),
    and it would still leave two cases unbound: a constant-text `==>` beside a joined one
    (`p.body ==> a.topics OR p.title ==> 'x'`), and an outer-join `ON` or anti-join qual that names
    only the searched relation (`posts p LEFT JOIN authors a ON a.id = p.author AND p.title ==>
    'x'`, `NOT EXISTS (.. WHERE a.id = p.author AND p.title ==> 'x')`), which Postgres puts in
    `joininfo` as a bare `OpExpr`. A join node evaluating any of these calls the operator, which
    raises `operator-without-index`, depending on the plan chosen. So `set_rel_pathlist`, which
    already walks `rel->joininfo` for `==>` (0b), binds in place (`shape::bind_matches`), before any
    join is planned: every `==>` `OpExpr` in `rel->joininfo`, and every `==>` in
    `rel->baserestrictinfo` whose query text holds a Var of this level (query text from the same
    row), whose document is a column of an eligible index of `rel` (0b's rules with the
    `IndexOptInfo`: `retired` skipped, `predOK` for partial indexes, `index-settings-conflict`), is
    replaced by `bitbm25.match_bound(left, right, <lowest eligible oid>, <column>)`. The document is
    matched to the index on a copy with every nulling bit removed (`remove_nulling_relids` over the
    query's relids) and no-op PlaceHolderVars stripped, as piece 4's highlight lookup does:
    `match_index_to_operand` matches only a Var with no `varnullingrels`, and Postgres 16+ adds
    clones of an outer join's qual whose Vars carry the lower join's nulling bit; the original
    expression stays `match_bound`'s argument (STRICT, so a NULL-extended row gives NULL, as `==>`
    does), and every clone is bound. Where: each RestrictInfo's `clause` is rewritten at any depth
    by an expression mutator (a bare `==>`, or under `OR`, `CASE`, `IS NOT FALSE`, a function) and
    assigned back; its `orclause` is walked by hand (the mutator doesn't take RestrictInfo nodes),
    each leaf sub-RestrictInfo's `clause` rewritten the same way; the RestrictInfo objects, their
    relids and the lists holding them stay, and every touched RestrictInfo's (sub-RestrictInfos'
    included, which `clause_selectivity` recurses into) cached `norm_selec`, `outer_selec` and
    `eval_cost` are reset so `match_bound`'s own selectivity and cost apply. When `rel`'s join or
    same-row clauses hold a `==>` (only then: no work for other relations), every bitbm25 index of
    `rel` (retired ones included, as 0b's `choose_index` does, so that un-retiring replans) joins
    `root->glob->relationOids`. A `==>` the bind can't place (no eligible index) stays
    the operator; one with a Var in its query text that still reaches the tree builder as a
    top-level clause gets 0b's per-row `in_tree = false` treatment, never a once-per-scan text. Gains: no cost for a query whose relations' join clauses hold no
    `==>` (0b already walks them), exact partial-index eligibility (`predOK` instead of a syntactic
    implication at simplify time), and piece 4's highlight support function still sees `==>` in
    the quals. Lost against the spec: a `==>` with a Var in its query text outside the quals (a
    target list, `HAVING`, `ORDER BY`, a window expression, `RETURNING`, a `MERGE` action's
    condition) keeps raising `operator-without-index`, as in 0b, and so does a `==>` inside a
    correlated subquery that isn't pulled up whose *document* is the outer row's (it arrives as a
    Param); and a same-row bind leaves
    `rel->baserestrictcost` and the paths Postgres built before the hook costed with `==>`'s cost
    (an estimate only). The spec's "never
    edits the restriction lists" is about bitmap sources and still holds. Reported to the parent.
27. **A constant-array `==> ANY` in a join clause is refused** (an outer join's `ON` or an
    anti-join qual naming only the searched relation, which Postgres keeps in `joininfo`): the
    spec refuses only arrays that reference a relation column; this shape has none, but nothing
    binds it (`match_bound` takes one query text) and a join node would call the operator. It is
    `query-array-form-unsupported` with its own message (Task 12) and the rewrite (an `OR` of `==>`,
    or `WHERE`), never a plan-dependent `operator-without-index`.

## Review Focus

1. **Leaf values in multi-source plans under NULLs and arrays.** A row absent from a union
   source takes UNKNOWN or FALSE by its field's NULL test, or `ArrayLeaf::value`; `IS UNKNOWN` and
   `IS FALSE` over each leaf agree with SQL on every path. Tests: `union_not_true_values`,
   `any_three_values` (Tasks 12, 17).
2. **NRA/TA output order is the exhaustive merge's, bit for bit**, ties at the cut included, and
   a negative weight never reaches a bound. Tests: `nra_equals_exhaustive`, `ta_equals_exhaustive`,
   `negative_boost_falls_back` (Task 19).
3. **Binding `==>` costs nothing for ordinary queries, and every join plans with any join
   method.** No `match_bound` without a joined or same-row query text or a `==>` in a join clause;
   `FULL JOIN` gives Postgres's own error; a `LEFT JOIN` with the searched relation preserved runs
   unparameterized; bare `==>` quals in `joininfo` are bound. Tests: `no_rewrite_without_vars`,
   `join_clauses_under_every_join_method`, `left_joins`, `full_join_is_postgres_refusal` (Tasks 14,
   15).
4. **`AT LEAST` counting and weights.** Commas, punctuation and stopwords count as the spec says;
   a span-context item weighs once however many combinations hold it; `tinql-at-least-too-wide`
   fires exactly past 64 combinations. Tests: `at_least_forms`, `lowering_at_least`,
   `weights_examples`, `at_least_too_wide_agrees_with_compile` (Tasks 5, 6).
5. **Lossy bitmap pages and partial indexes as sources.** Tests: `bitmap_lossy_pages`,
   `bitmap_shapes` (Task 18).
6. **Nothing else plans differently.** Test: `single_index_plans_unchanged` (Task 16); gate:
   Task 22's planning workloads.

---

## Files

Engine (`src/`): `msm.rs` (new: Task 1), `query.rs` (Tasks 2, 4, 6), `tin.rs` (Tasks 5, 6),
`lib.rs` (Tasks 1, 2, 7), `scan.rs` (Tasks 2, 3, 7), `span.rs` (Task 4), `oracle.rs` (Task 2),
`highlight.rs` (Task 2); `tests/query_shape.rs` (new: Tasks 2-8); `examples/bench_v2.rs` (Task 9).

Extension (`pg/`): `src/tinql.rs` (Task 10), `src/scan/shape.rs` (new: Tasks 11, 13, 14),
`src/scan/pred.rs` (Tasks 10, 12, 13, 15, 16), `src/scan/plan.rs` (Tasks 12, 13, 15, 16, 18),
`src/scan/exec.rs` (Tasks 10, 12, 15, 17), `src/scan/multi.rs` (new: Tasks 16, 18, 19),
`src/scan/multi_exec.rs` (new: Tasks 17-19), `src/scan/matcher.rs` (Tasks 12, 17),
`src/scan/cost.rs` (Tasks 10, 16, 18), `src/scan/count.rs` (Task 12), `src/diag.rs` (Task 10),
`src/query_shape_tests.rs` (new: Tasks 10-19), `t/lead_queries.txt` and `t/030_lead_compat.pl`
(Task 10), `t/032_lead_shapes.pl` (new: Task 20), `specs/epq.spec` (Tasks 17, 18), `docs/errors/*`
(Tasks 10, 12, 13, 20), `README.md` (Task 20).

open-search-bench (`qs-bench`): `bench/tinql.py`, `bench/sql_oracle.py`, `tests/test_tinql_oracle.py`,
`tests/test_sql_oracle.py` (Task 21); `bench/qs_det.py` (new: Task 22's workload and table script).

---

## Task 0: Pre-flight (the refresh pass)

- [ ] **Step 1:** When the parent reports wave 2 merged, cut `piece-query-shape` from `main` into
  `/Volumes/ExternalData/repos/bitbm25-qs` and `qs-bench` into
  `/Volumes/ExternalData/repos/open-search-bench-qs`. Record the branch point's hash in the ledger
  (`.superpowers/sdd/2026-12-04-query-shape/progress.md`): it is the gate's baseline.
- [ ] **Step 2:** Check every item of "Interfaces assumed from wave 2" against the merged code
  (`grep` the names). For each difference, ledger `Ruling (refresh): <assumed> is <actual>` and use
  the actual name in every task. In particular confirm `positive_weighted` is additive and walks
  `Span::each_positive` (test: `apple apple` weighs 2 and `(apple NEAR/5 pie) NOT ENCLOSES apple`
  weighs `apple` 1, `pie` 1); if not, stop and tell the parent (a wave-2 merge defect).
- [ ] **Step 3: Run the baseline suites** at the branch point:
  `cd /Volumes/ExternalData/repos/bitbm25-qs && cargo test` → every suite `ok`;
  `cd pg && PGPORT=29218 ./check.sh 18` → pgrx all pass, isolation all pass, TAP `PASS`
  (030 skipped without `LEAD_PORT`). Record the counts in the ledger.
- [ ] **Step 4: Commit** the ledger only: `ledger: query shape pre-flight at <hash>`.

---

## Milestone A: Engine

### Task 1: `src/msm.rs`

**Files:**
- Create: `src/msm.rs`
- Modify: `src/lib.rs` (`mod msm;`)
- Test: unit tests in `src/msm.rs`

**Interfaces:**
```rust
/// Whether a block can hold a row matching `AT LEAST min` of the kids: `present[k]` is kid k's own
/// may-match test in the block (for a kid that needs a term); `free` counts the kids that need no
/// term (they may match anywhere).
pub(crate) fn block_may_match(present: &[bool], free: u32, min: u32) -> bool;
/// The rows of a 64-row word where at least `min` of `masks` are set (bit-sliced counter:
/// ⌈log2(len+1)⌉ adders, then one compare); `min == 0` → `!0`; `min > masks.len()` → 0.
pub(crate) fn rows(masks: &[u64], min: u32) -> u64;
/// Whether every row an `AT LEAST min` node matches holds a term: `min` > the kids needing none.
pub(crate) fn needs_term(kids_need: &[bool], min: u32) -> bool;
```

- [ ] **Step 1: Write the failing tests:**
  - `rows_equals_counting`: 20,000 cases from a xorshift seeded 7: `len` in `0..=70`, `min` in
    `0..=len + 1`, each mask's bits set with probability 1/64, 1/2 or 63/64 (chosen per case);
    `rows(&m, min)` equals the per-bit count `≥ min`. Fixed cases: `rows(&[0b1011, 0b0110, 0b1100], 2)
    == 0b1110`; `rows(&[], 1) == 0`; `rows(&[x], 1) == x` for x = `0x8000_0000_0000_0001`;
    `rows(&[!0; 64], 64) == !0`; `rows(&[0b1, 0b1], 0) == !0`.
  - `block_may_match_cases`: `(&[true, false, false], 0, 2)` → false; `(&[true, true, false], 0, 2)`
    → true; `(&[true, false, false], 1, 2)` → true; `(&[], 0, 0)` → true; `(&[false], 0, 1)` → false.
  - `needs_term_cases`: `(&[true, true], 1)` → true; `(&[true, false], 1)` → false;
    `(&[true, false], 2)` → true; `(&[false, false], 2)` → false; `(&[true], 0)` → false.
- [ ] **Step 2: Run** `cargo test --lib msm::` — fails to compile (no module).
- [ ] **Step 3: Implement** the three functions (layout of the counter left to the builder).
- [ ] **Step 4: Run** `cargo test --lib msm::` → `test result: ok. 3 passed`.
- [ ] **Step 5: Commit** `msm: row counting and block tests for AT LEAST`.

### Task 2: `Query::AtLeast` through the engine

**Files:**
- Modify: `src/query.rs`, `src/lib.rs`, `src/scan.rs`, `src/oracle.rs`, `src/highlight.rs`
- Create: `tests/query_shape.rs`

**Interfaces:**
```rust
// src/query.rs (Query stays #[non_exhaustive])
/// TRUE where at least `min` kids match; `min = 0`: where the field holds at least one term
/// (empty text never matches, as `AnyTerm`). Every positive term of every kid scores where present.
AtLeast { min: u32, kids: Vec<Query> },
// src/lib.rs
enum Node { /* .. */ AtLeast { min: u32, kids: Vec<Node> } }
```
Every walk over `Query` gets an explicit `AtLeast` arm; these have catch-alls that would silently
mishandle it and are named here: `positive_terms` and `positive_weighted` (walk every kid),
`deeper_than`, `dispose`, `clear_src`, `each_pattern`, `each_span` (kids), `check_at` (kids at
`depth + 1` with `not_ok = false`, so a bare `Not` kid is refused; `all_inside` walks kids),
`slot_like` (false), the `Matcher`'s `eval` (evaluates every kid, in order, with no short-circuit,
since the `Matcher` hands out its prebuilt patterns in walk order, then counts the matching ones ≥
`min`; `min = 0`: the row has a term), `leaf_path` (false), `lib.rs`'s `expand` walk (its `pattern =>` catch-all would take it for
a pattern), `expanded_by_hand`, `Plan::new`'s `positional` (any kid), `oracle::expand_in`,
`highlight::leaves` (kids as an `OR`). `Node::new` → `Node::AtLeast { min, kids }` (kids through
`Node::new`, so every positive term is a plan term); `Node::needs_term` → `msm::needs_term`;
`Node::remap`; `Node::eval` → `min == 0`: `positional(&PosNode::AnyTerm, !0)`, else
`msm::rows(&kid_masks, min)`.

- [ ] **Step 1: Write the failing tests** (`tests/query_shape.rs`; `segment()` and `id()` copied
  from `tests/query_language.rs`; whitespace analyzer, positions on):
  - `at_least_matches_as_counting`: rows 0 `a b`, 1 `a`, 2 `c`, 3 `` (empty), 4 `b c d`, 5 NULL.
    `AtLeast{2,[a,b,c]}` → {0, 4}; `AtLeast{1,[a,b]}` → the rows of `Or[a,b]`; `AtLeast{0,[a,z]}`
    → {0, 1, 2, 4}; `AtLeast{4,[a,b,c]}` → {}; `AtLeast{2,[a,a,c]}` → {0, 1} (repeats count).
    Each through `count`, `for_each` and `top_k(10)`, equal to `oracle::search`; row 0's score for
    `AtLeast{2,[a,b,c]}` equals `Or[a,b,c]`'s bit for bit.
  - `at_least_hand_built_random_equals_oracle`: 2,000 leaves seeded 11 (`AtLeast` nested under
    `And`, `Or`, `Not` beside a positive kid, kids holding phrases, `Unscored(AnyTerm)`, nested
    `AtLeast` with `min` 0..=len+1) over 3,000 rows of terms t0..t30 with NULL and empty rows:
    `count`, `for_each`, `top_k(10)` equal `oracle::search`; `top_k(10)` equals
    `oracle::top_k_exhaustive` bit for bit.
  - `at_least_checks`: `AtLeast{1,[Not(a)]}` → `InvalidInput` "NOT must sit in an AND with a
    positive term"; `AtLeast{1,[All]}` → refused ("`All` ... may only be a leaf's whole query");
    65 nested `AtLeast{1,[..]}` → id `query-too-deep`.
  - unit `at_least_needs_term` (`src/lib.rs`): `AtLeast{2,[a, AnyTerm, b]}` needs a term (2 > 1
    free); `AtLeast{1,[a, AnyTerm]}` doesn't; `AtLeast{0,[a]}` doesn't.
- [ ] **Step 2: Run** `cargo test --test query_shape at_least` — fails to compile.
- [ ] **Step 3: Implement** the variant and every arm listed above.
- [ ] **Step 4: Run** `cargo test` → every suite `ok` (the existing suites unchanged).
- [ ] **Step 5: Commit** `engine: Query::AtLeast on the general path`.

### Task 3: The composed block test in `rank_tree`

**Files:**
- Modify: `src/scan.rs`
- Test: `tests/query_shape.rs`

**Interfaces:**
```rust
impl Node {
    /// Whether a block can hold a matching row, from which plan terms occur in it: Term its
    /// presence; Phrase all its terms; Span its presence formula's; AnyTerm, All, Not true; And
    /// all; Or any; AtLeast `msm::block_may_match` over its kids (a kid needing no term is free).
    pub(crate) fn may_match(&self, present: &dyn Fn(usize) -> bool) -> bool;
    pub(crate) fn has_at_least(&self) -> bool;
}
/// The whole plan's test: a leaf's node's; And all; Or and DisMax any; Not, Filter, True true.
fn plan_may_match(n: &PNode, plan: &PredPlan, present: &dyn Fn(usize) -> bool) -> bool;
```
In `rank_tree`, once per call: `let msm = plan.leaves.iter().any(|l| l.node.has_at_least());`;
per block, after 0a's `lazy` skip: `if msm && !plan_may_match(&plan.root, plan, &|j| rows_of[j]
.get(i).is_some_and(|&m| m != 0)) { continue; }` (`rows_of[j]` is empty for a term absent from the
segment: absent). Plans
without an `AtLeast` take exactly 0a's branch (ruling: the composed test is exact but changes which
blocks reach `tri`, so it stays off where it isn't needed). Bounds are untouched.

- [ ] **Step 1: Write the failing test** `may_match_never_skips_a_match`: 2,000 random trees seeded
  13 over 20,000 rows (blocks of 64 rows; terms placed so that some blocks hold only one term):
  `AtLeast` under `Or`, `DisMax`, `Not`, with `Unscored(AnyTerm)` and `AtLeast{0,..}` kids, beside
  filters; plus the fixed `Or[AtLeast{2,[a,b,c]}, d]` on a corpus whose block 3 holds only `d`
  (its rows must come back). `top_k(10)`, `cursor()` and `count` equal `oracle::search`; pruned
  equals exhaustive bit for bit. (Before the change it passes; it is written first so the change is
  checked against it: run it once green, then implement, then again.)
- [ ] **Step 2: Run** `cargo test --test query_shape may_match` → ok (pre-change baseline).
- [ ] **Step 3: Implement** `may_match`, `has_at_least`, `plan_may_match` and the skip.
- [ ] **Step 4: Run** `cargo test --test query_shape` and `cargo test --release --test
  foundation` → ok.
- [ ] **Step 5: Commit** `scan: skip blocks no AT LEAST can match in`.

### Task 4: Boosts inside spans; `pinned_terms`

**Files:**
- Modify: `src/query.rs` (`slot_like` accepts `Boost`; `Query::matches`'s slot test and every
  slot reader look through `Boost`; `pinned_terms`), `src/span.rs` (`shape` strips `Boost` and
  `Unscored` wrappers, ruling 9)
- Test: `tests/query_shape.rs`, unit tests in `src/query.rs`

**Interfaces:**
```rust
impl Query {
    /// The positive terms with at least one scoring occurrence under an explicit `Boost` (TIN's
    /// `explicitly_boosted`: `^1.0` counts). Piece 4's elision keeps them.
    pub fn pinned_terms(&self) -> std::collections::HashSet<&str>;
}
// span.rs: shape(s) = format!("{:?}", s with every Boost and Unscored wrapper in a slot or AllAt
// member taken off), so `(a^2 AND a) WITHIN 2` groups `a` twice, as written, and an unscored
// AT LEAST copy groups with the scored item it copies. (keep_groups still keeps apart children that
// differed before expansion: a term `ab` and a pattern `ab*` have different cores.)
```
`Node::new`'s `slot_terms` and `expand`'s slot walk already look through `Boost`; a test pins it.

- [ ] **Step 1: Write the failing tests:**
  - `boost_in_slot_matches_as_unboosted`: 500 random spans seeded 17 (NEAR, THEN, phrases with
    slots, relations, `WITHIN`, `IN`), each also with random boosts on its slots (factors 2, 0,
    −1.5, 1e-7): index, `Matcher` and oracle rows equal the unboosted span's on 2,000 rows.
  - `boosted_repeats_group_as_written`: `Span(MaxWidth(2, Unordered[Slot(Boost(a,2)),
    Slot(a)]))` and `Span(MaxWidth(2, Unordered[Slot(Unscored(a)), Slot(a)]))` each match `a a`
    and not `a` nor `a x x a`, equal to `(a AND a) WITHIN 2`; QL's existing `keep_groups` tests
    still pass.
  - unit `pinned_terms_cases`: `Or[Boost(a,1.0), b]` → {a}; `And[Boost(Or[a,b],2), c]` → {a, b};
    `Or[Boost(a,2), a]` → {a}; `And[x, Not(Boost(y,2))]` → {}; `Span` with `Slot(Boost(a,3))` →
    {a}; `Boost(Phrase[to,be],1)` → {to, be}; `AtLeast{2,[Boost(a,2), b]}` → {a}.
- [ ] **Step 2: Run** `cargo test --lib pinned_terms` — fails to compile; `cargo test --test
  query_shape boost` — the `Unscored` case of `boosted_repeats_group_as_written` fails (`shape`
  keeps the wrapper); the boosted cases may already pass (QL's `slot_like` and `slot_terms` accept
  `Boost`), and pin it.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test` → ok.
- [ ] **Step 5: Commit** `query: boosts inside spans match as written; pinned_terms`.

### Task 5: Parser: `^N`, `^=c`, `AT LEAST`

**Files:**
- Modify: `src/tin.rs` (lexer, `Ast`, parser); `tests/contract.rs`, `tests/foundation.rs` (the
  refusal assertions below)
- Test: unit tests in `src/tin.rs`

**Interfaces:**
```rust
enum T { /* .. */ Boost { factor: f32, constant: bool, text: String /* as written */ }, Comma { alone: bool } }
enum Ast { /* .. */
    Boost { inner: Box<Ast>, factor: f32, at: Range<usize> },
    Constant { inner: Box<Ast>, c: f32, at: Range<usize> },
    AtLeast { t: Threshold, items: Vec<Ast>, at: Range<usize> },
    Nothing(Range<usize>), // a list item of only commas (ruling 10): matches nothing, counts
}
#[derive(Clone, Copy, Debug, PartialEq)] enum Threshold { Count(u32), Percent(u32) }
/// `-?digits(.digits)?([eE][+-]?digits)?` parsed as f32 (round to nearest); finite and |x| ≤ 10000.
const MAX_BOOST: f32 = 10_000.0;
```
Grammar: `primary := base [boost]`, `boost := "^" ["="] number` touching both the expression
before it (a word, `*`, `)`, `]`, or a phrase with its slop; QL's `word()` returns `T::Star`
before its `^` check, so the boost check runs after a star too) and its number; `base` gains `"AT" "LEAST"
N ["%"] "OF" list` (keywords upper case, `%` touching N, N QL's `u32` number). Every existing
equality test against `T::Comma` becomes `matches!(.., T::Comma { .. })` (a slot holding only
commas stays `tinql-empty`). A boost token is
lexed only where it touches; anything else at `^` is `tinql-syntax-error`. Errors (engine ids,
spans in bytes of the original text):
- `tinql-boost-out-of-range` (`InvalidInput`): span the `^...` bytes, values `[("factor", <as written>)]`,
  message `a boost must be finite and between -10000 and 10000, not <as written>`.
- `tinql-syntax-error` for the other malformed forms; `tinql-number-out-of-range` for N past u32.
- `tinql-unsupported-construct` no longer fires for `^` or `AT LEAST` (QL's `unsupported()` stays
  for later use).

- [ ] **Step 1: Write the failing tests:**
  - `boost_numbers`: accepted with these factors: `t^2` 2.0, `t^1.5` 1.5, `t^1e3` 1000.0, `t^-2`
    −2.0, `t^0` 0.0, `t^10000` 10000.0, `t^-10000` −10000.0, `t^2E-1` 0.2. Refused
    `tinql-boost-out-of-range` with span `1..len`: `t^10001`, `t^1e5`, `t^-10001`, `t^1e39`.
    Refused `tinql-syntax-error`: `t ^2`, `t^ 2`, `t^`, `t^+2`, `t^-.5`, `t^.5`, `^2`, `t^2^3`.
  - `boost_placements` (asserting the `Ast`): `beer~2^3` (fuzzy then boost), `"big bad"~2^1.5`,
    `[t1 t2]^2`, `(t1 t2)^2`, `"craft [beer^2 ale]"` (boost inside the slot), `ipa^3 NEAR/5
    hoppy` (`Prox` over `Boost`), `wi-fi^2`, `(A NEAR/0 B)^3`, `t1 AND NOT t2^2`, `t1 NEAR/1 t2^2
    WITHIN 3` (`Prox(t1, Within(3, Boost(t2)))`: QL's `atomexpr := base [WITHIN N]`, the boost
    binding tighter).
  - `constant_forms`: `(shoes boots)^=1`, `shoes^=1`, `*^=0.5`, `(a)^=-1` parse to
    `Ast::Constant`; `a^=1e5` → `tinql-boost-out-of-range`; `a^= 1`, `a ^=1` → `tinql-syntax-error`.
  - `at_least_forms`: `AT LEAST 2 OF [a b c]` → `AtLeast{Count(2), 3 items}`; `AT LEAST 50% OF
    [a b c d]` → `Percent(50)`; `AT LEAST 4294967295% OF [a]` → `Percent(4294967295)`; `AT LEAST 0
    OF [a]`; inside `AT LEAST` lists: `[, t1]` → `[Nothing, t1]`, `[t1 , t2]` → `[t1, Nothing,
    t2]`, `[a,b]` → `[a, b]`, `[a,,b]` → `[a, b]`, `[beer,]` → `[beer]`, `[47,000 48,000]` → two
    words. Refused `tinql-syntax-error`: `AT LEAST 2 [a]`, `AT LEAST x OF [a]`, `AT LEAST 2 OF a`,
    `AT LEAST 2 % OF [a]`; `AT LEAST 4294967296 OF [a]` → `tinql-number-out-of-range`; `at least 2
    of [a]` parses as words and a list.
  - `shape_error_spans`: each id above with multibyte text before it (`ü t^10001` → span `4..10`).
  - QL's `numbers_and_suffixes` refusal list (`apple^2`, `"x"^1.5`, `"big bad"~2^1.5`, `(a)^3`,
    `AT LEAST 2 OF [a b]`) now parses; `a^1e5` → `tinql-boost-out-of-range` (update that test).
  - Existing suites that assert the old refusals: `tests/contract.rs:117`'s refused list drops
    `a^2` and `AT LEAST 2 OF [a b]` and gains `a^10001` (still `InvalidInput`);
    `tests/foundation.rs:1409` becomes `refusal(&Analyzer::default(), "a wi^10001") ==
    ("tinql-boost-out-of-range", Some(4..10))`; `:1450`'s `every_refusal_has_an_id` example
    becomes `("tinql-boost-out-of-range", parse_tin(.., "a^10001"))`; `:1473` parses `red AND
    blu^10001 fish` and asserts the span's text is `^10001`; `src/query.rs`'s unit test
    `tin_unsupported_constructs` (QL's) drops `a^2`, `"a b"^1.5` and `AT LEAST 2 OF [a b c]` from
    its refused list and asserts they parse.
- [ ] **Step 2: Run** `cargo test --lib tin::` — fails.
- [ ] **Step 3: Implement** in the lexer (QL's `boost()` returns the token instead of the error) and
  parser; `Lower` arms are Task 6 (until then the new `Ast` variants lower to
  `tinql-unsupported-construct`, so the crate builds).
- [ ] **Step 4: Run** `cargo test --lib tin::` → ok; `cargo test --test contract --test
  foundation` → ok.
- [ ] **Step 5: Commit** `tin: parse ^N, ^=c and AT LEAST n[%] OF`.

### Task 6: Lowering; `Query::parse_tin_leaf`

**Files:**
- Modify: `src/tin.rs` (`Lower` arms, `parse_leaf`), `src/query.rs` (`parse_tin_leaf`;
  `parse_tin_field` refuses `^=`)
- Test: unit tests in `src/tin.rs`

**Interfaces:**
```rust
impl Query {
    /// TINQL for one leaf: the query and how it scores (`(q)^=c` around the whole text →
    /// `Weighting::Constant(c)`, else `Bm25`).
    pub fn parse_tin_leaf(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<(Query, Weighting)>;
}
// tin.rs
pub(crate) fn parse_leaf(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<(Query, Weighting)>;
const MAX_AT_LEAST_COMBINATIONS: u64 = 64;
/// n for Count(n); ceil(p · len / 100) for Percent(p), in u64.
fn at_least_min(t: Threshold, len: usize) -> u64;
/// `s` with every slot's query (and AllAt member) wrapped in `Boost(_, w)` (ruling 8).
fn boost_slots(s: Span, w: f32) -> Span;
/// `s` with every slot's query (and AllAt member) wrapped in `Unscored { src: Some(src) }`, `src` the
/// item's span (ruling 9).
fn unscored_slots(s: Span, src: Range<usize>) -> Span;
```
Rules:
- *Boolean context:* `Ast::Boost` → `Query::Boost(q, f)`; `Ast::Constant` only as the root (after
  parentheses, which add no node) → `parse_leaf`'s weighting; anywhere else, and anywhere in
  `parse_tin_field`, `tinql-constant-not-whole-query` (`InvalidInput`, span the `^=c` operand and
  its suffix, message `a constant score ^=c must enclose the whole query`).
- *Span context:* a boosted slot is `Slot(Boost(q, f))`; a boosted non-slot operand
  `boost_slots(span, f)`; a boost over a whole span in boolean context is `Boost(Span(..), f)`.
- *`AT LEAST` items:* each item lowered; `None` (all stopwords) drops before counting; `Nothing`
  and items lowering to `Or([])` (no token) count and then drop from the kids; `len` = items
  counted; `min = at_least_min(t, len)`; no item counted → the node drops out (ruling 11).
- *Boolean result,* in this order: `min == 0` → `AtLeast{0, kids}`; `min > kids.len()` (u64
  compare) → `AtLeast{min saturated to u32::MAX, kids}`, which matches nothing while its kids still
  score where another branch accepts the row (Lead's walk visits every child of an `AtLeast`);
  `min == 1` → `Or(kids)`; `min == kids.len()` → `And(kids)`; each through QL's `join` (one kid is
  itself, as `AT LEAST 1 OF [the cat]` → `Term(cat)` needs); else `AtLeast{min, kids}`. In span context an `AT LEAST` that is `Span::Empty` weighs nothing (a
  documented difference from Lead, which still walks its items; it shows only in rows another
  `OR` branch accepts).
- *Span result* (Lead's `at_least_query`): in span context an item lowering to `Span::Empty` counts
  and then drops, as `Or([])` does in boolean context (Lead's `nonempty_children`); `min == 0` or
  `min > kids.len()` → `Span::Empty`; `min == 1` → `Or`; `min == kids.len()` → `Unordered` (both
  through `join`); else `Or` over the `Unordered` of every
  `min`-combination of the kids in Lead's order (lexicographic by item index, `collect_combinations`),
  each item's copies after its first through `unscored_slots` (ruling 9). More than 64 combinations
  → `tinql-at-least-too-wide` (`InvalidInput`, span the `AT LEAST` construct, values
  `[("combinations", <C(kids, min)>)]`, message `AT LEAST <min> OF <k> items needs <C> span
  combinations here, at most 64`), counted before any combination is built (in `u128`, saturating:
  `C(100, 50)` overflows `u64`; the DETAIL prints the saturated count as `> 10^30` when capped). The copies'
  pattern items are then counted in total (before any copy is made) and charged to `Lower`'s
  pattern count: past QL's `MAX_PATTERNS` (64) in all, the same id, values `[("combinations", C),
  ("patterns", P)]` with `P` the query's whole pattern count with every copy, at the `AT LEAST`'s span (not `check`'s spanless
  `query-too-many-patterns`). Each copy keeps its item's span as `src`, so an expansion limit hit
  inside a copy points at the item. No other limit (ruling 12).

- [ ] **Step 1: Write the failing tests** (whitespace analyzer unless noted, positions on):
  - `lowering_boosts`: `beer^2` → `Boost(Term(beer), 2.0)`; `wi-fi^2` (standard analyzer) →
    `Boost(Phrase[wi, fi], 2.0)`; `beer~2^3` → `Boost(Or[Term(beer), Unscored(Fuzzy{..})], 3.0)`;
    `(a b)^-0.5` → `Boost(And[a, b], -0.5)`; `t1^0` → `Boost(Term(t1), 0.0)`; `ipa^3 NEAR/5 hoppy`
    → `Span(Gaps{0, 5, Unordered[Slot(Boost(Term(ipa), 3.0)), Slot(Term(hoppy))]})`; `"craft [beer^2
    ale]"` → slot queries (`Span::slot_queries`) `[Term(craft), Boost(Term(beer), 2.0), Term(ale)]`;
    `(A NEAR/0 B)^3` → `Boost(Span(Gaps{0,0,Unordered[A,B]}), 3.0)`; `("big bad")^2 NEAR/5 x` → slot
    queries `[Boost(big,2), Boost(bad,2), Term(x)]`; `t1 AND NOT t2^2` → `And[t1, Not(Boost(t2,
    2))]`.
  - `lowering_constants`: `parse_tin_leaf("(shoes boots)^=1")` → `(And[shoes, boots],
    Constant(1.0))`; `shoes^=1` → `(Term(shoes), Constant(1.0))`; `*^=0.5` →
    `(Unscored(AnyTerm), Constant(0.5))`; `(a^=1)` → `(Term(a), Constant(1.0))`; `a^2` →
    `(Boost(a, 2.0), Bm25)`; `a OR b^=1` → `tinql-constant-not-whole-query` span `5..9`;
    `parse_tin_field("a^=1")` → `tinql-constant-not-whole-query`.
  - `lowering_at_least`: `AT LEAST 2 OF [a b c]` → `AtLeast{2,[a,b,c]}`; `AT LEAST 1 OF [a b]` →
    `Or[a,b]`; `AT LEAST 2 OF [a b]` → `And[a,b]`; `AT LEAST 0 OF [a b]` → `AtLeast{0,[a,b]}`;
    `AT LEAST 4 OF [a b c]` → `AtLeast{4,[a,b,c]}` (matches nothing); `AT LEAST 50% OF [a b c d]`
    → `AtLeast{2, 4 kids}`; `AT LEAST 50% OF [a b c d e]` → `AtLeast{3, 5 kids}`; standard analyzer:
    `AT LEAST 100% OF [... beer]` → `AtLeast{2,[beer]}`; `AT LEAST 100% OF [, t1]` →
    `AtLeast{2,[t1]}`; `AT LEAST 67% OF [, t1 t2]` → `AtLeast{3,[t1,t2]}`; `AT LEAST 1 OF [,]` →
    `AtLeast{1,[]}`; `AT LEAST 0 OF [,]` → `AtLeast{0,[]}`; `AT LEAST 2 OF [beer beer wine]` →
    `AtLeast{2,[beer,beer,wine]}`; `AT LEAST 4294967295% OF [a b]` → `AtLeast{85899346,[a,b]}`;
    `x OR AT LEAST 4 OF [a b c]` weighs `[(x,1), (a,1), (b,1), (c,1)]`; `stop=english`:
    `AT LEAST 1 OF [the cat]` → `Term(cat)`, `AT LEAST 2 OF [the cat
    dog]` → `And[cat, dog]`, `AT LEAST 1 OF [the a]` → whole query `Or[]` (dropped);
    `AT LEAST 1 OF ["t1 t2" t3 THEN/0 t4 t5~2]` → `Or[Phrase[t1,t2], Phrase[t3,t4], Or[t5,
    Unscored(Fuzzy)]]` (QL's consecutive-phrase shortcut);
    `t1 AND NOT AT LEAST 2 OF [t2 t3 t4]` → `And[t1, Not(AtLeast{2,..})]`.
  - `lowering_at_least_in_spans` (`U(x)` = `Slot(Unscored{Term(x), src: Some(<x's item span>)})`):
    `(AT LEAST 2 OF [t1 t2 t3]) NEAR/5 t4` → `Gaps{0, 5, Unordered[Or[Unordered[t1, t2],
    Unordered[U(t1), t3], Unordered[U(t2), U(t3)]], t4]}`; `min` 1 → `Or`, `min = len` →
    `Unordered`, 0 → `Empty`, `> len` → `Empty`; `(AT LEAST 2 OF [a b c d e f g h]) WITHIN 20`
    lowers (28 combinations); `(AT LEAST 7 OF [a b c d e f g h]) NEAR/3 x` lowers (8
    combinations of 7, compiled: ruling 12); `(AT LEAST 4 OF [a b c d e f g h i]) WITHIN 20` →
    `tinql-at-least-too-wide`, DETAIL value `combinations = 126`; `(AT LEAST 2 OF [a* b* c* d* e*
    f* g* h* i* j*]) NEAR/5 x` → `tinql-at-least-too-wide`, values `combinations = 45, patterns =
    90`, span the `AT LEAST`.
  - `at_least_too_wide_agrees_with_compile`: 2,000 random span texts seeded 19 holding an `AT
    LEAST` (`min` 1..=9, 2..=10 items) at random depths under `NEAR`, `THEN`, phrases, `WITHIN`,
    `IN`, relations, a third of the items patterns (`t1*`, `t?2`): lowering refuses with
    `tinql-at-least-too-wide` if and only if C(kids, min) > 64 or the copies take the pattern count
    past 64; otherwise the query passes `check()` (never `query-too-many-patterns` from an `AT
    LEAST`).
  - `weights_examples` (`positive_weighted` after lowering): `"craft beer"^3 OR (craft NEAR/5
    beer)` → `[(craft, 4.0), (beer, 4.0)]`; `"to be or not to be"^2` → `[(to, 4.0), (be, 4.0), (or,
    2.0), (not, 2.0)]`; `apple apple` → `[(apple, 2.0)]`; `(apple NEAR/5 pie) NOT ENCLOSES apple^2`
    → `[(apple, 1.0), (pie, 1.0)]`; `AT LEAST 2 OF [a^2 b a]` → `[(a, 3.0), (b, 1.0)]`; `(AT LEAST 2
    OF [a b c]) NEAR/5 d` → `[(a, 1.0), (b, 1.0), (c, 1.0), (d, 1.0)]` (ruling 9); Lead's own cases
    `(AT LEAST 2 OF [be be or]) NEAR/3 to` → `[(be, 2.0), (or, 1.0), (to, 1.0)]` and `(AT LEAST 2
    OF [be^2 be or]) NEAR/3 to` → `[(be, 3.0), (or, 1.0), (to, 1.0)]`, `pinned_terms` = {be};
    `beer~2^3` → `[(beer, 3.0)]`; `t1 AND NOT t2^2` → `[(t1, 1.0)]`.
- [ ] **Step 2: Run** `cargo test --lib tin::` — fails.
- [ ] **Step 3: Implement.** `check()` runs last, as QL's `parse` does.
- [ ] **Step 4: Run** `cargo test` → ok.
- [ ] **Step 5: Commit** `tin: lower boosts, constants and AT LEAST; Query::parse_tin_leaf`.

### Task 7: `Search::with_contributions`, `Cursor::contributions`

**Files:**
- Modify: `src/lib.rs` (`Search.contributions: bool`, `with_contributions`, the cursor's storage
  and accessor), `src/scan.rs` (`rank_tree` takes an optional contributions map;
  `Scan::contributions_of`)
- Test: `tests/query_shape.rs`

**Interfaces:**
```rust
impl Search {
    /// Keep, for each row a cursor yields, every contribution of each `Pred::Leaf` in the order
    /// the engine adds them. Off by default; a search with it runs the general path (ruling 7).
    pub fn with_contributions(self) -> Search;
}
impl Cursor {
    /// The row last yielded's contributions, one Vec per `Pred::Leaf` numbered depth-first (as
    /// `leaves()`): each scoring term's `w · score` (or the leaf's constant), in `leaf.positive`
    /// order; empty for a leaf not TRUE. `[]` for a search without `with_contributions`.
    pub fn contributions(&self) -> &[Vec<f64>];
}
// scan.rs
fn contributions_of(&self, b: u32, r: u32, plan: &PredPlan, fields: &[Option<FieldScan>], out: &mut Vec<Vec<f64>>);
pub(crate) fn rank_tree(seg, plan, fields, ranker, prune, truths, contribs: Option<&mut HashMap<u64, Vec<Vec<f64>>>>);
```
`contributions_of` computes exactly what `score_node` adds (`term_score` per positive term,
`c as f64` for a constant), leaf by leaf; it runs only for kept rows of a search that asked.

- [ ] **Step 1: Write the failing tests:**
  - `contributions_replay_to_the_score`: 1,000 random `Pred`s seeded 23 (leaves with boosts
    2, 0.5, −1, 0, 1e-7, 3e7, constants 2.5 and −1, `DisMax`, `Not`, filters) over 3,000 rows;
    `Search::in_schema(..).with_contributions().order(vec![SortKey::Score])?.cursor()` and the
    same ordered by a covered column (`SortKey::Column`, scores still computed): for every yielded
    row, a test-local walk over the `Pred` (depth-first; a TRUE
    leaf's contributions in order into one `f64`; `DisMax` adds its best child holding a TRUE leaf,
    each accumulated apart), rounded to `f32`, equals the yielded score bit for bit.
  - `contributions_off_by_default`: the same searches without it: `contributions()` is `[]`,
    rows and scores equal.
  - `contributions_of_constant_and_untrue`: `Or[Leaf(a, Constant(2.5)), Leaf(b, Bm25)]` on a row
    holding only `a` → `[[2.5], []]`.
- [ ] **Step 2: Run** `cargo test --test query_shape contributions` — fails to compile.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test` and `cargo test --release --test foundation` → ok.
- [ ] **Step 5: Commit** `engine: per-leaf score contributions, kept only when asked`.

### Task 8: Conformance

**Files:**
- Modify: `tests/query_shape.rs`

- [ ] **Step 1: Write the tests:**
  - `tinql_weights_equal_lead_walk`: 10,000 random TINQL texts seeded 29 (words t0..t20, boosts
    incl. negative, 0 and nested, repeated terms, phrases with slots, `NEAR`/`THEN`, relations incl.
    `NOT ENCLOSES`, `AND NOT`, fuzzy `~1`, `AT LEAST` in boolean and span context, lists), each
    generated from a test-local syntax tree (`Gen`) and printed to text, then parsed through
    `parse_tin_leaf` (whitespace, positions on): `positive_weighted()` equals `lead_walk(&gen)` in
    order and bit for bit. `lead_walk` walks the **written** tree, independent of lowering, as
    Lead's `collect_score_terms`/`for_each_term` do, with ruling 13's arithmetic: a word and a fuzzy
    literal push the running product; a phrase each word; `AND`/`OR`/lists/`AT LEAST` every written
    item once; `^N` multiplies; span operands left to right; nothing for the excluded side of `AND
    NOT`/`NOT ENCLOSES`/`NOT ENCLOSED BY`/`NOT OVERLAPPING`, patterns, ranges, `MATCHES`, `*`; sums
    per term in first-occurrence order; a boolean `AT LEAST` walks its items whatever `min` is; a
    span-context `AT LEAST` with `min` 0 or above its items walks nothing (Task 6's documented
    difference).
  - `random_tinql_with_shape_equals_oracle`: 2,000 such texts over 3,000 rows: `count`,
    `for_each`, `top_k(10)` equal `oracle::search`; pruned equals exhaustive bit for bit.
  - `span_at_least_equals_brute`: 500 texts `(AT LEAST n OF [..]) NEAR/k x`: the lowered span
    equals the hand-built `Or` of `Unordered` combinations in Lead's order (copies after an item's
    first unscored), and `Prog::eval` equals `span::brute` on 200 random rows each; fixed:
    `(AT LEAST 2 OF [a b a]) NEAR/5 x` doesn't match `a x` (combination {0, 2} needs two
    distinct `a`s) and matches `a a x`.
  - `dismax_tie_breaker_engine_equals_oracle`: random `Pred`s `Or[DisMax(children, each leaf
    boosted 1 − t), children each leaf boosted t]` (constant leaves as `Constant(c·w)`) for t in
    0.1, 0.5, 0.9: rows equal `oracle::search`, scores by `oracle::check_ranking`, pruned equals
    exhaustive; where every child scores ≥ 0, the score is within 1e-6 relative of
    `(1 − t)·max + t·Σ`.
  - `pinned_terms_through_tinql`: `a^1.0 b` → {a}; `"to be"^1 or` → {to, be}; `AT LEAST 1 OF
    [a^2 b]` → {a}.
- [ ] **Step 2: Run** `cargo test --test query_shape` → ok; a failure is fixed at its root in
  the owning task's code, in its own commit.
- [ ] **Step 3: Commit** `tests: query shape conformance against the oracle and Lead's weight walk`.

### Task 9: Engine workloads and the engine gate

**Files:**
- Modify: `examples/bench_v2.rs` (this piece's workloads), `bench/det/ab.py` (`STDIN=`, ruling 2:
  used by Task 22; added here so the tool changes once)

- [ ] **Step 1: Workloads** in `bench_v2`, named `qs-*`, built from each `or` query's words
  w0..w7 through `parse_tin_leaf` (whitespace analyzer); a workload needing more words than a
  query has skips that query (each workload prints how many it ran): `w0^2 w1`, `(w0 w1)^-0.5`, `w0^=1`
  (its `Weighting`), `AT LEAST 2 OF [w0 w1 w2 w3]`, `AT LEAST 3 OF [w0 … w7]`, `(AT LEAST 2 OF [w0
  w1 w2]) NEAR/10 w3` (positions segment); top 10 and count each; and, beside them at head, the
  comparison shapes `w0 w1` and `w0 OR w1 OR w2 OR w3` (the branch point's `bench_v2` lacks this
  file's workloads, so the comparison is within head: reported, not judged).
- [ ] **Step 2: `ab.py`:** a leading `STDIN=<path>` word opens `<path>` as the command's stdin;
  `python3 bench/det/ab.py 1 'STDIN=/etc/hosts /bin/cat' 'STDIN=/etc/hosts /bin/cat'` prints a
  ratio (smoke; `/bin/cat` is SIP-protected, so the seeds aren't fixed, which this smoke doesn't
  need).
- [ ] **Step 3:** Smoke `bench_v2` on 20k docs (under a minute). Commit
  `bench: query shape workloads; ab.py STDIN`.
- [ ] **Step 4: Ask the parent before the gate runs** (message; end the turn). Then:
  `sh bench/det/build.sh`; build `bench` and `bench_v2` `--release --examples` at the branch point
  (`git worktree add /Volumes/ExternalData/gate-qs/src-base <branch point>`,
  `CARGO_TARGET_DIR=/Volumes/ExternalData/gate-qs/target-base`) and at head (`target-head`), copy
  each binary aside; segments from `/Volumes/ExternalData/gate-0a/corpus.txt` at 250,000 docs
  (`bench build`), per-kind query files `or.tsv`, `and.tsv`, `phrase.tsv` from
  `/Volumes/ExternalData/gate-0a/queries.tsv`.
  - Queries, for each kind and `MODE` in top10, count: `python3 bench/det/ab.py 6 'MODE=<m>
    WARM=0 <A>/bench run <A>.seg <kind>.tsv /dev/null' 'MODE=<m> WARM=0 <B>/bench run <B>.seg
    <kind>.tsv /dev/null' 'MODE=none WARM=0 <A>/bench run <A>.seg <kind>.tsv /dev/null' 'MODE=none
    WARM=0 <B>/bench run <B>.seg <kind>.tsv /dev/null'` (the open-only runs subtracted).
  - `bench_v2` workloads present at both revisions: the same form with `ONLY=<name> LOOP=20
    SEG=<that side's prebuilt segment>` (so no run rebuilds its index) and `bench_v2`'s own
    arguments as its header documents, against `ONLY=__none__` with the same `SEG`.
  - Build: `python3 bench/det/ab.py 6 '<A>/bench build <corpus> 250000 /Volumes/ExternalData/gate-qs/a.seg' '<B>/bench build <corpus> 250000 /Volumes/ExternalData/gate-qs/b.seg'`.
  - The `qs-*` workloads at head (instructions and qps), reported.
  Expected: every query median ratio ≤ 1.010, build ≤ 1.03, segment bytes equal. When a side's
  per-pair ratios spread more than 0.5%, rerun to 10 pairs; still spread, or past the threshold
  by less than the spread: "inconclusive", to the parent.
- [ ] **Step 5:** Record in the ledger and the README's engine section. Commit
  `bench: query shape engine gate`.

---

## Milestone B: Extension

### Task 10: Leaves parse with their weighting; ids, pages, Lead lines

**Files:**
- Modify: `pg/src/tinql.rs` (`parse` returns the weighting; `parse_element`), `pg/src/scan/pred.rs`
  (`to_engine`'s leaf arm), `pg/src/scan/exec.rs` (`engine_pred`'s pre-parse,
  `Inner::evaluate_leaf`, the plain path's `Search::new`), `pg/src/scan/count.rs` (the plain count
  path and `pred_for`), `pg/src/scan/cost.rs` (`selectivity`'s parse; `fraction` and `postings`
  arms), `pg/src/diag.rs` (`ENGINE_IDS`), `pg/src/diag_tests.rs`, `pg/t/lead_queries.txt`,
  `pg/t/030_lead_compat.pl`, `pg/src/tinql_tests.rs` (`lead_manifest_here`'s counts)
- Create: `pg/src/query_shape_tests.rs` (+ its `mod` line), `pg/docs/errors/{tinql-boost-out-of-range,tinql-constant-not-whole-query,tinql-at-least-too-wide}.md`

**Interfaces:**
```rust
// pg/src/tinql.rs (ruling 25): QL's parse, now through Query::parse_tin_leaf
pub(crate) fn parse(field: &bitbm25::FieldSpec, text: &str) -> std::io::Result<(bitbm25::Query, bitbm25::Weighting)>;
/// One `ANY` element: Query::parse_tin_field, which refuses `^=c` (the leaf has one weighting).
pub(crate) fn parse_element(field: &bitbm25::FieldSpec, text: &str) -> std::io::Result<bitbm25::Query>;
// pg/src/scan/cost.rs: fraction(Boost(q, _)) = fraction(q); fraction(AtLeast{min, kids}) =
// P(at least min of the kids' independent events) by the O(len · min) dynamic program (min 0:
// the field's non-NULL fraction 1.0); postings(AtLeast) = Σ postings(kid); postings(Boost(q)) = postings(q)
```
Call sites of `tinql::parse` (every one listed; a site that builds an engine leaf puts the
weighting in `Pred::Leaf { weight }`, a site that only matches or estimates drops it): `to_engine`,
`engine_pred`'s pre-parse, `Inner::evaluate_leaf`'s parse (one path for EvalPlanQual and per-row
leaves, QL's ruling 28),
`start`'s plain path (`Search::new(parts, Pred::Leaf { field: 0, query, weight })`), `count.rs`'s
plain count path and `pred_for`, `cost.rs`'s `selectivity`, and Task 14's `match_bound`. So a
`^=c` text is accepted the same on every path and plan. `ENGINE_IDS` rows (engine id = ours):

| id | SQLSTATE | HINT |
|---|---|---|
| `tinql-boost-out-of-range` | 42601 | TIN's range is 0 to 10000 (negative down to -10000 here); write a smaller factor. |
| `tinql-constant-not-whole-query` | 42601 | Wrap the whole query: '(..)^=c'; for a constant part, split it into its own ==>. |
| `tinql-at-least-too-wide` | 42601 | Move the AT LEAST outside the span, or shorten the list. |
| `tinql-unsupported-construct` (row kept) | 0A000 | 0b's generic HINT again (ruling 18). |

- [ ] **Step 1: Write the failing tests** (`pg/src/query_shape_tests.rs`, `#[pgrx::pg_schema] mod
  tests`, helpers `ids(sql)`, `scores(sql)` and QL's `fields(sql)`):
  - `boost_and_constant_scores`: `b (id int, body text)` rows 1 `apple pie`, 2 `apple`, 3 `pie
    pie`, index `WITH (positions = true)`: `body ==> 'apple^2 pie'` scores equal `body ==> 'apple
    apple pie'`'s bit for bit (both weigh apple 2); `body ==> 'pie^=3'` → rows 1, 3, each 3.0;
    `body ==> '(apple)^-0.5'` → rows 1, 2, scores negative and equal to −0.5 × `body ==> 'apple'`'s
    within one f32 ulp; `body ==> '*^=0.5'` → rows 1-3 at 0.5; each also through the count path
    (`SELECT count(*)`, EXPLAIN `bitbm25 count`), the matcher (`.. OR id < 0`, `Mode: matcher`)
    and a per-row leaf (`(body ==> label(id)) IS TRUE` with a VOLATILE `label(int)` returning
    `'pie^=3'`): the same rows, no error.
  - `tinql_shape_errors_have_ids`: table `e (body text)` with one row, index `WITH (positions =
    true)`; for each (query, SQLSTATE,
    id, CONTEXT, DETAIL): `'a^10001'` 42601 `tinql-boost-out-of-range` `character 2: a^10001`
    `factor = 10001`; `'a OR b^=1'` 42601 `tinql-constant-not-whole-query` `character 6: a OR b^=1`;
    `'(AT LEAST 4 OF [a b c d e f g h i]) WITHIN 20'` 42601 `tinql-at-least-too-wide` DETAIL
    `combinations = 126`; `'a ^2'` 42601 `query-syntax`. Each HINT ends `See bitbm25 error <id>.`
  - `at_least_rows`: `al (id int, body text)` rows 1 `beer`, 2 `beer wine`, 3 `wine`, 4 ``, 5 NULL:
    `body ==> 'AT LEAST 2 OF [beer beer wine]'` → [1, 2]; `'AT LEAST 0 OF [t1 t2]'` → [1, 2, 3];
    `'AT LEAST 2 OF [beer wine ale]'` count path equals the row path ([2]).
  - unit `fraction_of_new_forms` (in `diag_tests.rs`'s no-Postgres style, a `#[test]` in
    `cost.rs`): with df/N 0.5 for a, b, c: `AtLeast{2,[a,b,c]}` → 0.5; `AtLeast{0,[a]}` → 1.0;
    `Boost(Term(a), 3.0)` → 0.5.
  - `engine_ids_mapped` gains the three rows; QL's `tinql_errors_have_ids` row `("a^2", "0A000",
    "tinql-unsupported-construct", ..)` becomes `("a^10001", "42601", "tinql-boost-out-of-range",
    "character 2: a^10001")`.
- [ ] **Step 2: Run** `cd pg && cargo pgrx test pg18 query_shape_tests` — fails.
- [ ] **Step 3: Implement**; pages in 0b's format (Message, SQLSTATE, Causes, Diagnose, Fix,
  Example), index rows in `docs/errors/README.md`; `tinql-unsupported-construct.md` says no
  construct raises it in this version.
- [ ] **Step 4: Lead manifest.** In `t/lead_queries.txt` the three `refused` lines (`t1^2`, `"t1
  t2"~2^1.5`, `AT LEAST 2 OF [t1 t2 t3]`) become `same`, and the other nineteen of this list are
  added, so the `same` lines are (no duplicates): `t1^2`, `"t1 t2"~2^1.5`, `t1~2^3`, `[t1 t2]^2`, `(t1 NEAR/0 t2)^3`, `t1^3
  NEAR/5 t2`, `"t1 [t2^2 t3]"`, `wi-fi^2`, `t1^0`, `t1^10000`, `t1^1e3`, `AT LEAST 2 OF [t1 t2
  t3]`, `AT LEAST 50% OF [t1 t2 t3 t4]`, `AT LEAST 50% OF [t1 t2 t3 t4 t5]`, `AT LEAST 2 OF [t1 t1
  t2]`, `AT LEAST 0 OF [t1 t2]`, `AT LEAST 100% OF [, t1]`, `AT LEAST 67% OF [, t1 t2]`, `AT LEAST
  4 OF [t1 t2 t3]`, `AT LEAST 1 OF ["t1 t2" t3 THEN/0 t4 t5~2]`, `(AT LEAST 2 OF [t1 t2 t3])
  NEAR/5 t4`, `t1 AND NOT AT LEAST 2 OF [t2 t3 t4]`; `error`: `t1^10001`, `t1^1e5`, `t1 ^2`;
  `superset`: `t1^-1` (equivalent `t1`), `t1^=2` (equivalent `t1`). `t/030` builds one empty-text
  row on its tables (the `AT LEAST 0` line). `lead_manifest_here`'s minimums: `refused` 0, `same`
  +22, `superset` +2, `error` +3. `perl -c t/030_lead_compat.pl` passes.
- [ ] **Step 5: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass (`every_error_id_has_page`,
  `lead_manifest_here` included).
- [ ] **Step 6: Commit** `pg: TINQL boosts, constants and AT LEAST reach every leaf; ids and Lead lines`.

### Task 11: `pg/src/scan/shape.rs`: `bitbm25.alias` and the GUCs

**Files:**
- Create: `pg/src/scan/shape.rs`
- Modify: `pg/src/scan/mod.rs` (`pub(crate) mod shape;`), `pg/src/lib.rs`
  (`scan::shape::register_gucs();` before QL's prefix reservation), `pg/src/query_shape_tests.rs`

**Interfaces:**
```rust
// schema bitbm25 (0b's #[pg_schema] pattern)
#[pg_extern(immutable, strict, parallel_safe)]
fn alias(value: pgrx::AnyElement, name: &str) -> pgrx::AnyElement; // returns `value` (ruling 5)
#[derive(Clone, Copy, PartialEq, Eq, pgrx::PostgresGucEnum)]
pub(crate) enum MultiForm { #[name = c"auto"] Auto, #[name = c"intersect"] Intersect, #[name = c"union"] Union, #[name = c"matcher"] Matcher }
pub(crate) static ENABLE_INDEX_PROBE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);
pub(crate) static DEBUG_MULTI_INDEX: pgrx::GucSetting<MultiForm> = pgrx::GucSetting::<MultiForm>::new(MultiForm::Auto);
pub(crate) fn register_gucs(); // both PGC_USERSET
```

- [ ] **Step 1: Write the failing tests:**
  - `alias_is_its_own_field`: `items (id int, description text)` rows 1 `shoes`, 2 `shop`, 3
    `boots`; `CREATE INDEX ON items USING bitbm25 (description, (bitbm25.alias(description,
    'grams')) bitbm25_text_ops (tokenizer = 'ngram', min_gram = 3, max_gram = 3))`:
    `bitbm25.alias(description, 'grams') ==> 'sho'` → [1, 2]; `description ==> 'sho'` → [];
    EXPLAIN (COSTS OFF) of the first shows `Custom Scan (bitbm25)` and `Predicate: Leaf 0`;
    `SELECT bitbm25.alias('a'::text, 'x')` = `a`; `bitbm25.alias(NULL::text, 'x') IS NULL`;
    `pg_get_indexdef` keeps `bitbm25.alias(description, 'grams'::text)` (not inlined).
  - `gucs_registered_before_reservation`: `SHOW bitbm25.enable_index_probe` = `on`;
    `SHOW bitbm25.debug_multi_index` = `auto`; `SET bitbm25.debug_multi_index = 'bogus'` → 22023;
    `SET bitbm25.enable_index_probes = off` → an error (the reserved prefix).
- [ ] **Step 2: Run** `cargo pgrx test pg18 query_shape_tests` — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: bitbm25.alias for several analyses of one column; the query-shape GUCs`.

### Task 12: `==> ANY (..)`

**Files:**
- Modify: `pg/src/scan/pred.rs`, `pg/src/scan/exec.rs`, `pg/src/scan/count.rs`,
  `pg/src/scan/matcher.rs`, `pg/src/scan/plan.rs`, `pg/src/scan/cost.rs` (`node_postings`),
  `pg/src/query_shape_tests.rs`
- Create: `pg/docs/errors/query-array-form-unsupported.md`

**Interfaces:**
```rust
// pg/src/scan/pred.rs
pub(crate) struct LeafEntry { /* 0b's */ pub(crate) array: bool, pub(crate) nonempty_const: bool }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayState { Null, Empty, Elements { null_element: bool } }
pub(crate) struct ArrayLeaf(pub(crate) ArrayState);
impl ArrayLeaf {
    /// SQL's `= ANY` value on a row: Null array UNKNOWN; Empty FALSE (NULL fields too); else TRUE
    /// where the engine's Or is TRUE, otherwise UNKNOWN if the field is NULL or an element is
    /// NULL, else FALSE. The one rule every path applies.
    pub(crate) fn value(&self, true_on_row: bool, field_is_null: bool) -> bitbm25::Truth;
}
impl PlanPred {
    /// 0b's, plus array leaves: Empty → False (its Not → True); Elements{null_element: true} stays
    /// a Leaf and its Not → False; Null joins `unknown`.
    pub(crate) fn candidate(&self, impure: &BTreeSet<u16>, unknown: &BTreeSet<u16>, arrays: &BTreeMap<u16, ArrayState>) -> PlanPred;
    /// `narrows`, with each `Not(Leaf(i))` of an array leaf whose array is not a non-empty
    /// constant read as True when `!holds_every_row` (anywhere, under And or Or).
    pub(crate) fn narrows_given(&self, tree: &Tree, holds_every_row: bool) -> bool;
}
impl Tree { pub(crate) fn admits_every_row(&self, holds_every_row: bool) -> bool; }
pub(crate) fn holds_every_row(desc: &Descriptor) -> bool; // ruling 20
```
`plan.rs`'s `is_match` and `matches_in` (which gate the hook, `choose_index`'s left sides,
`plan_custom_path`'s implied-leaf removal and `rewrite_leaves`) also take a `ScalarArrayOpExpr`
whose operator is one of `MatchOps`. Refusals, all `query-array-form-unsupported` (0A000, HINT
`Rewrite with unnest: EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE col ==> q.t) for ANY; the
docs page gives the ALL form and its NULL-element caveat.`) at planning: `useOr` false (`ALL`)
anywhere (the builder's `atom`, `register_nested_leaves`); an array holding a Var of this level
(`pull_varnos` non-empty: this row's or a joined relation's column) in `baserestrictinfo`; and any
`==> ANY/ALL` in `rel->joininfo` (a walk at the hook's start; 0b's `joininfo` raise for `OpExpr`
stays until Task 14), with its own message when the array holds no Var (an outer join's `ON` or
an anti-join qual naming only this relation): `==> ANY (..) in a join's ON clause or a NOT EXISTS
isn't supported: write it as an OR of ==>, or move it to WHERE`. A volatile array or one holding a subplan is a residual whose leaf is
`in_tree = false` (evaluated per row, as 0b does for such query text). A constant empty array →
`PlanPred::False`; else a leaf with `array = true` (`nonempty_const` for a non-empty Const).
`register_nested_leaves` and `rewrite_leaves` take such a `ScalarArrayOpExpr` too (an array leaf
with `in_tree = false`), so an `ANY` inside a residual (`(body ==> ANY(arr)) IS FALSE`) reads
`bitbm25.leaf` and never calls the operator. The NNF `NOT` arm maps `False ↔ True`. At execution
the array is evaluated once (`values`), each non-NULL element parsed with `tinql::parse_element`,
the leaf's query their `Or` (Weighting `Bm25`); `Inner::store`, `evaluate_leaf`, the matcher scan
and the count/aggregate modes pass every not-TRUE answer of an array leaf through
`ArrayLeaf::value`. Planning: on an index that doesn't hold every row, `admits_every_row(false)`
routes a tree with such a `Not` to 0b's matcher scan. Every site that reads a leaf's query
expression as text takes array leaves into account: `exec::plain()` answers false for a tree
holding an array leaf (so `start`'s and `count.rs`'s plain paths, which read `query_of(0)` as
text, never see one), `engine_pred`'s `text_of` and pre-parse go through the elements, and
`unknown_leaves` puts a NULL array in `unknown`; `cost.rs`'s `node_postings` gains a
`ScalarArrayOpExpr` arm (the postings of each constant element's query, summed; a default for a
non-constant array).

- [ ] **Step 1: Write the failing tests:**
  - `any_rows_and_scores`: `a (id int, body text, note int)` rows 1 `apple pie`, 2 `apple`, 3
    `pie`, 4 ``, 5 NULL, `note` NULL throughout (text-only index on `body`): `body ==>
    ANY(ARRAY['apple', 'apple pie'])` → [1, 2], scores equal `body ==> 'apple OR (apple pie)'`'s
    bit for bit; the query alone (no other restriction) plans `Custom Scan (bitbm25)`.
  - `any_three_values`: with `ak (id int, body text, tag text, note int)` (index `(body, tag
    bitbm25_keyword_ops)`, a keyword column, so it holds every
    row) beside `a`, for arr in `ARRAY['apple']`, `ARRAY['apple', NULL]`, `'{}'::text[]`,
    `NULL::text[]`, the ids of `(body ==> ANY(arr)) IS TRUE`, `IS FALSE`, `IS UNKNOWN` and of
    `NOT (body ==> ANY(arr))` equal SQL's: TRUE [1,2] / [1,2] / [] / []; FALSE [3,4] / [] /
    [1,2,3,4,5] / []; UNKNOWN [5] / [3,4,5] / [] / [1..5]. Each on the row scan (EXPLAIN `Custom
    Scan (bitbm25)`), the count path (`bitbm25 count`), the matcher (`OR note < 0`, `Mode:
    matcher`), and with `arr` as `$1` of a prepared statement under `plan_cache_mode =
    force_generic_plan`.
  - `empty_parameter_array_plans` (prepared, `SET plan_cache_mode = force_generic_plan`): on `a`
    (text-only), `NOT (body ==> ANY($1))` plans `Mode: matcher` and with `$1 = '{}'` returns [1,
    2, 3, 4, 5]; on `ak` it plans the row scan and returns all five, the NULL-body row included.
  - `any_const_folding`: `body ==> ANY('{}'::text[])` → [], EXPLAIN `Predicate: false`; `NOT (body
    ==> ANY('{}'::text[]))` → [1, 2, 3, 4, 5].
  - `array_forms_refused`: `body ==> ALL(ARRAY['a'])`, `(body ==> ALL(ARRAY['a'])) IS FALSE` (in
    a residual), `p.body ==> ANY(a.arr)` (a join: `joininfo`), `body ==> ANY(arr_col)` (the row's
    own column) → 0A000 `query-array-form-unsupported`, at planning (`EXPLAIN` raises it);
    `body ==> ANY(ARRAY['a^=1'])` → 42601 `tinql-constant-not-whole-query`.
  - `volatile_array_per_row`: `body ==> ANY(pick())` with a VOLATILE `pick() RETURNS text[]`
    (no Var: a Var is refused above) returning `{apple, NULL}` → TRUE [1, 2], UNKNOWN [3, 4, 5],
    through an `in_tree = false` leaf (EXPLAIN: a residual, `Mode: matcher`).
  - `any_in_a_tree`: on a `(title, body)` index, `title ==> 'x' OR body ==> ANY(ARRAY['a', 'b'])`
    and `title ==> 'x' AND NOT body ==> ANY(ARRAY['a', NULL])` rows equal plain SQL over the
    oracle's leaf values (`crate::testing`'s oracle helper).
- [ ] **Step 2: Run** — fails (0b reads the array expression as a residual).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: ==> ANY (..) as one leaf with SQL's three-valued rules`.

### Task 13: `bitbm25.disjunction_max`

**Files:**
- Modify: `pg/src/scan/shape.rs`, `pg/src/scan/pred.rs`, `pg/src/scan/plan.rs` (EXPLAIN,
  warnings), `pg/src/scan/count.rs` or `agg.rs` (`exact_filters`, wherever Task 0 finds it),
  `pg/src/query_shape_tests.rs`
- Create: `pg/docs/errors/dismax-tie-breaker-out-of-range.md`

**Interfaces:**
```rust
// shape.rs, schema bitbm25: IMMUTABLE PARALLEL SAFE, not STRICT; SQL's OR of the elements
#[pg_extern(immutable, parallel_safe)]
fn disjunction_max(preds: Option<pgrx::Array<bool>>, tie_breaker: pgrx::default!(Option<f32>, 0.0)) -> Option<bool>;
pub(crate) fn dismax_oid() -> Option<pg_sys::Oid>; // cached per backend, as match_operators
// pred.rs
pub(crate) enum PlanPred { /* .. */ DisMax(Vec<PlanPred>) }
pub(crate) struct LeafEntry {
    /* .. */
    pub(crate) weight: f32,              // 1.0 unless a tie-breaker copy's constant factor
    pub(crate) copy_of: Option<u16>,     // a tie-breaker copy: the original's ordinal
    pub(crate) tie: Option<(u16, bool)>, // a non-constant tie-breaker (custom_exprs index; true: the 1 − t side)
}
```
The builder's `atom` reads a `FuncExpr` of `dismax_oid()` whose first argument is an `ArrayExpr`:
each element walked to NNF on its own. The tie-breaker (ruling 24): a `Const` folds at planning —
NULL or outside `[0, 1]` raises 22023 `dismax-tie-breaker-out-of-range` (HINT `Give a value between
0 and 1.`), `t = 0` → `DisMax(children)`, `t = 1` → `Or(children)`, `0 < t < 1` →
`Or([DisMax(children, every leaf's weight × (1 − t)), children with every leaf a copy (`copy_of` =
the original, weight × t)])`; a `Param` or stable expression without Vars (Rule-checked as 0b's
`is_value`) plans that general rewrite with `tie` set, and `to_engine` multiplies by `1 − t` or
`t` evaluated once per execution (out of range or NULL → the same error, at execution); anything
else (a Var, volatile) → the same error at planning. Under `NOT` it is `And(Not child..)` (NNF of
an OR). Any other first argument: a
residual (`Rule::Unrecognized`), shown under EXPLAIN's `Not Pushed Down`, and with
`bitbm25.planner_warnings` a NOTICE `bitbm25.disjunction_max(...) is not pushed down: its first
argument is not an ARRAY[...] of predicates (no dis-max scoring)`. `to_engine` applies `weight`:
`Weighting::Constant(c · w)` for a constant leaf, else `Pred::Leaf { query: Query::Boost(q, w) }`
when `w != 1`. The originals carry the `1 − t` side and the copies (`copy_of`) the `t` side, so
`bitbm25.leaf(S, i)` reads the original's value; `engine_leaf_indexes` maps every registry entry,
copies included, to its own engine leaf; `Tree::encode`/`decode` and `display` carry `DisMax`, `weight`, `copy_of`, `tie`. Every
`PlanPred` walk gets an explicit `DisMax` arm (those with catch-alls named): `narrows` and
`candidate` treat it as `Or` (0b's `_ => true` / `other => other.clone()` would call a dis-max
over a residual narrowing); `has_residual`, `has_json_typed_filter`, `count_filters`,
`residual_reasons`, `engine_leaf_indexes`, `to_engine`, `display`, Task 12's `narrows_given`,
and `exact_filters` (0b's `count.rs`, Covering's `agg.rs` after wave 2; its `_ => true` would let
a dis-max over an inexact numeric filter, which `to_engine` turns into `True`, take the count path
with no heap recheck: all children must be exact). Task 16 gives its own new walks
(`homogeneous`, `union_narrowing`, `may_drive`, `source_pred`) the same arm.

- [ ] **Step 1: Write the failing tests** (`docs (id int, title text, body text)`, index `(title,
  body)`, rows 1 (`shoes`, `shoes shoes`), 2 (`shoes`, `boots`), 3 (`boots`, `shoes`), 4 (NULL,
  `shoes`)):
  - `dismax_scores`: with `t = 0`, each row's score equals `GREATEST` of the one-leaf scores
    (`title ==> 'shoes'`, `body ==> 'shoes'`) bit for bit; `t = 1` equals the plain `OR`'s bit
    for bit; `t = 0.1` within 1e-6 relative of `0.9·max + 0.1·Σ`; rows [1, 2, 3, 4] each time.
  - `dismax_negated_and_residual`: `NOT bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==>
    'shoes'])` rows equal `NOT (title ==> 'shoes' OR body ==> 'shoes')`'s; with a `flags bool[]`
    column, `title ==> 'shoes' AND bitbm25.disjunction_max(flags)` plans a bitbm25 scan with the
    dis-max a residual (`Rule::Unrecognized`): EXPLAIN shows it under `Not Pushed Down`; with
    `SET bitbm25.planner_warnings = on` the NOTICE above.
  - `dismax_tie_breaker_checked`: constants `1.5`, `-0.1`, `NULL` → 22023
    `dismax-tie-breaker-out-of-range` at planning (`EXPLAIN` raises it); `0` and `1` plan;
    prepared with `$1` under `plan_cache_mode = force_generic_plan` and under
    `force_custom_plan`: `$1 = 0.1` gives the same rows and scores as the literal `0.1` (six
    executions each), `$1 = 2` raises 22023 at execution; `t.x` (a column) → 22023 at planning.
  - `dismax_count_with_inexact_filter`: `dn (id int, body text, price numeric(10,2))`, index
    `(body, price)`: `SELECT count(*) FROM dn WHERE bitbm25.disjunction_max(ARRAY[body ==> 'x',
    price > 1.234])` and the same with `price > $1` (generic plan, `$1 = 1.234`) → plain SQL's
    count, and EXPLAIN shows no `bitbm25 count`.
  - `dismax_over_residual_on_text_only`: `dt (id int, title text, price int)` text-only index on
    `title`, row (1, NULL, 5): `bitbm25.disjunction_max(ARRAY[title ==> 'x', price > 3])` → [1]
    (plans `Mode: matcher`: the dis-max doesn't narrow).
  - `dismax_leaf_values`: `bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'x'], 0.5)
    IS NULL` (residual quals read `leaf()`): ids equal SQL's OR semantics ([4]: title NULL, body
    FALSE).
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: bitbm25.disjunction_max with a tie-breaker rewritten into frozen Pred nodes`.

### Task 14: `bitbm25.match_bound`: `==>` with query text from a relation

**Files:**
- Modify: `pg/src/scan/shape.rs`, `pg/src/scan/pred.rs` (`leaf()`'s "another table" raise becomes
  the per-row `in_tree = false` treatment), `pg/src/scan/plan.rs` (`set_rel_pathlist` binds first;
  its `joininfo` raise goes), `pg/src/scan/cost.rs` (`c_probe()`), `pg/docs/errors/index-not-found.md`
  (new id: 42704, HINT `Pass the oid of a bitbm25 index; the planner writes this call itself.`),
  `pg/src/plan_tests.rs` (`query_from_another_table` becomes `query_from_another_table_plans`:
  the same statement plans and returns the per-row constant queries' rows),
  `pg/src/query_shape_tests.rs`, `pg/docs/errors/query-unsupported.md` (retired case, ruling 21)

**Interfaces:**
```rust
// shape.rs, schema bitbm25; STRICT, STABLE, PARALLEL SAFE; SUPPORT match_bound_support
#[pg_extern(stable, strict, parallel_safe)]
fn match_bound(document: &str, query: &str, index: pg_sys::Oid, column: i16) -> bool;
#[pg_extern(stable, strict, parallel_safe, name = "match_bound")]
fn match_bound_array(document: pgrx::Array<&str>, query: &str, index: pg_sys::Oid, column: i16) -> bool;
/// match_bound's SupportRequestSelectivity (DEFAULT_MATCH_SEL, restriction and join) and
/// SupportRequestCost (startup 0, per call c_probe() = 200 × cpu_operator_cost); NULL for every
/// other request (SupportRequestIndexCondition included). Attached to match_bound only
/// (`ALTER FUNCTION .. SUPPORT` in this file's extension_sql); `==>` gets none (ruling 26).
#[pg_extern(immutable, parallel_safe)] fn match_bound_support(req: pgrx::Internal) -> pgrx::Internal;
pub(crate) fn match_bound_oids() -> Option<[pg_sys::Oid; 2]>;
/// Ruling 26: binds in place, at any depth, every `==>` of `rel->joininfo` (every clone) and
/// every `==>` of `rel->baserestrictinfo` whose query text holds a Var of this level, whose
/// document (nulling bits removed for the match) is a column of an eligible index of `rel`;
/// resets the touched RestrictInfos' cached selectivities and cost; adds every bitbm25 index of
/// `rel` to `root->glob->relationOids`. Returns how many it bound.
pub(crate) unsafe fn bind_matches(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps) -> usize;
// cost.rs (used here and by Task 16)
pub(crate) fn c_probe() -> f64; // 200 × cpu_operator_cost
```
`set_rel_pathlist` calls `bind_matches` first (after 0b's relation checks, before its
`leaves.is_empty()` early return), so a relation with no local `==>` still binds its join clauses.
The index column comes from `match_index_to_operand` over the `IndexOptInfo` (jsonb paths by
their column, as 0b's `leaf_matches`); several eligible indexes with different settings for the
column → 0b's `index-settings-conflict`; none → the `==>` stays the operator, whose evaluation
raises `operator-without-index` (the foundation's rule). `match_bound` evaluates through
`tinql::parse` for the column's field (weighting dropped) and `Matcher::matches_value`, exactly as
`evaluate_leaf`, caching per call site (ruling 14). 0b's `joininfo` raise for `==>` and `leaf()`'s
"another table" raise go; a same-row `match_bound` in `baserestrictinfo` is a residual
(`Rule::Unrecognized`) that Postgres evaluates. With no local `==>`, the hook leaves the
relation's paths to Postgres (a seqscan or other index path with the `match_bound` filter); Task 15
adds parameterized ones beside them.

- [ ] **Step 1: Write the failing tests** (`authors (id int, topics text)` 50 rows, `posts (id int,
  author int, body text, title text)` 2,000 rows, a bitbm25 index on `posts (body)` and on `posts
  (title)`, `tags (id int, label text)` with a bitbm25 index on `label`; "no `==>` operator"
  below means EXPLAIN (VERBOSE, COSTS OFF) prints no ` ==> ` operator, since from Task 15 a
  parameterized scan shows its leaves as `bitbm25.leaf(..)` rather than `match_bound`):
  - `join_clause_evaluates_anywhere`: `SELECT a.id, p.id FROM authors a, posts p WHERE p.body ==>
    a.topics` and `.. JOIN posts p ON p.body ==> a.topics AND p.author = a.id` → rows equal the
    union of the per-author constant queries; no `==>` operator.
  - `three_relation_join`: `authors a, posts p, tags t WHERE p.body ==> a.topics AND t.label ==>
    p.title` → rows equal the per-row constant queries.
  - `same_row_query_text`: `t (id int, body text, q text)`, index on `body`: `body ==> q` → each
    row decided by its own `q` (expected from `SELECT id FROM t WHERE id = <i> AND body ==> '<q_i>'`
    per row); with `SET bitbm25.enable_matcher_scan = off` too (Postgres's own path).
  - `no_rewrite_without_vars`: EXPLAIN VERBOSE of `body ==> 'x'`, of `body ==> $1` (prepared) and
    of a `LATERAL (.. WHERE p.body ==> a.topics ORDER BY .. LIMIT 3)` subquery (a `LIMIT` keeps it
    from being pulled up, so `a.topics` stays an outer-level Var) contains no `match_bound`.
  - `join_clauses_under_every_join_method` (ruling 26): `posts p LEFT JOIN authors a ON (p.body ==>
    a.topics OR p.title ==> 'x')`, the same `OR` as an inner join's clause, `posts p LEFT JOIN
    authors a ON a.id = p.author AND p.title ==> 'x'` (a bare `==>` in `joininfo`), and `SELECT
    p.id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = p.author AND p.title
    ==> 'x')` (an anti-join qual), `authors a LEFT JOIN posts p ON (p.body ==> a.topics) IS NOT
    FALSE` and `.. ON CASE WHEN a.id > 0 THEN p.body ==> a.topics END` (nested under parents with
    no argument list), `authors a LEFT JOIN posts p ON p.author = a.id LEFT JOIN tags t ON p.body
    ==> t.label` (an outer join's qual cloned with a nulling bit) and `authors a LEFT JOIN posts p
    ON p.author = a.id WHERE p.id IS NULL OR p.body ==> a.topics` (a nulled Var in a non-strict
    qual), each under `enable_nestloop`, `enable_hashjoin` and `enable_mergejoin` turned off one
    at a time (so both join orders run): rows equal plain SQL's (the per-row constant queries');
    no `==>` operator.
  - `without_index_still_raises`: `p.note ==> a.topics` (no index on `note`) → 0b's
    `operator-without-index`.
  - `cached_plan_replans`: a prepared join statement under `force_generic_plan` replans after
    `ALTER INDEX <posts body index> SET (retired = true)` (then `operator-without-index`).
  - `full_join_is_postgres_refusal`: `posts p FULL JOIN authors a ON p.body ==> a.topics` →
    SQLSTATE 0A000, message `FULL JOIN is only supported with merge-joinable or hash-joinable join
    conditions`.
  - `match_bound_estimates`: EXPLAIN of `authors a, posts p WHERE p.body ==> a.topics` estimates
    `round(50 × 2000 × 0.005) = 500` rows at the join.
  - `query_from_another_table_plans` (0b's test, turned around).
  - `match_bound_called_directly`: `SELECT bitbm25.match_bound('a', 'a', '<a btree oid>'::oid, 1)`
    → 0b's `not-a-bitbm25-index`; oid `0` → 42704 `index-not-found`; the posts body index with
    column `9` → 22023 `invalid-input`; with its oid and column 1 → `true`.
- [ ] **Step 2: Run** — fails (0b raises `query-unsupported`).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Planning check**, on the parent's go (two release installs): the single-user
  procedure of Task 22's Step 2 (two installs and data directories) with one table made by hand
  (`CREATE TABLE t (id int, body text); INSERT INTO t SELECT g, 'w' || g % 97 || ' x' FROM
  generate_series(1, 1000) g; CREATE INDEX ON t USING bitbm25 (body); CREATE TABLE u (id int);
  INSERT INTO u SELECT generate_series(1, 1000)`), the branch point against here, each file's
  first statement once as its open file (as Task 22's Step 3), `EXPLAIN (COSTS OFF) SELECT id FROM t WHERE body
  ==> 'x'` and the same joined to a second table by `t.id = u.id` (no `==>` in the join clause),
  each × 2,000 per file, `ab.py 6` → both ≤ 1.005. Ledger the ratios.
- [ ] **Step 6: Commit** `pg: ==> with query text from a relation evaluates through match_bound`.

### Task 15: Parameterized paths and `LATERAL`

**Files:**
- Modify: `pg/src/scan/plan.rs` (`set_rel_pathlist`: 0b's lateral refusal goes; parameterized
  paths), `pg/src/plan_tests.rs` (`lateral_placeholder_refused` → `lateral_placeholder_planned`),
  `pg/src/scan/pred.rs` (`build` takes extra clauses; `match_bound` calls on a cover
  index's column are leaves), `pg/src/scan/exec.rs` (the view kept across rescans),
  `pg/src/scan/cost.rs` (parameterized rows), `pg/src/query_shape_tests.rs`

**Interfaces:**
```rust
// pred.rs
pub(crate) unsafe fn build(root, rel, index, desc: &Descriptor, ops: MatchOps, extra: &[*mut pg_sys::RestrictInfo]) -> Built;
pub(crate) struct LeafEntry { /* .. */ pub(crate) outer: bool } // query text holds an outer reference: never implied
// exec.rs
pub(crate) struct Inner { /* .. */ view: Option<crate::view::View> } // reused while the metapage's (incarnation, generation) is unchanged
#[cfg(any(test, feature = "pg_test"))] pub(crate) static VIEW_OPENS: std::sync::atomic::AtomicU64;
```
`plan.rs`'s `is_match`/`matches_in` also take a `match_bound` call (`shape::match_bound_oids`)
whose query text holds no Var of the relation itself (a same-row `match_bound` stays a residual
that Postgres evaluates, Task 14: it never enters the main entry, the cover or a matcher plan).
The hook gets a second entry: a relation with no local `==>` but `match_bound` clauses in
`rel->joininfo` takes the index from the call's oid argument (re-checked: live, eligible) and adds
parameterized paths **beside** Postgres's own, without clearing `pathlist`; until Task 16, the
lowest-oid index among the calls' oids is taken and `match_bound` clauses on another index stay
join filters (never 0b's `leaves-on-several-indexes`). Paths: for each
distinct relid set referenced by those join clauses whose document is a column of the chosen index
(or cover, Task 16), united with `rel->lateral_relids`, deduplicated, plus their union: `ppi =
get_baserel_parampathinfo(root, rel, required_outer)`; the tree is built from `baserestrictinfo`
plus `ppi->ppi_clauses` (the builder's `atom` takes a `match_bound` call whose document is an
index column and whose query text references only `required_outer` as a leaf with `outer =
true`); a row path and, with score pathkeys, an ordered path, each with `param_info = ppi` and rows
`ppi->ppi_rows`. A relation with `lateral_relids` gets only paths parameterized by at least them
(its local-leaf paths included). Leaf query expressions stay in `custom_exprs` (0b's
`plan_custom_path`), so `create_customscan_plan` replaces outer Vars with nestloop params;
`rewrite_leaves` replaces the scan's `match_bound` leaves in its quals with `bitbm25.leaf(S, i)`,
so returned rows aren't analysed again. A `bitbm25.score` bound to the relation under a plan that
isn't the parameterized scan raises 0b's `score-unbound`.

- [ ] **Step 1: Write the failing tests** (Task 14's tables):
  - `lateral_top3_per_outer_row`: `SELECT a.id, s.id, s.score FROM authors a CROSS JOIN LATERAL
    (SELECT p.id, bitbm25.score(p.ctid) AS score FROM posts p WHERE p.body ==> a.topics ORDER BY 2
    DESC LIMIT 3) s` → per author, the constant query's top 3 (ids and scores bit for bit);
    `VIEW_OPENS` grows by 1 over the 50 rescans.
  - `join_clause_parameterized_scores`: `authors a LEFT JOIN posts p ON p.body ==> a.topics` with
    `bitbm25.score(p.ctid)`: EXPLAIN shows `Nested Loop Left Join` over `Custom Scan (bitbm25)` with
    `Predicate: Leaf 0`; rows and scores equal the per-author constant queries.
  - `left_joins`: `posts p LEFT JOIN authors a ON p.body ==> a.topics` → exact rows (unparameterized);
    adding `bitbm25.score(p.ctid)` raises `score-unbound` (0b's SQLSTATE 0A000) with the HINT this
    task gives it: `Call bitbm25.score in the select list of the query that has the ==>; for a
    score per joined row, search inside a LATERAL subquery: .. CROSS JOIN LATERAL (SELECT ..,
    bitbm25.score(ctid) FROM t WHERE col ==> outer.text ..)` (`exec.rs`'s `unbound` and
    `docs/errors/score-unbound.md` updated). Neither raises `could not devise a query plan`.
  - `lateral_rel_all_paths_parameterized`: 0b's `lateral_placeholder_refused` (`plan_tests.rs`)
    turned around and renamed `lateral_placeholder_planned`: `SELECT * FROM o LEFT JOIN LATERAL
    (SELECT s.id, o.x AS ox FROM s WHERE s.body ==> 'rare') l ON true` (a PlaceHolderVar gives
    `s` `lateral_relids`) plans, never `could not devise a query plan`, EXPLAIN shows the bitbm25
    scan parameterized, and rows equal plain SQL's; the same shape over Task 14's `authors`/`posts`.
  - `two_and_three_relation_joins_score`: the Task 14 join shapes with `bitbm25.score(p.ctid)` under
    `SET enable_hashjoin = off, enable_mergejoin = off`: scores equal the per-row constant queries'.
  - `score_per_side_of_a_join`: `posts p JOIN authors a ON p.author = a.id WHERE p.body ==> 'x' AND
    a.topics ==> 'y'` (an index on `authors (topics)`), `bitbm25.score(p.ctid) +
    bitbm25.score(a.ctid)` → each sum equals the two one-table scores' sum.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18` and `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: parameterized scans for join clauses and LATERAL; the view kept across rescans`.

### Task 16: The cover, sources and the two forms (planning)

**Files:**
- Create: `pg/src/scan/multi.rs` (+ `mod` line)
- Modify: `pg/src/scan/plan.rs` (`choose_index` → `multi::choose_cover`; `Mode::Multi`;
  `Private.multi`; `set_rel_pathlist` offers multi paths; `leaves-on-several-indexes` retired),
  `pg/src/scan/pred.rs` (`Ctx` over a cover: `build_cover`; `LeafEntry.source`; `Filter.src`),
  `pg/src/scan/cost.rs` (`multi_cost`), `pg/src/query_shape_tests.rs`, `pg/src/plan7_tests.rs`
  (`leaves_on_two_indexes_refused` becomes `leaves_on_two_indexes_planned`: its table `d` with
  `d_t (title)` and `d_b (body)` plans `Custom Scan (bitbm25 multi)` with both sources),
  `pg/docs/errors/leaves-on-several-indexes.md`

**Interfaces:**
```rust
// plan.rs (Private::decode gets an explicit arm per mode byte, 0, 1 and 2, and panics on any
// other: 0b maps every byte but 1 to Row, which would run a copied multi plan as a single-index scan)
pub(crate) enum Mode { Row = 0, Matcher = 1, Multi = 2 }
pub(crate) struct Private { /* 0b's */ pub(crate) multi: Option<crate::scan::multi::MultiPlan> }
// multi.rs
pub(crate) struct Cover { pub(crate) indexes: Vec<*mut pg_sys::IndexOptInfo>, pub(crate) leaf_index: Vec<u8> }
/// Spec "Index choice": one index covering every leaf → that index (0b's rule); else greedy:
/// the index covering most unassigned leaves, ties by most covered filters, fewest pages, lowest oid.
pub(crate) unsafe fn choose_cover(root, rel, rte, op: MatchOps, lefts: &[*mut pg_sys::Node]) -> Cover;
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Source { Index { oid: pg_sys::Oid, holds_every_row: bool, filter_only: bool }, Bitmap { clause: u16, plan: u16 } }
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Form { Intersect { driving: Vec<u8> }, Union }
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MultiPlan { pub(crate) sources: Vec<Source>, pub(crate) form: Form, pub(crate) nra: bool, pub(crate) key_source: Option<u8> }
pub(crate) fn homogeneous(p: &PlanPred, tree: &Tree, src: u8) -> bool;
pub(crate) fn union_narrowing(p: &PlanPred) -> bool;
/// Whether a text-only source may drive: every top-level conjunct it owns narrows under
/// `narrows_given(tree, false)` (Task 12).
pub(crate) fn may_drive(tree: &Tree, src: u8, holds_every_row: bool) -> bool;
/// Pred_i as a PlanPred: intersect And(T_i ∪ {Or(R_i ∪ {True})}) for a driving source, union
/// Or(every leaf of i, every positive filter atom of i), each leaf its own atom.
pub(crate) fn source_pred(tree: &Tree, src: u8, form: &Form) -> PlanPred;
/// The plan's implied leaves: top-level leaves of driving bitbm25 sources only.
pub(crate) fn implied_for(tree: &Tree, form: &Form, sources: &[Source]) -> Vec<u16>;
pub(crate) unsafe fn multi_paths(root, rel, rte, op: MatchOps, built: &crate::scan::pred::Built, cover: &Cover);
pub(crate) static mut MULTI_PATH_METHODS: pg_sys::CustomPathMethods;  // "bitbm25 multi"
pub(crate) static mut MULTI_SCAN_METHODS: pg_sys::CustomScanMethods;  // "bitbm25 multi", exec::create_state;
// registered with RegisterCustomScanMethods in plan::register (plan copy, readfuncs, workers)
// cost.rs
/// Σ streamed sources' 0b `Estimate` costs + Σ bitmap sources' `indextotalcost` + heap fetches
/// (`index_pages_fetched` over the candidate estimate, once) + probed sources'
/// `candidates × c_probe() × probed leaves`; candidates multiply selectivities (intersect) or add
/// them capped at the table's rows (union).
pub(crate) unsafe fn multi_cost(root, rel, plan: &MultiPlan, est: &[Estimate], bitmap_costs: &[f64]) -> (f64, f64, f64 /* rows */);
// c_probe() from Task 14
```
Offering: when one index covers every leaf, 0b's paths as today, plus multi paths only when a
filter source (another bitbm25 index covering a top-level filter the leaf index doesn't) or a
bitmap atom exists (Task 18); otherwise the cover's multi paths (the cheapest form per driving set,
each beside the matcher only where neither form applies). `bitbm25.debug_multi_index` forces a
form where it applies; a forced form that doesn't apply gives the NOTICE `bitbm25.debug_multi_index
= <form> does not apply to this query; planning as auto` and the auto plans. EXPLAIN (plan part):
`Source: <index> (leaves 0, 2)` / `(filters)`, `Combine: intersect|union`, `Driving: <names>`,
`Probed: <names>`. A tree with neither leaves on several indexes nor a filter or bitmap source never
calls `multi.rs` (the path list is 0b's).

- [ ] **Step 1: Write the failing tests** (EXPLAIN-level; execution is Task 17):
  - `cover_is_greedy`: `c (id int, title text, body text, note text)` with `ix_t (title)`, `ix_b
    (body)`, `ix_tb (title, body)`: `title ==> 'x' OR body ==> 'y'` plans `Custom Scan (bitbm25)` on
    `ix_tb`; after `DROP INDEX ix_tb`: `Custom Scan (bitbm25 multi)`, `Combine: union`, `Source:
    ix_t (leaves 0)`, `Source: ix_b (leaves 1)`; with `ix_bn (body, note)` added, `title ==> 'x' OR
    body ==> 'y' OR note ==> 'z'` → sources `ix_bn (leaves 1, 2)` then `ix_t (leaves 0)`.
  - `forms_chosen`: `title ==> 'x' AND body ==> 'y'` → `Combine: intersect`; `title ==> 'x' OR
    note = 'y'` (no index on note) → `Mode: matcher`.
  - `text_only_source_not_driving`: `title ==> 'x' AND (NOT (body ==> ANY($1)) OR body ==> 'z')`
    (prepared, `force_generic_plan`, `debug_multi_index = intersect`) → `Driving: ix_t`, `Probed:
    ix_b` (forced: the driving set is otherwise a cost choice; `ix_b` is excluded by rule).
  - `implied_per_plan`: `debug_multi_index = intersect`; with `ix_b` made a probed source (its
    conjunct written as `(body ==> 'y' OR NOT (body ==> ANY($1)))`, which can't drive on a
    text-only index), the quals show `bitbm25.leaf(<key>, 1)`; for `title ==> 'x' AND body ==>
    'y'` with both driving (the test hook `LAST_PATHS` shows the chosen `Driving:` set), no
    `Filter:` line.
  - `debug_multi_index_forces`: `union` on `title ==> 'x' AND body ==> 'y'` → `Combine: union`;
    `intersect` on `title ==> 'x' OR body ==> 'y'` → the NOTICE and `Combine: union`.
  - `filter_source_beside_single_index`: `f (id int, body text, price int)`, `ix_body (body)`,
    `ix_price (price)` (bitbm25, covering `price`): `body ==> 'x' AND price > 3` under `SET
    bitbm25.debug_multi_index = intersect` shows `Source: ix_price (filters)`; under `auto` the
    cheaper of 0b's plan and the multi plan (both offered: `LAST_PATHS` test hook lists both).
  - `single_index_plans_unchanged`: for `body ==> 'x'`, `body ==> 'x' AND note = 'y'` (no index on
    note), `body ==> 'x' ORDER BY score LIMIT 10`, `count(*)` of `body ==> 'x'`: EXPLAIN (COSTS
    OFF) text equals the branch point's (recorded as expected strings) and the test hook
    `LAST_PATHS` (`#[cfg(any(test, feature = "pg_test"))]`, set by `set_rel_pathlist`: each added
    path's methods name and `Mode`) lists only 0b's paths. (Costs and planning work are Task 22's.)
  - `leaves_on_several_indexes_retired`: 0b's former error case plans.
  - `multi_paths_not_count_paths`: `SELECT count(*) FROM c WHERE title ==> 'x' OR body ==> 'y'` (no
    `ix_tb`) → `Aggregate` over `Custom Scan (bitbm25 multi)`, never `bitbm25 count`.
- [ ] **Step 2: Run** — fails (0b raises `leaves-on-several-indexes`).
- [ ] **Step 3: Implement** planning; `plan_custom_path` for `MULTI_PATH_METHODS` produces a
  `CustomScan` with `MULTI_SCAN_METHODS`; execution of `Mode::Multi` raises `not-supported-yet`
  until Task 17 (tests here are EXPLAIN-only), so until Task 17 multi paths beside a single-index
  plan (filter and bitmap sources) are offered only under a forced `debug_multi_index`; Task 17
  turns them on under `auto`.
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: leaves on several indexes: the cover, sources and forms`.

### Task 17: Multi-source execution: merge, probes, leaf values, replayed scores

**Files:**
- Create: `pg/src/scan/multi_exec.rs`
- Modify: `pg/src/scan/exec.rs` (`Mode::Multi`; `Inner`'s per-source descriptors; `start` and
  `next` branch), `pg/src/scan/matcher.rs` (sources; probes), `pg/specs/epq.spec`,
  `pg/expected/epq.out`, `pg/src/query_shape_tests.rs`

**Interfaces:**
```rust
// exec.rs
enum Mode { /* 0b's */ Multi(Box<crate::scan::multi_exec::Merge>) }
pub(crate) struct Inner { /* .. */ source_desc: Vec<Arc<Descriptor>>, source_schema: Vec<Arc<bitbm25::Schema>> } // [0] = the single index's
impl Inner { fn store_all(&mut self, truths: Vec<Truth>); } // every logical leaf's value for the row
// matcher.rs
pub(crate) struct BatchSource { pub(crate) index: pg_sys::Relation, pub(crate) desc: Arc<Descriptor>, pub(crate) schema: Arc<bitbm25::Schema>, pub(crate) pred: bitbm25::Pred, pub(crate) stats: bitbm25::CollectionStats }
pub(crate) struct SourceHit { pub(crate) score: f32, pub(crate) truths: Vec<Truth>, pub(crate) contributions: Vec<Vec<f64>> }
impl Batches { pub(crate) unsafe fn new(heap, estate, sources: Vec<BatchSource>, contributions: bool) -> Batches; } // one source, false: 0b's behaviour
/// Each row's hits in `src` from a batch segment of those heap rows searched with `src`'s statistics
/// (pred: Or(each of its leaves, True)), with contributions.
pub(crate) unsafe fn probe_rows(heap, estate, src: &BatchSource, rows: &[(u64, *mut pg_sys::TupleTableSlot)]) -> Vec<SourceHit>;
// multi_exec.rs
pub(crate) struct Merge { /* sources' sorted streams, bitmap TIDs (Task 18), probes, the plan */ }
pub(crate) unsafe fn start(inner: &mut Inner, plan: &MultiPlan) -> Merge;
impl Merge { pub(crate) unsafe fn next(&mut self, inner: &mut Inner) -> Option<(u64 /* tid */, Vec<Truth>, Option<f32>)>; }
/// The oracle's walk over the rewritten logical tree: each TRUE leaf's contributions in order into
/// one f64; And, Or, Not recurse; DisMax adds its best child holding a TRUE leaf, each apart.
pub(crate) fn replay(p: &PlanPred, truths: &[Truth], contributions: &dyn Fn(u16) -> &[f64], acc: &mut f64);
```
Per spec "Sources and the two plan forms": each bitbm25 source searches its `source_pred` (Task
16) through 0b's `engine_pred` pipeline with its own descriptor and schema and the shared
`values` (`candidate` with that source's `unknown`, `impure` and array states, then `to_engine`,
then `engine_leaf_indexes` to map the source's `Cursor::leaves` and contributions back to logical
leaf ordinals; its unknown leaves stored as UNKNOWN, never parsed as `""`) and
`Search::in_schema(..).with_contributions().cursor()` drained and sorted by id with each row's
leaf values and contributions (the cursor is best first; 0b's `Mode::Sorted` sorts the same way);
bitmap sources yield
TIDs (Task 18). Intersect: candidates are the driving sources' common ids; probed sources run
`probe_rows` on candidate batches (batch size the builder's). Union: candidates are the union; a
row missing from bitbm25 source i gets for each of i's leaves its not-TRUE value from the heap row
(the indexed expression evaluated, no analysis): UNKNOWN if in `unknown` or the expression is
NULL, else FALSE, an array leaf through `ArrayLeaf::value`. Scores: `replay(&tree.pred, ..)` rounded
once to `f32`. Rows come out in heap order (sorted ids). Implied leaves are `implied_for`'s.
EvalPlanQual's `recheck` evaluates every leaf through `evaluate_leaf` with `leaf.source`'s
descriptor. A tree that is neither form runs the matcher scan with one `BatchSource` per bitbm25
source. EXPLAIN ANALYZE adds `Rows Read: <source> <n>, ..` and `Probes: <n>`. A rescan (a
parameterized or `LATERAL` multi scan) drops the `Merge` and starts the next one from the new
values; Task 18's bitmap children, initialized once, are `ExecReScan`ned, never initialized
again.

- [ ] **Step 1: Write the failing tests:**
  - `multi_equals_matcher_and_single_index`: `m (id int, title text, body text, note text, tags
    text[])` 2,000 seeded rows (NULL and empty fields), single-column indexes on each text column,
    and `m1`, a copy with one index over all of them: 200 random WHERE trees seeded 31 (AND, OR,
    NOT; `ANY` with NULL elements and empty arrays; dis-max with t 0, 0.3, 1; boosts incl.
    negative; constants): for each of `intersect`, `union`, `matcher`, `auto` that applies, rows
    equal `m1`'s single-index plan's and the matcher's; scores within one f32 ulp of `m1`'s.
  - `union_not_true_values`: `SELECT id FROM m WHERE (title ==> 'x' OR body ==> 'y') AND (title
    ==> 'x') IS UNKNOWN` → rows whose title is NULL and body matches `y`; `.. IS FALSE` → title not
    NULL and not matching; with `title ==> ANY(ARRAY['x', NULL])` the second set becomes UNKNOWN.
  - `intersect_probe_filters`: `title ==> 'x' AND body ==> 'y'` forced with `ix_b` probed: rows
    equal plain SQL; a row matching only `x` is rejected by `bitbm25.leaf(.., 1)` in the quals.
  - `multi_scores_replay`: `title ==> 'x^-1' OR body ==> 'x'` (negative weight): each score equals
    `m1`'s bit for bit (same contributions, same order, one rounding).
  - `filter_source_rows`: Task 16's `f` query `body ==> 'x' AND price > 3` under `SET
    bitbm25.debug_multi_index = intersect` returns plain SQL's rows and the single-index plan's
    scores bit for bit.
  - `dismax_across_indexes`: `bitbm25.disjunction_max(ARRAY[title ==> 'x', body ==> 'x'], t)` on
    `m` for t 0, 0.1, 1: rows equal `m1`'s; scores equal `m1`'s bit for bit (the replay over the
    rewritten tree).
  - Isolation `epq.spec`: a permutation where session 1 updates a row's `body` under a two-index
    intersect plan's `SELECT .. FOR UPDATE` in session 2, and one with an `ANY` leaf holding a
    NULL element (`body ==> ANY(ARRAY['x', NULL]) IS NOT FALSE`) on a single-index plan
    (`expected/epq.out` regenerated and reviewed: the rechecked row uses the new text, its leaf
    UNKNOWN or TRUE as SQL says).
- [ ] **Step 2: Run** — fails (`not-supported-yet`).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18` and `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: multi-source scans: intersect, union, probes, replayed scores`.

### Task 18: Bitmap sources

**Files:**
- Modify: `pg/src/scan/multi.rs` (discovery), `pg/src/scan/plan.rs` (`custom_paths` /
  `custom_plans`), `pg/src/scan/multi_exec.rs` (the bitmap child), `pg/src/scan/cost.rs`,
  `pg/src/scan/pred.rs` (`Built.residual_nodes`), `pg/specs/epq.spec`, `pg/src/query_shape_tests.rs`

**Interfaces:**
```rust
// pred.rs
pub(crate) struct Built { /* 0b's */ pub(crate) residual_nodes: Vec<*mut pg_sys::Node> } // planning only, by clause
// multi.rs
/// The cheapest BitmapHeapPath answering `clause` (a top-level conjunct, or a positive atom under
/// an OR) over a plain key column of a non-bitbm25 index of `rel` with `amgetbitmap`: `col op c` /
/// `c op col` (op in the column's opfamily, `get_op_opfamily_strategy`; c a Const, Param or stable
/// expression without Vars of rel), `col = ANY(array)` (`amsearcharray`), `col IS [NOT] NULL`
/// (`amsearchnulls`), or an OR of such atoms (`create_bitmap_or_path`); partial indexes need
/// `predOK`. None when `bitbm25.enable_index_probe` is off.
pub(crate) unsafe fn bitmap_source(root, rel, clause: *mut pg_sys::Node) -> Option<*mut pg_sys::Path>;
/// An IndexClause for `rinfo` on `index`'s column `col`, commuting `c op col`.
unsafe fn index_clause(root, index: *mut pg_sys::IndexOptInfo, col: i32, rinfo: *mut pg_sys::RestrictInfo) -> Option<*mut pg_sys::IndexClause>;
// multi_exec.rs
struct BitmapChild { state: *mut pg_sys::PlanState, exact: Vec<u64>, lossy: Vec<pg_sys::BlockNumber> }
```
Paths come from `create_index_path` (bitmap, no ordering), `create_bitmap_or_path`,
`create_bitmap_heap_path`; the relation's `IndexOptInfo` and restriction lists are never edited.
The `BitmapHeapPath` goes in the custom path's `custom_paths`; `plan_custom_path` receives its plan
in `custom_plans`; at execution only its `lefttree` (the bitmap qual) is `ExecInitNode`d and run
with `MultiExecProcNode`, giving a `TIDBitmap` iterated per ruling 22; a lossy page contributes
every line pointer of that heap page as a candidate; the bitmap's TIDs are intersected or united
with the bitbm25 sources' id lists before any heap fetch (spec "Execution order"); the atom stays
a qual, so Postgres rechecks every bitmap row. EXPLAIN ANALYZE adds `Bitmap: exact <e> pages,
lossy <l> pages` per bitmap source. Cost: the bitmap path's `indextotalcost` only. `bitbm25.planner_warnings` names a
residual that had no bitmap source: `<clause> has no index to probe: it stays a filter`.

- [ ] **Step 1: Write the failing tests** (`d (id int, body text, author_id int, n int, pad
  text)` 20,000 rows with a 1,000-byte `pad` (about 7 rows a page, about 2,900 pages), author 42
  on 2 rows, btree on `author_id`, `id`, `n`; bitbm25 on `body`):
  - `bitmap_source_intersect`: `body ==> 'x' AND author_id = 42` → `Combine: intersect`,
    `Source: d_author_id_idx (bitmap: author_id = 42)` among `Driving:`; rows equal plain SQL;
    EXPLAIN ANALYZE shows `Rows Read` per source.
  - `bitmap_source_union`: `body ==> 'x' OR id = 7` → `Combine: union`; rows include row 7 with
    score 0 when it doesn't match `x`.
  - `bitmap_shapes`: `42 = author_id` (commuted), `author_id = ANY('{42, 43}')`, `author_id IS
    NULL`, `(author_id = 42 OR n = 3)` (a `BitmapOr`), a partial btree `WHERE n > 0` with `n > 5`
    in the query, and [ps-shapes]'s stable-expression range `created_at >= now() - interval '7
    days'` (a `timestamptz` column with a btree) under `ORDER BY 2 DESC LIMIT 10` → each a bitmap
    source (under `debug_multi_index = intersect`); `lower(body) = 'x'` (no expression index) stays
    a filter and the warning names it.
  - `bitmap_lossy_pages`: `SET work_mem = '64kB'`, `SET bitbm25.debug_multi_index = intersect`, the
    test hook `multi::FORCE_DRIVING` (`#[cfg(any(test, feature = "pg_test"))]`, the driving set by
    source name) set to the btree and `body`,
    `body ==> 'x' AND n < 10000` (n spread over every page, half the rows: past the ~1,000 exact
    pages 64kB holds) → the scan's own EXPLAIN ANALYZE line `Bitmap: exact <e> pages, lossy <l>
    pages` shows `l > 0` (the BitmapHeapScan plan is never initialized, so the scan reports it);
    rows equal plain SQL (lossy pages rechecked).
  - `enable_index_probe_off`: with it off, `body ==> 'x' AND author_id = 42` plans 0b's
    single-index row scan: EXPLAIN shows `Custom Scan (bitbm25)` with `author_id = 42` as a
    `Filter`, no `bitbm25 multi`, and `LAST_PATHS` lists only 0b's paths.
  - `epq.spec`: a union plan with a bitmap source under concurrent update.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18` and `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: other Postgres indexes as bitmap sources of a bitbm25 scan`.

### Task 19: Top-k across sources: NRA and TA

**Files:**
- Modify: `pg/src/scan/multi_exec.rs`, `pg/src/scan/multi.rs` (pathkeys, `nra`, `key_source`),
  `pg/src/query_shape_tests.rs`

**Interfaces:**
```rust
/// Σ f64(next_up(last_s)) over the sources, × (1 + (n + 1)·2^-52), n the plan's leaf count,
/// rounded toward +∞ to f32: never below the rounded score of any row it bounds.
pub(crate) fn bound_of(lasts: &[f32], n_leaves: usize) -> f32;
fn round_up(x: f64) -> f32; // the least f32 ≥ x
/// Planning: no DisMax whose children lie in different sources, every LeafEntry.weight ≥ 0, and
/// every leaf whose query text is a Const parses (as cost.rs's estimate does) with no negative
/// weight or constant; a non-constant text is decided at execution (ruling 19).
pub(crate) fn nra_applies(tree: &Tree, const_texts: &[Option<&str>]) -> bool;
```
Per spec "Top-k": with pathkeys `score DESC` and every scored source streaming (`.order(vec![Score])
.with_contributions().cursor()`), the scan reads cursors best first, round-robin (step sizes the
builder's), after every streaming source's first row; intersect uses NRA over the driving sources
(a row seen in all is complete; an incomplete row's bound adds `f64(next_up(last))` of each source
that hasn't yielded it; a row missing from an exhausted source is dropped; unseen rows bounded by
the sum, or excluded once any driving source is exhausted); union uses TA (a first-seen row probed
in every other bitbm25 source, so seen rows are complete; unseen rows bounded by the
non-exhausted sources' sum; a bitmap source's rows probed when read, and it is read whole once the
unseen bound reaches 0). The best complete row is output once `(score, id)` is strictly better
than every bound compared after rounding; a tie at a bound waits. A probed scored source in
intersect form, or column keys not all in one driving source: collect and let Postgres sort (no
pathkeys). Column keys all in one driving source `s` (intersect): `s` streams in key order, the
other driving sources are read first into maps from id to leaf values and contributions (so the
combined score can be replayed), only the column keys are advertised (Postgres's
Incremental Sort orders by score within a group). At execution a negative weight or constant
switches to collect-and-sort inside the scan (ruling 19). Multi-source plans never use
`bounded(k)`; cursors stop lazily.

- [ ] **Step 1: Write the failing tests** (`m` and `m1` from Task 17, with 30 duplicated rows so
  scores tie, plus a column `n int` and `ix_bn (body, n)` replacing `ix_b` for the column-key
  test):
  - unit `bound_of_cases` (no Postgres): `bound_of(&[1.0, 2.0], 2) ≥ 1.0 + 2.0` and is the least
    f32 ≥ `(f64(next_up(1.0)) + f64(next_up(2.0)))·(1 + 3·2^-52)`; `bound_of(&[0.0], 1) > 0`.
  - `nra_equals_exhaustive` (`m` is insert-only, so ids follow heap order and `ORDER BY .., 1`
    breaks ties as the engine does): 300 queries seeded 37 `title ==> q1 AND body ==> q2 ORDER BY 2 DESC
    LIMIT k` (k in 1, 10, 100) on `m`: ids and scores equal the same statement ordered `2 + 0 DESC,
    1` (no pathkeys: collect and Sort), bit for bit, ties in id order.
  - `ta_equals_exhaustive`: the same for `OR`.
  - `negative_boost_falls_back`: `title ==> 'x^-1' OR body ==> 'y' ORDER BY 2 DESC LIMIT 10`
    (constant text: `nra_applies` false, a `Sort` above the scan) and the same with the text as
    `$1` under `force_generic_plan` (pathkeys advertised; the scan collects and sorts itself,
    ruling 19): both in the collected form's order, scores bit for bit.
  - `ties_at_the_cut`: 20 identical rows, `LIMIT 5` → the 5 lowest ids.
  - `dismax_across_sources_no_nra`: `bitbm25.disjunction_max(ARRAY[title ==> 'x', body ==> 'x'],
    0.1) ORDER BY 2 DESC LIMIT 10` plans a `Sort` (or `Limit` over the collected scan without
    pathkeys) above `Custom Scan (bitbm25 multi)`; rows and scores equal the collected form's.
  - `column_keys_in_one_source`: with `ix_bn (body, n)`: `title ==> 'x' AND body ==>
    'y' ORDER BY n, 2 DESC LIMIT 10` → `Incremental Sort` above `Custom Scan (bitbm25 multi)`; rows
    equal plain SQL.
- [ ] **Step 2: Run** — fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18` and `PGPORT=29217 ./check.sh 17` → all pass.
- [ ] **Step 5: Commit** `pg: top-k across sources by NRA and TA, exact to the tie`.

### Task 20: Lead shapes, error pages, README

**Files:**
- Create: `pg/t/032_lead_shapes.pl`, `pg/docs/errors/{query-array-form-unsupported,dismax-tie-breaker-out-of-range}.md` (if not made in Tasks 12-13)
- Modify: `pg/docs/errors/README.md`, `pg/README.md`

- [ ] **Step 1:** `t/032_lead_shapes.pl` (skips without `LEAD_PORT`, as `t/030`): the same tables
  on a Lead database and here with single-column indexes, and here once more on one multi-field
  index: several `==>` under `AND` and `OR`, `==> ANY (..)`, a join with a score on each side, the
  `LATERAL` top 3, `==>` with a btree lookup under `AND` and under `OR`: rows equal, top-10 ids
  equal up to ties. `perl -c` passes; under `check.sh` it reports `skipped`.
- [ ] **Step 2:** Pages complete for the five new ids and `index-not-found` (the spec's "Errors" HINTs; `query-array-
  form-unsupported`'s Fix gives the `EXISTS (.. unnest ..)` form for `ANY` and the `NOT EXISTS
  (.. WHERE NOT (col ==> q.t))` form for `ALL` with its NULL-element difference); the two retired
  pages per ruling 21; index rows.
- [ ] **Step 3:** README: boosts and constants, `AT LEAST`, `ANY`, `bitbm25.alias`,
  `bitbm25.disjunction_max`, several indexes (cover, sources, forms, EXPLAIN), joins and `LATERAL`
  (with the `FULL JOIN` → `LEFT JOIN .. UNION ALL` rewrite and `score-unbound`'s `LATERAL` form),
  the two GUCs, the spec's ParadeDB table, the dis-max all-negative difference from Tantivy, and
  the two scoring differences from Lead: a span-context `AT LEAST` that matches nothing weighs
  nothing, and scores across indexes are summed exactly (Lead sums per-index `f32` scores).
- [ ] **Step 4: Run** `PGPORT=29218 ./check.sh 18`, then `PGPORT=29217 ./check.sh 17` → all pass (`every_error_id_has_page`).
- [ ] **Step 5: Commit** `pg: Lead shape comparison, error pages and README for query shape`.

### Task 21: The SQL oracle learns query shape (open-search-bench `qs-bench`)

**Files:**
- Modify: `bench/tinql.py`, `bench/sql_oracle.py`, `tests/test_tinql_oracle.py`,
  `tests/test_sql_oracle.py`

**Interfaces:**
```python
# bench/tinql.py — written from the query-shape spec, sharing no code with the engine
def parse(text: str) -> Node            # + Boost(node, factor), Constant(node, c) at the root, AtLeast(threshold, items), Nothing
def scoring_weights(leaf) -> dict[str, float]   # the additive rule; replaces scoring_terms; a boolean
                                                # AT LEAST walks every item whatever min is, a span-context
                                                # one each written item once, nothing if it can't match
def weighting(leaf) -> float | None     # the root constant, if any
# bench/sql_oracle.py
def leaf_scores(values, query, gaps="collapse", transpositions=False) -> dict   # weights and constants
def any_leaf(values, elements: list | None, gaps="collapse") -> dict             # SQL's = ANY three values per row
def random_stmt(rng, spec) -> str   # + several single-column indexes and btree indexes, ANY (NULL elements, empty), dis-max, joins
```

- [ ] **Step 1: Write the failing tests** (`tests/test_tinql_oracle.py`, no server):
  `test_at_least_counts` (`AT LEAST 2 OF [beer beer wine]` matches `beer`; `AT LEAST 100% OF [,
  t1]` and `AT LEAST 67% OF [, t1 t2]` match nothing; `AT LEAST 0 OF [t1]` doesn't match ``);
  `test_boost_weights` (`"craft beer"^3 OR (craft NEAR/5 beer)` → {craft: 4, beer: 4};
  `(AT LEAST 2 OF [be be or]) NEAR/3 to` → {be: 2, or: 1, to: 1}; `x OR AT LEAST 4 OF [a b c]` →
  {x: 1, a: 1, b: 1, c: 1}; `t1 AND NOT
  t2^2` → {t1: 1}); `test_constant` (`t1^=2` scores 2.0 on matching rows); `test_any_three_valued`
  (the four arrays of Task 12 on its five rows).
- [ ] **Step 2: Run** `uv run pytest tests/test_tinql_oracle.py` → fails.
- [ ] **Step 3: Implement**, then the server test `test_query_shape_against_extension` (skipped
  when `BENCH_PG_DSN` is unreachable): tables with single-column bitbm25 indexes and btree indexes,
  60 statements from `random_stmt` per table spec through `compare`, joins included.
- [ ] **Step 4: Run** the unit tests, then the server test against the pgrx pg18 server (port
  29218, database `sqloracle`, extension from this branch) → all pass.
- [ ] **Step 5: Commit** (open-search-bench) `sql oracle: boosts, constants, AT LEAST, ANY, several indexes and joins`.

### Task 22: The extension gate (instruction counts) and the reported workloads

**Files:**
- Create: `bench/qs_det.py` (open-search-bench: tables and workload SQL files)
- Modify: `pg/README.md` (numbers), the ledger

- [ ] **Step 1: Ask the parent before running** (message; end the turn); every other
  code-running session paused is not required (instruction counts), but no other gate runs.
- [ ] **Step 2: Two installs and data directories.** `/bin/cp -R /Volumes/ExternalData/XDG/pg-bench/18.7
  /Volumes/ExternalData/gate-qs/pg-base` and `pg-head`; `cargo pgrx install --release --pg-config
  <side>/bin/pg_config` from the branch point's worktree and from head. `initdb` `data-base` and
  `data-head` (`fsync = off`, `shared_buffers = 128MB`, `autovacuum = off`, `jit = off`,
  `max_parallel_workers_per_gather = 0`, `max_parallel_maintenance_workers = 0`,
  `default_statistics_target = 400`, so `ANALYZE`'s 120,000-row sample reads every row of the
  100,000-row tables and both sides get identical statistics). Start each in turn on port 28911,
  `createdb gate`, run `python3 bench/qs_det.py setup <dsn>`, which builds its tables itself (the
  same SQL as gate.py's `_setup` for clean, churned, `two_field` and `sparse_t` from
  `synthetic-500000` at 100,000 docs, without its pg_search tables, which pg-bench 18.7 lacks),
  plus the query-shape tables from 100,000 Wikipedia docs: `docs (id, title, body, author_id)`
  with bitbm25 on `(title, body)` only, btree on `author_id` and `id`; `docs2`, the same rows with
  bitbm25 on `title` and on `body` (the two-index workloads: while one index covers every leaf,
  Task 16 offers no multi path), btree on `author_id` and `id`; `authors (id, topics)` 1,000 rows;
  `VACUUM ANALYZE; CHECKPOINT`; stop.
- [ ] **Step 3: Workload files.** `python3 bench/qs_det.py sql <dir>` writes, per workload, a
  file `<wl>.sql` (one statement per line: the first 50 gate queries of the kind × 20
  repetitions, 1,000 statements) and its own setup file `<wl>.open.sql` (that file's first
  statement, once: the same library load, view opens, cache mapping and pending build as the
  workload's own first statement, and nothing else, so `ab.py`'s subtraction leaves the workload's
  work alone); `plan-<wl>.sql` holds the same statements as `EXPLAIN (COSTS OFF)` × 100 (5,000
  statements: planning is cheap, so more of it keeps the setup's ±1.5% below 0.5% of the total)
  with `plan-<wl>.open.sql` its first EXPLAIN once. Every file first runs once through `psql -v
  ON_ERROR_STOP=1` against each side's started server with no error (a single-user backend logs
  an error and goes on, which `ab.py` would not see), and `qs_det.py check` asserts, from one
  EXPLAIN per workload, the node it is meant to measure (`Custom Scan (bitbm25 multi)` for the
  `docs2` two-index workloads, `Custom Scan (bitbm25)` for the single-index ones).
- [ ] **Step 4: Judged runs**, each `python3 bench/det/ab.py 6 'STDIN=<wl>.sql <pg-base>/bin/postgres
  --single -D <data-base> gate' 'STDIN=<wl>.sql <pg-head>/bin/postgres --single -D <data-head>
  gate' 'STDIN=<wl>.open.sql …base…' 'STDIN=<wl>.open.sql …head…'`:
  - queries: top 10 and count × OR and AND × clean and churned; two-field (order field, other
    field); sparse → median ratio ≤ 1.010;
  - planning: `plan-*.sql` of the same workloads plus `body ==> 'x' AND id > 3` on a gate table
    with no btree index (a residual with no bitmap source, so it must plan as before) →
    ≤ 1.005;
  - build: `REINDEX INDEX` of the clean table's index in a file, minus an open file holding
    `SELECT 1` → ≤ 1.03.
  Noise rule as Task 9.
- [ ] **Step 5: Reported runs** at head (and the branch point's equivalent where one runs): the
  spec's table — `body ==> 'a^2 b'`, `'(a b)^-0.5'`, `'a^=1'` (base: `'a b'`, `'(a b)'`, `'a'`);
  `AT LEAST 2 OF [a b c d]`, `AT LEAST 3 OF [8 terms]` (base: the `OR` of the terms); `title ==>
  'x' OR body ==> 'x'` on `docs2`'s two indexes and on `docs`'s `(title, body)` (base: the latter);
  `title ==> 'x' AND body ==> 'y'` on `docs2`; `body ==> 'x' AND author_id = 42` and `body
  ==> 'x' OR id = 7` (base: same SQL); `body ==> ANY (ARRAY[5 queries])`; the `LATERAL` top 3 for
  1,000 authors; `bitbm25.disjunction_max(ARRAY[title ==> 'x', body ==> 'x'], 0.1)` on `docs` and
  on `docs2` — top 10 and
  count each (a query with fewer words than a workload needs is skipped, as in Task 9). Ruling 23's runs with `bitbm25.enable_index_probe` on and off decide its default.
- [ ] **Step 6:** Ledger every ratio; README's numbers; report "inconclusive" or failing workloads
  to the parent (the wall-clock and pg_search runs are the parent's per-wave gate). Commit
  (bitbm25 README, open-search-bench `bench/qs_det.py`) `gate: query shape instruction counts`.

---

## Spec coverage (self-review)

| Spec section | Tasks |
|---|---|
| Boosts `^N` (grammar, range, lowering, spans) | 4, 5, 6, 10 |
| Weights: TIN's additive rule; `pinned_terms` | 0 (check), 4, 6, 8 |
| Constant score `^=c`; `parse_tin_leaf` | 5, 6, 10 |
| `AT LEAST` (boolean, span, counting) | 2, 5, 6, 8, 10 |
| `src/msm.rs` and the composed block test | 1, 2, 3 |
| Several analyses (`bitbm25.alias`) | 11 |
| `==> ANY (..)` | 12 |
| Disjunction-max | 13 |
| Index choice, cover, filter sources | 16 |
| Bitmap sources | 18 |
| Sources and the two forms, implied per plan, exactness | 16, 17 |
| Scores across sources (contributions, replay) | 7, 17 |
| Top-k (NRA/TA), bounded, counts and aggregates | 16, 19 |
| Cost and choice, EXPLAIN, execution order | 16, 17, 18 |
| Query text from another relation (`match_bound`, parameterized, `LATERAL`, same row) | 14, 15 |
| Scores across joined tables | 15, 20 |
| Feature class and switches (two GUCs) | 11, 16, 18, 22 |
| Errors (five ids, two retired; `index-not-found`, ruling 14) | 6, 10, 12, 13, 14, 16, 20 |
| Speed risks and gate workloads | 9, 22 |
| Tests (engine, pg, isolation, SQL oracle, Lead) | 1-8, 10-21 |
| Foundation amendment (revision 5) | 0 (already in 0a `1cb418b`) |

## Review log

- **Self-review (author).** Coverage table above; every spec test bullet mapped to a named test.
  Fixed before review: `$E` must word-split into an `env` call (a leading assignment in a variable
  is not one); a byte span (`ü t^10001` is `4..10`); `ANY` inside a residual must be registered and
  rewritten like a nested `==>`, or Postgres would call the operator; a one-kid `AT LEAST` is the
  kid; encode/decode for every new tree field; EXPLAIN ANALYZE counters; tests for a filter
  source's rows and for dis-max across indexes with and without NRA; the unchanged-plan test
  compares `COSTS OFF` text and the path list, leaving costs to the gate; single-user gate files
  pre-checked through `psql` since a single-user backend doesn't stop on an error.
- **Round 1 (fresh Opus reviewer): NOT ALIGNED, 7 blocking, 19 minor.** All 7 blocking fixed:
  (1) span-context `AT LEAST` weighed each item once per combination; Lead walks written items
  once (`for_each_term`, its `lower.rs` tests): copies after an item's first are now `Unscored`,
  `span::shape` strips `Unscored`/`Boost` so grouping holds, ruling 9 rewritten, `lead_walk` walks
  the written tree; follow-on found while fixing: a boolean `AT LEAST` with `min` above its items
  stays `AtLeast` (not `Or[]`) so its items still score under an `OR`, as Lead's walk visits them;
  (2) the "gapped, > 6" refusal was wrong (no gap filter reads a combination's `Unordered`):
  dropped, only the 64-combination limit, test made "if and only if" (ruling 12);
  (3) two pinned values corrected (`t1 NEAR/1 t2^2 WITHIN 3` precedence; `t3 THEN/0 t4` is a
  `Phrase`); (4) `tinql::parse` itself returns the weighting, every call site listed, `ANY`
  elements through `parse_element` (ruling 25); (5) `is_match`/`matches_in` take `ANY` and
  `match_bound`, a second hook entry for join-only relations, a `joininfo` walk refusing `==>
  ANY/ALL`; (6) every `PlanPred` walk with a catch-all gets a `DisMax` arm (as `Or` where narrowing
  is asked), test `dismax_over_residual_on_text_only`; (7) `$E` didn't word-split in zsh: commands
  now start with an explicit `export`. Minors taken: 1-12, 14-17, 19 (cursor drained and sorted;
  `Mode::Multi` decode arm; `RegisterCustomScanMethods`; GUC enum names; generic-plan tests; the
  `note` column; `segment()`; a LATERAL shape that sets `lateral_relids`; a planning workload
  without a btree; id → contributions maps; `relationOids`; volatile arrays per row and nested
  `ALL`; `match_bound` leaves rewritten to `bitbm25.leaf`; forced forms in cost-dependent tests; a
  column-ordered contributions test; the stable-expression range shape; `check.sh 17` in every pg
  task). Minor 13 (an `OR` join clause with a constant `==>` failing outside the scan) was made a
  fix, not a note: the failure would have depended on the join method chosen, so the hook binds
  such `==>`s in place (ruling 26). Minor 5's prepared tie-breaker became ruling 24 (accepted and
  checked at execution, since a custom plan turns `$1` into a `Const`). Declined: 18 (the bound's
  margin stays the spec's leaf count; the `next_up` slack dominates, as the reviewer notes).
- **Round 2 (fresh Opus reviewer): NOT ALIGNED, 2 blocking, 16 minor** (it recomputed the pinned
  values and found them right, and judged rulings 6, 7, 9, 10, 12, 14, 22, 24 sound). Fixed: (1)
  ruling 26's "a `==>` in a join clause is always nested" was false (an outer-join `ON` qual or an
  anti-join qual naming only the searched relation reaches `joininfo` bare); together with minor
  13 (a support function on `==>` costs every `==>` query a fmgr call against the ≤ 1.005 planning
  gate), ruling 26 now binds `==>` in the hook instead of a support function: every `==>` in
  `joininfo`, bare or nested, and every same-row one, with `predOK`-exact eligibility and reset
  cached selectivities; Task 14 rewritten (`bind_matches`), a planning check right after it, test
  `join_clauses_under_every_join_method`; (2) existing tests that assert retired refusals are named
  with what each becomes (`tests/contract.rs`, `tests/foundation.rs`, `tinql_tests.rs`,
  `plan_tests.rs` ×2, `plan7_tests.rs`, the round-trip files). Minors taken: 1 (`nra_applies`
  parses constant texts), 2 (only `match_bound` without a same-row Var enters the main entry), 3
  (copied patterns charged at lowering, refused with the `AT LEAST`'s span), 4 (`plain()` and the
  text readers skip array leaves), 5 (no short-circuit in the matcher's `AtLeast`), 6, 7, 8
  (`bitbm25_keyword_ops`), 9 (wide rows; the scan reports lossy pages), 10, 11 (`ANY` in
  `epq.spec`), 12, 13 (measured after Task 14), 14 (1,000 statements per file), 16 (README).
  Minor 15 (piece 4's highlight support function) is moot under the new ruling 26.
- **Round 3 (fresh Opus reviewer): NOT ALIGNED, 2 blocking, 12 minor**; it judged ruling 26's
  departure from the spec sound (pointers in `ppi_clauses` and join paths reach createplan after
  the hook; the plan cache copies the Query; EvalPlanQual and semi/anti joins evaluate the bound
  call) and the pinned values right. Both blocking were gaps in ruling 26's binding, fixed: (1)
  `match_index_to_operand` matches only Vars with no `varnullingrels`, and Postgres 16+ clones an
  outer join's qual with nulled Vars, so the document is now matched on a copy with nulling bits
  removed (as piece 4's lookup does), the original kept as the argument, every clone bound; (2) a
  `==>` under `IS NOT FALSE`, `CASE`, a `NullTest` has no argument list, so each RestrictInfo's
  `clause` is rewritten by an expression mutator at any depth, `orclause` walked by hand, every
  touched (sub-)RestrictInfo's cached selectivity and cost reset; tests for both shapes under
  every join method. Minors taken: 1, 2 (EXPLAIN assertions that survive Task 15), 3 (`c_probe()`
  moves to Task 14), 4 (every bitbm25 index of the relation into `relationOids`), 5 (`match_bound`
  opens through `open_bitbm25_index` under `AccessShareLock`; its support function answers only
  selectivity and cost), 6 (an accurate message for `ANY` in an outer join's `ON`), 7 (16 cached
  matchers per call site), 8, 9 (the full "lost" list), 10 (a missed Var-holding `==>` gets the
  per-row treatment), 11 (pattern total counted before refusing), 12.
- **Round 4 (fresh Opus reviewer): NOT ALIGNED, 1 blocking, 16 minor**; it judged rulings 5, 6,
  7, 12, 14, 22, 24 and 26's mechanics sound and the pinned values right. Fixed: (1)
  `exact_filters` (0b's `count.rs`, Covering's `agg.rs`) also ends in `_ => true`, so a dis-max over
  an inexact numeric filter could take the count path unrechecked; it gets a `DisMax` arm, its
  file joins the edit list, test `dismax_count_with_inexact_filter`. Minors taken: 1 (QL's
  `tin_unsupported_constructs`), 2 (ruling 9's `src`), 3 (`score-unbound`'s HINT gains the LATERAL
  form), 4 (`match_bound` with a missing oid or bad column: `index-not-found`, `invalid-input`), 5
  (ruling 27), 6, 7, 8 (Task 14's check behind the parent's go, its table inline), 9, 10, 11, 12,
  13 (`node_postings` for `ANY`), 14, 15, 16 (the Speed constraint names `Inner::store`'s branch).
- **Round 5 (fresh Opus reviewer, the last): NOT ALIGNED, 2 blocking, 13 minor**; it found the
  engine and executor tasks aligned (contributions and replay match `score_node`'s order; the
  NRA/TA bounds are safe with the final rounding; union/intersect leaf values and lossy-page
  candidates exact; the catch-all walks fully enumerated) and the pinned values right. Both
  blocking were in Task 22's gate procedure, fixed: (1) one shared `setup.sql` subtracted more
  setup than each workload pays (every index's view and pending build, and execution-time opens an
  EXPLAIN never does), distorting the ratios; each workload now subtracts its own first statement,
  planning files run 5,000 EXPLAINs, Task 14's check does the same; (2) with a `(title, body)`
  index on `docs`, the two-index workloads would have measured the single-index plan; they move to
  `docs2` (single-column indexes only), and `qs_det.py check` asserts each workload's plan node.
  All 13 minors taken (sources through `engine_pred`, multi-scan rescans, a forced driving set
  for the lossy test, Task 9's comparison within head and `SEG=`, identical statistics on both
  sides, `createdb gate` without pg_search tables, saturating combination counts, `join` and
  `Span::Empty` items, a boost after `*`, `T::Comma` matches, multi paths under `auto` only from
  Task 17, an insert-only `m`, `engine_leaf_indexes` wording, `Prog::eval`).
- **Stopped at the round cap.** Blocking per round: 7 → 2 → 2 → 1 → 2, each round's in a new area
  (TINQL weights and pg walks; existing tests and `joininfo` binding; nulling bits; one catch-all;
  the gate procedure), every one fixed; the last round found the engine and executor tasks
  aligned and its two blocking were gate-procedure defects with mechanical fixes. Verdict after
  the fixes: aligned by the author; no sixth round (the cap). The refresh pass (Task 0) re-checks
  every wave-2 name when wave 2 merges.

## Lead decisions (2026-12-05, after round 5)

These settle the plan's open items. Task 0 applies them before any code is written.

1. **Ruling 26 stands.** `==>` is bound by the planner hook, not by a support function on `==>`. Every query using `==>` keeps its planning cost, and a query never succeeds or fails depending on the join method. The narrowing against spec call 12 is loud, not silent: a `==>` whose query text holds a Var outside the quals (target list, `HAVING`, `ORDER BY`, window, `RETURNING`, a `MERGE` action) raises `operator-without-index`. Task 0 extends that id's HINT and docs page with the rewrite that works: move the match into the quals of a subquery over the searched table, for example `EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics)` as a select-list column. Task 0 adds a pg test proving that rewrite returns the right rows, and a test pinning the error and its HINT for the select-list form. The docs page lists the shapes that raise it.
2. **Ruling 10 is overridden. A comma is a separator in every TINQL list, `AT LEAST` included, and any `AT LEAST` item that analyzes to no token (commas, punctuation such as `...`, a discarded long token, stopwords) drops out before counting** (the spec is amended to match; `AT LEAST 100% OF [... beer]` matches `beer` rows). A run made only of commas separates items, and empty items are dropped, exactly as QL lexes `ALL OF`/`ANY OF` lists. Lead's `MatchNone` item for a lone comma is a TIN quirk. Following it would make `[t1 , t2]` mean one thing in `AT LEAST` and another in `ALL OF`. The user's standing direction is to follow the least-surprising, Postgres-style reading over TIN fidelity. Superseded:
   - `T::Comma { alone }` is not added; the lexer keeps QL's `T::Comma`.
   - The `[, t1]` → `[Nothing, t1]` lowering lines are dropped.
   - Expected values change: `AT LEAST 100% OF [, t1]` → `AtLeast{1,[t1]}`, which matches `t1` rows; `AT LEAST 67% OF [, t1 t2]` → `AtLeast{2,[t1,t2]}`, which rounds the same way as without the comma; `AT LEAST 1 OF [,]` → the empty-list error QL gives `ALL OF [,]`.
   - Lead comparison: t/030's manifest marks these lines as a known difference from Lead (`differs`, with the reason), not `same`.
   - The docs page for `AT LEAST` states the difference.
3. **`ALL OF [t1 , t2]`** (reported to the lead as a QL difference from Lead) stays as QL lowers it, `t1 AND t2`, for the same reason. Lead comparison records it as a known difference.
4. **The last review round's fixes are re-checked at Task 0** against the merged wave 2. Those were the gate's setup subtraction and the two-index workload, which must plan the multi-index scan. Task 0 runs the two-index workload's `EXPLAIN` and confirms it shows the multi-index plan before Task 22 measures anything.
