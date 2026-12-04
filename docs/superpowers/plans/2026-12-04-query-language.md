# Query language (piece 1+2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `Query::parse_tin_field` answers all of TINQL except boosts and `AT LEAST`: phrases with
gaps, slots and slop, split words, `NEAR/N`, `THEN/N`, `WITHIN`, the span relations, positional
filters, wildcards, fuzzy, `MATCHES`, ranges and `*`, with TIN's rows and the foundation's scores.

**Architecture:** The parser (`src/tin.rs`) builds a syntax tree with byte spans, then lowers it
against the field's analyzers into `Query`, which gains `Span`, `Unscored`, `Range` and `AnyTerm`.
`src/span.rs` holds the span tree, its compiled program, the one evaluator (`eval`, minimal
intervals) and an enumerating `brute`. The engine runs leaves holding the new variants on 0a's
general `Pred` path: expansion turns patterns into OR-of-terms inside `Unscored`, `Node::new` compiles
a span to `PosNode::Span` (presence formula + program), and `Scan::positional` evaluates it per row
from position lists. `Matcher` evaluates the same program over a row's own positions.

**Tech Stack:** Rust 2021, `regex` / `regex-syntax` (already dependencies), no new crates.

**Spec:** `docs/superpowers/specs/2026-12-03-query-language-design.md` (rev 8), on top of
`docs/superpowers/specs/2026-12-03-parity-foundation-design.md` (rev 4) and 0a's plan
`docs/superpowers/plans/2026-12-03-foundation-engine.md`.

## Global Constraints

- Base: branch `piece-query-language` from `found-engine-0a` `7b39232`. Never commit to `main`.
- Cargo always with `CARGO_HOME=/Volumes/ExternalData/XDG/cargo`; one cargo build at a time;
  `memory_pressure | tail -1` before heavy steps; test corpora at most 250k docs.
- Files this piece owns: `src/tin.rs`, `src/query.rs`, `src/span.rs` (new),
  `tests/query_language.rs` (new), `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`, the docs
  pages of its error ids. Edits elsewhere only where the spec's "File ownership" lists them:
  `src/lib.rs` (`expand`, `Node::new`, `Node::needs_term`, `Plan::new`'s positional test,
  `PosNode::terms`/`remap`, test helpers), `src/scan.rs` (`Node::eval`'s `Pos` arm, `positional`),
  `src/analyzer.rs` (`without_stop()` only), `src/oracle.rs` (`expand_in` only), `src/highlight.rs`
  (compile-only arms).
- Corrupt or crafted query text gives an error with a stable-id `Diagnostic`, never a panic,
  unbounded recursion or unbounded allocation. Depth limit stays `MAX_DEPTH = 64` (parser 60).
- Error ids (spec "Errors"): `tinql-syntax-error`, `tinql-empty`, `tinql-number-out-of-range`,
  `tinql-wildcard-in-range`, `tinql-bad-range-bound`, `tinql-bad-regex`, `tinql-literal-split`,
  `tinql-match-all-in-span`, `tinql-unsupported-construct`, plus 0a's `query-too-many-patterns`,
  `query-too-many-terms`, `query-too-deep`, `phrase-needs-positions`. All `InvalidInput` except
  `phrase-needs-positions` (`Unsupported`, as 0a raises it). Spans are byte ranges of the original
  query text.
- Limits: 64 patterns a query; 65,536 terms in all for unscored expansions; 8,192 for scored ones
  (`Query::parse`'s patterns).
- Exactness: pruned equals exhaustive bit for bit; `span::eval` equals `span::brute` on every input.
- Default paths unchanged: `Term`, `Phrase` (consecutive), `And`/`Or`/`Not` of them keep
  `leaf_path() == true` and today's `Shape` paths; nothing new runs on them.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Rulings (decisions the spec leaves to the builder, or minor deviations)

1. One id per error (parent's ruling, replacing this plan's first ruling): the syntax error keeps
   0a's id `tinql-syntax-error` (0b maps it to 42601 with a caret), not the spec's `tinql-syntax`.
   The other new ids go to 0b's `ENGINE_IDS` as a follow-up, since `pg/src/diag.rs` is 0b's.
2. `*` inside a relation's left operand is `Span::Whole` (an explicit variant) rather than a
   `Slot`: it has no terms.
3. `Edits` uses `u32` cells for every distance (one implementation, banded rows clipped to the
   literal), not a separate `u8` automaton for `N ≤ 2`; the fuzzy workload checks the cost.
4. The evaluator computes each node's antichain bottom-up into pooled interval buffers (linear in
   the positions read for `Or`, `Ordered`, `Unordered` and the filters; a gap-read `Unordered`
   costs a factor of its distinct child orders, k! at most, as spec rev 9 states), and is not lazy
   per child; a few small per-node vectors (child lists,
   pointers) are still allocated per row (Claude review minor; a follow-up if profiles show it).
   Per-row positions are read for every slot whose terms the row holds.
5. An `Unordered` read by a gap filter (the disjoint form, one `Ordered` per distinct order) may
   have at most 6 children; a hand-built span with more is refused `query-too-many-patterns`
   (TINQL never builds more than 2: `NEAR/N` is binary).
6. A wildcard character that touches no token after analysis (`foo-*-bar`) names no term: the
   word matches nothing, as `@*` does (Grok r1 #4).
7. A word removed by stopwords drops out of span operands as of booleans: an n-ary span node
   loses that child (one child left: the child; none: the node drops); a positive relation one of
   whose sides drops is its other side (it holds both, like AND); a negated relation whose left
   side drops matches nothing (like `AND NOT` with nothing positive), whose right side drops is its
   left side (Grok r1 #2).
8. `_` gaps count only as whole whitespace-separated runs of `_` inside a phrase; `foo_bar` is a
   word. Gaps and slots both end a phrase run.
9. Gap count of a node that is not `Ordered`, disjoint `Unordered`, or an `Or`/`Gaps` passing one
   through, is 0 (the interval is one chain element).
10. `pg/src/tinql.rs`, the parse call-site switch and the SQL oracle's `leaf_rows` need 0b's
    `FieldOptions`, `raise_engine` and `bench/sql_oracle.py`, which are not on this branch: they
    are done after 0b merges (follow-up). `parse_tin` keeps working for today's call sites.
11. pg_search comparisons need the extension with this parser wired in (ruling 10); the engine
    workloads are measured here and the pg_search ratios are a follow-up.
12. A one-position stack (`AllAt`) on a field without positions (the spec: the AND of its terms)
    is deferred to piece 6: no analyzer on this branch stacks tokens, and the per-row `Matcher`
    would need the field's positions flag to agree with the index. Until then such a span needs
    positions like any other (Grok r1 #1; follow-up for piece 6).
13. Every limit is in `Query::check` (the parent's security review): a fuzzy literal is at most
    256 characters (`MAX_FUZZY`, `value-out-of-range`; work per term is then at most the literal's
    length times the term's whatever the distance); spans are depth-checked and compiled there
    (the disjoint form's limit); expansions charge one shared budget per term as found
    (`checked_sub`, `query-too-many-terms`).
14. The parser's depth stays 60 (0a's), leaving room under `check`'s 64 for the levels lowering
    adds; regex groups after `MATCHES` don't count toward it (the regex crate bounds them, so
    `MATCHES` with 10,000 `(` is `tinql-bad-regex`).
16. "Structurally equal" children of an `Unordered` are decided by shape (the span's structure
    with `Unscored` sources ignored), grouped by hashing (linear), on the query as written:
    expansion wraps children that were different but expand alike in single-child `Or`s, so the
    index, the matcher and the oracle group alike (Claude review #2, #3).
18. Spec revision 9 (Codex final round), engine side: `TinqlOptions::positions` (with
    `TinqlOptions::for_field(&FieldSpec)`) lowers a one-position stack to the AND of its terms on
    a field without positions (replacing ruling 12); the matcher's extent is `max(len, last + 1)`
    as 0a's `field_extent`; errors found while a search is built carry `("leaf", n)`; two gap-read
    workloads. The pg side (adapter, call sites, `ENGINE_IDS` rows, HINT builder) waits for 0b.
17. The crate's one-leaf entry points (`top_k`, `top_k_exhaustive`, `count`, `for_each_match` over
    raw segments, test and lab only) refuse spans, unscored patterns and `*` with
    `not-supported-yet`; `Collection::top_k_exhaustive` runs through `Search` (Claude review #4).
15. `ALL` is reserved (the spec's keyword list), so `ALL [a]` is `tinql-syntax-error` (0a read it as a
    term); a word with no term is match-nothing even beside others (`!! a` matches nothing).

## Review Focus

1. Pathological query text: 10,000 nested `(`, `[` or `"[` slots; 1 MB of `a NEAR/1 a NEAR/1 ...`;
   a MATCHES pattern with unbalanced `(`/`[` — each is an id'd error, no stack overflow.
   Test: `pathological_text_is_refused` (Task 5).
2. Huge numbers and products: `IN FIRST 4294967295%`, `~4294967295`, `NEAR/4294967295`,
   `WITHIN 0`, `t~0:4294967295` — no overflow panic in debug builds. Test:
   `numbers_at_u32_max` (Task 6) and `window_arithmetic_saturates` (Task 2).
3. Rows where positions exceed `len` (preserve gaps, arrays) under `IN LAST`/`IN MIDDLE` and
   `*` relations: index and `Matcher` agree. Test: `preserve_and_arrays_agree` (Task 7).
4. A slot expanding to thousands of terms (`a* NEAR/3 b*`) on a 250k-row corpus: finishes, and
   the unscored budget refuses past 65,536 with the pattern's span. Test:
   `wide_expansion_limits` (Task 4).
5. A query whose only terms are unscored (`appl*`, `*`, `MATCHES x`) under `top_k`, `count`,
   `cursor`: id order, score 0, pruned equals exhaustive. Test: `unscored_only_in_id_order`
   (Task 7).

---

### Task 1: Widened fuzzy (`Edits` over u32, `Fuzzy` fields u32)

**Files:**
- Modify: `src/query.rs` (`Query::Fuzzy`, `Edits`, `pattern()`, the core parser's fuzzy arm)
- Modify: `src/lib.rs` test helpers that build `Query::Fuzzy`; `src/oracle.rs` `random_query` if it builds one
- Test: unit tests in `src/query.rs`

**Interfaces:**
- Produces: `Query::Fuzzy { term: String, distance: u32, prefix: u32, transpositions: bool }`;
  `Edits::new(term: &str, max: u32, transpositions: bool)`; `Pattern` for any distance.

- [ ] **Step 1: Write the failing tests** `fuzzy_any_distance` and `fuzzy_no_wrap`:
  - for distances 0, 1, 2, 3, 254, 255, 2692, 10_000, `u32::MAX` and prefixes 0, n, n+1,
    `u32::MAX`, over random ASCII and non-ASCII terms (lengths 0..40 plus one of 3,000 chars),
    `Pattern::matches` equals a plain full-matrix Levenshtein (restricted transpositions when the
    flag is set) `≤ distance` with the prefix lock, testing the terms in sorted order through one
    `Pattern` (the incremental path).
  - `"a".repeat(256)` with `~0:254` (distance 254, prefix 0) does **not** match `"bb"`.
  - distance 0 matches only the exact term.
- [ ] **Step 2: Run** `cargo test --lib fuzzy_` — fails to compile (u8 fields).
- [ ] **Step 3: Implement.** Cells `u32`, additions saturating. Row `i` covers query columns
  `j ∈ [max(0, i−max), min(n, i+max)]`; store each row with its own `lo`, in the flat `rows`
  buffer with per-row offsets, so a row is at most `min(2·max+1, n+1)` cells. `max` is clamped to
  `u32::MAX − 1` so `far = max + 1` fits. Before the DP: a term with `|m − n| > max` is refused
  from its character count; `max ≥ max(n, m)` matches outright (after the prefix check). Keep the
  prefix-sharing reuse and `dead`/`died`. `Query::parse`'s `~`/`~2` arm and every literal
  constructor cast to u32. `pattern()` no longer refuses distances other than 1 and 2 (the core
  parser still only writes 1 or 2).
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** `query: fuzzy distance and prefix widened to u32; banded edits in u32 cells`.

### Task 2: `src/span.rs` — span tree, program, evaluator, brute

**Files:**
- Create: `src/span.rs` (add `mod span;` and `pub use span::{Span, PosFilter};` in `src/lib.rs`)
- Test: unit tests in `src/span.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Clone, Debug, PartialEq)] #[non_exhaustive]
  pub enum Span {
      Slot(Query), AllAt(Vec<Query>), Whole, Empty,
      Or(Vec<Span>), Ordered(Vec<Span>), Unordered(Vec<Span>),
      Gaps { lo: u32, hi: u32, inner: Box<Span> }, MaxWidth(u32, Box<Span>),
      Window(PosFilter, Box<Span>),
      Containing(Box<Span>, Box<Span>), ContainedBy(Box<Span>, Box<Span>),
      NotContaining(Box<Span>, Box<Span>), NotContainedBy(Box<Span>, Box<Span>),
      Overlapping(Box<Span>, Box<Span>), NonOverlapping(Box<Span>, Box<Span>),
      Before(Box<Span>, Box<Span>), After(Box<Span>, Box<Span>),
  }
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum PosFilter { FirstWords(u32), FirstPct(u32), LastWords(u32), LastPct(u32), MiddlePct(u32), Words(u32, u32) }
  impl PosFilter { pub(crate) fn window(self, len: u32) -> Option<(u32, u32)> }   // inclusive, None = empty
  pub(crate) struct Prog { /* nodes over slot numbers */ }
  impl Span { pub(crate) fn compile(&self, slot: &mut dyn FnMut(&[&Query]) -> usize) -> Prog }
      // `slot` gets one Slot's query (or an AllAt's queries) and returns its number
  #[derive(Default)] pub(crate) struct Scratch { /* reused buffers */ }
  impl Prog {
      pub(crate) fn slots(&self) -> usize;
      pub(crate) fn all_at(&self, slot: usize) -> bool;  // an AllAt slot: positions = intersection
      pub(crate) fn eval(&self, s: &mut Scratch, pos: &dyn Fn(usize) -> &[u32], len: u32, extent: u32) -> bool;
      pub(crate) fn intervals(&self, s: &mut Scratch, pos: &dyn Fn(usize) -> &[u32], len: u32, extent: u32, out: &mut Vec<(u32, u32)>);
  }
  #[cfg(any(test, feature = "oracle"))] pub(crate) fn brute(p: &Prog, pos: &dyn Fn(usize) -> &[u32], len: u32, extent: u32) -> Vec<(u32, u32)>;
  ```
  `pos(slot)` is ascending, deduplicated; for an `AllAt` slot the caller passes each member's list
  under its own slot number and the program intersects them (so `compile` gives an `AllAt` one
  slot number per member query).

- [ ] **Step 1: Write the failing tests:**
  - `table_examples` — each row of the spec's table on hand-made rows, including: `"t1 _ t3"`
    (`Gaps(1,1,Ordered(t1,t3))`) on `t1 t1 t3` → no match; `Gaps(0,0,Unordered(t1, Or(t1,t2)))`
    on `t1 t2` → match `[0,1]`; `Gaps(2,2,Ordered(Gaps(1,1,Ordered(a,b)),c))` on `a x b x x c`
    → match; `Gaps(1,2,Ordered(a,b))` (`"a _ b"~1`); `Whole` under `NotContaining` with extent
    larger than len; each relation and its `NOT` form; `Before`/`After` with equal starts (no
    match); `MaxWidth`; each `PosFilter`.
  - `window_arithmetic_saturates` — `PosFilter::window` against the spec formulas at `len` 0, 1,
    7, 50,000,000 and `u32::MAX`, percentages 0, 1, 25, 50, 100, 101, `u32::MAX`; `FirstPct(100)`
    at len 50,000,000 covers 42,949,673 positions; `LastWords(n)` with `len` 0 or n 0 → None;
    `MiddlePct` empty when `len−x−1 < x`; `Words(1,n)` = `FirstWords(n)`; `Words(a,b)` with
    `a > b` or `b = 0` → None. No panic in debug.
  - `eval_equals_brute` — 100,000 random trees (all node kinds, depth ≤ 5, children ≤ 3, slots
    over 4 terms, repeated children allowed) over random rows (length 0..24, positions with
    repeats, equal positions and gaps, extent ≥ last position + 1): `intervals` equals `brute`
    and `eval` equals `!brute.is_empty()`. Seeded, deterministic.
- [ ] **Step 2: Run** `cargo test --lib span::` — fails (module missing).
- [ ] **Step 3: Implement** `Span`, `PosFilter::window`, `compile`, `eval`, `intervals`, `brute`.
  Algorithms (all over antichains sorted by start, ends strictly increasing):
  - `minimize`: sort by (end asc, start desc), keep an interval iff its start exceeds every
    kept start; equal intervals keep the smallest gap count.
  - `Ordered`: for each interval of the first child, the forward greedy chain (each next child's
    first interval starting after the previous end; per-child pointers only advance); candidates
    `[s1, en]`, minimized. Gap count of a kept `[s, e]`: walk back from the last child's interval
    ending at `e`, each earlier child's latest interval ending before the chosen one's start;
    `width − Σ widths`.
  - `Unordered` (not gap-read): group structurally equal children (`==`) into groups of size `m`;
    for each start `s` from the union of the children's starts, each group's first `m` intervals
    starting at or after `s` (none: stop); candidate `[min start, max end]`; minimized.
  - `Unordered` read by a gap filter (direct child of `Gaps`, or through `Or`s under it): the
    union over every distinct permutation of the children of `Ordered(permutation)` with gap
    counts, minimized; refuse > 6 children in `compile` (ruling 5).
  - `Gaps`: filter the child antichain (gap-read form) by gap count; gap count passes through
    `Or` and `Gaps`; every other node's intervals carry 0.
  - Filters and relations scan the left antichain once against the right one (both sorted);
    `Before`: some `b.s > a.s` ⇔ the right side's last start `> a.s`; `After`: first start
    `< a.s`.
  - `Whole`: `[0, extent−1]` when `len > 0`.
  - `brute`: enumerate every witness per the table (chains as cartesian products, then minimal
    ones, then the reported chain and its gap count), sharing no algorithm with `eval`.
  - `Scratch`: a stack of `Vec<(u32, u32, u32)>` buffers reused across rows.
- [ ] **Step 4: Run** `cargo test --lib span::` — pass.
- [ ] **Step 5: Commit** `span: minimal-interval span evaluator, its brute reference and windows`.

### Task 3: `Query` gains `Span`, `Unscored`, `Range`, `AnyTerm`; `Matcher` evaluates spans

**Files:**
- Modify: `src/query.rs`, `src/highlight.rs` (compile arms), `src/oracle.rs` (`expand_in` arms)
- Test: unit tests in `src/query.rs`

**Interfaces:**
- Consumes: Task 2's `Span`, `Prog`, `Scratch`.
- Produces:
  ```rust
  Query::Span(Box<Span>)
  Query::Unscored { inner: Box<Query>, src: Option<Range<usize>> }
  Query::Range { lower: Option<String>, upper: Option<String> }
  Query::AnyTerm
  ```
  `Pattern` gains `Kind::Range { lower, upper }` with `Pattern::seek(&self) -> &[u8]` (where to
  start in a sorted lexicon: the lower bound, else the prefix) and
  `Pattern::past(&self, term: &[u8]) -> bool` (no later term can match: range above `upper`, or
  the term no longer starts with the prefix). `Query::leaf_path` is false for the four new
  variants. `positive_terms`/`positive_weighted` skip `Unscored`, walk `Span` slots on positive
  sides only (not the right side of `NotContaining`, `NotContainedBy`, `NonOverlapping`).
  `deeper_than`, `check_depth`, `dispose` walk into spans (span nodes count one level each).
  `check`: a `Span`'s slots are checked like leaves; `Unscored` maps an error without a span from
  inside to its `src`; `AnyTerm` is allowed anywhere (unlike `All`).

- [ ] **Step 1: Write the failing tests:**
  - `matcher_spans` — `Query::Span` trees from the Task 2 examples via `matcher().matches_value`
    over `TextValue::One` / `Many`, `Collapse` / `Preserve`: same answers as `span::brute` over the
    row's `field_tokens`.
  - `matcher_unscored_patterns` — `Unscored(Wildcard)`, `Unscored(Regex)`, `Unscored(Range)`,
    `Unscored(AnyTerm)` (empty text false, `"x"` true), a slot holding a pattern.
  - `positive_terms_skip_unscored_and_negated` — `And[Term(a), Unscored(Term(b))]` → `[a]`;
    `Span(NotContaining(Gaps(0,5,Unordered(apple,pie)), apple))` → `[apple, pie]`;
    fuzzy shape `Or[Term(lit), Unscored(Fuzzy)]` → `[lit]`.
  - `deep_span_refused` — a span nested 70 deep is `query-too-deep` from `check`, and
    `dispose` drops a 100,000-deep one without overflow.
- [ ] **Step 2: Run** `cargo test --lib` — fails to compile.
- [ ] **Step 3: Implement.** `Matcher` keeps compiled patterns in the order a fixed walk (into
  spans too) reaches them; `matches_value` expands each pattern node against the row's own terms
  (the walk replaces it by `Or` of the matching row terms) and evaluates the result: booleans as
  today, a `Span` by compiling it (slot numbers to term lists) and running `Prog::eval` with
  positions from the row (`Row`'s map), `len` = the number of tokens, `extent` = last position + 1
  (0 when none). `AnyTerm` = len > 0. Highlight: new variants contribute nothing yet (piece 4).
  Oracle `expand_in`: `Unscored` keeps its wrapper around the expanded inner; `Span` expands its
  slots; `Range`/`AnyTerm` as patterns (`AnyTerm` stays).
- [ ] **Step 4: Run** `cargo test --lib` — pass.
- [ ] **Step 5: Commit** `query: span, unscored, range and any-term variants; the matcher evaluates spans`.

### Task 4: Engine — expansion, planning and positional evaluation

**Files:**
- Modify: `src/lib.rs` (`expand_in`, `MAX_PATTERNS`, `MAX_TERMS`, `Node`, `PosNode`,
  `Node::new`, `Node::needs_term`, `Plan::new`'s positional test, `expanded_by_hand`)
- Modify: `src/scan.rs` (`Node::eval`'s `Pos` arm, `Scan::positional`, a span scratch on `Scan`)
- Test: `tests/query_language.rs` (new; engine tests through `Search` and `oracle`)

**Interfaces:**
- Consumes: Tasks 2-3.
- Produces:
  ```rust
  pub(crate) enum PosNode {
      Phrase(Vec<usize>),
      Span { prog: Arc<span::Prog>, slots: Vec<Vec<usize>>, presence: Box<Node> },  // slot -> plan terms
      AnyTerm,
  }
  impl PosNode { pub(crate) fn presence(&self, masks: &[u64]) -> u64 }  // replaces `terms()` in Node::eval
  ```
  `MAX_PATTERNS = 64`; scored budget 8,192 (`Query::parse` patterns, outside `Unscored`), unscored
  budget 65,536 (inside `Unscored`); error `query-too-many-terms` carries the `Unscored.src` span.

- [ ] **Step 1: Write the failing tests** in `tests/query_language.rs`:
  - `engine_equals_oracle_spans` — hand-built `Query::Span` / `Unscored` / `AnyTerm` leaves over
    `oracle::corpus(3_000, …)` on one segment and on three segments with an exclusion:
    `Search::top_k(10)` pruned equals exhaustive bit for bit (as 0a's suite checks it), `count`
    and `for_each` equal `oracle::search` (rows) and scores bit for bit.
  - `any_term_without_positions` — `Unscored(AnyTerm)` on an index without positions runs;
    `Span(Gaps(0,1,Ordered(a,b)))` there is `phrase-needs-positions`.
  - `span_on_second_field` — a two-field schema whose field 1 lengths differ from field 0's:
    `Window(LastWords(2), slot)` and `Whole` relations on field 1 equal the oracle.
  - `wide_expansion_limits` — 65 patterns → `query-too-many-patterns`; an `Unscored` prefix
    matching > 65,536 terms → `query-too-many-terms` whose span is the `src`; 60,000 unscored
    terms run; `Query::parse("a*")` past 8,192 is still refused.
- [ ] **Step 2: Run** `cargo test --test query_language` — fails.
- [ ] **Step 3: Implement.** `expand_in`: `Unscored` walks its inner with the unscored budget and
  keeps the wrapper; `Span` expands each slot query (an expanded slot is `Unscored{Or[Term..]}` or
  `Or[Term, Unscored{Or[..]}]`); `Range` iterates the lexicon from `seek()` until `past()`;
  `AnyTerm` stays; patterns inside spans count toward 64. `Node::new`: `Unscored` → its inner's
  node; `AnyTerm` → `Node::Pos(PosNode::AnyTerm)`; `Span` → compile with slots resolved to plan
  term indices, presence formula per the spec (slot → OR of its terms; `Ordered`, `Unordered`,
  `AllAt`, positive relations → AND; `Or` → OR; negated relations → the kept side; filters → inner;
  `Whole` → `Node::All`; `Empty` → `Or([])`). `needs_term`: `AnyTerm` false, `Span` its presence
  formula's. `Plan::new`'s positional test: `Span` true, `AnyTerm` false. `Node::eval`'s `Pos` arm:
  `rows = p.presence(masks)`, then `positional(p, rows)` if non-zero. `Scan::positional`:
  `AnyTerm` → rows (within the block's valid rows) with `field_len > 0`; `Span` → per row, each
  slot's positions (union of its terms' positions in the row, read as `adjacent` reads them, into
  reused buffers), then `prog.eval(len = field_len, extent = field_extent)`.
- [ ] **Step 4: Run** `cargo test` — pass (whole suite: default paths unchanged).
- [ ] **Step 5: Commit** `engine: unscored expansion, span and any-term nodes on the general path`.

### Task 5: TINQL lexer and parser (syntax tree with spans)

**Files:**
- Modify: `src/tin.rs` (rewrite)
- Test: unit tests in `src/tin.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `fn syntax(text: &str) -> io::Result<Ast>` with
  ```rust
  enum Ast {   // every node carries `at: Range<usize>` (bytes of the original text)
      Or(Vec<Ast>), And(Vec<Ast>), AndNot(Box<Ast>, Vec<Ast>),
      List { all: bool, items: Vec<Ast> },          // [..] and ALL OF [..]
      Word(Word), Phrase { parts: Vec<PPart>, slop: Option<u32> },
      Matches(String), Star, Range(Bound, Bound),
      Prox { then: bool, n: u32, l: Box<Ast>, r: Box<Ast> }, Within(u32, Box<Ast>),
      Rel(RelOp, Box<Ast>, Box<Ast>), In(PosFilter, Box<Ast>),
  }
  struct Word { text: String /* escapes resolved */, wild: Vec<usize> /* byte offsets of unescaped * ? in text */, fuzzy: Option<(u32 /*prefix*/, u32 /*distance*/)>, at: Range<usize> }
  enum PPart { Words(Vec<(String, Range<usize>)>), Gap(u32), Slot(Vec<Ast>) }
  ```
  Boost and `AT LEAST` are parsed then refused `tinql-unsupported-construct` (message names piece
  3: "boosts (^N) arrive with piece 3 (scoring controls)").
- [ ] **Step 1: Write the failing tests:**
  - `precedence_table` — TIN's precedence rows (`a OR b c` = `a OR (b AND c)`; `a b AND NOT c` =
    `a AND (b AND NOT c)`; `a THEN/1 b NEAR/2 c` left-grouped; `a NEAR/2 b WITHIN 3` = `a NEAR/2
    (b WITHIN 3)`; `a NEAR/1 b IN FIRST 3 WORDS` = `(a NEAR/1 b) IN …`; `a ENCLOSES b OR c` =
    `(a ENCLOSES b) OR c`; `[a OR b AND c]` = one item `a OR (b AND c)`).
  - `keywords_and_terms` — `ANDROID`, `THENSOME`, `INSIDE`, `OVERLAPS`, `CONTAINING`, lower-case
    keywords, `FIRST`/`WORDS`/`BY`/`OF` outside their constructs are words; `"AND"` is a phrase
    word; `AND(` splits; `THEN /3` and `THEN/x` are `tinql-syntax-error`.
  - `lists_and_commas` — `[a,b]` = `[a b]`; `[47,000 48,000]` two words; `[t1 , t2]` and `[a,,b]`
    drop the empty item; `1,000` outside a list is one word; `[]` is `tinql-empty`.
  - `escapes` — `\*`, `\?` literal in words (`wild` empty); `foo\bar` keeps its backslash; in
    phrases `\" \\ \_ \[ \]` and `\x`; `"t1\x t2"`; an escaped `\"` in a phrase slot is
    `tinql-syntax-error`.
  - `matches_lexing` — `MATCHES colou?r`, `MATCHES (a|b)c` keeps its group, `(MATCHES ab)` ends at
    `)`, `[MATCHES a] ` ends at `]`, `MATCHES [a]]` keeps the class, `MATCHES a\ b` is `a b`.
  - `numbers_and_suffixes` — `t~2`, `t~0:2`, `t~3:1`, `"a b"~2`; `t~` , `"a b" ~2`, `10 %` are
    `tinql-syntax-error`; `t~4294967296` is `tinql-number-out-of-range`; `apple^2`, `"x"^1.5`,
    `"big bad"~2^1.5`, `AT LEAST 2 OF [a b]` are `tinql-unsupported-construct`.
  - `error_spans` — for each id above, the `Diagnostic::Refused` span is the offending bytes
    (multi-byte text before it included); `NOT t1`, `t1 NEAR t2`, `t1 THEN t2`, `t1 :tag` are
    `tinql-syntax-error`; `t1 AND :tag` parses; `""` and `"[]"` are `tinql-empty`; `a ENCLOSES b
    ENCLOSES c` is `tinql-syntax-error`.
  - `pathological_text_is_refused` — 10,000 `(`, 10,000 `[`, `"` + 10,000 `[` + `"`, 1 MB of
    `a NEAR/1 ` repeated, a MATCHES with 10,000 `(`: each returns an error (`query-too-deep` or
    `tinql-syntax-error`), within 1 s, no overflow (run in a thread with a 256 KB stack).
- [ ] **Step 2: Run** `cargo test --lib tin::` — fails.
- [ ] **Step 3: Implement** a hand-written lexer (tokens with byte spans; list context from a
  bracket stack; MATCHES reads its pattern raw; phrase text scanned with its escapes into `PPart`s,
  slot text re-lexed in list mode) and recursive descent following the spec's grammar. Depth
  counter shared by parentheses, lists, slots and span operators, limit 60, error
  `query-too-deep`. Chains (`THEN`/`NEAR`, `AND`, `OR`) are loops, not recursion.
- [ ] **Step 4: Run** `cargo test --lib tin::` — pass.
- [ ] **Step 5: Commit** `tin: TINQL lexer and parser with byte spans and stable error ids`.

### Task 6: Lowering — analysis, phrases, patterns, spans; `parse_tin_field`

**Files:**
- Modify: `src/tin.rs` (lowering), `src/query.rs` (`parse_tin_field`, `TinqlOptions`),
  `src/analyzer.rs` (`without_stop()`), `src/lib.rs` (re-export `TinqlOptions`)
- Test: unit tests in `src/tin.rs`

**Interfaces:**
- Consumes: Task 5's `Ast`, Tasks 2-3's variants, 0a's `field_tokens`, `Analyzer::literal()`,
  `max_token()`.
- Produces:
  ```rust
  #[derive(Clone, Debug, Default)] #[non_exhaustive]
  pub struct TinqlOptions { pub fuzzy_transpositions: bool, pub index_max_token: Option<usize> }
  impl Query { pub fn parse_tin_field(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<Query> }
  impl Analyzer { pub(crate) fn without_stop(&self) -> Analyzer }
  ```
  `parse_tin(a, text)` = `parse_tin_field(a, Collapse, text, &TinqlOptions::default())`.
- [ ] **Step 1: Write the failing tests** (`lowering_*`), asserting exact `Query` trees:
  - words: one token → `Term`; `wi-fi` → `Phrase([wi, fi])`; `the cat` on `stop=english` → `cat`;
    `,` → `Or([])`; `t1 AND ,` → `Or([])`-emptied AND; `t1 AND NOT ,` → `t1`; `t1 OR ,` → `t1`.
  - phrases: `"a b c"` → `Phrase`; `"a _ b __ c"` → `Span(Gaps(2,2,Ordered(Gaps(1,1,Ordered(a,b)),c)))`;
    `"a _ b"~1` → `Gaps(1,2,Ordered(a,b))`; `"a _ b __ c"~1` → `Gaps(3,4,..)`; `"running the cat"`
    under `Preserve` + `stop=english` → `Gaps(1,1,Ordered(running,cat))`, under `Collapse` →
    `Phrase`; `"running the cat"~1` preserve → `Gaps(1,2,..)`; `"big [wi-fi] wolf"` → slot is the
    phrase `wi fi`; `"[A NEAR/3 B C THEN/0 D] wolf"` per the spec; `"_ t1"` → `t1`; `"_"` →
    `Or([])`; a stacking analyzer is not available on this branch, so equal positions are tested
    by constructing `field_tokens` output through a test-only hook (`lower_run` takes the
    `(term, pos)` list).
  - patterns: `inter*` → `Unscored(Prefix(inter))`; `*tion` → `Unscored(Regex("(?s).*tion"))`;
    `t?1` → regex; `e-mail*` → `Span(Gaps(0,0,Ordered(e, Unscored(Prefix(mail)))))`; `?wi-fi`,
    `e-mail*tail` per the spec; `@*` → `Or([])`; `T1*` folds case; a literal longer than
    `index_max_token` → `tinql-literal-split`.
  - fuzzy: `colour~2` → `Or[Term(colour), Unscored(Fuzzy{colour,2,1,false})]`; `t~0:2`;
    transpositions from options; `e-mail~1` → phrase with a fuzzy last slot.
  - ranges: `a TO c`, `* TO b`, `a TO *`, `* TO *`; `ban* TO cat` → `tinql-wildcard-in-range`;
    `wi-fi TO z` → `tinql-bad-range-bound`.
  - `MATCHES T1` → `Unscored(Regex("T1"))` (unfolded); `MATCHES (` → `tinql-bad-regex` with span.
  - `*` → `Unscored(AnyTerm)`; `* AND NOT t1`; `* NOT ENCLOSES t1` → `Span(NotContaining(Whole, t1))`;
    `t1 NEAR/3 *` and `"[*] a"` → `tinql-match-all-in-span`.
  - span operators: `A THEN/N B`, `A NEAR/N B`, `WITHIN`, each relation, `IN` filters,
    `(t1 AND t2) NEAR/3 t3` → `Gaps(0,3,Unordered(Unordered(t1,t2),t3))`,
    `(t1 AND NOT t2) NEAR/3 t3` → `NotContaining`.
  - `numbers_at_u32_max` — `NEAR/4294967295`, `IN FIRST 4294967295%`, `t~0:4294967295`,
    `WITHIN 0` lower without panic.
- [ ] **Step 2: Run** `cargo test --lib tin::` — fails.
- [ ] **Step 3: Implement** lowering in `src/tin.rs`: `bool_ctx(&Ast) -> Lowered` and
  `span_ctx(&Ast) -> Lowered` where `Lowered` is `Dropped | Nothing | Q(Query) | S(Span)`;
  phrase runs through `field_tokens(search, gaps, One(run))`, grouped by equal positions,
  pinned gaps `p2 − p1 − 1` plus `_`s; wildcards by stripping unescaped `*`/`?`, analyzing with
  `literal()` (`for_each_token` spans locate each wildcard's token), each token with wildcards
  becoming `Prefix` (one trailing `*`) or an anchored `(?s)` regex built from escaped literal
  pieces; regexes compiled at parse time (`Query::pattern()`) so errors carry spans. `check()`
  runs last.
- [ ] **Step 4: Run** `cargo test` — pass (old `tin` tests updated where the spec changes their
  meaning: phrases, `INSIDE` now a term, `tinql-syntax-error` id).
- [ ] **Step 5: Commit** `tin: lower TINQL to queries and spans against the field's analyzers`.

### Task 7: Conformance — random TINQL against the oracle, scoring rules

**Files:**
- Modify: `tests/query_language.rs`; `src/oracle.rs` only if a TINQL generator needs a pub hook
  (prefer generating text in the test file).
- Test: `tests/query_language.rs`

- [ ] **Step 1: Write the tests:**
  - `random_tinql_equals_oracle` — 2,000 seeded random TINQL texts (every construct, depth ≤ 4)
    over random rows (terms t0..t30, NULL, empty and array fields, both gap modes, `stop=english`
    standard analyzer on one variant): `count`, `for_each` and `top_k(10)` equal `oracle::search`,
    and pruned equals exhaustive bit for bit.
  - `preserve_and_arrays_agree` — `IN LAST 2 WORDS`, `IN MIDDLE 50%`, `* NOT ENCLOSES t1` on
    array rows under `Preserve`: index and `Matcher` agree, counted and ranked.
  - `scoring_rules` — fuzzy literal present scores, absent adds nothing; patterns and ranges add
    0; `(apple NEAR/5 pie) NOT ENCLOSES apple` scores apple and pie; `x AND NOT y` adds nothing
    for y.
  - `unscored_only_in_id_order` — `appl*`, `*`, `MATCHES t1.*` under `top_k`, `count`, `cursor`:
    ascending ids, score 0.
  - `adjacent_equals_gaps_zero` — random consecutive phrases: `Query::Phrase` rows equal
    `Span(Gaps(0,0,Ordered(..)))` rows (the fast path against the span evaluator).
- [ ] **Step 2: Run** `cargo test --test query_language`; fix what fails (root causes, in the
  owning task's code).
- [ ] **Step 3: Commit** `tests: TINQL conformance against the oracle`.

### Task 8: Workloads and the gate

**Files:**
- Modify: `examples/bench_v2.rs` (candidate-only TINQL workloads)

- [ ] **Step 1:** Add workloads parsed with `Query::parse_tin` over the whitespace analyzer from
  each `or` query's words `w0 w1 w2 …`: `"w0 w1"` and `"w0 w1 w2"`, `"w0 w1"~2`, `w0 NEAR/5 w1`,
  `w0 THEN/0 w1 THEN/3 w2`, `(w0 NEAR/10 w1) IN FIRST 100 WORDS`, `w0 ENCLOSED BY (w1 NEAR/20 w2)`,
  `"w0 [<first 3 bytes of w1>*]"`, `<first 4 of w0>*`, `*<last 3 of w0>`, `MATCHES <w0 with one
  char made optional>`, `w0 TO <w0 with last char bumped>`, `w0~2` (transpositions on),
  `<first char of w0>*` and `<first char>* NEAR/3 <first char of w1>*`,
  `(w0 NEAR/5 w1 NEAR/5 w2 NEAR/5 w3) WITHIN 30`, `[w0 w1 w2] NEAR/10 [w3 w4]`. Each top 10 and
  count, 1 client (the engine bench is single-threaded); print qps and p99. `ONLY=` filters.
- [ ] **Step 2:** Build and smoke-run on 20k docs (under a minute).
- [ ] **Step 3:** Ask the parent before the full runs (message, end turn). Then run
  `scripts/engine-gate.py 7b39232 /Volumes/ExternalData/gate-0a/corpus.txt
  /Volumes/ExternalData/gate-0a/queries.tsv 250000 <work>` and `bench_v2` on 250k docs.
- [ ] **Step 4:** Record the numbers in the README's engine section and the final report.
- [ ] **Step 5: Commit** `bench: TINQL workloads; gate results`.

### Task 9: Lead manifest, compat test, docs pages

**Files:**
- Modify: `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`
- Create: `pg/docs/errors/{tinql-syntax,tinql-empty,tinql-number-out-of-range,tinql-wildcard-in-range,tinql-bad-range-bound,tinql-bad-regex,tinql-literal-split,tinql-match-all-in-span}.md`
  (0b's page format: Message, SQLSTATE, Causes, Diagnose, Fix, Example)

- [ ] **Step 1:** `lead_queries.txt`: move every `refused` line except `^` and `AT LEAST` to
  `same`; add the spec's list (Tests, `t/030` bullet) verbatim; add `error` (both reject) and
  `superset` (Lead rejects, we accept) kinds; header documents all five kinds.
- [ ] **Step 2:** `030_lead_compat.pl`: `positions = true` on every index; third and fourth table
  pairs with `position_gaps = 'preserve'` and `'collapse'` on both sides; handle `error` and
  `superset`; fuzzy lines also under `SET bitbm25.fuzzy_transposition_cost = 2` (skipped until
  the GUC lands with ruling 10); the fold-to-nothing preserve fixture skipped until piece 6.
- [ ] **Step 3:** Write the eight docs pages with the spec's HINTs.
- [ ] **Step 4:** `perl -c pg/t/030_lead_compat.pl` passes (the test itself needs `LEAD_PORT`
  and 0b's options; noted in the report).
- [ ] **Step 5: Commit** `pg: Lead manifest and compat test for TINQL; error pages`.
