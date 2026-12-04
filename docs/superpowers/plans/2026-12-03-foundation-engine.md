# Foundation: Engine (piece 0a) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine crate (`src/`) gets format 7 and contract v2 as the parity foundation spec freezes them: several text fields and covered columns in one segment, one three-valued predicate tree (`Pred`) evaluated per block, per-field statistics and bounds, weights, constant scores and dis-max, column sort keys with pruning, exhaustive and bounded cursors, and aggregates. Today's one-field searches stay bit-for-bit what they are and no slower.

**Architecture:** Task 1 lands every contract v2 public type with stub bodies, so piece 0b (the extension) compiles against it from day one. Later tasks fill them in, in this order: goldens of today's behaviour, value semantics, the oracle, format 7 (fields, then columns, then merge), per-field statistics, the `Pred` plan and its three-valued evaluation, column filters, scoring, sort keys and cursors, aggregates, structured errors, and the engine benchmark. A one-leaf `Pred` maps onto today's `Plan`/`Shape` paths unchanged. Everything else runs through one new general path in `src/scan.rs`. That path calls two functions that later pieces fill in: `filter_block`, the per-block three-valued column filters (piece 7), and `positional`, the phrase/span check (piece 1+2).

**Tech Stack:** Rust 2021 (Homebrew cargo), the crate's existing dependencies, and no new ones. Big-integer and exactly rounded float sums are written in-crate, in about 100 lines.

**Spec:** `docs/superpowers/specs/2026-12-03-parity-foundation-design.md` (revision 4). Read it before any task. The sections this plan implements are "The index shape" (engine side), "Statistics and scoring", "Positions", "Segment format 7", "Logical types and comparison semantics (frozen)", "Contract v2", the engine half of "Gates", the 0a row of "The pieces", and the wave-2 note. The host API it extends is `2026-11-25-engine-contract-design.md`.

## Global Constraints

- Worktree `/Volumes/ExternalData/repos/bitbm25-found-0a`, branch `found-engine-0a`, cut from `main` at `741d794`. Never commit to or merge into `main`, and never push. Piece 0b builds `pg/` against this branch's stub commit; **do not edit `pg/`**.
- Shell: `CARGO_HOME=/Volumes/ExternalData/XDG/cargo` on every cargo call. Use `/bin/rm`, `/bin/mv`, `/bin/cp`, `/bin/ls` and `/bin/df`, since the shell aliases the plain names. Downloads go only to `/Volumes/ExternalData`.
- 16 GB laptop that falls over under swap: one cargo build at a time; check `memory_pressure | tail -1` before heavy builds. Tests use corpora of at most 50,000 rows. Benchmarks only in Task 15, and only when the dispatcher allows one.
- Exactness (spec anti-goal): filters, sorts and aggregates equal the oracle's; each score within 1e-5 of the oracle's (relative, floor 1.0, `oracle::check_ranking`); pruned results equal unpruned ones **bit for bit**; ties go to the lower id; float `sum`/`avg` within the ulp bound Task 13 fixes.
- Speed: `Search::new(parts, Pred::Leaf { field: 0, query, weight: Bm25 })`, which is `Search::new(parts, query)`, on a one-field segment runs today's code path. Its top-k and count instruction counts stay within 2% of the baseline (`lab bench`, Task 15).
- Size: a one-field segment without positions or columns writes today's lexicon and postings bytes (Task 2's goldens). The rest of the file may differ only in the header and section table.
- No Postgres concepts in the engine. Public options and result types are `#[non_exhaustive]`; `Pred`, `Filter`, `Weighting` and `Agg` are too, since pieces 3 and 7 add variants.
- All of a row's leaf contributions accumulate in one f64 sum, rounded once to the f32 result.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **NULL against empty text under `NOT`:** `NOT (body ==> 'x')` drops rows whose body is NULL and keeps rows whose body is empty, in count, cursor and aggregate. Test: `pred::not_leaf_null_vs_empty` (Task 9).
2. **Scores ≤ 0 everywhere** (all weights negative, `Constant(0.0)`, filter-only `Pred`, `True`): the search still returns every match with exact scores, in the search's order (score descending, then id), and nothing is pruned or refused. A score of 0 beats a negative k-th score, and a lower id tied at 0 wins. Test: `scoring::non_positive_enumerates` (Task 11).
3. **A row admitted by an `OR` branch that holds no scored term** (`Or[Leaf, Filter]`): zero-score rows appear in top-k once fewer than k rows score above zero, and under ties. Test: `scoring::or_filter_zero_rows` (Task 11).
4. **Mixed segments in one search:** one-field and two-field parts, a part built before a jsonb path was discovered (fewer fields or columns), and parts whose excluded rows hold the only copy of a term. Every missing field or column reads NULL, and statistics count non-NULL rows only. Test: `fields::prefix_compatible_parts` (Task 8).
5. **Values at the edges of their kinds:** NaN, `-0.0`, `±Infinity` floats; `numeric(1,-100)`, `numeric(2,5)` and NaN/±Inf numerics; `i64::MIN`; `±infinity` dates and timestamps; empty ranges and keywords with `0xff` bytes. Compare, filter, sort, min/max and sum all agree with the oracle. Tests: `value::edges` (Task 3), `filter::edges` (Task 10), `agg::edges` (Task 13).

---

## Files

- `src/pred.rs` (new, Task 1): `Pred`, `Weighting`, `Filter`, `CmpOp`, `RangeOp`, `SortKey`, `SortTuple`, `SortValue`, `SharedThreshold`. From Task 9 on, also the predicate's plan (`PredPlan`) and its block evaluation over leaves.
- `src/value.rs` (new, Task 1): `Value`, `Decimal`, `RangeValue`, `RangeFlags`, `ColumnKind`, `ColumnSpec`, `FieldSpec`, `PositionGaps`, `TextValue`, `SchemaId`, `Diagnostic`. From Task 3 on, also Postgres comparison semantics.
- `src/agg.rs` (new, Task 1): `Agg`, `AggOutput`, `Group`, `AggState`, `Sum`, `BigSum`; from Task 13 the exact accumulators.
- `src/column.rs` (new, Task 9): per-column sections, plain encodings and block summaries. Piece 7 later adds encodings here under new tags.
- `src/lib.rs`: `Search` (new methods), `Cursor`, `Visibility::visible`, `CollectionStats` per field, planning glue.
- `src/scan.rs`: per-field bound data on `QTerm`; the general `Pred` path; the extension points `filter_block` and `positional`.
- `src/seg.rs`: format 7 (section table with tags, field table, per-field sections, schema identity, skippable inline positions); `Builder::add_row`; merge of fields and columns.
- `src/analyzer.rs`: a position increment in the token callback (Task 4 only; piece 6 owns the file afterwards).
- `src/query.rs`: the `Query::Boost` and `Query::All` variants (Task 11 only; pieces 1+2 and 3 own the file afterwards).
- `src/oracle.rs`: exhaustive `Pred`, order and aggregate reference (Task 5).
- `tests/contract.rs`, `tests/stats.rs`, and new `tests/foundation.rs`: the conformance suite for contract v2, with one `mod` per spec property.
- `tests/golden.rs` (new, Task 2): today's bytes and answers, pinned.
- `examples/lab.rs`, `scripts/engine-gate.py`: two-field and filtered workloads, pruning counters, the paired engine gate (Task 15).

---

### Task 1: Contract v2 public types, stub bodies

Piece 0b compiles against this commit, so every signature here is the contract. Bodies are minimal: anything not yet built returns `io::ErrorKind::Unsupported` with a message naming the task that builds it. Nothing panics, so the extension's tests fail cleanly rather than abort.

**Files:**
- Create: `src/pred.rs`, `src/value.rs`, `src/agg.rs`, `tests/foundation.rs`
- Modify: `src/lib.rs` (`mod`/`pub use`, `Search`, `Cursor`, `Visibility`, `CollectionStats`), `src/seg.rs` (`BuildOptions` fields, `Builder::add_row`), `tests/stats.rs`

**Interfaces (produces, exactly):**

```rust
// src/value.rs
#[non_exhaustive] #[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> { Null, Int(i64), Float(f64), Numeric(Decimal), Bool(bool), Uuid([u8; 16]),
    Date(i32), Time(i64), Keyword(Cow<'a, [u8]>), Range(Box<RangeValue<'a>>), Multi(Cow<'a, [Value<'a>]>) }
impl Value<'_> { pub fn into_owned(self) -> Value<'static>; }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decimal { Finite { digits: i128, scale: i16 }, NaN, PosInf, NegInf } // digits × 10^(−scale)
#[derive(Clone, Debug, PartialEq)]
pub struct RangeValue<'a> { pub lower: Value<'a>, pub upper: Value<'a>, pub flags: RangeFlags }
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeFlags { pub empty: bool, pub lower_inc: bool, pub upper_inc: bool, pub lower_inf: bool, pub upper_inf: bool }
#[non_exhaustive] #[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnKind { Int, Float, Numeric { scale: i16 }, Bool, Uuid, Date, Timestamp, TimestampTz, Keyword, Range(Box<ColumnKind>) }
#[non_exhaustive] #[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSpec { pub kind: ColumnKind, pub multi: bool }       // ColumnSpec::new(kind, multi)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PositionGaps { #[default] Collapse, Preserve }
#[non_exhaustive] #[derive(Clone, Debug)]
pub struct FieldSpec { pub analyzer: Analyzer, pub search_analyzer: Option<Analyzer>, pub params: Params,
                       pub positions: bool, pub gaps: PositionGaps }   // FieldSpec::new(analyzer): default params, positions off, Collapse
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SchemaId { pub base: u64, pub paths: u32 }
#[derive(Clone, Copy, Debug)]
pub enum TextValue<'a> { One(&'a str), Many(&'a [&'a str]) }  // Many: array elements, NULL elements left out by the host
#[non_exhaustive] #[derive(Clone, Debug)]
pub struct Schema { pub id: SchemaId, pub fields: Vec<FieldSpec>, pub columns: Vec<ColumnSpec>, pub order_field: Option<u16> }
// Schema::new(id, fields, columns): order_field None (resolved at the first build, see SegmentInfo::order_field)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Truth { True, False, Unknown }
#[non_exhaustive] #[derive(Clone, Debug, PartialEq)]
pub enum Diagnostic { Incompatible(Incompatible),
    Refused { id: &'static str, construct: String, span: Option<Range<usize>>, values: Vec<(&'static str, String)> } }

// src/pred.rs
#[non_exhaustive] #[derive(Clone, Debug, PartialEq)]
pub enum Pred { Leaf { field: u16, query: Query, weight: Weighting }, Filter(Filter),
    And(Vec<Pred>), Or(Vec<Pred>), Not(Box<Pred>), DisMax(Vec<Pred>), True }
impl From<Query> for Pred   // Leaf { field: 0, query, weight: Bm25 }
#[non_exhaustive] #[derive(Clone, Copy, Debug, PartialEq)]
pub enum Weighting { Bm25, Constant(f32) }
#[non_exhaustive] #[derive(Clone, Debug, PartialEq)]
pub enum Filter { Cmp { col: u16, op: CmpOp, value: Value<'static> }, In { col: u16, values: Vec<Value<'static>> },
    Prefix { col: u16, prefix: Vec<u8> }, IsNull(u16), RangeOp { col: u16, op: RangeOp, value: Value<'static> } }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum CmpOp { Eq, Ne, Lt, Le, Gt, Ge }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum RangeOp { Overlaps, Contains, ContainedBy }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey { Score, Column { col: u16, desc: bool, nulls_first: bool } }
#[derive(Clone, Debug, PartialEq)]
pub struct SortTuple { pub keys: Vec<SortValue>, pub id: u64 }
impl SortTuple { pub fn to_bytes(&self) -> Vec<u8>; pub fn from_bytes(b: &[u8]) -> io::Result<SortTuple>; } // real in Task 1
#[derive(Clone, Debug, PartialEq)]
pub enum SortValue { Score(f32), Value(Value<'static>) }
/// The host's threshold for `bounded`, which it may keep in shared memory across processes.
pub trait SharedThreshold: Send + Sync { fn get(&self) -> Option<SortTuple>; }

// src/agg.rs
#[non_exhaustive] #[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agg { Count(Option<u16>), Sum(u16), Min(u16), Max(u16), Avg(u16) }  // Count(None): count(*)
#[non_exhaustive] #[derive(Clone, Debug, Default, PartialEq)]
pub struct AggOutput { pub groups: Vec<Group> }
#[non_exhaustive] #[derive(Clone, Debug, PartialEq)]
pub struct Group { pub key: Vec<Value<'static>>, pub rows: u64, pub states: Vec<AggState> }
#[non_exhaustive] #[derive(Clone, Debug, Default, PartialEq)]
pub struct AggState { pub count: u64, pub min: Option<Value<'static>>, pub max: Option<Value<'static>>, pub sum: Option<Sum> }
#[derive(Clone, Debug, PartialEq)]
pub enum Sum { Exact(BigSum), Float(f64) }
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BigSum { pub negative: bool, pub magnitude: Vec<u8> /* big-endian */, pub scale: i16, pub nan: u64, pub pos_inf: u64, pub neg_inf: u64 }
impl AggOutput { pub fn subtract(&mut self, other: &AggOutput) -> io::Result<()>; } // counts and exact sums only

// src/lib.rs
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CollectionStats { pub fields: BTreeMap<u16, FieldStats> }
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldStats { pub rows: u64, pub total_len: u64, pub df: BTreeMap<String, u64> }
// CollectionStats: add, to_bytes (field count u64, then per field: number u64 and the OLAP layout), from_bytes
impl Search {
    pub fn new(parts: Vec<Part>, pred: impl Into<Pred>) -> io::Result<Search>;
    pub fn stats(&self) -> io::Result<CollectionStats>;
    pub fn with_stats(self, st: CollectionStats) -> Search;
    /// `new` under the index's current schema: parts with another base or more discovered paths
    /// are refused; fields and columns a part lacks read as NULL. `new` uses the parts' own
    /// schema, which must be one. Every schema-dependent check runs here, at construction.
    pub fn in_schema(schema: Arc<Schema>, parts: Vec<Part>, pred: impl Into<Pred>) -> io::Result<Search>;
    pub fn order(self, keys: Vec<SortKey>) -> io::Result<Search>;          // ≤ 3 keys, then id ascending
    pub fn cursor(self) -> Cursor;                                         // exhaustive
    pub fn bounded(self, k: usize, shared: Arc<dyn SharedThreshold>) -> Cursor;
    pub fn count(&self, vis: &mut impl Visibility) -> io::Result<u64>;
    pub fn aggregate(&self, aggs: &[Agg], group_by: &[u16], vis: &mut impl Visibility) -> io::Result<AggOutput>;
}
impl Cursor {
    pub fn tuple(&self) -> Option<&SortTuple>;  // the last row's full sort tuple, for the host's threshold
    pub fn leaves(&self) -> &[Truth];           // the last row's result for each Pred::Leaf, depth-first order
}
impl Merge { pub fn in_schema(schema: Arc<Schema>, parts: Vec<Part>) -> io::Result<Merge>; }
/// `visible`: the host clears `out` and pushes one answer per id, in order.
pub trait Visibility { /* existing three */ fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()>; }
// BuildOptions gains: pub schema: Option<Schema>. None means one field from `analyzer`, `params`
// and `positions`, as today.
impl Builder {
    pub fn add_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<()>;
    pub fn mark_impure(&mut self, col: u16);  // a typed jsonb sub-column saw a value that isn't of its kind
}
// SegmentInfo gains: pub schema: SchemaId, pub fields: u16, pub columns: u16,
//   pub order_field: Option<u16> (resolved: the host records it in its descriptor at the first build
//   and passes it in Schema::order_field after; None for an index with no text field, whose rows
//   stay in the order added), pub impure: Vec<u16> (typed columns not type-pure here).
```

Decisions this task fixes, beyond the spec's sketch:
- `Search::new` takes `impl Into<Pred>`, so every existing `Search::new(parts, query)` compiles unchanged.
- The spec's `Arc<SharedThreshold>` is `Arc<dyn SharedThreshold>`. Postgres's parallel workers are processes, so the engine reads the threshold through the host's trait; the host stores `SortTuple::to_bytes()` in shared memory and is the only writer.
- The cursor's `Item` stays `io::Result<(u64, f32)>`; `Cursor::tuple` exposes the sort tuple instead.
- Keyword values are `Cow`, so `Value<'static>` is the owned form; `Value` has no second, owned twin.
- `CollectionStats` is per field; the OLAP layout is `fields[&0]`.
- `Visibility::visible` has a default body: `count_visible(&[id])` for each id. That is correct but slow, so existing hosts compile unchanged.
- `Diagnostic` is declared here; errors start to carry it in Task 14, and until then `Incompatible` stays the payload.
- One `Schema` type serves the builder, searches and merges (`in_schema`, so validation happens at construction), so the engine always knows the current field and column list (a column no part holds reads NULL instead of being refused) and the order field.
- `Cursor::leaves` gives 0b each leaf's three-valued result for the row, for the recheck parameters of mixed `OR` predicates. Leaves are numbered depth-first in the `Pred` given to `Search::new`. A one-leaf search reports `[True]` for every row and stores nothing extra.
- Type purity (spec "jsonb"): the host converts each jsonb value; when one at a typed sub-column's path isn't a number (or boolean) that parses exactly into the kind, it passes `Null` and calls `mark_impure(col)`. The segment records the flag, a merge ORs its inputs', and 0b pushes a filter down only when no part reports the column impure.
- `SortTuple`'s bytes are real from this task, so 0b can test shared-memory thresholds against the stub: id u64, key count u16, then per key a tag byte (0 score as f32 bits, 1 value) and the value's encoding (a tag byte per kind; fixed widths; keywords and multi as u32 length plus contents; ranges as flags byte, lower, upper).

- [ ] **Step 1: Write the failing tests** in `tests/foundation.rs`, `mod stubs`:
  - `query_is_a_leaf`: on a 3,000-row `oracle::corpus` segment, `Search::new(parts, q)` and `Search::new(parts, Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 })` give equal `top_k(10)` bits and equal counts, for each query of `oracle::random_query` seeds 0..20.
  - `unbuilt_is_unsupported`: `Search::new(parts, Pred::True)`, `.order(vec![SortKey::Column { col: 0, desc: false, nulls_first: false }])`, `.aggregate(&[Agg::Count(None)], &[], &mut AllVisible)`, the first item of `.bounded(10, shared)` and `Builder::add_row` with two fields each fail with `ErrorKind::Unsupported`.
  - `default_visible`: a host that implements only the three existing methods gets `visible(&[1, 2, 3])` answers from `count_visible`.
  - `stats_bytes_round_trip`: `CollectionStats` with fields 0 and 3 survives `to_bytes`/`from_bytes`; trailing bytes are refused.
  - `sort_tuple_bytes`: tuples holding a score, `Null`, NaN, `Decimal::NegInf`, a 0xff keyword, a range with an infinite bound and a `Multi` survive `to_bytes`/`from_bytes`; truncated bytes are refused.
  - Each later task deletes the `unbuilt_is_unsupported` line for what it builds.
  - `tests/stats.rs` moves to `st.fields[&0]` and keeps passing.
- [ ] **Step 2:** Run `cargo test --test foundation stubs`. It fails to compile, because the types don't exist yet.
- [ ] **Step 3:** Add the types and signatures above. `Search::new` accepts `Pred::Leaf { field: 0, weight: Bm25, .. }` and turns any other `Pred` into `Unsupported` ("Pred trees arrive in foundation task 8"). `order` with `[]` or `[Score]` returns `self`; anything else is `Unsupported`. `bounded` returns a `Cursor` whose first item is that error. `aggregate` returns `Unsupported`. `add_row` with one `TextValue::One` and no values calls `add`; anything else is `Unsupported`. `stats`/`with_stats` work for field 0. `in_schema` accepts a schema of one field and no columns and is `Unsupported` otherwise; `Cursor::leaves` returns `[True]`; `mark_impure` is a no-op until Task 9.
- [ ] **Step 4:** Run `cargo check --all-targets`, `cargo test`, and `cargo check --all-targets --features oracle,lab`. All must pass, and `pg/` must not be touched.
- [ ] **Step 5: Commit** ("Contract v2 types with stub bodies"). Send the hash to piece 0b.

### Task 2: Goldens of today

The pins that every later task must keep: the one-field bytes and answers as they are before format 7.

**Files:** Create: `tests/golden.rs`

- [ ] **Step 1:** Write `golden::one_field_bytes`. Build a fixed 20,000-row `oracle::corpus(20_000, 7, 60)` segment (whitespace analyzer, positions off, default order). Assert the CRC32 of its lexicon-heads, lexicon and postings sections against constants. Read the sections through a `#[doc(hidden)] pub fn section_crcs(&Segment) -> Vec<(&'static str, u32)>` added in `src/lab.rs`, which is behind `lab`. Run the test under `--features lab`, recording the constants from this commit.
- [ ] **Step 2:** Write `golden::one_field_answers`. For 200 `oracle::random_query` queries over the same corpus with positions on, hash every `(id, score.to_bits())` of `top_k(10)`, `top_k(1000)` and `count`, and assert the hash against a constant recorded now.
- [ ] **Step 3:** Run both tests, record the constants, and run them again to see them pass. Commit ("Pin today's one-field bytes and answers").

Later tasks change these constants only where the spec allows it. The lexicon of a positions-on segment changes in Task 6, and that test isn't pinned here. A task that must change a pinned constant stops and reports.

### Task 3: Value semantics (the frozen table)

**Files:** Modify: `src/value.rs`; test in it (`#[cfg(test)] mod tests`).

**Interfaces (produces):** `pub(crate) fn pg_cmp(a: &Value, b: &Value) -> Option<Ordering>` gives SQL order for two non-NULL values of the same kind, and `None` across kinds. `pub(crate) fn pg_eq(a, b) -> bool` is `pg_cmp == Equal`. `impl Decimal { pub(crate) fn cmp_pg(&self, o: &Decimal) -> Ordering }`. Ranges: `pub(crate) fn range_op(op: RangeOp, col: &RangeValue, arg: &Value) -> bool`, under Postgres's range semantics (empty ranges overlap nothing; `@>` of an element; inclusive and infinite bounds).

- [ ] **Step 1: Test `value::edges`:**
  - Floats: NaN equals NaN and sits above `+inf`, and `-0.0` equals `0.0`.
  - Decimals: `Finite{1, -100}` (1e100) > `Finite{i128::MAX, 0}`; `Finite{10, 1}` = `Finite{1, 0}`; `Finite{-100, 0}` < `Finite{-1, 0}`; `Finite{-1, 5}` < `Finite{0, 0}` < `Finite{1, 5}`; `Finite{0, 3}` = `Finite{0, -7}`; `NegInf` < any finite < `PosInf` < `NaN`; `NaN` = `NaN`.
  - Dates: `Date(i32::MIN)` < `Date(0)`.
  - Keywords: `[0xff]` > `b"z"`.
  - Ranges: `[1,5)` and `[5,6]` don't overlap; the empty range overlaps nothing and is contained by everything; `(,3]` contains 3; `[1,1)` is empty.
- [ ] **Step 2:** Run it and see it fail.
- [ ] **Step 3:** Implement. Decimals compare by sign (zero is its own sign class, between negatives and positives), then the magnitudes: by the decimal exponent of the leading digit (`digits` length − `scale`), then by digit strings with trailing zeros stripped; for two negatives the magnitude order is reversed. This is exact for any scale and needs no rescaling.
- [ ] **Step 4:** Run it and see it pass. Commit.

### Task 4: Position increments and gap modes

**Files:** Modify: `src/analyzer.rs`, `src/seg.rs` (`Builder::add` calls `field_tokens`), `src/query.rs` (`Matcher::matches_value`)

**Interfaces:** `pub(crate) fn for_each_token(&self, text: &str, f: impl FnMut(&str, Range<usize>, u32))`. The third argument is the position increment. It is 1 normally, 0 for a token at the previous position, and 1 + the number of dropped tokens before it. `for_each_term_at` calls this and ignores the increment. Also `pub(crate) fn literal(&self) -> Analyzer`: the same analyzer with `stem`, `stop` and `maxtoken` off (same tokenizer and folding), and `pub(crate) fn max_token(&self) -> Option<usize>`, so piece 1+2 can refuse a literal longer than the field's limit, which wave 2's piece 1+2 uses for wildcard, fuzzy, range and `MATCHES` literals (TIN doesn't stem them). One function places tokens for the builder, the oracle and (wave 2) the matcher and TINQL parser: `pub(crate) fn field_tokens(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str, u32 /*position*/))`. It places a token at `prev + min(inc, 1)` under `Collapse` and at `prev + inc` under `Preserve`; array elements follow on under `Collapse` and are 100 positions apart under `Preserve`. The first token is at position 0 under `Collapse` and at `inc − 1` under `Preserve`.

`Matcher::matches_value(&self, a: &Analyzer, gaps: PositionGaps, value: TextValue) -> bool` (public; 0b uses it for `text[]` rows and EvalPlanQual rechecks): the query evaluated over `field_tokens(a, gaps, value, ..)`'s terms and positions, `a` being the field's index analyzer; phrases check positions. `Matcher::matches(a, text)` becomes `matches_value(a, Collapse, One(text))`. Under `Collapse` a phrase can span array elements, as in the index; under `Preserve` it can't (100 apart).

- [ ] **Step 1:** Test `query::matches_value`: `"cat hat"` against `"the cat of the hat"` with stopwords is true under `Collapse` and false under `Preserve`; against `Many(["a cat", "hat b"])` true under `Collapse`, false under `Preserve`; `matches` unchanged on today's fixtures. Test `analyzer::literal`: `stem=english stop=english` analyzer's `literal()` keeps `running` and `the`, still folds `Café` to `cafe`, and keeps a 300-byte word whole; `max_token()` is `Some(256)` for the default analyzer and `None` for `whitespace`. Test `analyzer::increments`. With English stopwords, `"the cat of the hat"` gives `cat` increment 2 and `hat` increment 3. Then test `analyzer::field_tokens`: `"the cat of hat"` with stopwords gives `cat@0, hat@1` under `Collapse` and `cat@1, hat@3` under `Preserve`; `Many(["a b", "c"])` gives `c@2` and `c@101`. (Index-level gap tests need positions wider than the length and arrays, so they are Task 7's.)
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement. Phrase matching through `places` and `adjacent` already works on position values. Equal positions must be allowed, so check that `adjacent`'s binary search and `write_pos` accept non-decreasing lists. `Builder::add` keeps writing positions `0..len`, since `Collapse` with one string is today's stream.
- [ ] **Step 4:** Run them and see them pass. Run `golden::*`: unchanged. Commit, and send the hash to piece 0b (it uses `Matcher::matches_value`).

### Task 5: The oracle for `Pred`, orders and aggregates

**Files:** Modify: `src/oracle.rs`

**Interfaces (produces), behind `oracle`:**

```rust
pub struct Row { pub id: u64, pub texts: Vec<Option<Vec<String>>> /* array elements */, pub values: Vec<Value<'static>>, pub excluded: bool }
// uses bitbm25::Schema
/// Every unexcluded row where `pred` is TRUE, sorted by `order` (then id), with f64 scores.
pub fn search(rows: &[Row], s: &Schema, pred: &Pred, order: &[SortKey]) -> Vec<(u64, f64)>;
pub fn aggregate(rows: &[Row], s: &Schema, pred: &Pred, aggs: &[Agg], group_by: &[u16]) -> AggOutput; // groups sorted by key
pub fn random_pred(seed: u64, s: &Schema, vocab: &[String]) -> Pred;   // leaves, filters, NOT/AND/OR/DisMax, weights
pub fn random_rows(seed: u64, s: &Schema, n: usize) -> Vec<Row>;       // NULLs, empty texts, the Review Focus edge values
```

The oracle evaluates `Pred` three-valued, straight from the spec's text. A leaf is UNKNOWN when its field is NULL; otherwise it matches over the row's `(term, position)` list, which the oracle builds with `field_tokens` (Task 4) so gaps and array boundaries count, and phrases check positions. Statistics per field run over non-NULL rows, excluded rows included. Scores follow Task 11's rule (written out there once, and implemented here independently): a leaf contributes when TRUE, wherever it sits; `And`/`Or`/`Not` add their children's contributions depth-first into one f64 accumulator; `DisMax` scores each child holding a satisfied leaf into its own accumulator and adds the max. A constant leaf scores `c`. Arithmetic is f64. Sums are exact: integers and numerics as decimal big integers, floats by exact rational addition, rounded once. Without `group_by` there is exactly one group, even over no rows (`rows: 0`, `sum: None`); with a key, no rows means no groups. It shares no code with `scan.rs`.

- [ ] **Step 1:** Write `oracle_ref::hand_computed` (in `tests/foundation.rs`). Two fields and three rows, with the numbers worked by hand: per-field N, avglen and df; two leaves summed; a NULL body under `NOT`; dis-max; `Constant(2.5)`; `sum` over `numeric(2,5)` values `0.00001` and `0.00002` equal to digits 3 at scale 5; and the empty-input group shapes above.
- [ ] **Step 2:** Run it and see it fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run it and see it pass. Commit.

### Task 6: Format 7 for fields (container, field table, one-field fast path)

**Files:** Modify: `src/seg.rs`, `src/lib.rs` (`SEGMENT_FORMATS`), `src/lab.rs`

The layout is left to the builder. This plan fixes it:
- The header holds magic, `VERSION = 7`, the section count, the block shift, flags, rows, the `SchemaId` (u64 + u32), the field count u16 and the column count u16. Then come the field table, one 64-byte entry per field: k1 f64, b f64, flags (positions, gaps), non-NULL rows u64, total length u64, average length f64, and the bound scale's average length f64. The column table follows, one 8-byte entry per column: kind tag u16, multi u8, impure u8, scale i16. The header also records the resolved order field (u16). Then the section table, one entry per section: kind u16, field-or-column u16, encoding u16, zero u16, offset u64, bytes u64, crc32 u32, zero u32. The header CRC comes last.
- Section kinds: lexicon heads, lexicon, postings, ids (shared, once each); and per field: lengths, null mask, block length classes, positions, extents. Columns come in Task 9. An absent optional section has no entry, and a reader treats it as empty: no null mask means no NULLs, no extents means extent = length.
- The analyzer texts (index and search) go in one more section, `field_texts`: per field, two length-prefixed UTF-8 strings.
- Inline positions (df ≤ 2) are written after a varint byte count, so `Meta::read` skips them in O(1). `Meta.pos` keeps its meaning.
- The bit width of a chunk's packed positions is the larger of the bits its largest **extent** (last position + 1) needs and `ilog2(largest tf in the chunk) + 1`, so Elias-Fano's `width − ilog2(tf)` never underflows when equal positions repeat. `write_positions` reads the extents section. Lengths stay the emitted-term count.
- With one field, lexicon keys are today's. With several, each key starts with the field number as two bytes, big-endian.
- Format 6 is refused with `incompatible("segment", 6, 7..=7)`.

The internal shape: `Index` gets `fields: Vec<FieldData>`. `FieldData` holds `{ dl: Column, nulls: Option<Arr<u64>>, blen: Arr<u8>, pos: Option<Arr<u64>>, extents: Option<(Arr<u32>, Arr<u32>)>, stats: Stats, params: Params, rows: u64 }`; the extents are sorted rows with their extent. `Index::dl(row)` and `Index::blen` become `field(f).dl(row)` and so on. `Postings` carries its field number. Every existing caller uses field 0.

- [ ] **Step 1:** Tests:
  - `seg::v7_round_trip`: a one-field segment written, reopened and verified equals the in-memory one on every query of Task 2's set.
  - `seg::v6_refused`: a header with version 6 gives `Incompatible { found: 6 }`.
  - `seg::inline_positions_skip`: a lexicon walk over a positions-on segment never decodes position varints. Check it with a `cfg(test)` counter in `get_varint` calls from `Meta::read`, which is zero for the positions blob.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement the format. `Builder::add` builds field 0. `verify` checks every section's CRC and that the sections cover the file without overlapping.
- [ ] **Step 4:** Run them and see them pass. `golden::one_field_bytes` and `golden::one_field_answers` pass unchanged. `tests/contract.rs` passes once its format-version expectations move to 7.
- [ ] **Step 5:** Commit ("Segment format 7: section table, field table, skippable inline positions").

### Task 7: Several text fields and `add_row` for texts

**Files:** Modify: `src/seg.rs` (`Builder`, `assemble`)

`Builder` keeps, per field, its lengths, NULL bits, terms keyed by `(field, term)`, positions from `field_tokens`, and extents. `add_row` takes `texts` aligned with the schema's fields. `None` is NULL: length 0, the null bit set, no terms. `One(s)` is analyzed with the field's index analyzer. `Many(xs)` is the elements in order, positions per the field's `gaps`. Missing trailing entries are NULL. `values` must be empty until Task 9 (`Unsupported`).

Row order comes from `Schema::order_field`. When it is `None` and the schema has text fields (the index's first build), `assemble` picks the field with the largest average length and records it; with no text field, rows stay in the order added and `SegmentInfo::order_field` is `None`; `SegmentInfo::order_field` reports it, the host stores it in its descriptor, and every later build and merge passes it. Rows a host leaves out (a text-only index skips rows whose every field is NULL) are the host's choice; the engine stores every row it is given. Every field's block length class is its shortest non-NULL row in the block; a block with no such row gets class 255 and holds no postings of that field. Bound bytes for field f use field f's lengths and average length.

Statistics: a field's `rows` is its non-NULL rows. A segment without field f, whose schema came earlier, reads as all-NULL for f.

- [ ] **Step 1:** Tests (in-crate, `seg.rs`'s test module, since leaf queries on field 1 arrive in Task 8):
  - `fields::two_field_build`: 5,000 rows with a title and a body, 10% of titles NULL, 5% empty. Each field's lengths, null mask, non-NULL row count, total length and df of 20 terms equal what the rows say; title terms and body terms with the same text are distinct lexicon entries.
  - `fields::one_field_add_row_is_add`: `add_row(id, &[Some(One(t))], &[])` writes the same bytes as `add(id, t)`.
  - `fields::merge_equals_rebuild`: merging three two-field parts with exclusions gives the same per-field sections as building the live rows at once.
  - `fields::refusals`: more `texts` than fields is `InvalidInput`; nothing is added.
  - `fields::order_field_kept`: a first build reports field 1 (longer bodies); a later build given `order_field: Some(1)` whose titles are now longer keeps ordering by field 1.
  - `fields::equal_positions`: a term at position 0 four times in a row (increment 0), and a df > 2 term with repeated positions, read back exactly after reopen and merge.
  - `fields::gaps_and_extents`: under `Preserve`, the phrase `"cat hat"` doesn't match `"the cat of the hat"` and `"b c"` doesn't match `Many(["a b", "c"])`; under `Collapse` both match. A term with df > 2 whose rows have extents far above their lengths (`Preserve`, many stopwords, arrays) reads back every position exactly after reopen and after merge (checked against `field_tokens`).
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Commit.

### Task 8: Per-field statistics, bound scale, `CollectionStats` and per-field k1/b

**Files:** Modify: `src/lib.rs` (`prepare`, `stats`, `with_stats`), `src/scan.rs`

`prepare` builds one `Stats` per field the `Pred` scores: N_f and total length over the parts' field tables (or `with_stats`), with df per `(field, term)`. Parts must agree on each scored field's k1 and b (`InvalidInput` otherwise). Under `Search::in_schema`, every part must have the schema's base and at most its path count (`InvalidInput` naming both identities otherwise), and fields or columns past a part's own count read NULL. Under `Search::new`, the parts must share one identity, which is the schema. `Merge::in_schema` applies the same rule and writes the schema's identity and order field.

`QTerm` gains `f: &'a FieldScan`, built once per segment per field: `{ blen: &[u8], norm: [f32; 256], unit: f32, cap: u8, k1p1, c0, c1, dl: &Column }`. On the general path, `Scan` reads `t.f` where it reads `self.norm`, `self.unit`, `self.cap` and `idx.blen` today; on the one-leaf fast path, `Scan::new` copies the leaf's field's values into those same fields, so today's loops in `scan.rs` stay as they are. `ranked()` computes `muls` from each term's own maximum bound (`idf × k1p1 × max(unit scale)`), not from a single `unit`. One-field searches get the same numbers as today: the `golden` tests prove it.

`Pred::Leaf { field: f, weight: Bm25 }` alone, on any field, runs today's `Shape` paths over that field's `FieldScan`, so `Search::new` accepts it from this task on.

`stats()` reports, for each field the `Pred` scores, its rows, total length and df of each scored term. `with_stats` fails at search time when a scored field or term is missing.

- [ ] **Step 1:** Tests:
  - `fields::leaf_per_field`: Task 7's two-field rows; for 100 random queries on each field, `top_k(10)` and count equal the oracle's, and pruned equals exhaustive bit for bit.
  - `fields::prefix_compatible_parts` (Review Focus 4): one-field and two-field parts mixed under `in_schema`; statistics and answers equal the oracle's, which reads the missing field as NULL. A search and a merge whose parts are all older than the schema work, through the whole public call sequence (Task 10 adds a filter on a column no part holds, which reads NULL); a part with a newer path count or another base is refused at construction.
  - `stats::two_field_split_parts`: tests/stats.rs's two-phase check, for a leaf on each field of a two-field index, bit for bit against one index of every row.
  - `fields::per_field_params`: title k1 = 2.0, b = 0.3, and body at the defaults; scores equal the oracle's.
  - `fields::bound_scale_per_field`: a field whose average length grows tenfold under `with_stats` still prunes exactly.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Run `golden::*`. Commit.

### Task 9: Columns in format 7 (`src/column.rs`), `add_row` values, and the `Pred` plan

**Files:** Create: `src/column.rs`. Modify: `src/seg.rs`, `src/pred.rs`, `src/lib.rs`, `src/scan.rs`

**Column storage:** one section set per column, under encoding tag `PLAIN = 1`:
- Values in row order: i64 for `Int`, `Date`, `Timestamp` and `TimestampTz`. Floats as f64 bits, NaNs canonicalized, `-0.0` kept. Numerics as `i128` digits plus a specials byte array (finite, NaN, +Inf, −Inf), or `Unsupported` at build if a value's digits exceed i128. Bools as a bit per row, UUIDs as 16 bytes. Keywords as u32 codes into a sorted dictionary section (offsets and bytes). Ranges as lower and upper in the scalar encoding plus a flags byte.
- A row NULL mask, present only when some row is NULL.
- Multi-valued columns: u32 offsets per row into the value arrays, and an element NULL mask over the value arrays, present only when some element is NULL. An empty array is a non-NULL row with no elements.
- A block summary per 64 rows: min and max of the non-NULL values in Postgres order (NaN greatest; for ranges, of the lower bound), a count of NULL rows (u8), and flags: has-NaN (floats), has an empty array, has a NULL element (multi).

`add_row` checks each `Value` against its `ColumnSpec`: the kind, the scale for numerics (the host rescales), and `Multi` only on a multi column. A mismatch is `InvalidInput`.

**Pred plan (`src/pred.rs`):** `PredPlan` compiles a `Pred` into
- `terms: Vec<(u16 /*field*/, &str)>`, distinct by `(field, term)`; their order is the leaves' in tree order and each leaf's `Plan` order inside it;
- leaves, each with its field, a leaf `Node` over the plan's term indices, a scoring list `[(term index, weight)]`, and a `Weighting`. A term shared by two leaves is looked up once and appears in both scoring lists;
- a node tree: `Leaf(i)`, `Filter(i)`, `And`, `Or`, `Not` and `DisMax` as children, and `True`.

Before choosing a path, `PredPlan` simplifies the tree: `True` children of `And` are dropped (an empty `And` is `True`); an `Or` or `DisMax` with a `True` child is `True` when it holds no leaf, and otherwise keeps it (a row can be TRUE through it, so `needs_term` is false); a single-child `And`/`Or` becomes its child (never `DisMax`, whose child scores in its own accumulator, so collapsing it would change scores under cancellation). `Or[Leaf, True]` stays on the general path with `needs_term` false and visits every block; it answers correctly, though 0b plans that shape as a matcher scan. `Cursor::leaves` still numbers the leaves of the tree the host gave. After it, a `Pred::Leaf { weight: Bm25 }` alone, on any field (Task 8), with every weight foldable (Task 11), is planned as today's `Plan` and runs today's `Shape` paths. That is the fast path; `Search::new(parts, query)` always takes it, and so does `And[Leaf, True]`, the shape a query with a heap qual arrives in. Test `pred::residual_true_fast_path`: `And[Leaf, True]` and `Or[Leaf]` take the fast path (a plan-kind assertion under `cfg(test)`) and answer bit-identically to the bare leaf.

**Three-valued block evaluation (`src/scan.rs`):** `struct Tri { t: u64, u: u64 }`, and `fn eval(&mut self, b: u32, node) -> Tri`:
- `And`: `t = t1 & t2`, `u = (t1|u1) & (t2|u2) & !t`.
- `Or`: `t = t1|t2`, `u = (u1|u2) & !t`.
- `Not`: `t = valid & !(t1|u1)`, `u = u1`.
- `DisMax`: as `Or`. `True`: `t = valid`.
- `Leaf`: `u = field nulls(b) & valid`, `t = node.eval(masks, positional) & !u`.
- `Filter`: `filter_block(b, filter)`.
- `valid` is the block's existing rows. The result is `t & !excluded(b)`.

**The two wave-2 extension points live in `scan.rs`:**
- `fn filter_block(&self, b: u32, f: &Filter) -> Tri` (piece 7's): Task 10's summary shortcuts, else a per-row evaluation through `value::pg_cmp`.
- `fn positional(&self, b: u32, rows: u64, node: &PosNode) -> u64` (piece 1+2's): today `adjacent`, for `PosNode::Phrase(Vec<usize>)`.

**Candidate blocks:** the rule is over **all plan terms, whatever their weight** (scored, weight 0, or unscored pattern expansions). If every TRUE row of the `Pred` holds some plan term, the scan visits only blocks where some plan term occurs, as today. `PredPlan::needs_term` decides it recursively, asking each leaf through `Node::needs_term(&self) -> bool` (in `src/lib.rs`, next to `Node::new` and `Node::eval`, so wave 2's new query nodes add their arm there without touching `src/pred.rs`; true when every TRUE row holds some plan term, false for `Query::All`): a `Leaf` → its node's answer; `Not`, `Filter`, `True` → false; `And` → true if any child is; `Or` and `DisMax` → true only if every child is. So `And[Not x, Not y]` and `And[Not x, Filter]` visit every block. Otherwise it visits every block. A visited block whose summed bound is 0 is still scored until the threshold is above 0 (Task 11).

**Unscored plan terms:** a plan term may carry weight 0 (`Query::Boost(q, 0.0)`, and wave 2's pattern, range and `MATCHES` expansions, which TIN never scores). Such a term is located for matching, but the scan reads no frequencies for it and adds no bound.

This task wires `count`, `for_each` and `Sink::Blocks` (unscored) for any `Pred`, and records each leaf's `Truth` per returned row when `Cursor::leaves` can differ from `[True]` (several leaves, or a leaf under `OR`/`NOT`/`DisMax`). The per-hit cost is one byte pair per leaf, and only on the general path. Scoring comes in Task 11. `Search::new`/`in_schema` validate: leaf fields and filter columns exist in the schema (`in_schema`'s, else the parts'); a filter's value kind matches its column's kind (`Null` is allowed and is UNKNOWN); `Weighting::Constant` is finite; `Query::check` passes for each leaf. The `count` fast paths (the one-term df shortcut and the `Shape::Any` window popcount) stay for one-leaf searches.

- [ ] **Step 1:** Tests:
  - `pred::not_leaf_null_vs_empty` (Review Focus 1), for `count` and `for_each` here; Task 11 adds the cursor and Task 13 the aggregate to the same test.
  - `pred::random_counts`: 300 `oracle::random_pred` seeds over 4,000 random rows (2 fields, 6 scalar columns of different kinds, NULLs) split into 3 parts with exclusions; filters limited to `Cmp` and `IsNull` here (Task 10 widens it to every filter). `count(AllVisible)` and the `for_each` id sets equal the oracle's.
  - `columns::column_only_index`: a schema with no text field and three columns builds (rows in the order added, `order_field: None`), reopens, merges, and answers filter-only `count` and `for_each` like the oracle (cursor and aggregate on it: Tasks 11 and 13).
  - `pred::true_and_filter_only`: `Pred::True` counts every unexcluded row, and filter-only `Pred`s count right.
  - `columns::round_trip`: every kind and its multi form, written, reopened and verified.
  - `columns::impure_merges`: a part built with `mark_impure(2)` reports `impure: [2]`, and a merge of it with a pure part reports `[2]`.
  - `columns::merge_equals_rebuild`: merging three parts with exclusions gives the same column values and summaries as building the live rows at once.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Run `golden::*`. Commit.

### Task 10: Column filter semantics

**Files:** Modify: `src/scan.rs` (`filter_block`), `src/column.rs`

Each filter follows the frozen table:
- `Cmp` uses `pg_cmp`, and a NULL row is UNKNOWN (except as stated for empty `In` below).
- `In` is an OR of `Eq`.
- `Prefix` (keywords) is a dictionary code range.
- Keyword `Eq` and `In` are code lookups.
- `IsNull` is never UNKNOWN.
- `RangeOp` uses `range_op`.
- A `Null` constant is handled before any shortcut. On a scalar column, `Cmp` with `Null` is UNKNOWN for every valid row. On a multi-valued column, `Null = ANY(arr)` is FALSE for an empty array and UNKNOWN otherwise. `In` with a `Null` among its values is TRUE where another value matches, FALSE on an empty array, else UNKNOWN.
- A `Null` `RangeOp` constant is UNKNOWN on every row (`&&`, `@>`, `<@` are strict), so `NOT` admits nothing. `Prefix` on a multi-valued column follows `= ANY` like `Cmp`.
- The `Null`-constant rule above comes first; what follows is for non-`Null` constants (an `In` mixing `Null` and other values: TRUE where another value matches by the rules below, else FALSE on an empty array, else UNKNOWN).
- On a multi-valued column, `Cmp` and `In` follow `= ANY` with the element on the left (`element op value`; 0b flips `7 < ANY(arr)` to `Gt`): TRUE if some element is TRUE; else UNKNOWN if some element is NULL; else FALSE (an empty array is FALSE). `RangeOp Overlaps` follows Postgres's `&&` (`arrayoverlap`), which skips NULL elements: TRUE if some element matches, else FALSE; UNKNOWN only for a NULL row. `Contains`/`ContainedBy` on arrays are piece 7's (`Unsupported`).
- `In { values: [] }` is FALSE on every row, NULL rows included (`NULL = ANY('{}')`).

Summary shortcuts give a whole block's `Tri` only when they prove it, and only for non-`Null` constants:
- The block's min and max prove every non-NULL value FALSE, and no element is NULL: `t = 0`, `u` = the NULL rows (from the row NULL mask; `IsNull` instead gives `t` = the NULL rows, `u = 0`).
- Every value satisfies it, there are no NULL rows, no NULL elements and no empty arrays: `t` = every valid row, `u = 0`.
- Otherwise row by row. Range columns always go row by row (their summary is the lower bound only, which proves no range operator).

- [ ] **Step 1:** Test `filter::edges` (Review Focus 5): every `CmpOp` on every kind against the edge values, and against NULLs; `In` with duplicates; `Prefix` with `""` and with `0xff 0xff`; ranges `Overlaps`/`Contains`/`ContainedBy` with empty and infinite bounds; filters nested under `NOT`. Everything equals the oracle. Also test `filter::summary_exact`: blocks built all-equal, all-NULL, all-NaN, NULLs mixed with failing values, `[7]` beside `{}` and `[NULL]` arrays, each under the filter and under `NOT`, must give the same `Tri` through the shortcut as row by row, and the oracle's answers (`NOT (7 = ANY('{NULL}'))` UNKNOWN, `NOT (7 = ANY('{}'))` TRUE). Under `NOT`: `x = NULL` on a block of `x = 7` rows stays UNKNOWN (no row admitted); `NULL = ANY('{}')` is FALSE, so `NOT` admits that row; `x IN (NULL)` behaves as `x = NULL`; `In(labels, [Null, 1])` on a row `labels = '{2}'` is UNKNOWN, so `NOT` drops it; `labels && '{1}'` with `labels = '{NULL}'` is FALSE, so `NOT` admits the row; `x IN ()` under `NOT` admits NULL rows.
  - `pred::random_counts` now draws every filter kind, multi-valued columns included.
  - `fields::prefix_compatible_parts` widened: under `in_schema`, a filter on a column no part holds reads NULL (`IS NULL` TRUE everywhere, `x = 1` UNKNOWN, so `NOT` admits nothing).
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Commit.

### Task 11: Scoring `Pred`: leaves, weights, constant score, dis-max, non-positive searches

**Files:** Modify: `src/query.rs` (`Query::Boost(Box<Query>, f32)`, plus its arms in `check`, `matches`, `positive_terms`, `expand`, the oracle and highlight), `src/pred.rs`, `src/scan.rs`, `src/lib.rs`

**Rules (spec "Statistics and scoring"):**
- A term's weight in a leaf is the product of the `Boost` factors on the path to its first positive occurrence, in depth-first order. Each distinct positive term of a leaf scores once. Weights and constants must be finite. The `Pred`'s score range, composed by the bound rules below in f64 (an upper bound with `max(0, ·)` contributions and a lower bound with `min(0, ·)` ones, dis-max taking the max of upper and the min of lower), must lie within ±`f32::MAX`: `InvalidInput` (`weight-out-of-range`) otherwise, checked after nested boosts multiply. So `DisMax[Constant(2e38), Constant(2e38)]` is accepted and `Or[Constant(2e38), Constant(2e38)]` is not.
- `Query::All` (new, `#[non_exhaustive]` allows it): matches every row whose field is non-NULL, whatever its text (empty included); the query has no scoring terms. It is how a constant-scored leaf with no terms is written (ParadeDB's `pdb.const` over everything). TINQL's `*` is not this (it needs at least one term); piece 1+2 adds its own node for it. `Query::check` refuses `All` anywhere but the root of a leaf's query (optionally under `Boost`), so it is never inside a tree; `* AND NOT x` is written `And[Leaf{All}, Not(Leaf{x})]` at the `Pred` level. `Node::needs_term` is false for `All` and `Boost(All, w)` alike. A leaf with no positive plan term (an `All` leaf, under `Bm25` or `Constant`) never takes the fast path, so today's `prepare` rejection doesn't apply to it: it runs on the general path, whose leaf mask is the valid rows minus the field's NULL rows, scoring 0 under `Bm25`. Tests: `scoring::all_only_at_root` (`Or[a, All]` and `And[All, Not(x)]` refused; `Leaf{All, Constant(1)}`, `Leaf{Boost(All, 2), Constant(1)}` and `Leaf{All, Bm25}` each return every non-NULL row, blocks without any term included, scoring 1, 1 and 0).
- A row's score, for a row the whole `Pred` holds TRUE, is computed by `fn score_node(&self, b, r, node, acc: &mut f64)`, which adds contributions depth-first into **one** f64 accumulator (the spec's single sum; `Or[C(1e30), Or[C(−1e30), C(1)]]` gives 1):
  - `Leaf`: if the leaf is TRUE for the row, each term present adds `w · s` (s its f32 BM25 part, as today; the product in f64), or the leaf adds `c` if constant; otherwise nothing.
  - `And`, `Or`, `Not`: their children, in order, add into the same accumulator. This is the spec's "sum over the leaves the row satisfies", literally: a satisfied leaf counts wherever it sits, under a FALSE branch or a `NOT` too (TIN sums the predicates that matched). So `Or[Not(Leaf a), Leaf b]` on a row holding both scores a + b, and `Or[And(Leaf a scoring 5, false filter), Leaf b scoring 1]` scores 6.
  - `DisMax`: each child holding at least one satisfied leaf is scored into its own fresh accumulator, and the largest is added; a child with none is not a candidate. So `DisMax[Constant(−2) on a, Constant(−3) on b]` scores −2 on a row matching only `a`, and `DisMax[And(Leaf a scoring 5, false filter), Leaf b scoring 1]` scores 5.
  - `Filter`, `True`: nothing.
  - The total is rounded once to f32.
- Bounds, all in score space, follow the spec's composition: a leaf's is Σ `max(0, w)·bound(term)` over its terms (a constant leaf: `max(c, 0)`); `And`, `Or` and `Not` sum their children's (a leaf under `NOT` can contribute, so its bound counts); `DisMax` takes their max; `Filter` and `True` are 0. A term in two leaves counts in each.
  - General path: per window, one `f64` bound array per leaf (each term's block bound added in f64, as today's scan adds bounds), then composed up the tree per block. Rows: per-leaf row bounds composed the same way. No u8 or u16 quantization, so nothing saturates; comparisons keep today's `(1 + 1e-5)` margin against the threshold.
  - Fast path (one leaf, every weight positive): a weight folds into `QTerm.idf` only when `idf · w ≥ 2^-60` (so every score stays a normal f32 for any row length) and `idf · w · (k1 + 1) · 2^32` is finite in f32, so `idf · tf · k1p1` can't overflow for any tf; then today's accumulators and `Lanes` run unchanged. Otherwise the leaf runs on the general path, whose per-term products are f64.
- Pruning and zero: the threshold is the k-th tuple's score once the heap holds k rows. A block is skipped only when its bound × (1 + 1e-5) is below a **positive** threshold; rows are filtered by bound only against a positive threshold. With the heap not full or the threshold ≤ 0, every candidate block is visited and every TRUE row is scored. The seed pass (best blocks first) marks the blocks it has scored in a bitset rather than zeroing their accumulators, so a later pass never scores a block twice.
- Pruning is off entirely (`prune = false`) when the `Pred`'s best possible score is ≤ 0. The result order is still the search's order.
- Ranked general path: `ranked()` with `locate` replaced by `eval` → T mask, then the bound filter above, then `score_node`. When the root is `And` of one `Bm25` leaf with foldable positive weights whose shape is `All`, plus filters, and the search is score-ordered top-k, `Shape::All`'s lead-term walk runs and filters are evaluated only in blocks whose bound passes (counts and column-first scans evaluate them in every candidate block); under a root `AND`, this is the tree's own T mask.
- Leaf scores use each field's `Stats` and `FieldScan` (Task 8).

- [ ] **Step 1:** Tests:
  - `scoring::random_pruned_equals_exhaustive`: 400 random `Pred`s (with `Boost` ∈ {0.5, 2, −1, 0, 1e30}, constants including negative and 0, dis-max with negative children, terms shared across leaves, filters), `top_k` k ∈ {1, 10, 100}. Pruned equals `oracle::top_k_exhaustive` bit for bit, and `check_ranking` against `oracle::search` passes.
  - `scoring::shared_term_two_leaves`: `Or[Leaf a, Leaf a]` scores `2 × bm25(a)` and the pruned top-10 equals the exhaustive one.
  - `scoring::weight_overflow`: `Boost(Boost(q, 1e30), 1e30)` and `Constant(f32::INFINITY)` are refused; `Boost(q, 1e38)` on a term with idf 4.2 is refused because its best score overflows f32; `Boost(q, 1e37)` with N = 100, df = 1, default k1/b, one row of length 100 holding the term 100 times and 99 rows of length 1, scores ≈ 6.36e37, finite (no intermediate overflow); `DisMax[Constant(2e38), Constant(2e38)]` scores 2e38.
  - `scoring::leaf_anywhere`: `Or[Not(Leaf a), Leaf b]` on a row holding a and b scores a + b; `Or[And(Leaf a, false filter), Leaf b]` scores a + b; `DisMax[And(Leaf a, false filter), Leaf b]` scores max(a, b); all pruned equal exhaustive.
  - `scoring::single_accumulator`: `Or[C(1e30), Or[C(−1e30), C(1)]]` and the same under nested `And` score 1, as the oracle (which accumulates the same way) does; `Or[C(1e30), DisMax[Or[C(−1e30), C(1)]]]` scores 0 (the dis-max child sums apart).
  - `pred::leaf_truths` (moved here from Task 9, since it reads the cursor): for `Or[Leaf a, Not(Leaf b), Filter]`, `Cursor::leaves` on every row equals the oracle's three-valued leaf results.
  - `scoring::zero_threshold_many_blocks`: 5,000 rows; positive terms only in excluded rows and in the first block; `Or[Leaf, Filter]` with k = 50. Every filter-admitted row appears with score 0, lower ids first, and none twice.
  - `pred::not_leaf_null_vs_empty` widened to the cursor.
  - `scoring::non_positive_enumerates` (Review Focus 2): includes unequal negative scores (`(1, −2)` after `(2, −1)`) and `Leaf { query: All, weight: Constant(0.0) }`.
  - `scoring::or_filter_zero_rows` (Review Focus 3).
  - `scoring::single_leaf_boost_fast_path`: `Boost(q, 2.0)` gives exactly the scores of `q` doubled within 1 ulp, and its instruction count equals the unboosted query's within 2%, measured by `prof` counters on blocks scored.
  - `golden::one_field_answers` is unchanged.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Commit.

### Task 12: Sort keys, cursors and the shared threshold

**Files:** Modify: `src/lib.rs` (`TopK`, `Cursor`, `Search::order`/`cursor`/`bounded`), `src/scan.rs`, `src/pred.rs`

- `SortTuple` order: each key in turn. `Score` is descending under `f32::total_cmp`. A column key compares with `pg_cmp` in its direction, with NULLs placed per `nulls_first`. The id comes last, ascending. `order(keys)` refuses more than 3 keys, a column outside the schema, multi-valued or range columns, and a key that names the same column twice (`InvalidInput`).
- `order` = `[]` or `[Score]` keeps today's `TopK` of `(score, id)` and its pruning code. Score first and then columns use `TopK<SortTuple>`, still pruned by score bounds. Rows whose score equals the threshold are never skipped (today's floor), and the tuple decides among them.
- A column first uses `TopK<SortTuple>` over blocks visited in the order of their **best possible tuple**: the first key's best value in the block (NULL if the block has NULL rows and NULLs sort first in this key's direction, else the min or max of its non-NULL values; a block with only NULLs has NULL), then for each later key its best possible value (a score key: the block's score bound; a column key: that column's best value by the same rule), then id 0. A block is skipped only when that tuple sorts strictly after the k-th tuple; the scan stops at the first such block in visiting order.
- Cursor: each refill computes the best k′ rows that sort **strictly after the last tuple yielded** (search-after; k′ = 10, then doubling). This gives the same stream as today's re-run-and-skip, and it stays right when a shared threshold rises between refills.
- `bounded(k, shared)`: while `shared.get()` is `None` (fewer than k rows accepted), nothing is skipped beyond the cursor's own rules. Once it is `Some`, the cursor's runs also drop, and prune against, rows whose best possible tuple sorts **strictly after** `shared.get()`. The engine never skips a row equal to it. The first run's k′ is `k`. `Cursor::tuple()` returns the last yielded row's tuple.
- A score key over a `Pred` with no leaves is 0 for every row.

- [ ] **Step 1:** Tests:
  - `order::random_orders`: 300 random `(Pred, keys)` over the Task 9 rows. The cursor's whole stream equals `oracle::search` exactly in ids where the first key is a column and later keys don't reach a score; where a score key decides, scores agree within `check_ranking`'s tolerance, and two rows may come in either order only when every key before the score key is exactly equal for them and their oracle scores tie within the tolerance; every column key is otherwise checked exactly. `top_k` pruned equals exhaustive bit for bit.
  - `order::exact_score_tie_column`: rows with bit-identical f32 scores under `[Score, Column]` come in the column's order, checked exactly.
  - `order::search_after_ties`: 1,000 rows with equal score and equal column value; the cursor yields them in id order, without repeats or gaps.
  - `order::bounded_threshold`: a `SharedThreshold` set by the test to the 10th tuple after reading 10. The stream equals the exhaustive cursor's prefix up to and including every row equal to the threshold. A threshold that rises between refills never loses a row it shouldn't.
  - `order::nulls_and_nan`: NULLs first and last, NaN floats, keyword `0xff`; a block `{NULL, 1}` beside a block `{10}` under ascending NULLS LAST keeps the `1`; column-then-score order with a block whose first key ties the k-th tuple but whose score bound is higher.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Run `golden::*`. Commit.

### Task 13: `count` and `aggregate` under visibility

**Files:** Modify: `src/agg.rs`, `src/lib.rs`

- `count` keeps its two-pass protocol for any `Pred`, through the general path's `Sink::Blocks`.
- `aggregate` makes two passes, as `count` does. Pass one calls `all_visible` once per block with T rows. Pass two sends every row of a block it said false to `visible`, in chunks of 64Ki ids, ascending, unless the row lies in a range said true to. Visible rows feed the accumulators. Columns are read only for TRUE, visible rows.
- Groups: `group_by` of length 0 or 1, else `Unsupported` ("piece 7"). Without `group_by` there is always exactly one group, `rows: 0` over no rows; with a key, no rows means no groups. Aggregates and group keys on multi-valued or range columns are `Unsupported` (piece 7 defines them). Keys group with `pg_eq` (NaN with NaN, `-0.0` with `0.0`) and NULLs together. A group's output key is its lowest-id row's value; the sign of a zero may differ from the heap's, and the docs say so.
- `Count(None)` is the group's `rows`; `Count(Some(c))` counts the non-NULL values.
- `Sum`/`Avg` over `Int` and `Numeric` accumulate a `BigSum`: limbs of u32 at the column's scale, plus counts of NaN, +Inf and −Inf. Over `Float`, they use an exact fixed-point accumulator over the whole f64 range (i64 limbs from 2^-1074 to past 2^1024, with 64 bits of headroom, enough for any u64 count of inputs across every segment), rounded once to nearest at the end, so intermediate overflow can't happen (`[1e308, 1e308, -1e308]` gives `1e308`). NaN and ±Inf are counted apart and combined by Postgres's rules at the end.
- `Min`/`Max` use `pg_cmp`.
- `subtract` works for counts and exact sums, and returns `InvalidInput` naming the aggregate for anything else. A keyed group whose `rows` reach 0 is dropped (the unkeyed group stays, `rows: 0`); an aggregate whose `count` reaches 0 gets `sum: None`.
- The bound against Postgres's row-order float sum is the classical one for sequential addition, relative to the inputs, not the result: |engine − heap| ≤ (n − 1) · 2^-53 · Σ|xᵢ| (doubled for `avg`'s division). `[1e16, 1, -1e16]` gives 1 here and 0 in Postgres, within it. Where Postgres's sequential sum overflows (`float8pl` raises "value out of range") the engine returns the finite exact sum; the docs say so. Doc comment on `Sum::Float`; 0b's SQL oracle checks it with Σ|xᵢ| computed in SQL.

- [ ] **Step 1:** Tests:
  - `columns::column_only_index` widened: cursor and aggregate on the column-only index equal the oracle.
  - `pred::not_leaf_null_vs_empty` widened to `aggregate`.
  - `agg::random`: 200 random `(Pred, aggs, group_by ≤ 1)` over the Task 9 rows. Everything equals `oracle::aggregate` exactly (floats: bitwise against an exactly rounded oracle).
  - `agg::edges` (Review Focus 5): `numeric(1,-100)` sums, mixed NaN and ±Inf, `i64::MIN`+`i64::MIN`, `[1e308, 1e308, -1e308]`, `[1e16, 1, -1e16]`, and both empty-input shapes (`group_by = []`: one group, `rows: 0`, `sum: None`; one key: no groups).
  - `agg::visibility`: a host that says false to every other range and answers `visible` from a set. The result equals the oracle over the visible rows, and no id inside a range said true to is passed to `visible`.
  - `agg::subtract`: count and sum subtract to the oracle over the remaining rows, including a keyed group emptied (dropped) and a sum whose count reaches 0 (`None`); min subtract errs.
- [ ] **Step 2:** Run them and see them fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and see them pass. Commit.

### Task 14: Structured errors (`Diagnostic`)

**Files:** Modify: `src/lib.rs`, `src/seg.rs`, `src/exclusion.rs`, `src/query.rs`, `tests/contract.rs`

Every `io::Error` the engine returns gets a `Diagnostic` payload. `Incompatible` becomes `Diagnostic::Incompatible(..)`, and every refusal becomes `Diagnostic::Refused` with a stable id. The ids are:
- `tinql-unsupported-construct`
- `query-too-many-patterns`
- `query-too-many-terms`
- `query-too-deep`
- `filter-type-mismatch`
- `order-too-many-keys`
- `order-unsupported-column`
- `params-mismatch`
- `schema-mismatch`
- `stats-missing-term`
- `phrase-needs-positions`
- `exclusion-foreign`
- `builder-limit`
- `value-out-of-range`
- `weight-out-of-range`

Query errors from `Query::parse_tin` carry the byte span. `pub fn diagnostic(e: &io::Error) -> Option<&Diagnostic>` is the host's accessor.

**This changes what 0b downcasts.** Send 0b the commit before merging it.

- [ ] **Step 1:** Test `errors::every_refusal_has_an_id`: one call for each id above, asserting kind, id and (for queries) span. Update `tests/contract.rs`'s `Incompatible` downcasts.
- [ ] **Step 2:** Run it and see it fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run it and see it pass. Commit.

### Task 15: Engine benchmark and the speed check

**Files:** Modify: `examples/lab.rs`, `src/scan.rs` (counters under `prof`). Create: `examples/bench.rs`, `scripts/engine-gate.py`.

- `lab build` gains `fields=<n>` (splits each line's words round-robin into n fields) and `cols` (adds an `Int` column `i % 1000` and a `Keyword` column of 50 values). `lab` opens files from bytes and runs `Segment::verify`, as the extension opens a segment.
- `examples/bench.rs` is the gate's one instrument. It uses only API both revisions have (`BuildOptions`, `Builder`, `build_file`, `Segment::from_bytes`, `verify`, `Search::new(parts, Query)`, `top_k`, `count`), so the same source builds against the baseline and the candidate. `bench build` builds an index (recording build time and bytes); `bench run` opens it from bytes and verifies it as the extension does, runs an untimed warm-up pass, then records every query's latency for top-10 and count per query kind (OR, AND, phrase).
- `lab bench` (candidate only) adds the new workloads: two-field (query on the order field and on the other), sparse field (90% NULL) and `Leaf AND Int < 100` filtered top-k, with the `prof` counters for blocks scored and skipped. Their figures are reported beside the gate, not paired with a baseline.
- `scripts/engine-gate.py <baseline-rev> <corpus> <queries>` applies the spec's speed gate to the engine: it makes a worktree of the baseline revision, copies the candidate's `examples/bench.rs` into it, builds `bench` in release for both, builds each index with its own binary, then runs the two `bench run` binaries alternately, at least 5 pairs, discarding a run when `memory_pressure` isn't normal or swap grew. Per workload it reports the paired qps ratio's mean, its 95% bootstrap interval and the p99 ratio, and adds pairs up to 10 while an interval straddles 0.95–0.98. Pass: mean ≥ 0.98 with the interval above 0.95, p99 within 110%, size ≤ 102% and build time ≤ 105% for the one-field, positions-off configuration. Instruction counts (`/usr/bin/time -l`) are reported beside, as a diagnostic.
- Run it on a 1M-row Wikipedia prefix (`open-search-bench/lab/export.py` output) for the baseline (`main` at `741d794`) and this branch, only when the dispatcher grants the machine's benchmark slot with no other code-running session active. The container gate is 0b's harness; this is the engine benchmark the spec asks every piece to run.
- [ ] **Step 1:** Implement `bench`, the `lab` workloads and the counters; check `engine-gate.py` with the baseline revision against itself (expect a pass, ratio ≈ 1).
- [ ] **Step 2:** Run the gate. If a one-field workload fails or is inconclusive, stop and report with a profile (`samply`) rather than merge.
- [ ] **Step 3:** Commit the numbers in `docs/superpowers/plans/2026-12-03-foundation-engine-results.md`.

---

## Scope check against the 0a row

| 0a scope item | Task |
|---|---|
| Format 7 (all sections, plain encodings) | 6, 7, 9 |
| Schema fingerprint | 6 (stored), 8 (checked) |
| Per-field statistics and bound scale; one-field fast path | 8; 9 and 11 keep the fast path |
| Position skipping | 6 |
| `Pred` with three-valued leaves and filters, field null masks | 7, 9, 10 |
| `SortKey` cursors with column pruning; exhaustive and bounded cursors with a shared threshold | 12 |
| Weights, constant score and dis-max execution with the frozen bound rules; unpruned enumeration for non-positive searches | 11 |
| `CollectionStats` | cherry-pick, then 1, then 8 |
| `Visibility::visible` | 1 (default), 13 (used) |
| `aggregate` with Count/Sum/Min/Max/Avg, big-integer sums, zero or one group key | 13 |
| Per-field k1/b and search analyzer | 6 (stored), 8 (k1/b used); the search analyzer is stored for the host, since queries are analyzed host-side |
| Oracle | 5 |
| Engine benchmark | 15 |
| Analyzer position increment, `field_tokens`, `literal` | 4 |
| Wave-2 extension points `filter_block` and `positional` | 9 |
| Structured errors (contract v2) | 14 |
| Current schema for searches and merges; jsonb type purity; per-leaf results for the host's recheck | 1 (types), 8 (schema), 9 (purity flags, leaf results) |

**Merge of fields and columns** (needed by 0b's merges): it is part of Task 7 for fields and Task 9 for columns. Each extends `merged()` in `src/lib.rs` to concatenate the per-field and per-column sections in merged row order. Tests `fields::merge_equals_rebuild` (Task 7) and `columns::merge_equals_rebuild` (Task 9): merging three parts with exclusions gives the same answers and the same column values as building the live rows at once.

## Declined review points

- **Codex r1 #5 (non-positive searches must be output in id order).** Declined. The spec's "enumerates every match in id order with exact scores" (lines 328–331) describes how the scan runs when pruning is off; the result order stays the contract's "Score order is today's (score descending, id ascending)" (line 442), which holds for every search. Returning `(2, −1)` before `(1, −2)` is that order. The plan's wording now says so, and `scoring::non_positive_enumerates` pins it.
- **Grok r1 minor 3 (rows whose every text field is NULL).** Partly declined: which rows enter the index is the host's rule (0b), as it is today; the engine stores every row it is given. Task 7 says so.

## Revision history

- r8 (after Grok r4 NOT ALIGNED, 2 points; Codex was at its usage limit, so the Claude stand-in's round 4 was the other reviewer, folded as r7): `not_leaf_null_vs_empty` split across Tasks 9, 11 and 13; a `Null` `RangeOp` constant is UNKNOWN on every row; `Prefix` on arrays follows `= ANY`; an exact-score-tie column test; the single-child `DisMax` accumulator case. Round 4 was the last pre-execution round (converging: Codex 17→7, stand-in 4→1, Grok 8→4→3→2); Codex gets a confirmation round after its reset, folded in as rulings.

- r7 (after the Claude stand-in's round 4: NOT ALIGNED, 1 point; its round-3 points all confirmed fixed): single-child `DisMax` is never collapsed; fold floor `idf · w ≥ 2^-60`; Task 4's commit goes to 0b; `Or[Leaf, True]` stated.

- r6 (after Grok r3 NOT ALIGNED, 3 points): `All` leaves (bare, under `Boost`, under `Bm25`) run on the general path and enumerate every non-NULL row; the `Null`-constant rule explicitly precedes the multi-valued rules; the ordering test lets rows swap only when every earlier key is equal; the `Shape::All` filter skip only for score-ordered top-k; the fast path keeps today's scan fields; a merge test for `impure`. Also, from the wave-2 spec writer: `Matcher::matches_value`, `Node::needs_term`, `literal()` without `maxtoken` plus `max_token()`.
- r5 (after round 3's second reviewer, a fresh-context Claude agent standing in for Codex, which was at its usage limit: NOT ALIGNED, 4 points): `Query::All` only at a leaf query's root; multi-valued `&&` as Postgres's `arrayoverlap` (NULL elements skipped); `PredPlan` simplifies residual `True` so `And[Leaf, True]` keeps the fast path; score-ordered tests compare within tolerance. Minor: f64 general-path bounds and a normal-f32 fold condition; `Shape::All` shortcut only for foldable BM25 leaves; empty `In`; `subtract` drops emptied groups; element-on-the-left for multi `Cmp`; one fast-path field rule. Codex gets one confirmation round after its reset (2026-12-04 00:43); its blocking findings fold in during execution.
- r4 (after Grok r2 NOT ALIGNED, 4 points): `needs_term` defined recursively, so `And[Not x, Not y]` visits every block; scores sum every satisfied leaf wherever it sits (`NOT` included) and dis-max picks among children holding a satisfied leaf; packed position width covers repeated equal positions; the missing-column filter test moved to Task 10; scope table, error id list, test conditions, range summaries and `SharedThreshold` `None` stated. Also, from the wave-2 spec writer: candidate blocks over all plan terms, and unscored (weight 0) plan terms.
- r3 (after Codex r2 NOT ALIGNED, 7 points): weights with f64 per-term products off the fast path and a fold condition that rules out intermediate overflow; the score-range check composed by the bound rules (dis-max included); one depth-first f64 accumulator with dis-max children scored apart; `Null` constants handled before shortcuts, shortcuts only when they prove FALSE; `Search::in_schema` / `Merge::in_schema` so schema validation happens at construction; column-only indexes (`order_field: Option<u16>`, rows as added); tasks 4 and 5 swapped (`field_tokens` before the oracle) and the leaf-truth cursor test moved to Task 11; the gate's one instrument (`examples/bench.rs`) built against both revisions; float accumulator headroom for any u64 count; `Query::All` wording.
- r2 (after Codex r1 NOT ALIGNED, 17 points; Grok r1 NOT ALIGNED, 8 points): zero-threshold pruning (positive thresholds only, processed-block bitset); score-space bounds composed per leaf and node, no quantization on the general path; dis-max over TRUE children; weight overflow checks; `Query::All` for termless constant leaves; exact filter summaries (NULL rows stay UNKNOWN, empty arrays, element NULL mask); `Schema` with `with_schema` for searches and merges; type-purity flags; `Cursor::leaves`; position width from extents and the shared `field_tokens`; overflow-free exact float sums and a justified bound; decimal order for negatives and zero; column-order best tuples with NULLs and later keys; empty `GROUP BY` shapes; multi-valued aggregates refused; order field resolved once; engine gate with paired runs; task order fixes; real `SortTuple` bytes.
