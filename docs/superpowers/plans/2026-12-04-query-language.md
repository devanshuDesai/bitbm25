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

---

## Addendum (2026-12-05): the Postgres half, after 0b

> Same sub-skill as above. Branch `piece-query-language` rebased onto `found-ext-0b` `df4f7c4`
> (0b plus 0a through `df7eec8`). This addendum does ruling 10 and the pg rows of ruling 18.

**Goal:** `==>` reads TINQL per field (search analyzer, gaps, positions, max token, the fuzzy GUC);
every new error id reaches SQL with its SQLSTATE, caret, CONTEXT and HINT, including errors found
while a search is built; `phrase-needs-positions` names the exact switchover SQL; the SQL oracle
checks TINQL leaves independently; the Lead manifest runs on our side.

**Global constraints (addendum):** everything in the first part's list, plus:
- `PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-ql` (servers 29017/29018, tests 33017/33018);
  `PGPORT=290$v ./check.sh $v` (`check.sh` takes `PGPORT`, commit `e7efe0d`).
- pg files this addendum edits, per spec "File ownership": `pg/src/tinql.rs` (new),
  `pg/src/tinql_tests.rs` (new), `pg/src/lib.rs` (two `mod` lines, one call in `_PG_init`),
  `pg/src/scan/pred.rs` (`Inputs`, `to_engine`'s leaf arm), `pg/src/scan/exec.rs` (the parse sites,
  `engine_pred`, the `Search::new`/`in_schema` raise sites), `pg/src/scan/count.rs` (the same),
  `pg/src/scan/cost.rs` (its parse line), `pg/src/scan/matcher.rs` (a comment), `pg/src/testing.rs`
  (`column: None`), `pg/src/diag.rs` (rows, `EngineAt::Query`'s column, the
  positions HINT), `pg/src/diag_tests.rs` (`engine_ids_mapped`), `pg/docs/errors/*` (this piece's
  pages and their index rows), `pg/t/030_lead_compat.pl`, `pg/t/031_positions_hint.pl` (new),
  `pg/README.md` (query text, limits, the GUC). open-search-bench branch `ql-bench` (from
  `found-gate-0b` `a406ccf`): `bench/tinql.py` (new), `bench/sql_oracle.py` (`leaf_scores`,
  `tokens`, `Spec`'s two new fields and `load_leaves`' call only), `tests/test_tinql_oracle.py` (new).
- No engine (`src/`) change is planned. If one becomes necessary, the instruction-count gate runs
  against `df4f7c4` (queries ≤ +1.0%, builds ≤ +3%). It runs once at the end either way, since the
  rebase put this piece's engine half on top of 0a's `df7eec8`.

### Rulings (addendum)

19. `Inputs` gains `fields: &[bitbm25::FieldSpec]` (the schema's) and loses `analyzer_of` (its only
    user was the leaf parse), instead of the spec's `field_spec_of` closure: a slice is the
    smaller interface for the same data.
20. `tinql::register_gucs()` is called from `_PG_init` (one line beside the `mod` line; the spec
    named only the `mod` line, but a GUC is defined at load).
21. The engine id `tinql-syntax-error` keeps 0b's mapping to our `query-syntax` (0b's Task 8
    ruling; one id per error at the SQL level). This piece's page `tinql-syntax-error.md` is
    folded into `query-syntax.md` and removed.
22. SQLSTATEs: Postgres's own where it has one (the user's rule; this piece's pages already said
    so): `tinql-number-out-of-range` 22003, `tinql-bad-regex` 2201B (as `'a' ~ '('`); 42601 for
    the other `tinql-*` ids; `tinql-unsupported-construct` 0A000 (0b's row); 54000 for limits
    (0b's rows). (The spec's Errors section says 42601 for all; revised here.)
23. The positions HINT is computed from the catalog with SPI (`pg_get_indexdef(index, k, false)`,
    `pg_opclass`, `pg_collation`, `attoptions`, `reloptions`, `indpred`, the tablespace), every
    name quoted by Postgres's `quote_ident` and every option value by `quote_literal`; a jsonb
    path field (index-level settings) turns the index-level `positions` on and pins the text
    columns that inherited `false` to `positions = 'false'`, so no other field changes. A text
    column is one whose opclass's options function is `bitbm25_text_options` (text and text[]).
    The new index and the retired old one are named `<old, 40 bytes> || '_positions_' || <old
    oid>` and `<old, 40 bytes> || '_retired_' || <old oid>` (ruling 33; no other relation takes those names
    by accident; a rerun after a failure finds its own leftover and stops). The catalog SQL is
    schema-qualified (`pg_catalog.`), as Postgres's own internal queries are. The swap is
    one `DO` block (one transaction): it raises unless the new index exists on the table, is
    valid and is retired (so a stopped `CREATE INDEX CONCURRENTLY` or a name taken meanwhile
    changes nothing), then sets `retired` on both and renames the old index to its retired name;
    the final `DROP INDEX CONCURRENTLY` names the retired name, which exists only if the swap
    committed. So a failure at any step, under any psql setting, leaves the old index serving.
    The HINT ends in an SQL comment, so the whole HINT pastes into psql and runs.
26. A build error is raised at its leaf's text only when it names a leaf and its id is not
    `invalid-input` (a host inconsistency such as an exclusion bitset of the wrong size, which
    stays `EngineAt::Other`: `invalid-input`, 22023, as 0b raises it today).
27. The pg_search ratios of the spec's workload table (top 10 and count, 1 and 8 clients,
    Wikipedia) belong to the parent's wave gate (its standing instruction: per-piece gates are
    instruction counts; the pg paths get a pgbench smoke, measured only). Task 17's smoke runs
    our side alone. Cost if wrong: ratios below 1.0 surface at the wave gate, not here.
28. `Inner::evaluate_leaf` parses through one code path for both the per-row and the in-tree
    (EvalPlanQual recheck) leaf, so the per-row tests cover the recheck's parse too.
29. A manifest line may end with `only=<table>,…`: the tables it applies to (`wi-fi~2` is a
    `superset` line on the splitting tokenizer's tables and a `same` line on `docs_ws`, where
    nothing splits).
30. For an index on a partition (`relispartition`) the positions HINT is not runnable SQL: its
    partitioned parent requires it, so it can't be swapped alone; the HINT says to build the
    partitioned index (named) again with positions on this field.
31. The engine's `("leaf", n)` is internal numbering (EXPLAIN's `Leaf i` is the host's): it goes
    to the server log (`detail_log`), never to DETAIL.
32. `_PG_init` reserves the `bitbm25` GUC prefix (`MarkGUCPrefixReserved`) after every bitbm25
    GUC is defined, so a misspelled setting that would change rows (`SET
    bitbm25.fuzzy_transposition_costs = 1`) is Postgres's error, not a silent no-op, once the
    library is loaded (a backend's first bitbm25 index); one set before that draws Postgres's
    WARNING at load and is dropped (`session_preload_libraries` loads it at connection).
33. Names in the positions HINT: the old name clipped to 40 bytes on a character boundary, then
    `_positions_<oid>` / `_retired_<oid>`, quoted with `quote_identifier` (pgrx).
34. Deferred (whole-branch review minor): a `==>` evaluated row by row outside the engine's tree
    (a volatile query text) answers a phrase on a field without positions through the matcher,
    where the same text in the tree is refused `phrase-needs-positions`. No wrong rows; refusing
    it alike needs a public `Query::is_positional` in the engine.
35. Span shapes (the `Unordered` grouping) ignore `Boost`: with additive weights a repeated
    scoring pattern's terms expand to `Boost(term, 0)`, which must not split equal children; a
    slot may hold a weighted query (whole-branch review, merge finding).
24. The SQL oracle's `leaf_scores` answers every leaf through the new TINQL module (the old
    two-shape `parse` is TINQL's `a b` / `a OR b` and goes). `Spec` gains `gaps` and
    `transpositions` (defaults `collapse`, `False`) and `load_leaves` passes them; `random_stmt`,
    `compare` and `make_table` are untouched (pieces 7's and 0b's).
25. `t/030` keeps `skip_all` without `LEAD_PORT` (no Lead here); the manifest's own-side checks
    (every `same`/`superset` line answers, `superset` equals its equivalent, `refused` and `error`
    lines are refused) run in the pgrx suite instead (`lead_manifest_here`), so the lines are
    exercised without Lead.

### Task 10: `pg/src/tinql.rs` — the GUC and the per-field parser; parse sites switch

**Files:**
- Create: `pg/src/tinql.rs`, `pg/src/tinql_tests.rs`
- Modify: `pg/src/lib.rs` (`mod tinql;`, `#[cfg(any(test, feature = "pg_test"))] mod tinql_tests;`,
  `tinql::register_gucs();` in `_PG_init`), `pg/src/scan/pred.rs` (`Inputs`, `to_engine`),
  `pg/src/scan/exec.rs` (`engine_pred`, `Inner::evaluate_leaf`'s two parses, `start`'s plain
  path; `Inner::search_analyzer` deleted), `pg/src/scan/count.rs` (`count`'s plain path),
  `pg/src/scan/cost.rs` (`selectivity`'s parse)

**Interfaces:**
```rust
// pg/src/tinql.rs
pub(crate) static FUZZY_TRANSPOSITION_COST: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(2);
/// bitbm25.fuzzy_transposition_cost: 2 (TIN's, default) or 1 (ParadeDB's transposition_cost_one),
/// Userset, range 1..=2 (Postgres refuses 3 with its own 22023).
pub(crate) fn register_gucs();
/// TINQL for one field: its search analyzer (else its analyzer), its gaps, TinqlOptions::for_field
/// (index max token, positions) and the GUC's transpositions.
pub(crate) fn parse(field: &bitbm25::FieldSpec, text: &str) -> std::io::Result<bitbm25::Query>;
// pg/src/scan/pred.rs
pub(crate) struct Inputs<'a> {
    pub(crate) values: &'a [Option<(pg_sys::Datum, pg_sys::Oid)>],
    pub(crate) desc: &'a Descriptor,
    pub(crate) field_of: &'a dyn Fn(&LeafTarget) -> Option<u16>,
    pub(crate) fields: &'a [bitbm25::FieldSpec],
}
```

- [ ] **Step 1: Write the failing tests** in `pg/src/tinql_tests.rs` (`#[pgrx::pg_schema] mod tests`,
  helpers `ids(sql) -> Vec<i32>` and 0b's `fields(sql)` copied from `diag_tests.rs`):
  - `fuzzy_transposition_guc`: table `f (id int, body text)` rows `(1,'abcd'), (2,'acbd'),
    (3,'xyz')`, index `WITH (positions = true)`. `SHOW bitbm25.fuzzy_transposition_cost` = `2`.
    `body ==> 'abcd~1'` → `[1]` (`acbd` is a swap: 2 edits at TIN's cost); after
    `SET bitbm25.fuzzy_transposition_cost = 1` → `[1, 2]`; `SET … = 3` → error, SQLSTATE `22023`;
    `SET bitbm25.fuzzy_transposition_costs = 1` (misspelt) → an error (ruling 32).
  - `literal_split_from_the_index`: index `WITH (max_token_bytes = 4)`; `body ==> 'abcdefg*'`
    → SQLSTATE `42601`, HINT ends `See bitbm25 error tinql-literal-split.` (Task 11 adds the row;
    until then this checks the message `the literal "abcdefg" is 7 bytes; the index cuts terms
    at 4: shorten it below that`).
  - `options_reach_every_parse_site`: the queries whose rows depend on the field's options:
    `abcd~1` under `SET bitbm25.fuzzy_transposition_cost = 1` (rows `abcd` and `acbd`; at cost 2
    only `abcd`), and `abcdefg*` on a field with `max_token_bytes = 4` (error
    `tinql-literal-split`, until Task 11 the message `the literal "abcdefg" is 7 bytes; …`).
    Tables: `p1 (id int, body text, note int)` with a one-field index, `p2 (id int, title text,
    body text, note int)` with a two-field index, both `WITH (positions = true)` and the
    `max_token_bytes = 4` variants `p1m`, `p2m`; rows 1 `abcd`, 2 `acbd`, 3 `xyz` (title `t` on
    p2). Each path, its plan shape asserted with `EXPLAIN (COSTS OFF)` first:
    (a) plain row scan `SELECT id FROM p1 WHERE body ==> q` (`Custom Scan (bitbm25)`,
    `Predicate: Leaf 0`); (b) general row scan `SELECT id FROM p2 WHERE title ==> 'zz' OR body ==> q`
    (`Predicate: (Leaf 0 OR Leaf 1)`); (c) plain count `SELECT count(*) FROM p1 WHERE body ==> q`
    (`bitbm25 count`); (d) tree count on p2 as (b) (`bitbm25 count`); (e) matcher
    `SELECT id FROM p1 WHERE body ==> q OR note < 0` (`Mode: matcher`); (g) the per-row leaf `SELECT id FROM p1 WHERE id > 0 AND (body ==>
    label(id)) IS TRUE` with a VOLATILE `label(int)` returning q. Expected ids: `[1, 2]` at cost 1,
    `[1]` at cost 2, and the literal-split error on the `m` tables, on every path. (`cost.rs`'s
    parse changes only an estimate and has no row-level test; it is the one-line switch. The
    EvalPlanQual recheck shares (g)'s parse, ruling 28.)
  - `preserve_arrays_in_query_and_index` (a regression check; it passes before the change: the
    query-side gaps and positions flag can't be observed until piece 6's analyzers drop or stack
    tokens): table `pa (id int, tags text[])` rows `(1, ARRAY['w1 w2', 'w3 w4'])`, index
    `WITH (positions = true, position_gaps = 'preserve')`: `tags ==> '"w2 w3"'` → `[]` (100
    positions apart), `tags ==> 'w2 NEAR/150 w3'` → `[1]`; under `collapse` both `[1]`.
- [ ] **Step 2: Run** `PGRX_HOME=… cargo pgrx test pg18 tinql_tests` — the GUC tests fail
  (`unrecognized configuration parameter`), `literal_split_from_the_index` and every path of
  `options_reach_every_parse_site` fail (no error and no cost-1 swap: the default options).
- [ ] **Step 3: Implement.** `parse`:
  ```rust
  let mut o = bitbm25::TinqlOptions::for_field(field);
  o.fuzzy_transpositions = FUZZY_TRANSPOSITION_COST.get() == 1;
  bitbm25::Query::parse_tin_field(field.search_analyzer.as_ref().unwrap_or(&field.analyzer), field.gaps, text, &o)
  ```
  Call sites: `to_engine` → `crate::tinql::parse(&inp.fields[field as usize], text)?`;
  `engine_pred`'s pre-parse → `crate::tinql::parse(&schema.fields[f as usize], &text)` and
  `Inputs { .., fields: &schema.fields }`; `evaluate_leaf` (both) →
  `crate::tinql::parse(&self.schema.as_ref().unwrap().fields[field as usize], &text)` through one
  code path (ruling 28: the text is the row's for a per-row leaf, the scan's for an in-tree one,
  and an in-tree leaf's matcher is still kept across rows); `start`'s
  plain path and `count`'s plain path → `crate::tinql::parse(&schema.fields[0], text)`; `cost.rs`
  → `let Ok(q) = crate::tinql::parse(f, text) else { return None };`. `testing.rs`'s test
  helpers keep `parse_tin` (test-only, index analyzer).
- [ ] **Step 4: Run** `PGPORT=29018 ./check.sh 18` — all pass.
- [ ] **Step 5: Commit** `pg: TINQL per field (search analyzer, gaps, positions, max token) and bitbm25.fuzzy_transposition_cost`.

### Task 11: the new ids in `ENGINE_IDS`, their pages and the catalog index

**Files:**
- Modify: `pg/src/diag.rs` (`ENGINE_IDS`), `pg/src/diag_tests.rs` (`engine_ids_mapped`),
  `pg/src/tinql_tests.rs`, `pg/docs/errors/README.md`, `pg/docs/errors/query-syntax.md`,
  `pg/docs/errors/tinql-bad-range-bound.md`; delete `pg/docs/errors/tinql-syntax-error.md`

Rows (engine id = our id; SQLSTATE; HINT):
| id | SQLSTATE | HINT |
|---|---|---|
| `tinql-empty` | 42601 | Remove the empty phrase or list, or put a word inside it. |
| `tinql-number-out-of-range` | 22003 | Use a number at most 4294967295. |
| `tinql-wildcard-in-range` | 42601 | Range bounds are plain terms: remove the wildcard, or use MATCHES with a regex over whole terms. |
| `tinql-bad-range-bound` | 42601 | A range bound must be one term after analysis (the message lists what it became): pick one of those terms as the bound, or use MATCHES with a regex over whole terms. |
| `tinql-bad-regex` | 2201B | Fix the regex where the message says; MATCHES takes the regex crate's syntax and matches whole terms. |
| `tinql-literal-split` | 42601 | Shorten the pattern's literal below the index's max_token_bytes. |
| `tinql-match-all-in-span` | 42601 | * matches documents, not positions: put a term, phrase or list there; to exclude documents write * AND NOT x. |
| `tinql-unsupported-construct` (row exists; HINT replaced) | 0A000 | Not available in this version: remove ^N; write AT LEAST n OF [...] as an OR of the ALL OF combinations, or drop it. |

- [ ] **Step 1: Write the failing tests:**
  - `engine_ids_mapped` also collects ids from the engine's `err("<id>"` calls (`src/tin.rs`'s
    helper) and asserts `(ours, SQLSTATE)` for the seven new rows: `("tinql-empty", "tinql-empty",
    ERRCODE_SYNTAX_ERROR)`, … `("tinql-match-all-in-span", …, ERRCODE_SYNTAX_ERROR)`.
  - `tinql_errors_have_ids` (pgrx, `tinql_tests.rs`), table `e (body text)` index
    `WITH (positions = true, max_token_bytes = 4)`; for each `(query, sqlstate, id, context)`:
    `'""'` 42601 tinql-empty `character 1: ""`; `'a~4294967296'` 22003
    tinql-number-out-of-range `character 3: a~4294967296`; `'ab* TO c'` 42601
    tinql-wildcard-in-range `character 1: ab*`; `'MATCHES ('` 2201B tinql-bad-regex
    `character 9: MATCHES (`; `'abcdefg*'` 42601 tinql-literal-split `character 1: abcdefg*`;
    `'a NEAR/3 *'` 42601 tinql-match-all-in-span `character 10: a NEAR/3 *`; `'a^2'` 0A000
    tinql-unsupported-construct; `'NOT a'` 42601 query-syntax. Each: `f[0]` the SQLSTATE,
    `f[3]` ends `See bitbm25 error <id>.`, `f[4]` contains the CONTEXT text, `(f[5], f[6])` =
    `("e", "e_idx")`. `tinql-bad-range-bound` needs a splitting tokenizer: a second index
    `e2 (body text)` with the default `unicode` tokenizer, `'wi-fi TO z'` → `character 1: wi-fi`.
- [ ] **Step 2: Run** `cargo pgrx test pg18 engine_ids_mapped tinql_errors_have_ids` — both fail
  (unmapped ids; ids fall back to `query-syntax`).
- [ ] **Step 3: Implement** the rows. Pages: index rows in `README.md` for the seven pages
  (SQLSTATE 42601, one-line summaries); `query-syntax.md` takes `tinql-syntax-error.md`'s causes
  and fixes (that file is deleted); `tinql-bad-range-bound.md` says the message (not DETAIL) lists
  the terms and drops the `bitbm25.explain_query` reference (no such function); every page's
  Example shows the row's HINT; `tinql-unsupported-construct.md` lists only `^N` and `AT LEAST`
  (phrases and the rest are supported now).
- [ ] **Step 4: Run** `PGPORT=29018 ./check.sh 18` — all pass (`every_error_id_has_page`
  included).
- [ ] **Step 5: Commit** `pg: TINQL error ids with their SQLSTATEs, HINTs and pages`.

### Task 12: errors found while a search is built point at their leaf

**Files:**
- Modify: `pg/src/diag.rs` (`query_leaf`), `pg/src/scan/matcher.rs` (a comment), `pg/src/scan/exec.rs` (`engine_pred` returns the leaves'
  texts; `start`'s `Search::new` and `Search::in_schema` raise sites), `pg/src/scan/count.rs`
  (`pred_for`, `count` and `aggregate`'s sites), `pg/src/tinql_tests.rs`

**Interfaces:**
```rust
// pg/src/diag.rs
/// The engine's leaf number an error names (`("leaf", n)` in its values), if any.
/// The engine's leaf number a build error names (`("leaf", n)` in its values), when the error is
/// about that leaf's query: None for `invalid-input` (ruling 26) and errors naming no leaf.
pub(crate) fn query_leaf(e: &std::io::Error) -> Option<usize>;
// pg/src/scan/exec.rs
/// The engine leaves' texts by the engine's leaf number, to raise a search's build error at the
/// text of the leaf it names.
pub(crate) struct LeafTexts { texts: Vec<(String, i32 /* caret location */)>, estate: *mut pg_sys::EState, relation: Option<(pg_sys::Oid, pg_sys::Oid)> }
// Task 13 adds each leaf's `LeafColumn` to the tuple.
impl LeafTexts { pub(crate) fn raise(&self, e: std::io::Error) -> ! }  // EngineAt::Query at the named leaf, else Other
pub(crate) fn engine_pred(..same arguments..) -> (bitbm25::Pred, BTreeSet<u16>, Vec<Option<usize>>, LeafTexts);
```
The texts are the ones `engine_pred` already builds for its pre-parse (no new allocation per
leaf beyond keeping them); the caret is computed only when raising (0b's rule).

- [ ] **Step 1: Write the failing tests** (`tinql_tests.rs`):
  - `build_error_at_its_leaf`: `b2 (title text, body text)`, index `(title, body)` (no positions),
    one row; `fields("SELECT * FROM b2 WHERE title ==> 'x' AND body ==> '\"a b\"'")` → `f[0]`
    `55000`, `f[4]` contains `bitbm25 query text, character 1: "a b"`, `(f[5], f[6])` =
    `("b2", "b2_idx")`, `f[2]` holds no `leaf` (ruling 31).
  - `plain_path_error_at_its_leaf`: one-field `b1 (body text)` without positions:
    `body ==> '"a b"'` → the same CONTEXT and names (the plain path's `Search::new`); the same for
    `SELECT count(*) FROM b1 WHERE body ==> '"a b"'` (EXPLAIN `bitbm25 count`, plain count path).
  - `expansion_limit_at_its_pattern`: `b3 (body text)`, one row of 70,000 distinct terms
    (`string_agg('x' || g, ' ')`), index `WITH (tokenizer = 'whitespace')`:
    `body ==> 'y OR x*'` → SQLSTATE `54000`, id `query-too-many-terms`, CONTEXT
    `character 6: y OR x*`.
  - `count_error_at_its_leaf`: `SELECT count(*) FROM b2 WHERE title ==> 'x' AND body ==> '"a b"'`
    (EXPLAIN shows `bitbm25 count`) → the same CONTEXT.
  - `matcher_and_aggregate_errors_at_their_leaf`: `b2` with a `note int` column (not covered):
    `SELECT * FROM b2 WHERE body ==> '"a b"' OR note < 0` (`Mode: matcher`: the statistics
    search), and a second table `b4 (title text, body text, note int)` with `note` covered by its
    index: `SELECT count(*), sum(note) FROM b4 WHERE title ==> 'x' AND body ==> '"a b"'` (the
    aggregate scan) → the same CONTEXT.
- [ ] **Step 2: Run** — they fail (`f[4]` has no `bitbm25 query text`; no table names).
- [ ] **Step 3: Implement.** `raise_engine` moves `("leaf", _)` from DETAIL to `detail_log`. `query_leaf`: `bitbm25::diagnostic(e)` → `Refused { id, values }`
  with `id != "invalid-input"` → the `"leaf"` value parsed. `engine_pred` fills `texts[j]` for
  engine leaf `j = engine_idx[i]`. `start`: plain path `Search::new(..)` raises at `inner.at(&text,
  0)` when `query_leaf(&e).is_some()`, else `Other`; general path `Search::in_schema(..)` (row and matcher-stats sites) →
  `.unwrap_or_else(|e| texts.raise(e))`. `count.rs`: `pred_for` returns the `LeafTexts`; its
  `in_schema` sites raise through it; the plain path raises at its `at` under the same rule
  (`EngineAt` derives `Clone, Copy`). `matcher.rs`'s per-batch `in_schema` keeps `Other`, with a
  comment: `start`'s statistics search has raised any leaf error before a batch runs.
- [ ] **Step 4: Run** `PGPORT=29018 ./check.sh 18` — all pass.
- [ ] **Step 5: Commit** `pg: a search's build errors raised at their leaf's text (caret, CONTEXT, index)`.

### Task 13: `phrase-needs-positions` names the switchover from the catalog

**Files:**
- Modify: `pg/src/testing.rs` (`column: None` on its three `EngineAt::Query`), `pg/src/diag.rs` (`LeafColumn`, `EngineAt::Query.column`, `IndexDef`, `switchover`,
  `positions_hint`, `raise_engine`'s HINT), `pg/src/diag_tests.rs` (unit `switchover_text`),
  every `EngineAt::Query` construction (`exec.rs` `Inner::at`, `engine_pred`, `LeafTexts::raise`;
  `count.rs`'s plain path; `testing.rs` with `column: None`), `pg/docs/errors/phrase-needs-positions.md`
- Create: `pg/t/031_positions_hint.pl`

**Interfaces:**
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeafColumn { Text(i16 /* index column, 1-based */), Json }
pub(crate) enum EngineAt<'a> {
    Query { text: &'a str, cursor: i32, relation: Option<(pg_sys::Oid, pg_sys::Oid)>, column: Option<LeafColumn> },
    Other,
}
/// An index as the switchover rebuilds it, every name and value quoted by Postgres.
pub(crate) struct IndexDef {
    pub(crate) old: String,            // schema-qualified, quoted
    pub(crate) schema: String,         // quoted
    pub(crate) new: String,            // quoted, unqualified
    pub(crate) table: String,          // schema-qualified, quoted
    pub(crate) columns: Vec<IndexColumn>,
    pub(crate) options: Vec<(String, String)>, // reloptions: name, quoted value
    pub(crate) tablespace: Option<String>,
    pub(crate) predicate: Option<String>,
}
pub(crate) struct IndexColumn { pub(crate) def: String /* key, COLLATE, opclass */, pub(crate) options: Vec<(String, String)>, pub(crate) text: bool /* takes `positions` */ }
// IndexDef also holds `retired: String` (the old index's retired name, quoted, unqualified, free
// when the HINT is made); `new` is free likewise.
pub(crate) fn switchover(d: &IndexDef, column: LeafColumn) -> String;
pub(crate) fn positions_hint(index: pg_sys::Oid, column: LeafColumn) -> Option<String>; // SPI over the catalog, then switchover; None for a partition's index (ruling 30)
```
`switchover` output, one line (the `DO` tag is `$swap$`, `$swap1$`, … whichever the text
doesn't contain):
`CREATE INDEX CONCURRENTLY <new> ON <table> USING bitbm25 (<def> [(<k> = <v>, …)], …) WITH (<options but retired>, retired = 'true')[ TABLESPACE <ts>][ WHERE <pred>]; DO $swap$ BEGIN IF NOT EXISTS (SELECT FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid WHERE i.indexrelid = pg_catalog.to_regclass('<schema>.<new>') AND i.indrelid = '<table>'::regclass AND i.indisvalid AND 'retired=true' = ANY (c.reloptions)) THEN RAISE EXCEPTION 'the new index is missing, not valid or not retired: drop it if it exists, then run the CREATE again'; END IF; ALTER INDEX <schema>.<new> SET (retired = false); ALTER INDEX <old> SET (retired = true); ALTER INDEX <old> RENAME TO <retired>; END $swap$; DROP INDEX CONCURRENTLY <schema>.<retired>; -- a copy of the index with positions on this field, built beside it and swapped in`
(the regclass literals are the quoted names, `'` doubled).
Catalog reads (one SPI query a column, `k` 1-based): the key from `pg_get_indexdef(i, k, false)`
(the column name or expression only); ` COLLATE <nsp>.<name>` when `indcollation[k-1]` (oidvector,
0-based) is neither 0 nor the default collation; ` <nsp>.<opcname>` from `indclass[k-1]`; the
column's `attoptions`; `text` = the opclass's options support function is
`bitbm25_text_options`. The index's `reloptions`, `pg_get_expr(indpred, indrelid)` and its
tablespace.
— the target text column's options without `positions`, then `positions = 'true'`; for `Json`,
`positions = 'true'` among the index options (replacing one) and `positions = 'false'` on every
`text` column without its own `positions`. Without a relation or column (test helpers), 0b's
generic HINT stays.

- [ ] **Step 1: Write the failing tests:**
  - unit `switchover_text` (`diag_tests.rs`, no Postgres): an `IndexDef` with columns
    `title x.bitbm25_text_ops` and `body x.bitbm25_text_ops` (options `k1 = '2'`,
    `positions = 'false'`), options `b = '0.5'`, `retired = 'false'`, predicate `(id > 0)`:
    `switchover(&d, LeafColumn::Text(2))` =
    (`new` = `pt_idx_positions_16384`, `retired` = `pt_idx_retired_16384`)
    `CREATE INDEX CONCURRENTLY pt_idx_positions_16384 ON public.pt USING bitbm25 (title x.bitbm25_text_ops, body x.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); DO $swap$ BEGIN IF NOT EXISTS (SELECT FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid WHERE i.indexrelid = pg_catalog.to_regclass('public.pt_idx_positions_16384') AND i.indrelid = 'public.pt'::regclass AND i.indisvalid AND 'retired=true' = ANY (c.reloptions)) THEN RAISE EXCEPTION 'the new index is missing, not valid or not retired: drop it if it exists, then run the CREATE again'; END IF; ALTER INDEX public.pt_idx_positions_16384 SET (retired = false); ALTER INDEX public.pt_idx SET (retired = true); ALTER INDEX public.pt_idx RENAME TO pt_idx_retired_16384; END $swap$; DROP INDEX CONCURRENTLY public.pt_idx_retired_16384; -- a copy of the index with positions on this field, built beside it and swapped in`;
    and a quoting case: table `"q t"`, index `"q'idx"`: the regclass literals read
    `'public."q t"'::regclass` and `pg_catalog.to_regclass('public."q''idx_positions_1"')`.
    and `LeafColumn::Json` gives `title x.bitbm25_text_ops (positions = 'false')`, body's options
    unchanged, `WITH (b = '0.5', positions = 'true', retired = 'true')`.
  - pgrx `positions_hint_from_catalog` (`tinql_tests.rs`): `pt (id int, title text, body text)`
    with the row `(1, 'x', 'a b')` (an empty index raises nothing: `validate` sees no segment),
    index `pt_idx ON pt USING bitbm25 (title, body bitbm25_text_ops (k1 = 2)) WITH (b = 0.5)
    WHERE id > 0`; `fields("SELECT * FROM pt WHERE id > 0 AND body ==> '\"a b\"'")[3]` starts
    with `CREATE INDEX CONCURRENTLY pt_idx_positions_<'pt_idx'::regclass::oid> ON public.pt USING bitbm25 (title ` and
    contains `body ` … `(k1='2'` or `k1 = '2'` as `attoptions` spells it `, positions = 'true')`,
    `WITH (b = '0.5', retired = 'true') WHERE (id > 0);` and ends with `swapped in.  See bitbm25
    error phrase-needs-positions.`; a jsonb case: `pj (id int, title text, meta jsonb)` index
    `(title, meta)` with a row `{"c": "a b"}`, `meta->>'c' ==> '"a b"'` → the HINT has
    `title <nsp>.bitbm25_text_ops (positions = 'false')` and `positions = 'true'` among the
    `WITH` options; a partition's index → `This index is on a partition, so it can't be swapped
    alone: build the partitioned index <parent> again with positions = true on this field.`
    (ruling 30).
  - TAP `t/031_positions_hint.pl`: the same table and index with 2 rows (`'a b'`, `'b a'`); the
    phrase query fails; the HINT (from psql's stderr) runs as given through psql with
    `on_error_stop => 0` (a user's default); the query then returns `1`; `pt_idx` no longer
    exists; `title ==> '"x y"'` still fails with `phrase-needs-positions` (only `body` gained
    positions). Failure cases, each on a fresh table, the HINT made first, then run with
    `on_error_stop => 0`: (i) an index of the new name made meanwhile on another table: the
    CREATE fails, the `DO` raises (wrong table), the DROP finds no retired index, the old index
    still answers; (ii) the new name made meanwhile on the same table `WITH (retired = true)`,
    then marked `indisvalid = false` by hand (a stopped concurrent build's state): the `DO` raises
    (not valid) and the old index still answers; (iii) the jsonb case end to end (the
    `meta` path gains positions, `title` doesn't); (iv) names with a space and a `'`.
- [ ] **Step 2: Run** — the unit test fails to compile, the pgrx test fails (0b's placeholder).
- [ ] **Step 3: Implement** as above. `raise_engine`: when the mapped id is
  `phrase-needs-positions` and `at` is `Query { relation: Some((_, index)), column: Some(c), .. }`,
  `d.hint(positions_hint(index, c))`. `Inner::at` / `LeafTexts` resolve the leaf's field to its
  column: `desc.base.fields.get(f).map_or(LeafColumn::Json, |fd| LeafColumn::Text(fd.column))`.
  The page's Fix shows the generated HINT.
- [ ] **Step 4: Run** `PGPORT=29018 ./check.sh 18` (TAP 031 included) — all pass.
- [ ] **Step 5: Commit** `pg: phrase-needs-positions names the switchover for the field, from the catalog`.

### Task 14: the Lead manifest on our side; `t/030` with positions on `docs2`

**Files:**
- Modify: `pg/src/tinql_tests.rs`, `pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`

- [ ] **Step 1: Write the test** `lead_manifest_here` (pgrx): four tables as `t/030` builds them
  (default, `tokenizer = 'whitespace'`, `position_gaps = 'preserve'`, `'collapse'`; all
  `positions = true`) over `fixtures/tin-analysis/corpus.txt` (`include_str!`) plus
  `bitbm25.test_corpus(2000, 41, 40)`; for every line of `t/lead_queries.txt` (`include_str!`)
  on every table: `same` → the count query succeeds; `superset` → its row digest equals its
  equivalent's; `refused` → error id `tinql-unsupported-construct`; `error` → an error. Fuzzy
  lines under `SET LOCAL bitbm25.fuzzy_transposition_cost = 2`. At least 110 `same`, 3
  `superset`, 3 `refused`, 7 `error` lines are seen.
- [ ] **Step 2: Run** it — it passes or names the line that doesn't (a failure is a bug in the
  engine or the manifest: fixed at its root, in its own commit).
- [ ] **Step 3:** `t/lead_queries.txt`: the `wi-fi~2` superset line gains `only=docs,docs_pre,docs_col`
  and a line `same	wi-fi~2	only=docs_ws` is added (ruling 29); the header documents `only=`.
  `t/030` and `lead_manifest_here` skip a line on tables its `only=` leaves out; `t/030`'s
  thresholds count table runs (`superset` ≥ 4·2 + 3) and its docs2 pairs take only the `same`
  lines whose `only=` admits `docs` (the `only=` field split off before the query is used).
  `t/030`: `docs2_idx ... WITH (positions = true)` (its pairs now include phrases).
  `perl -c` passes; under `check.sh` the test reports `skipped: set LEAD_PORT to a running Lead
  server to compare with it` (no Lead here).
- [ ] **Step 4: Commit** `pg: the Lead manifest runs on our side; docs2 has positions`.

### Task 15: the SQL oracle reads TINQL (open-search-bench `ql-bench`)

**Files:**
- Create: `bench/tinql.py`, `tests/test_tinql_oracle.py`
- Modify: `bench/sql_oracle.py` (`leaf_scores`, `tokens` → positions, `Spec`, `load_leaves`' call)

**Interfaces:**
```python
# bench/tinql.py — written from the spec (Syntax, Semantics, the span table), sharing no code
# with the engine; whitespace analysis with case folding (the oracle tables' tokenizer)
def parse(text: str) -> Node                      # the spec's grammar (no escapes: NotImplementedError)
def lower(node: Node) -> Leaf                     # boolean tree over span trees
def positions(value, gaps: str) -> dict[str, list[int]]  # field_tokens' rule: arrays +100 under preserve
def matches(leaf: Leaf, row: Row, lexicon: list[str], transpositions: bool) -> bool
def scoring_terms(leaf: Leaf) -> set[str]          # positive plain terms and fuzzy literals
def antichain(span, row) -> list[tuple[int, int, int]]   # (s, e, gaps), by brute enumeration
# bench/sql_oracle.py
def leaf_scores(values: dict, query: str | None, gaps: str = "collapse", transpositions: bool = False) -> dict
@dataclass class Spec: name; rows; icu; gaps: str = "collapse"; transpositions: bool = False
```
Brute per the table: `Ordered` = every chain (DFS with `e_i < s_{i+1}`), minimal, each with the
spec's reported chain (last child's interval ending at `e_n` starting latest, then backwards the
latest-starting interval ending before the next chosen start) and gap count `width − Σ widths`;
`Unordered` = every choice (distinct intervals for equal children), minimal; gap-read
`Unordered` = the `Or` of `Ordered` over distinct orders; `Or` = union, minimal, equal intervals
keep the smallest gap count; filters and relations per their rows; `Whole` = `[0, extent−1]`.

- [ ] **Step 1: Write the failing tests** (`tests/test_tinql_oracle.py`, no server):
  `test_span_table` — `"t1 _ t3"` on `t1 t1 t3` → no; `t1 NEAR/0 [t1 t2]` on `t1 t2` → yes;
  `(t1 AND t2) NEAR/3 t3` on `t1 x t2 t3` → yes, on `t1 x x x x t3 t2` → no;
  `"a _ b __ c"` on `a x b x x c` → yes; `"a _ b"~1` on `a x x b` → yes, on `a b` → no;
  `t1 BEFORE t2` on `t2 t1` → no; `* NOT ENCLOSES t1` on the preserve array `["t2", "t1"]` → no;
  `(* ENCLOSES t1) IN FIRST 2 WORDS` on `t1 t2` → yes and on the preserve array `["t1", "t2"]` →
  no; each `IN` filter at its spec formulas on a 7-word row; `IN WORDS 1 TO 1` = `IN FIRST 1 WORDS`.
  `test_terms` — `abc~1` matches `abc`, `abx`, `abcd`, `ab`, not `acb` (a swap: 2 edits) unless
  transpositions (then `acb` too); never `bbc` (first character locked); `ab~0:2` matches `ba`;
  `w1 TO w2` byte order; `MATCHES w1.*` unfolded and whole; `w?1`, `*1`, `w1*`.
  `test_scores` — `(apple NEAR/5 pie) NOT ENCLOSES apple` scores `{apple, pie}`;
  `x AND NOT y` scores `{x}`; `colour~2` scores `{colour}`; `appl*` scores nothing.
  `test_leaf_scores_compat` — 0b's `test_leaf_oracle_matches_bench_oracle` and
  `test_leaf_three_values` still pass.
- [ ] **Step 2: Run** `uv run pytest tests/test_tinql_oracle.py` — fails (no module).
- [ ] **Step 3: Implement.** Server test `test_tinql_against_extension` (skipped when
  `BENCH_PG_DSN` is unreachable): for `gaps` in collapse, preserve and cost in 2, 1:
  `make_table` (3,000 rows), `ALTER INDEX … SET (positions = true, position_gaps = …)`, `REINDEX`,
  `SET bitbm25.fuzzy_transposition_cost`; 60 statements from `random_stmt` with each leaf's text
  replaced by `random_tinql(rng)` (every construct over `VOCAB[:40]`, depth ≤ 3, no text an error),
  each through `compare`.
- [ ] **Step 4: Run** the unit tests, then the server test against the pgrx pg18 server (port
  29018, database `sqloracle`, extension from this branch): all pass.
- [ ] **Step 5: Commit** (open-search-bench `ql-bench`) `sql oracle: TINQL leaves, written from the query-language spec`.

### Task 16: README (pg) — query text, limits, the GUC

**Files:** Modify `pg/README.md`: "Query text" (TINQL but boosts and `AT LEAST`, a table of the
new forms, positions needed for spans, link to the root README's TINQL section), "TINQL
equivalents of tsquery operators" (`a <N> b` → `"a _ b"` with N−1 `_`; `a:*` → `a*`), the
Execution row and a line for `bitbm25.fuzzy_transposition_cost`, "Limits this round" (drop the
pattern line; the CJK line: a phrase, needing positions; `IN LAST`/percentages count terms),
the planned order (positions and term expansion done).
- [ ] **Step 1:** Edit; **Step 2: Commit** `pg: README for TINQL`.

### Task 17: measurements

- [ ] **Step 1:** Engine instruction gate (the method of ruling 13 / ledger line 13): `bench`
  built at `df4f7c4` and at the head in `/Volumes/ExternalData/gate-ql`, 250k docs, ≥ 5
  alternating runs, medians: queries ≤ +1.0%, build ≤ +3%.
- [ ] **Step 2:** pgbench smoke on the release server (lock `bench.lock`, port 28900, extension
  built `--release`), measured only: a 100k-row positions-on table; 1 client, 10 s each:
  `w0` (term), `"w0 w1"`, `w0 NEAR/5 w1`, `w0*`, `w0~1`, top 10 by score and `count(*)`.
  Stop the server and remove the lock.
- [ ] **Step 3:** Record in the ledger and the report.
