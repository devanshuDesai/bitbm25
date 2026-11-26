# The engine contract: bitbm25's host API

Date: 2026-11-25. Status: design, for review. Applies to the engine crate (`bitbm25`), whichever
branch carries the engine; today that is `claude/fts-framework-e3d4ec`. The Postgres extension spec
(`2026-11-20-postgres-extension-design.md`) is rewritten to use only this API.

## Why

The engine is meant to be hosted: by the Postgres extension now, by other hosts later. The engine
will keep changing how it stores and finds rows (row order, posting forms, bounds, SIMD paths). A
host must not need rewriting when it does.

That already failed once. Between `main` and the framework branch the public signatures barely
changed, but one meaning did: in `SegView = (&Index, &[u64])`, bit `r` is the segment's row `r`,
and row `r` stopped being the r-th row added once segments were sorted by length. The extension spec
had built on row numbers (ctid-ordered segments, per-block masks matched to heap pages, bitsets by
row), so the engine change broke it although "the API" held.

There is one engine at a time. This is not a plug-in system; it is a fixed API whose behaviour is
written down and tested, so that what the engine does behind it is free to change.

## Goals

1. **A fixed public API in host terms.** Hosts name rows by their own ids, store the engine's bytes
   without reading them, and supply visibility; nothing in the API depends on how rows are laid out.
2. **Behaviour written down,** down to scoring, statistics, ties, errors and versions, so two
   implementations of the API can be told apart only by speed and size.
3. **A conformance suite** that checks that behaviour through the public API only, run on every
   engine change. A layout experiment that passes it cannot break a host.
4. **Explicit breaks.** Changes that alter results or stored bytes (scoring, analysis, formats) are
   versioned, so a host can say "REINDEX needed" instead of returning wrong rows.
5. **Rust's own mechanisms** wherever they fit: `Iterator`, `ControlFlow`, `io::Write`,
   `io::Error` kinds, `FromStr`/`Display`, `Arc`, `Default`, `#[non_exhaustive]`, cargo features
   and integration tests. Nothing home-made where std already has the shape.

## Non-goals

- Several engines in one build, a trait for engines, or a C interface.
- Promises about speed or size. The benchmarks judge those.
- Reading old formats forever. An engine may drop a format version; the contract only makes that
  visible.
- Hosts other than Postgres this round. `Collection` and the Python module move onto the API
  because they live in the crate, not as new hosts.

## Anti-goals

- **An API shaped like Postgres.** No ctids, heap pages, WAL or snapshots in the engine. Postgres
  needs are met with general mechanisms (ids, a visibility trait, writers, a cancel check).
- **An API shaped like today's engine.** No row numbers, blocks, row orders or posting forms in it.
- **A contract without teeth.** If a property matters to a host and the suite doesn't test it, it
  isn't in the contract.

## Approaches considered

1. **A fixed API plus a conformance suite (chosen).** The crate's public surface is the contract;
   everything else is `pub(crate)`. The suite in `tests/` sees only what a host sees.
2. **An engine trait** with the extension generic over it. Rejected: there is one engine at a
   time, and a trait with one implementation adds a layer without adding a check the suite doesn't
   already make.
3. **A C interface** with the engine as a separately loaded library. Rejected: it only pays off
   for engines swapped at load time or written in other languages, and costs hand-written bindings.
4. **Keep today's API and document it.** Rejected: the leak is in the API itself (`SegView`'s row
   bits, `Index::id(row)`, `row_of`), so documenting it would make row numbers part of the contract.

## Division of work

| The engine owns | The host owns |
|---|---|
| Segment and exclusion byte layouts, row order, posting forms, bounds | Where bytes live, durability, WAL, replication |
| How a search runs, and when it asks for visibility | Which segments and exclusions a search reads (its snapshot of the index) |
| Which segments to merge, and how much memory a merge needs | When to merge, under which locks, within which memory budget |
| Checksums inside its bytes, `verify` | Calling `verify` once per copy it makes |
| Text analysis, query semantics, BM25 scoring | Keeping row text, for rechecks and highlights |
| | Visibility of rows, cancellation, errors as its users see them |

## The API

Signatures are the contract's shape; names may still change in review. Every public struct of
options or results is `#[non_exhaustive]`, so fields can be added without breaking hosts.

### Text model

```rust
pub struct Analyzer;                      // impl FromStr + Display: the text form round-trips
pub const ANALYSIS_VERSION: u32;          // bumped whenever any analyzer's output changes

#[non_exhaustive]
pub enum Query { Term(String), Phrase(Vec<String>), And(Vec<Query>), Or(Vec<Query>), Not(Box<Query>),
                 Prefix(String), Wildcard(String), Fuzzy { .. }, Regex(String) }
impl Query {
    pub fn parse(a: &Analyzer, text: &str) -> io::Result<Query>;      // the engine's grammar
    pub fn parse_tin(a: &Analyzer, text: &str) -> io::Result<Query>;  // the TIN subset (below)
    pub fn check(&self) -> io::Result<()>;
    pub fn matcher(&self) -> io::Result<Matcher>;                     // patterns compiled once
}
impl Matcher { pub fn matches(&self, a: &Analyzer, text: &str) -> bool; }
pub fn highlight(a: &Analyzer, q: &Query, text: &str) -> Vec<Range<usize>>;
pub fn snippet(a: &Analyzer, q: &Query, text: &str, max_bytes: usize, before: &str, after: &str) -> String;
```

- The analyzer, its text form and its switches are as in the extension spec's options (tokenizer,
  case and accent folding, stemmer and stopwords, emoji, long-token splitting), with TIN's defaults.
  The analyzer is part of the contract because every implementation must produce the same terms.
- **TIN's default analysis is defined by Lead's output**, PlanetScale's open-source TIN-compatible
  extension (AGPL; run, never copied). A script runs Lead in Docker over a fixture corpus and records
  each text's terms and lengths; the fixtures are committed and the suite asserts them. That corpus
  covers emoji, long tokens (where they split, and how the pieces count towards length), CJK,
  apostrophes, numbers, hyphens and accents, for both tokenizers. Where Lead and the fixtures
  disagree after `ANALYSIS_VERSION` 1, the fixtures win until a deliberate version bump.
- `parse_tin` reads the TIN subset in the extension spec's query table and refuses everything else
  with a message naming the construct. It lives here, not in the extension, so every host speaks it.
  `parse` keeps the engine's own grammar.
- `Matcher` is the recheck for one row, from its text alone, with no index. It agrees with search
  on every row (the suite checks this). Patterns are matched against the row's own terms.

### Scoring and statistics

These hold for every search, and the oracle (cargo feature `oracle`) implements them in f64:

- A **part** is a segment plus an optional exclusion. A search reads a list of parts.
- **Statistics** count every row of every part, excluded rows included: N rows, each term's df, and
  the average length. A row's length is the number of terms the analyzer emits for it (stopwords it
  drops don't count). Merges drop excluded rows, so statistics change when a merge lands.
- **Score** of a row: the sum, over the distinct positive terms of the query that the row contains,
  of `idf · tf·(k1+1) / (tf + k1·(1 − b + b·len/avglen))` with `idf = ln(1 + (N − df + 0.5)/(df + 0.5))`.
  Positive terms are those not under a `Not`. A phrase scores as its words. A pattern contributes
  every term it matches that the row contains; a term matched twice counts once.
- **Phrases** match words at consecutive positions; positions count emitted terms only.
- **Order:** score descending, then id ascending. Scores are f32.
- **Exactness:** each score is within 1e-5 (relative, floor 1.0) of the oracle's; pruned results
  equal unpruned ones bit for bit; ranking equals the oracle's with scores within tolerance treated
  as ties.
- **Ids:** any u64, in any order. Within one segment an id appears once. Across the parts of one
  search an id may appear in several (ids reused after a delete), but is unexcluded in at most one;
  if it is unexcluded in two, results are unspecified but safe (no panic, no UB).

### Segments and building

```rust
#[derive(Clone)] pub struct Segment;      // cheap to clone (Arc inside); Send + Sync + 'static
impl Segment {
    pub fn from_bytes(bytes: Arc<dyn AsRef<[u8]> + Send + Sync>) -> io::Result<Segment>; // 8-aligned; O(1)
    pub fn open(path: impl AsRef<Path>) -> io::Result<Segment>;  // maps the file
    pub fn verify(&self) -> io::Result<()>;                        // reads every byte
    pub fn info(&self) -> SegmentInfo;    // rows, format version, k1/b, has positions, bytes
}

#[derive(Default)] #[non_exhaustive]
pub struct BuildOptions { pub params: Params, pub analyzer: Analyzer, pub positions: bool,
                          pub threads: usize, pub tuning: String }
impl Builder {
    pub fn new(o: BuildOptions) -> io::Result<Builder>;
    pub fn add(&mut self, id: u64, text: &str) -> io::Result<()>;
    pub fn memory_bytes(&self) -> usize;  // what it holds now; a host cuts segments by it
    pub fn rows(&self) -> usize;
    pub fn interrupt(self, f: impl Fn() -> bool + Send + 'static) -> Builder;
    pub fn finish(self) -> io::Result<Segment>;                       // in memory
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>; // streamed, no seeks
}
```

- Opening checks the header and that the parts fit together, and nothing else. Queries on bytes
  never verified may panic or return wrong results, never cause undefined behaviour; hosts verify
  each copy once.
- `tuning` is engine-specific build knobs as text (`order=length`, say). The engine refuses keys it
  doesn't know. Tuning may change speed and size, never results; the suite runs with each knob. A
  segment records its tuning, and a merge's output keeps its inputs' (the oldest input's, if they
  differ), so a host never has to pass tuning again after a build.
- The engine's defaults are its best settings for its hosts, Postgres first. When a knob proves
  better for Postgres in the benchmark, the default changes; hosts don't hard-code knobs.
- `threads` (default 1) caps the threads the engine may start. It never calls a host closure from
  one of them.

### Exclusions

```rust
pub struct Exclusion;                     // Clone + Send + Sync
impl Segment {
    /// A new exclusion: `base`'s rows plus every other row whose id `dead` returns true for.
    /// Calls `dead` once per row not already excluded, in no particular order (like `Vec::retain`).
    pub fn exclude(&self, base: Option<&Exclusion>, dead: impl FnMut(u64) -> bool) -> io::Result<Exclusion>;
    /// The ids of rows not excluded, in no particular order.
    pub fn live_ids<'a>(&'a self, ex: Option<&'a Exclusion>) -> impl Iterator<Item = u64> + 'a;
    pub fn exclusion_from_bytes(&self, bytes: &[u8]) -> io::Result<Exclusion>;
}
impl Exclusion { pub fn write_to(&self, out: &mut impl Write) -> io::Result<()>; pub fn excluded(&self) -> u64; }
```

Exclusion bytes carry a format version and the checksum of the segment they belong to; loading
them against another segment fails.

### Searching

```rust
#[non_exhaustive] pub struct Part { pub segment: Segment, pub exclusion: Option<Exclusion> }
#[derive(Clone)] pub struct Search;       // owns its parts and query; Send + 'static
impl Search {
    pub fn new(parts: Vec<Part>, q: Query) -> io::Result<Search>; // checks, expands patterns, statistics
    pub fn interrupt(self, f: impl Fn() -> bool + Send + 'static) -> Search;
    pub fn top_k(&self, k: usize) -> io::Result<Vec<(u64, f32)>>;
    pub fn cursor(self) -> Cursor;        // impl Iterator<Item = io::Result<(u64, f32)>>, best first
    pub fn count(&self, vis: &mut impl Visibility) -> io::Result<u64>;
    pub fn for_each(&self, f: impl FnMut(u64) -> ControlFlow<()>) -> io::Result<()>; // no order
}

pub trait Visibility {
    /// True only if every row with an id in `ids` is visible. May say false whenever unsure.
    /// Costs about one host lookup per visibility unit (a heap page, in Postgres) the range spans.
    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool;
    /// How many of `ids` (ascending, distinct) are visible. May be expensive.
    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64>;
}
pub struct AllVisible;                    // impl Visibility: a plain count
```

- `Search` owns everything it reads, so a host can keep a cursor in its own scan state (Postgres's
  executor state is not a Rust stack frame). Cloning segments is cheap, so this costs nothing.
- `count` returns the matching, unexcluded rows that are visible. A matching, unexcluded row whose
  id lies in any range that returned true during this `count` is counted without being passed to
  `count_visible`; every other one is passed to `count_visible` exactly once. So a host can tell
  afterwards, from the ranges it said true to, how each row was counted. Ranges may overlap, and an
  engine whose rows aren't in id order checks each candidate against the true ranges it collected.
  How the engine groups rows into ranges is its own business; a host only answers.
- Ids within one `count_visible` call ascend; across calls they need not.
- `for_each` stops when `f` returns `ControlFlow::Break(())`.
- The `Cursor` returns every match, best first, until the host stops; refills report errors
  (`Interrupted`, say) as items rather than panicking.

### Merging

```rust
pub struct SegmentStats { pub rows: u64, pub excluded: u64, pub bytes: u64 }
pub fn merge_plan(segs: &[SegmentStats], rewrite_excluded_fraction: f64) -> Vec<Vec<usize>>;

impl Merge {
    pub fn new(parts: Vec<Part>) -> io::Result<Merge>;
    pub fn memory_needed(&self) -> usize;
    pub fn memory(self, bytes: usize) -> Merge;
    pub fn scratch(self, dir: &Path) -> Merge;   // the engine's temporary files, if any, go here
    pub fn interrupt(self, f: impl Fn() -> bool + Send + 'static) -> Merge;
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo>;
}
```

- A merge writes one segment holding the parts' unexcluded rows, ids kept. Parts must share k1/b
  and agree on positions.
- `merge_plan` takes segments oldest first and returns disjoint groups to merge (a group of one
  rewrites a segment past `rewrite_excluded_fraction`). It guarantees, under any sequence of
  appended segments with the plan applied after each: O(log rows) segments, and each row rewritten
  O(log rows) times. The suite checks both on adversarial sequences, including steadily shrinking
  segments, which today's policy fails.
- A merge's heap allocations stay within `max(memory, memory_needed())` bytes; mapped inputs and
  scratch files don't count. `memory_needed()` may grow with the parts' rows and with the largest
  term's live postings and positions, never with the total size of the parts; merging a term in
  chunks, if that bound proves too high, is engine work behind the contract. Below
  `memory_needed()` a merge fails with `OutOfMemory` before writing anything. It creates files only in `scratch`, under names of its own,
  and removes them before returning.

### Errors

All calls return `io::Result`. The kind tells the host what happened; hosts map kinds to their own
errors (Postgres SQLSTATEs).

| Kind | Meaning |
|---|---|
| `InvalidInput` | bad query text or options, a query that fails `check`, pattern limits, parts with different k1/b |
| `Unsupported` | the query needs what the parts lack (a phrase on segments without positions) |
| `InvalidData` | corrupt bytes; with an `Incompatible { what, found, supported }` payload (via `get_ref`) for a format version the engine can't read |
| `Interrupted` | the interrupt closure returned true; nothing partial is returned |
| `OutOfMemory` | a merge budget below `memory_needed()` |
| anything else | passed through from the host's writer or the scratch directory |

### Versions

- `SegmentInfo::format_version` and the `Incompatible` error tell a host when stored bytes can't be
  read. An engine may read several versions; the range it reads is part of its documentation.
- `ANALYSIS_VERSION` changes whenever any analyzer's output for any text changes. A host stores it
  next to the analyzer's text form and refuses to search when it differs.
- The crate follows semver for this API. Changes to scoring or statistics are breaking changes.

### Environment rules

What a host like Postgres needs from code running inside it:

- No global state, no environment variables, no output, no signal handlers. Files only where the
  host names a path (`open`, `scratch`).
- Built with `panic = "unwind"`. A host closure (`dead`, `Visibility`, `f`, `interrupt`) may panic
  (pgrx turns a Postgres error into one); the panic unwinds out of the engine, and every engine value
  stays usable afterwards.
- The interrupt closure is polled from the calling thread between units of bounded work, often
  enough that a query, a build or a merge stops within milliseconds of it turning true.
- Host closures are called only from the calling thread.

## The conformance suite

`tests/contract.rs`, an integration test: it compiles as a separate crate, so it can only use the
public API. It runs in `cargo test` on every engine branch, once per `tuning` knob.

1. **Exactness:** random corpora and query trees (terms, phrases, patterns, nested AND/OR/NOT),
   k in {1, 2, 10, 100, 1000}, several parts with different average lengths; compared with the
   oracle under the tolerance rule.
2. **Splitting doesn't matter:** the same rows split into different parts give the same results.
3. **Ids:** 0, u64::MAX, ctid-shaped ids with gaps, added in random order.
4. **Exclusions:** excluded rows never returned yet counted in statistics; `exclude` idempotent;
   `live_ids` is added minus excluded; bytes round-trip; bytes refused against another segment.
5. **Reused ids:** an id excluded in one part and live in another is returned once, scored from the
   live part.
6. **Visibility:** `count(AllVisible)` equals the oracle's count; with a random visibility map,
   including `all_visible` answers that randomly say false, the count is exact, every row in a true
   range is kept from `count_visible`, every other row reaches it exactly once, and ids ascend within
   each call. Run with every row order, so ranges overlap.
7. **Cursor and for_each:** cursor prefixes equal `top_k`; the cursor outlives the `Search` and
   segment handles it came from; `for_each` visits each match once and stops on `Break`.
8. **Merges:** merged output equals the oracle over live rows and passes `verify`; it keeps its
   inputs' tuning; `merge_plan` bounds hold on adversarial sequences; `OutOfMemory` below the
   budget; peak allocations (a counting global allocator in the test) within it; scratch left empty.
9. **Interrupts:** searches, cursor refills, builds and merges return `Interrupted` and nothing
   partial.
10. **Bytes:** flipped or truncated bytes are caught by `verify`; unverified, they never cause UB
    (run under Miri on small cases); a wrong version gives `Incompatible`.
11. **Panics:** a panicking `dead` or `Visibility` unwinds out, and the same values keep working.
12. **Text:** analyzer text forms round-trip; default analysis matches the Lead fixtures; the TIN
    parser's cases from the extension spec; `Matcher` agrees with search on every row of the
    exactness corpora.
13. **Types:** `Segment`, `Exclusion`, `Search`, `Cursor` are `Send`, and all but `Cursor` `Sync`
    (compile-time assertions).

## What a host may not assume

Row order or row numbers; any byte layout; that ids come back in any order outside `top_k` and
the cursor; that `count` asks for visibility in any particular pattern; that a segment's size
follows from its row count; that tuning knobs exist from one version to the next.

## What changes in the engine

On the framework branch, relative to its current API:

- `Index` becomes `Segment` (cheap `Clone`); `id(row)`, `row_of`, `order()` and `rows()` leave the
  public API (`rows` moves to `SegmentInfo`).
- `SegView` and its row bitsets become `Part` and `Exclusion`.
- `top_k`, `top_k_exhaustive`, `count`, `for_each_match`, `expand` and `Cursor::new` become the
  `Search` builder; the cursor owns its search and yields `io::Result` items; `top_k_exhaustive`
  stays as a test helper behind the `oracle` feature.
- `merge` and `merge_to` become `Merge`, writing to any `Write`; `merge_plan` moves out of
  `Collection`, with the policy fixed to meet the bounds.
- `Builder` takes `BuildOptions`, gains `memory_bytes`, `interrupt`, `write_to`; `Order` becomes the
  `order=` tuning knob.
- `Query` becomes `#[non_exhaustive]`, gains `parse_tin` and `matcher`; the analyzer gains its
  switches, `FromStr`/`Display` and `ANALYSIS_VERSION`.
- `lab` moves behind a `lab` feature; the brute-force oracle is public behind `oracle`.
- `Collection` and the Python module are moved onto the public API.

After that, the work in the report's "next steps" (superblock bounds, 4-bit bounds, x86 SIMD, row
order) changes nothing a host sees.

## How the extension uses it

| Extension need | API |
|---|---|
| CREATE INDEX, flushes | `Builder` cut by `memory_bytes`, `write_to` a page-chain writer |
| Pending rows searched in memory | `Builder::finish` |
| ambulkdelete | `Segment::exclude(base, tid_is_dead)` |
| CREATE INDEX CONCURRENTLY validation | `live_ids` |
| VACUUM merges | `merge_plan`, `Merge::memory_needed` against `maintenance_work_mem`, `write_to` |
| Ordered, unordered and count scans | `Search::cursor`, `for_each`, `count` with a visibility-map `Visibility` |
| Rechecks after concurrent updates | `Matcher::matches` on the new row's text |
| Cache files and verification | `Segment::open`, `verify` |
| Extension upgrades | `Incompatible` and `ANALYSIS_VERSION` become a "REINDEX needed" error |
| Statement timeouts and cancel | `interrupt(|| interrupt pending)` |

## Left to the builder

- Exact names, module layout and doc wording.
- Exclusion byte layout, and the polling interval for interrupts.
- How the engine groups rows into `all_visible` ranges, and how it meets `merge_plan`'s bounds.
- Whether `build_file` stays as a convenience over `Builder` and `Merge`.
