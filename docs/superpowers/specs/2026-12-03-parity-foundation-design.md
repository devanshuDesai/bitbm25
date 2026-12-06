# Parity foundation: the shape every gap-closing piece builds on

Date: 2026-12-03. Revision 5 (2026-12-05: additive term weights, approved by the user; revision 4
after builder check and three review rounds by Codex and Grok, and the user's directions; changes
listed at the end). Applies to the engine crate (`src/`) and the Postgres extension (`pg/`). Gap
evidence: `open-search-bench/research/fts/competitor-features.md` (ParadeDB pg_search and PlanetScale
TIN, cited). Builds on `2026-11-25-engine-contract-design.md` (the host API) and
`2026-11-20-postgres-extension-design.md` (the extension, whose "Road to parity" this replaces).

## Intent

pg_bitbm25 is faster and exact where it competes today (2-13x pg_search's queries per second on
ParadeDB's own Wikipedia benchmark, exact top-k). It answers a small part of what ParadeDB and TIN
offer. The user chose to close every gap: all of TIN's query language and functions, ParadeDB's
analysis breadth, and ParadeDB's covering-index features (filters, sorting and aggregates inside the
index), **without giving up speed or exactness on what already works.**

Several gaps change what an index stores, how a query is represented, or what the engine promises a
host. This document settles every such decision once, so format 7 and contract v2 are fixed before
any piece is built, and the pieces add behaviour behind them without reworking each other. It also
fixes the gates every piece must pass and the order the pieces are built in.

## Goals

1. **One index shape** that serves ParadeDB's single covering index over many columns and TIN's one
   index per text column combined by several `==>` predicates.
2. **One segment format change** (format 7) that carries everything the pieces need.
3. **One engine API extension** (contract v2) whose types, semantics and invariants are frozen here.
4. **One predicate representation** in the planner, with SQL's three-valued logic, that every piece
   extends.
5. **Gates** that can actually detect a regression on this machine, and an independent correctness
   oracle.
6. **A build order** that fits this machine (at most three code-running sessions, one benchmark
   machine-wide) and gives each session files no other session edits at the same time.
7. **A scope map:** every row of the competitor matrix has an owning piece or a stated reason not to.

## Non-goals

- Designing each piece in full. Each piece gets its own spec, reviewed the same way. A piece may not
  change anything this document freezes; if it must, it comes back here first.
- Hybrid search with vectors (ParadeDB's RRF with pgvector): the embedding work stream owns vectors;
  users combine scores in SQL.
- `ALTER INDEX ... SET (k1, b)` taking effect without a rebuild at full speed. Block bounds bake k1
  and b in; bounds that don't would loosen pruning for every query, which the speed constraint
  forbids. Offered instead: query-time k1/b on an unpruned exact path (piece 4), and `REINDEX
  CONCURRENTLY` for a permanent change. (Reported to the user as a trade.)
- Non-heap tables and `pg_upgrade`. (Logical replication works at the row level; piece 5 tests a
  subscriber with a bitbm25 index.)
- Matching TIN's default scores. Scores stay exact BM25 (TIN's `tin.full_score` rule); TIN's
  dense-term elision comes as an opt-in (piece 4).

## Anti-goals (failure even if it works)

- **A feature that slows what exists.** Measured by the speed gate below, whose tolerance is stated
  plainly: a workload may lose at most 2% on its paired mean (with the confidence interval above
  95%). Anything that costs more than that on today's workloads ships off by default behind a switch
  (see "Feature cost and switches"). A win on one metric bought with another is a trade to report,
  never a silent default.
- **Approximation.** Filters, sorts, aggregates and facets equal what plain SQL over the heap returns
  under the same snapshot (float sums: see "Aggregates"); scores equal the oracle's; pruned results
  equal unpruned ones bit for bit.
- **Two query languages in Postgres.** `==>` speaks TINQL, the only query language (the user's
  decision). ParadeDB's features arrive as plain SQL pushed into the scan, not as a second operator
  or builder-function DSL. Postgres's built-in `tsquery` / `@@` is not accepted by bitbm25 indexes,
  as in TIN; TINQL covers every tsquery operator (`AND`/`OR`/`AND NOT`, phrases, `_` gaps for
  `<N>`, `*` for `:*`; weight labels map to separate fields).
- **A format churned per piece.** Format 7's sections carry encoding tags, so a piece may add an
  encoding without a format bump, but not a section.

## Constraints

- Postgres 17 and 18, pgrx 0.20.1, heap tables, everything durable in index pages (Generic WAL).
- The engine contract's division of work holds: no Postgres concepts in the engine.
- First-party mechanisms first: opclass parameters via `amoptsprocnum`, the planner's own path and
  pathkey machinery, Postgres's own aggregate final functions; Rust std in the engine.
- This laptop: 16 GB, swap on a small internal disk. At most three code-running sessions at once;
  one benchmark machine-wide, with every other code-running session paused during a gate run; all
  installs and caches on `/Volumes/ExternalData`.
- **Unmerged engine work.** The OLAP branches (`olap-*`: collection statistics from outside, lexicon
  stored apart, TopN, columnar output) and the x86 SIMD branch change `src/seg.rs`, `src/scan.rs`
  and `src/lib.rs`. They are merged into `main`, or explicitly dropped, before the foundation
  starts; the foundation builds on whatever `main` then holds. Contract v2 adopts the OLAP stream's
  `CollectionStats` for shared statistics rather than inventing a second form.

## Approaches considered

**Order of design (chosen by the user: A).** A. Fix the shared shape first, then design and build the
pieces mostly in parallel. B. The old parity order, one round at a time: several-`==>` work would be
built on single-column indexes and redone. C. Covering index first: delays the cheap wins.

**Where several text fields live.**
- *One segment holds every field (chosen).* Terms carry a field number; each field has its own
  lengths, statistics, per-block length classes, bound scale and positions; rows share one
  numbering. A cross-field AND or OR is one tree over one row space, so it prunes like any AND, and
  covered columns sit in the same rows. Cost: rows follow one field's length order, so rare terms of
  other fields get looser block bounds (common terms keep tight per-block bound bytes in any order).
  Gated by the two-field workloads below.
- *A segment per field, joined by id.* Tight bounds per field, but a cross-field query becomes a join
  of id streams with no shared blocks to prune, and covered columns need a copy per field. Rejected.
- *Only TIN's model.* No covering index. Rejected by the choice of C.

**Where covered columns live.**
- *Inside the segment, in row order, with per-block summaries (chosen).* The engine evaluates the
  whole `Pred` per block (filters and leaves together, three-valued) and scores only rows whose TRUE
  mask is set, so top-k stays exact and pruning still works. There is no separate pre-score filter
  mask: under `OR` a filter can admit rows the search leaves don't.
- *A separate column store keyed by id.* An id lookup per row and its own merge and crash story.
  Rejected.
- *Bitmap combination with btree indexes (TIN's way).* A selective filter can't prune the top-k and
  facets fetch every match. Kept only as the path for uncovered columns.

**Positions default.** On for text fields, *conditional on the speed gate*: if term workloads on a
positions-on index fail the gate, the default flips to off and the README reports what positions
cost. TIN answers phrases on every index, and a hyphenated word is a phrase in TIN, so an index
without positions refuses ordinary queries like `wi-fi`.

## Design

### How people use it

The user's bar: as simple as Postgres's built-in full-text search, an extension you drop in.

```sql
CREATE EXTENSION pg_bitbm25;                                   -- no preload, no restart, no settings
CREATE INDEX ON posts USING bitbm25 (body);                     -- TIN's defaults; nothing to tune
SELECT id, title FROM posts
WHERE body ==> 'postgres search' AND published_at > now() - interval '1 year'
ORDER BY bitbm25.score(ctid) DESC LIMIT 10;                    -- exact BM25, filter in the index if covered
```

- **One operator, one score function, one index.** Every feature in this document arrives as either
  TINQL inside `==>` or plain SQL the planner pushes down. No builder functions to learn.
- **Zero required configuration.** Defaults pass the speed gate and are the best general settings;
  every GUC is an opt-in for a trade. Autovacuum does all maintenance (merges, page reuse).
- **Visible behaviour.** `EXPLAIN (ANALYZE)` shows what the scan did (piece 5's counters), so a slow
  query explains itself.
- **Packaging** (piece 5): prebuilt packages for the PGDG apt and yum repositories, Homebrew, PGXN and
  a Docker image, for Postgres 17 and 18 on x86-64 and arm64; `CREATE EXTENSION` needs nothing else.
  Managed clouds that don't allow custom extensions are out of our hands.
- **Coming from built-in full-text search:** no `tsvector` / `@@` compatibility and no converter
  (the user's decision: TINQL only, as TIN does). The docs show TINQL equivalents of tsquery's
  operators in one table.

### Diagnostics for people and agents (cross-cutting)

The user's direction: competitors' errors assume a human who knows the system. Ours should let an AI
agent unblock itself with no human and no guessing: agents tolerate verbosity but lack institutional
knowledge, so every diagnostic carries the full context and the exact fix. Research in
`open-search-bench/research/fts/agent-diagnostics.md` backs these rules, which shape the contract and
every piece:

- **Postgres's own error fields, used fully** (no invented formats), through `ereport` with a real
  SQLSTATE, never pgrx's `error!` (always `XX000 internal_error`, today's behaviour for bad options
  and several runtime errors). The SQLSTATE is chosen by what the reader must do: retry (`40001`),
  fix the query (`42601`), fix the definition (`22023`), rebuild (`55000` with a REINDEX hint),
  report a bug (`XX000`, corruption `XX002`). A short primary message; DETAIL with the facts and
  engine state as numbers (index, options it was built with, the construct, segment and pending-list
  figures when they matter); HINT with the fix as exact, runnable SQL and what it costs, given only
  when it is certainly right; the index named through `errtableconstraint`; a caret on the query
  literal through `executor_errposition`, plus a CONTEXT line quoting the TINQL text up to the error.
  Large dumps go to the server log only (`errdetail_log`). psql at default verbosity shows message,
  caret, DETAIL, HINT and CONTEXT but not the SQLSTATE, so nothing an agent needs lives only there.
- **Stable error identifiers.** Every error has a readable, never-reworded id (`reindex-required`,
  `tinql-unsupported-construct`) at the end of its HINT; every error has a HINT, which contains
  runnable SQL only when that fix is certainly right and otherwise says what to check. One docs page
  per id with causes, how to check each, and fixes. A regression test checks every id raised in the code has its page.
- **Engine errors carry structure.** Contract v2's errors keep `io::ErrorKind` and add a payload (via
  `io::Error::get_ref`) with the id, the construct, a byte span into the query text and named values,
  so the host fills the fields above without parsing message strings. It is one payload type, which
  carries the contract's existing `Incompatible { what, found, supported }` as one of its variants.
- **Planner explanations.** `EXPLAIN` always names any restriction that was not pushed down and the
  rule that stopped it. `bitbm25.planner_warnings` (off by default) also emits a NOTICE whenever a
  fast path was not taken and why (a filter not pushed down and which rule stopped it, a matcher scan
  chosen, a `LIMIT` not pushed), as ParadeDB's setting of the same kind does.
- **Inspection functions** (piece 4), taking `regclass`, returning `jsonb` as well as text:
  `bitbm25.explain_query(index, text)` (the TINQL tree, each word's terms per field, pattern
  expansions, df per term) and `bitbm25.index_info(index)` (options, segments, pending rows and
  bytes, merge debt, cache files). Today's `verify` and `cache_bytes` move from `oid` to `regclass`.
- **`EXPLAIN`** shows the parsed predicate and the scan's counters in every format, `FORMAT JSON`
  included (piece 5).
- **Docs for agents:** an `llms.txt` index of the docs and an agent skill that teaches TINQL, the
  switches and the error catalog, as ParadeDB ships.
- **Every refusal says what to do instead**, including "not supported yet": the construct, the TINQL
  alternative if one exists, the docs page.
- **Never:** secrets or row contents beyond the query text in errors; unbounded dumps to the client;
  `Debug` dumps (today's `{e:?}` in `pg/src/page/chain.rs`); `XX000` for user errors; guessed fixes;
  wording an agent can't match across versions.

Evidence and sources: `open-search-bench/research/fts/agent-diagnostics.md`.

### Feature cost and switches

The user's rule: a feature that noticeably erodes the speed advantage over the competitors is gated
behind a switch, and each switch has a defined lifecycle. Every feature falls in one of three
classes, and its piece spec must say which, with the measurement that puts it there.

| Class | Examples | Cost when unused | Switch | Turning it on or off |
|---|---|---|---|---|
| **Query-only** | phrases on an index with positions, wildcards, fuzzy, boosts, `AT LEAST`, highlighting, `tokenize` | none: no stored bytes, no hot-path branch | none | nothing to do |
| **Storage** | positions, covered columns, extra text fields, jsonb sub-fields, n-grams and other analysis, a separate search analyzer, per-field k1/b | none for indexes that don't declare it: absent sections are absent, and a one-field index without positions or columns stores and reads today's bytes | the index definition (columns, opclass parameters, `WITH` options) | a new index definition, switched over with no error window by the procedure in "Index choice" (create retired, flip both `retired` flags in one transaction, drop the old one), or `REINDEX`. Same segment format, same engine; never a different storage engine. Postgres has no `ALTER INDEX ... ADD COLUMN`, so a rebuild is unavoidable |
| **Execution** | matcher scan, opt-in elision, query-time k1/b, parallel scan | some, whenever enabled | a GUC (`bitbm25.enable_matcher_scan`, `bitbm25.max_parallel_workers`, ...), settable per session, role or database | `SET`/`ALTER ... SET`; no rebuild |

- **Defaults rule.** With every switch at its shipped default, today's workloads pass the speed gate
  against the pre-foundation baseline. A storage or execution feature whose presence fails it ships
  default-off, and the README states what turning it on costs (measured, in the gate's terms).
  Positions are the first case: if a positions-on index fails the gate on term workloads, positions
  default to off and phrases need `positions = true`.
- **Per-feature cost when used** is reported against the competitor's same feature (each piece's own
  workloads). A ratio below 1.0 is reported, and the piece spec says whether to ship it as is,
  default-off, or not at all; that decision goes to the user.
- **No hidden switches in the format.** Storage switches are recorded in the schema descriptor, so
  every segment of an index has the same sections; merges never convert between configurations.
- **Covering without rebuilding the text index** (a second bitbm25 index over only the covered
  columns, combined with the text index by id) is possible under piece 3's cross-index leaves, but
  loses fused pruning of filtered top-k; it is documented as an option, not the default.

### The index shape

```sql
CREATE INDEX docs_idx ON docs USING bitbm25 (
  title,                                       -- text field: index-level analysis
  body bitbm25_text_ops (stemmer = 'en'),      -- text field with its own analysis
  tags,                                        -- text[]: a multi-valued text field
  category bitbm25_keyword_ops,                -- keyword column
  labels bitbm25_keyword_ops,                  -- text[] as a multi-valued keyword column
  meta,                                        -- jsonb: text and typed sub-fields per path
  price, published_at, in_stock, valid_during  -- typed columns (int, timestamptz, bool, range)
) WITH (k1 = 1.2, b = 0.75);
```

- **Columns or expressions** (as today).
- **Kinds,** chosen by operator class:
  - *Text field* (`bitbm25_text_ops`, default for `text`, `varchar`, `citext`, and `text[]`
    elements): analyzed, searchable with `==>`, scored. Array elements are one field, positions
    separated by the field's `position_gaps` rule.
  - *Keyword column* (`bitbm25_keyword_ops` on `text`, `varchar`, `text[]`): exact values, filters,
    sort, facets. Not scored. Not allowed on `citext` (its equality is case-insensitive).
  - *Typed column* (default opclasses): `int2/4/8`, `float4/8`, `numeric(p,s)` with p ≤ 38,
    `date`, `timestamp`, `timestamptz`, `bool`, `uuid`, range types over these
    (`int4range`, `int8range`, `numrange`, `daterange`, `tsrange`, `tstzrange`), and arrays of the
    scalar kinds as multi-valued columns. Unconstrained `numeric` is refused at `CREATE INDEX` with a
    message asking for a typmod.
  - *jsonb* (`bitbm25_json_ops`, default for `jsonb`): sub-fields per object-key path, discovered
    at build. Identity of a field or column is `(index column, JSON path)`; plain columns have the
    empty path. Semantics are defined by Postgres's own operators so pushdown is equivalence, not
    approximation:
    - The **text sub-field** at a path indexes exactly what `doc #>> path` returns for every row
      where it is not NULL: strings unquoted, and numbers, booleans, arrays and objects as their
      JSON text. So `meta->>'color' ==> 'red'` (and `#>>`) map to it for every value type.
    - A **keyword sub-column** at a path holds the same `#>>` text; equality, `IN` and `IS NULL`
      on `meta->>'k'` push down to it.
    - A **typed sub-column** exists at a path only while every value there, in every segment, is a
      JSON number that parses exactly into the kind (`bigint`: integers in range; `float8`: any
      number, parsed by the same routine as `float8in`) or a JSON boolean. A segment records, per
      path, whether it is type-pure; a filter `(meta->>'k')::bigint > 10` pushes down only when every
      part is pure for that kind (a cast that would error on some row must still error, so impure
      paths stay residual). `::numeric` casts on JSON are never pushed down (unconstrained numeric).
    - Arrays inside JSON are indexed through their `#>>` text only; per-element JSON semantics are
      not pushed down. Discovery limits (paths, depth) are piece 7's, under one rule fixed here: a
      path over a limit is never added to the descriptor (never stored for some rows only), and a
      row's paths are all discovered and published before its segment or pending entry is sealed.
    - **Descriptor ancestry.** Discovery only appends. The descriptor holds a base fingerprint and an
      append-only list of discovered paths with sequence numbers; a segment or pending entry records
      the base fingerprint and the list length it was built with, and is compatible iff the base
      matches and its length is at most the current one. An extension is WAL-logged and published
      under the structure lock before any segment or pending entry that references it.
- **Per-field options** are opclass parameters through an `amoptsprocnum` support function:
  `tokenizer`, `case_folding`, `accent_folding`, `stemmer`, `stopwords`, `max_token_bytes`,
  `positions`, `position_gaps`, `k1`, `b`, piece 6's analysis options, and a **search analyzer**
  (`search_tokenizer` and its own folding/stemming options; ParadeDB's `search_tokenizer`, used for
  edge n-gram autocomplete). The schema stores, per field, the resolved index analyzer and the
  resolved search analyzer (equal unless set). Index-level `WITH` options act as defaults for a text
  field whose opclass options leave them unset; `max_mutable_segment_size`,
  `dead_percent_threshold`, `order_field` are index-level only. Changing any option needs REINDEX
  (as today). Per-field k1/b costs nothing extra: bounds are already per field.
- `amcanmulticol = true`. `amoptionalkey` stays false and `amsearchnulls` false: the AM still offers
  no index scan of its own; keyless and `IS NULL` scans are planned only by the extension's hook.
- **Row order** follows the text field with the largest average length in the build (recorded in
  the schema; later segments keep it) unless `order_field` names one. A one-field index is exactly
  today's layout.
- **Which rows are indexed.** An index with any keyword, typed or jsonb column indexes every heap
  row, so `IS NULL` and filter-only scans are exact. A text-only index skips rows whose every text
  field is NULL, as today's one-field index skips NULL text.
- **HOT.** Updating any indexed column or expression input prevents HOT for that update, so a covered
  value in a segment always equals the indexed row version's. Updates to unindexed columns stay HOT;
  postings still go through HOT-chain-aware fetches (as today). Covering more columns costs more
  non-HOT updates; the README says so.

### The built schema

The metapage's single analyzer string becomes a **schema descriptor** in its own copy-on-write page
chain: a version; `order_field`; per text field its `(column, path)`, resolved index analyzer and
resolved search analyzer (text forms), `ANALYSIS_VERSION`, k1, b, positions and `position_gaps`; per
column its `(column, path)`, logical kind, original Postgres type, typmod, collation and whether
multi-valued. Its **identity** is a base fingerprint (64 bits over everything except discovered
jsonb paths) plus the length of the append-only list of discovered paths (see "Descriptor
ancestry"); there is no second, whole-descriptor fingerprint. Every segment and every pending entry
records that pair. `Search` and `Merge` accept parts whose base fingerprint equals the current one
and whose list length is at most the current one, and refuse anything else. In a prefix-compatible segment, a field or
column discovered after it was built reads as NULL and does not count toward that field's `N_f`. A metapage of the old layout, including an index
holding only pending rows, is refused with the REINDEX error.

### Statistics and scoring

- **Per field:** `N_f` = indexed rows with a non-NULL value in field `f`; `avglen_f` = total emitted
  terms in `f` / `N_f`; `df_f(t)` = rows whose field `f` contains `t`. Statistics are over every part
  of a search (today's rule), and from contract v2 may instead come from outside
  (`CollectionStats`) so parallel workers and partitions share them.
- **Predicate leaves.** Each `==>` predicate is a leaf `(field, query)`. A row's score is the sum,
  over the leaves the row satisfies, of that leaf's score. A leaf's score is today's rule for one
  query on that field: the sum, over the leaf's distinct positive terms present in the row, of BM25
  with that field's statistics. A leaf the row does not satisfy contributes nothing, even if some of
  its terms are present. The same term in two leaves counts in each.
- **Consequences.** One `==>` on a one-field index scores exactly as today. A TIN query
  `title ==> 'a' OR body ==> 'b'` on two single-column indexes and on one two-field index scores the
  same (TIN sums the scores of predicates that matched; ParadeDB sums matching clauses). A one-field
  index that keeps NULL-text rows (because it covers a typed column) scores exactly as today, since
  `N_f` and `avglen_f` exclude rows where `f` is NULL.
- **Bounds.** Bound bytes are scaled per field (each field's own segment average), and a prepared
  term carries a direct reference to its field's length-class array and norm table, so the bound
  loop for a one-field query is today's loop.
- **Weights and constant scores (execution in 0a, syntax in 3).** A leaf may carry per-term weights
  `w` (any finite real; TIN's `^N`, ParadeDB's boosts incl. negative) and may be constant-scored
  (score `c` when it matches, ParadeDB's `pdb.const`, possibly with no terms at all). A leaf's upper
  bound is `max(c, 0)` for a constant leaf, else the sum over its terms of `max(0, w)·bound(term)`.
  An AND or OR node's bound is the sum of its children's bounds; a disjunction-max node contributes
  the max of its children's bounds once. Every bound is non-negative and negative contributions are
  never subtracted at any level, so a bound composed inside an OR can never fall below a row the OR
  admits through another branch. When the best possible score of the whole search
  is ≤ 0 or it has no scored term (negative-only, constant 0, match-all), pruning is off and the
  search enumerates every match in id order with exact scores. Today's rejection of searches without
  positive terms (`src/lib.rs` `prepare`) is lifted for these cases only.
  - **Revision 5:** a leaf's weight for a term is the sum, over its positive scoring occurrences,
    of the product of the boosts above each (TIN's rule, Lead's `compile_scoring_terms`). A query
    that names each term once scores as today. A term written twice counts twice: `apple apple`
    weighs `apple` 2, and `"craft beer"^3 OR (craft NEAR/5 beer)` weighs `craft` 4. Patterns
    never add: a term a prefix, wildcard, fuzzy or regex stands for weighs nothing more where the
    query names it plainly or an earlier pattern already stood for it (`color OR col*` weighs
    `color` 1).
- **Arithmetic.** The leaf sum above is the default (unweighted) case; weights, constant score and
  dis-max (below) replace it where used. All of a row's leaf contributions accumulate in one f64 sum,
  rounded once to the f32 result, as `score` does today.

### Positions

- Each occurrence has a position (u32). Within a field of a row, positions are non-decreasing; equal
  positions are allowed (overlapping alternatives at index time, such as edge n-grams of one word).
- `position_gaps` per field: `collapse` (default; today's stream: dropped stopwords take no position,
  array elements follow on) or `preserve` (each dropped token keeps its position; array elements are
  separated by a gap of 100 positions). TIN's option of the same name; piece 1+2 checks both against
  Lead.
- BM25 length stays the count of emitted terms. A row's position extent (last position + 1) is
  stored only for rows where it exceeds the length (gaps), and the position bit width follows the
  extent.
- Multi-word synonyms are query-time only (expanded to an OR of phrases); no token graph is stored.
- The analyzer's per-token callback gains a position increment (0 for a token at the previous
  position, 1 normally, more for preserved gaps), so analyzers can emit the equal positions allowed
  above; 0a changes the callback, piece 6's analyzers use it.
- **Position data is skippable in O(1) during term lookup**: format 7 removes today's walk over inline
  positions in `Meta::read` for terms with df ≤ 2, so a term query never touches position bytes.

### Segment format 7

Format 6 is refused with `Incompatible` (REINDEX); nothing has been released. Format 7 adds:

- **A field table** and **a column table**, keyed by schema index (the descriptor holds names).
- **Terms carry their field** in the lexicon key, so each field's terms are contiguous and prefix,
  wildcard and range expansion stay lexicon ranges. A segment with one text field omits the field
  number from its keys, so its lexicon is byte-for-byte today's.
- **Per field:** row lengths, a null mask (present only when the field has NULL rows, so NULL text
  and empty text stay distinct), per-block length class (today's `blen`), bound scale, k1/b,
  positions stream and extents if enabled.
- **Per column:** an encoding tag; values in row order (multi-valued: offsets plus values); a null
  mask; and per 64-row block a summary: min, max (in the column's Postgres order, NaN greatest), null
  count, and for floats a has-NaN flag. Keyword columns are dictionary-coded against a sorted
  dictionary, so equality, `IN`, prefix and ranges are code ranges and facets count codes. Range
  columns store lower, upper and flags (empty, inclusivity, infinite bounds).
- The foundation implements one plain encoding per kind; piece 7 may add encodings under new tags.

### Logical types and comparison semantics (frozen)

Engine kinds and their Postgres meaning. A filter is pushed down only if its operator is one of the
type's default btree operators (or range operators listed), its other side is a constant, a
parameter, or a stable expression (such as `now() - interval '1 year'`, evaluated once at scan
start, as Postgres does for index quals), of the column's own type (no cross-type or timezone-dependent casts), and the column's
collation is deterministic.

| Kind | Stored | Order and equality |
|---|---|---|
| `Int` (int2/4/8) | i64, original type kept | integer |
| `Float` (float4/8) | f64, original type kept; `-0.0` kept as is; all NaNs as one NaN | Postgres's: NaN = NaN, NaN above +Infinity, `-0.0` = `0.0` |
| `Numeric(scale)` | finite values as i128 digits × 10^(−scale), scale signed (Postgres allows −1000..1000, so `numeric(1,-100)` holds `1e100`); `NaN`, `+Infinity`, `-Infinity` as flagged specials; values whose digits at the scale pass an i128 as `WideNumeric`, order-preserving bytes of any precision Postgres holds (`2026-12-05-wide-numeric-design.md`) | Postgres's: exact decimal at any precision, narrow and wide compared exactly, `-Infinity` < finite < `+Infinity` < `NaN`, `NaN = NaN` |
| `Bool` | bit | false < true |
| `Uuid` | 16 bytes | bytewise |
| `Date` | i32 days; ±infinity as i32 extremes (Postgres's own values) | integer |
| `Timestamp`, `TimestampTz` | i64 µs (UTC for tz); ±infinity as Postgres's | integer |
| `Keyword` | bytes, dictionary-coded | equality and `IN`: bytewise, any deterministic collation; `<`, `>`, `BETWEEN`, `LIKE 'p%'`, ORDER BY: only `C`/`POSIX` collation |
| `Range(kind)` | lower, upper, flags | `&&`, `@>`, `<@` with a constant range or element; Postgres's range semantics |

- **NULLs, three-valued:** every comparison with NULL is UNKNOWN; `NOT UNKNOWN` is UNKNOWN; AND/OR
  follow SQL; a row passes only if TRUE. `IS [NOT] NULL` are the only NULL tests. A multi-valued
  column follows `= ANY` / `&&` semantics (piece 7 lists them).
- **Search leaves are three-valued too.** `==>` is strict: a leaf is UNKNOWN when the row's field is
  NULL (the field's null mask) or the query text is NULL, TRUE or FALSE otherwise (empty text is
  FALSE). So `NOT (body ==> 'x')` drops NULL-body rows and keeps empty-body rows, as SQL does.
- The engine evaluates `Pred` as two masks per block (TRUE, UNKNOWN), so `NOT` is exact.

### Contract v2 (shapes and invariants; names may change in review)

```rust
// Building
pub struct FieldSpec { pub analyzer: Analyzer, pub search_analyzer: Option<Analyzer>, pub params: Params, // k1, b
                       pub positions: bool, pub gaps: PositionGaps }
pub struct ColumnSpec { pub kind: ColumnKind, pub multi: bool }
// BuildOptions gains: fields, columns, order_field, schema: SchemaId { base: u64, paths: u32 }
pub enum Value<'a> { Null, Int(i64), Float(f64), Numeric(Decimal), WideNumeric(Cow<'a, [u8]>), Bool(bool), Uuid([u8; 16]),
                     Date(i32), Time(i64), Keyword(&'a [u8]), Range(..), Multi(&'a [Value<'a>]) }
pub enum Decimal { Finite { digits: i128, scale: i16 }, NaN, PosInf, NegInf } // value = digits × 10^(−scale)
impl Builder { pub fn add_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<()>; }
// TextValue: one string, or several (array elements)

// Querying
pub enum Pred { Leaf { field: u16, query: Query, weight: Weighting }, Filter(Filter),
                 And(Vec<Pred>), Or(Vec<Pred>), Not(Box<Pred>), DisMax(Vec<Pred>), True }
pub enum Weighting { Bm25, Constant(f32) }          // per-term weights live in Query (piece 3's syntax)
pub enum Filter { Cmp { col: u16, op: CmpOp, value: Value }, In { col: u16, values: Vec<Value> },
                  Prefix { col: u16, prefix: Vec<u8> }, IsNull(u16), RangeOp { col: u16, op: RangeOp, value: Value } }
pub enum SortKey { Score, Column { col: u16, desc: bool, nulls_first: bool } }
impl Search {
    pub fn new(parts: Vec<Part>, pred: Pred) -> io::Result<Search>;      // Pred::Leaf alone == today's Search
    pub fn with_stats(self, st: CollectionStats) -> Search;               // shared statistics, per field
    pub fn order(self, keys: Vec<SortKey>) -> io::Result<Search>;         // ≤ 3 keys, then id ascending
    pub fn cursor(self) -> Cursor;                                        // exhaustive: every match, in order
    pub fn bounded(self, k: usize, shared: Arc<SharedThreshold>) -> Cursor; // may skip rows that can't make top k
    pub fn count(&self, vis: &mut impl Visibility) -> io::Result<u64>;    // unchanged fast path
    pub fn aggregate(&self, aggs: &[Agg], group_by: &[u16], vis: &mut impl Visibility) -> io::Result<AggOutput>;
}
pub trait Visibility {
    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool;          // unchanged
    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64>;          // unchanged (count's path)
    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()>; // new: per-row answers
}
```

- **`Pred`** is the whole WHERE clause as far as the index can evaluate it; parts it can't are
  `True` in the engine's tree and stay heap quals (see "The predicate plan"). Leaves are the only
  scored nodes. `Search::new(parts, Pred::Leaf{field: 0, query})` is today's search, and today's
  `Query` API keeps working on one-field segments.
- **Ordering.** Score order is today's (score descending, id ascending). Column order follows the
  column's Postgres order with the given NULL placement; ties fall to the next key, finally id
  ascending. The first key drives pruning (score bounds, or column block summaries); later keys
  break ties exactly.
- **Shared statistics.** `CollectionStats` (adopted from the OLAP stream) is extended to per-field
  figures: per field, `N_f` and total emitted length, and document frequency keyed by
  `(field, term)`. The OLAP stream's layout is the one-field case. `with_stats` supplies these for
  every field the predicate scores, including parts the caller does not hold.
- **Two cursor modes.** `cursor` is exhaustive, as today: every match, best first, no external
  threshold. `bounded(k, shared)` is for `LIMIT`: `k` is LIMIT + OFFSET, and it may skip rows whose
  best possible sort tuple is strictly worse than `shared`. The threshold is a **full sort tuple**
  (every key, then id), never the first key alone, so a block is skipped only when every row in it
  sorts strictly after it and tiebreak winners survive. The host owns `shared` (in shared memory
  for parallel workers) and raises it only to the k-th best tuple among **k distinct accepted rows**
  (visible, past every heap qual, counted once per id), and only when the `LIMIT` sits directly on
  the scan (no join, aggregate or `DISTINCT` between them). Rows equal to the threshold are never
  skipped, so id tiebreaks stay exact. Before k rows are accepted nothing is skipped (today's rule,
  `src/scan.rs` top-k pruning starts only at k hits).
- **Aggregates** return portable states, not Postgres's internal transition states: per group, the
  row count, and per aggregate a count of non-NULL inputs, min, max, and a sum. Integer and numeric
  sums are exact big integers (sign, magnitude bytes, scale) plus counts of `NaN`, `+Infinity` and
  `-Infinity` inputs, so they never overflow. The host turns them into SQL values with Postgres's own
  public functions: the sum through `numeric_in` (or an `int8` when the SQL type is `bigint`),
  `avg` as `numeric_div(sum, count)`, which is what `numeric_avg` and `int8_avg` compute, special
  values by Postgres's rules (any `NaN` → `NaN`, `+Inf` with `-Inf` → `NaN`), `sum` of no rows NULL,
  and `sum(int4)` overflow impossible in `bigint` (checked anyway). Floats: the engine's sum is
  exactly rounded; Postgres's heap result depends on row order, so float `sum`/`avg` are compared
  within a stated ulp bound, and that difference is documented. Float `min`/`max` equal the heap's
  except the sign of a zero when both `0.0` and `-0.0` are present (Postgres's own answer then
  depends on row order); documented. Every other aggregate equals the heap result exactly. Piece 7 adds the rest of ParadeDB's aggregate surface behind `Agg`.
- **Grouping.** `group_by` is a list of columns; a group key is the tuple of their values, NULLs
  grouping together (SQL `GROUP BY`), output as one row per group with the key tuple and the
  aggregate states, in no particular order. The foundation implements zero or one key; piece 7 the
  rest, without changing the signature.
- **Aggregates and MVCC.** Rows in ranges `all_visible` approved use the segment's values (equal to
  the row version's, by the HOT rule); every other candidate goes through `visible`. After the
  aggregate, the host rereads the index generation: unchanged, the result stands; only exclusions
  changed, it reruns the same aggregate over just the newly excluded rows inside approved ranges and
  removes them (only counts, exact integer and numeric sums, and count buckets subtract; min, max,
  float sums and averages, and any other bucket statistic rerun from scratch); a flush or merge, it
  recomputes, up to three times, then falls back to `visible` for every candidate; on a replica, any
  change cancels with 40001. `count` keeps its current, cheaper protocol.
- **`matches_only`** is `Pred` without leaves: no scoring, used for filter-only scans.
- **Oracle** (`oracle` feature): exhaustive evaluation of `Pred`, orders and aggregates with exact
  integer and decimal arithmetic and f64 scores, against which the conformance suite checks.

### The predicate plan (planner and executor)

- **One tree per table** from its restrictions, first put in negation normal form (`NOT` pushed to
  leaves by De Morgan and Postgres's own `negate_clause`), so every residual and every leaf appears
  only under AND/OR. `==>` restrictions become leaves; restrictions on covered columns that meet the
  pushdown rules become filters; everything else (uncovered columns, volatile expressions, sublinks,
  RLS quals, and a `NOT` that can't be pushed into a leaf or filter) is a **residual**, kept whole as
  one subtree.
- **Candidate generation.** The engine receives the tree with each residual subtree replaced by
  `True`. In negation normal form every residual sits under AND/OR only, so the engine's matches are
  a superset of the rows the full tree accepts. A tree whose index part then admits every row (for
  example `body ==> 'x' OR uncovered_col < 10`) is planned as a **matcher scan**: a sequential heap
  scan that evaluates each leaf with its `Matcher` and scores it with the index's statistics. It is
  exact and slow (an execution-class switch, `bitbm25.enable_matcher_scan`), chosen by cost or when
  nothing else applies. With no eligible index, `==>` still errors.
- **Whole-expression recheck.** The executor's qual list keeps the original restrictions (pushed
  ones included), with each `==>` replaced by a `PARAM_EXEC` parameter the scan sets for the current
  row: the leaf's three-valued result (from the engine for an index row, from the leaf's `Matcher`
  for an EvalPlanQual replacement row or a matcher-scan row). Postgres then evaluates every
  restriction whole, mixed ones such as `A OR R` included, with SQL's own semantics. Pushed filters
  only shrink candidates and drive ordering; nothing depends on trusting them. A refill continues the
  cursor until the plan stops asking.
- **Aggregate and count modes** (no heap fetch for all-visible rows) are planned only when the tree
  has no residual, including RLS quals; otherwise the ordinary Aggregate runs over the row scan.
- **Ordering** advertises pathkeys only for the keys the scan supplies, at most three keys before the
  implicit id: score alone, score then up to two columns, or up to three columns (score allowed as a
  later key). `ORDER BY score DESC, published_at DESC` then keeps
  `LIMIT` stopping the scan.
- **Plan state** is made of Postgres nodes (`copyObject`-able), never Rust pointers, so it survives
  prepared statements, plan caching and parallel workers.
- **Score binding.** `bitbm25.score(t.ctid)` binds at plan time to the scan of the range-table entry
  its `ctid` Var names, so several scored scans in one query (self-joins, partitions, several
  tables) are never ambiguous.
- **Selectivity and costs (0b).** Today the scan's cost is a placeholder (`rows * 0.01 + 1`,
  `pg/src/scan/plan.rs:295`) and `==>` has no selectivity function, so the planner guesses row
  counts above the scan, in joins especially. 0b gives `==>` a `RESTRICT` selectivity function
  that estimates from the index's document frequencies (via `CollectionStats`, without running the
  search), and costs every path the planner can choose between (pruned search, exhaustive search,
  filter-driven scan, column-ordered scan, matcher scan, count and aggregate modes) from the same
  estimates: segments to open, blocks expected to be scored, heap pages to fetch. Postgres then picks
  join orders and between our paths with real numbers. Piece 5 calibrates the constants against
  measured runs.
- **Index choice:** eligible indexes are found per leaf by expression matching on any index column
  (not only column 0), partial-index predicates must be implied, and conflicting analyzer settings
  between candidate indexes still error. Among eligible indexes, one covering every leaf and filter
  wins; then the smallest. **Switching a storage feature** without an error window: an index option
  `retired = true` (settable with `ALTER INDEX ... SET`, no rebuild) takes an index out of planning,
  so the documented switchover never has two conflicting indexes live: create the new index
  concurrently `WITH (retired = true)`, then in one transaction set `retired = false` on the new one
  and `retired = true` on the old one, then drop the old one concurrently. 0b owns the option; the README documents the procedure.
- **Leaves on different indexes** of one table, and `==>` under SQL `OR` mixed across indexes, are
  piece 3's; the representation above already holds them.

### Pending list, entry format 2

An entry carries every indexed column of the row in portable form (texts as UTF-8, arrays as counts
plus elements, typed values in the engine's `Value` encoding, NULLs marked), the descriptor
identity (base fingerprint and path count), and a CRC. Long values overflow to chains as today, one chain per long value, all owned
by the entry. An entry always fits one page: when the assembled entry would not, its values move to
overflow chains, largest first, until it fits. The flush threshold counts inline and overflow bytes. NULL-only rows are appended when the
index indexes every row. The in-memory pending segment is built with `add_row`.

### Gates

**Speed gate** (each piece before it merges; the dispatcher schedules gates so only one runs and no
other code-running session is active):
- **Paired runs.** Baseline (`main` at the piece's branch point) and candidate are built into the same
  container image and run alternately, at least 5 pairs, after an untimed warm-up each. Each run
  records every query's latency, not only qps. Before each run: `memory_pressure` normal and swap use
  not growing since the previous run, or the run is discarded.
- **Pass:** for every workload, the paired qps ratio's mean is at least 0.98 with its 95% bootstrap
  confidence interval above 0.95, and p99 latency within 110%. If an interval straddles, add pairs up
  to 10; still straddling is "inconclusive", reported to the user, not passed.
- **Size and build:** for an index configured as today (one field, positions off), index plus cache
  bytes at most 102% and paired build time at most 105% of baseline. Positions-on size and build time
  are reported on their own (the engine's own estimate is about 2x) beside pg_search's (which records
  positions by default); the qps and p99 rules alone decide whether positions default on. Each later
  piece's size check compares the same configuration before and after it.
- **Workloads:** today's eight (top 10 and count, OR and AND, 1 and 8 clients) on clean and churned
  heaps; plus, from the foundation on: a two-field index queried on its order field and on the other
  field; a sparse field (most rows NULL); a steady-insert run (pending list non-empty during queries);
  and a cold run (cache files removed and every backend new, since a running backend keeps its mapped
  segments). Each piece adds workloads for
  its features, compared with pg_search where pg_search has the feature, and reports ratios below 1.0
  in the README.
- **Engine benchmark:** a Wikipedia-sized segment opened and verified as the extension opens it,
  measuring top-k, count and phrase latency, plus pruning counters (blocks scored, blocks skipped).
  Pieces run it on every change; the container gate runs before merge.
- **Integration check:** at the end of each wave, `main` against the pre-foundation baseline.

**Correctness gate:**
- Conformance suite with the oracle for every addition; pruned equals unpruned bit for bit.
- Extension tests on 17 and 18 (in-backend, isolation, TAP, crash points for each new page-writing
  path, replicas).
- `t/030_lead_compat.pl` extended for each TIN construct a piece adds.
- **SQL oracle:** open-search-bench's independent Python oracle computes each leaf's matching ids and
  scores from the heap's texts into a temporary table; the same statement is then run by Postgres as
  a join against that table, with ordinary filters, sorts and aggregates over the heap. Results must
  equal the extension's (float sums within the ulp bound). Run on randomized tables with NULLs,
  NaN, ±0, infinities, negative and larger-than-precision numeric scales (`numeric(1,-100)`,
  `numeric(2,5)`), ranges, arrays, multiple collations, and concurrent updates.

### The pieces

Each piece gets its own spec (reviewed by Codex and Grok until aligned), a plan, and a session in its
own worktree.

| # | Piece | Scope | Owns |
|---|---|---|---|
| 0a | **Foundation: engine** | Format 7 (all sections, plain encodings), schema fingerprint, per-field statistics and bound scale, one-field fast path, position skipping, `Pred` with three-valued leaves and filters, field null masks, `SortKey` cursors with column pruning, exhaustive and bounded cursors with a shared threshold, weights, constant-score and dis-max execution with the frozen bound rules, unpruned enumeration for non-positive searches, `CollectionStats`, `Visibility::visible`, `aggregate` with `Count`/`Sum`/`Min`/`Max`/`Avg`, big-integer sums and zero or one group key, per-field k1/b and search analyzer, oracle, engine benchmark | `src/` |
| 0b | **Foundation: extension** | Multi-column index and opclasses (text, keyword, typed, jsonb, arrays, ranges), schema descriptor chain, pending entry 2, predicate plan (leaves, filters, residuals, matcher scan), pathkeys, score binding, aggregate mode for the 0a aggregates, SQL oracle and gate harness | `pg/`, open-search-bench gate harness |
| 1+2 | **Query language** | Phrases (`"..."`, `_`, `[...]`, `~N`, phrase prefix, regex phrase), hyphenated words, `NEAR`, `THEN`, `WITHIN`, span relations, positional filters; prefix, wildcard, fuzzy, `MATCHES`, `TO`, `*`; both `position_gaps` modes | `src/tin.rs`, `src/query.rs`, new `src/span.rs` |
| 6 | **Analysis** | Stopword lists, literal, regex, n-gram and edge n-gram, ICU, source-code, CJK dictionaries (cargo features), more stemmers, graphemes, `long_tokens` modes, query-time synonyms | `src/analyzer.rs`, new tokenizer modules |
| 7 | **Covering** | Column encodings, the full `Agg` surface (ParadeDB's aggregates, histograms, ranges, percentiles, cardinality, top hits), facets beside a top-k (`count(*) OVER ()` style), `GROUP BY` on several keys, multi-valued and range semantics, jsonb discovery limits | `src/column.rs` (new), aggregate paths, `pg/src/scan/agg.rs` (new) |
| 3 | **Query shape** | Leaves across indexes, `==>` under SQL `OR`, boost syntax `^N` and its SQL forms (positive, negative), constant score, disjunction-max (execution from 0a), `AT LEAST n OF` (its own pruned iterator in a new `src/msm.rs`), `ANY(ARRAY[...])`, query text from joined tables, scores summed across joined tables | `pg/src/scan/plan.rs`, `pg/src/scan/exec.rs`, `src/query.rs` (after 1+2 merges), `src/msm.rs` |
| 4 | **Functions** | Highlight and snippets (incl. statement-derived query), `tokenize`, `max_score`, `score_inspect`/explain, opt-in elision and `score_stop_words`, query-time k1/b (unpruned), more-like-this | `pg/src/sql.rs`, `src/highlight.rs` |
| 5 | **Execution and scale** | Parallel build, parallel scan (shared stats and threshold), partitioned tables (per-partition statistics as TIN, optional global via `CollectionStats`); heap fetches through Postgres 17's read-stream API in heap order with prefetch; covered-column output without heap fetches on all-visible pages (index-only, as Postgres's index-only scans); top-k over joins (late materialization, `LIMIT` pushed below foreign-key joins that can't drop or duplicate rows); `EXPLAIN` counters (segments, blocks scored and skipped, heap pages, cache-file hits); cost-constant calibration; cache prewarm after restart or failover; pending-list cost under steady inserts, background merging if the write benchmark calls for it; packaging | `pg/src/build.rs`, `pg/src/scan/exec.rs`, `pg/src/pending.rs`, packaging |

**Waves** (≤ 3 code-running sessions; gates serialized):
1. **0a and 0b** together. 0a first lands the contract v2 types with stub bodies (a day's work) so 0b
   compiles against them; 0b merges after 0a.
2. **Query language, Analysis, Covering.** Disjoint by the ownership above: 0a puts the phrase/span
   check and the per-block evaluation of `Pred`'s column filters behind separate functions in
   `src/scan.rs` (one three-valued evaluation of the whole tree, never an AND mask), and the pieces
   fill them from their own modules.
3. **Query shape, Functions.** Query shape owns `src/query.rs` after Query language merged; Functions
   only adds SQL functions and highlight.
4. **Scale,** after Query shape merges (both change `pg/src/scan/exec.rs`).

Piece specs for wave n+1 are written and reviewed while wave n builds.

## Scope map

Every row of the competitor matrix (`competitor-features.md` §2) and its owner:

| Matrix area | Owner |
|---|---|
| Tokenizers, filters, stemmers, stopwords, synonyms, CJK, n-grams, ICU, literal, regex, source code, graphemes, long tokens | 6 |
| Several text fields, JSON fields and sub-fields, arrays, range types, numeric/date/bool/uuid columns | 0a, 0b (shapes); 7 (semantics beyond the frozen table) |
| Phrases, slop, phrase prefix, regex phrase, proximity, spans, positional filters, prefix, wildcard, fuzzy, regex, term ranges | 1+2 |
| Boosts, negative boosts, constant score, disjunction-max, minimum-should-match, several predicates, SQL OR, query from joins | 3 |
| Highlighting, snippets, `tokenize`, `max_score`, score explanation, elision, query-time k1/b, more-like-this | 4 |
| Filters, sort by columns with tiebreakers, aggregates, facets, GROUP BY | 0a/0b (core), 7 (full surface) |
| Parallel build and scan, partitioned tables, write throughput, joins (MPP-style), cost model calibration | 5 (selectivity and costs: 0b) |
| Exact (unanalyzed) terms and term sets, match-all `*`, exists | 1+2 (`MATCHES`, `*`); keyword columns and `IS NOT NULL` (0a/0b) |
| Separate search analyzer, per-field k1/b | 0a/0b (schema and execution); 6 (the analyzers) |
| Composite fields (many columns as one field) | expression columns, e.g. `(title || ' ' || body)`; documented, no new work |
| Tokenizer preview, highlight byte offsets, several snippets, `maybe_quote` | 4 |
| Partitioning inside the index (`partition_by`, segment pruning) | 5 (segments clustered by a key; pruning from 0a's block summaries) |
| Segment and maintenance options, background merging, build progress, `CREATE`/`REINDEX CONCURRENTLY`, logical replication subscriber | 5 |
| ParadeDB's own query-string syntax (Tantivy) | non-goal: one query language (anti-goal); TINQL covers its operators |
| Sharding (Citus, Neki) | non-goal this round: single node; Citus compatibility is a later test, not a design input |
| Postgres 15 and 16 | non-goal (17 and 18, as today) |
| Hybrid vector search | non-goal (embedding work stream) |
| `ALTER INDEX` k1/b without rebuild at full speed | non-goal (speed constraint); query-time k1/b in 4 |

### What Postgres lets the extension optimize, and what it doesn't

- **Ours to define:** which paths exist and what they cost (`set_rel_pathlist_hook`,
  `create_upper_paths_hook`, `set_join_pathlist_hook` for join-aware top-k), selectivity of `==>`
  (operator `RESTRICT`/`JOIN` functions), custom scan and custom join execution, how and in what
  order heap pages are fetched (read streams, prefetch, visibility-map checks in batches), parallel
  workers and their shared memory, `EXPLAIN` output, and everything inside the engine: which term
  drives an AND, whether a filter or the search drives a scan (from block summaries), pruned versus
  exhaustive iteration, posting forms, row order, SIMD and memory layout. Segment bytes live in
  per-backend mapped cache files, outside `shared_buffers`, so their cache behaviour is the OS page
  cache's and ours.
- **Not ours:** the buffer manager and heap page layout (`CLUSTER` is the user's tool), other
  executor nodes' internals, the planner's join search beyond the paths we add (replacing the whole
  planner through `planner_hook` is possible but would make every query ours to break; not done), and
  how a managed provider configures Postgres.

## Decisions taken with the user

- Option C (close every gap); design order A (foundation first).
- Features that erode the speed advantage go behind switches (see "Feature cost and switches").
- TINQL is the only query language; no `tsquery` compatibility and no converter.
- Diagnostics designed for agents to unblock themselves.

## Left to the builder (foundation)

- Byte layouts of the field, column and descriptor sections and of pending entry 2; plain encodings.
- Where per-field statistics live for a fast `Search::new` (header or computed at open).
- Opclass names, support function numbers, parameter parsing, error messages.
- The bootstrap procedure and the ulp bound's exact value.

## Calls made without the user (check these)

- Positions on by default, conditional on the speed gate.
- Scores summed over matching predicate leaves; per-field statistics over non-NULL rows.
- Keyword ordering pushed down only under `C`/`POSIX` collation; equality under any deterministic one.
- Float `sum`/`avg` exactly rounded rather than heap-order dependent, compared within an ulp bound.
- Unconstrained `numeric` refused as a covered column.
- `ALTER INDEX` k1/b at full speed is a non-goal.
- The matcher scan defaults to on (it only runs queries that would otherwise error, so it can't slow
  today's workloads), behind `bitbm25.enable_matcher_scan`.
- jsonb `::numeric` casts never pushed down; typed jsonb sub-columns only for type-pure paths.
- Sharding and Postgres 15/16 are non-goals this round.
- Format 6 dropped without a reader.

## Revision 5: what changed and why

The user approved additive term weights on 2026-12-05, asked for by the Query shape spec
(`specs-wave34` 394e91a, "Foundation amendment"). It replaces 0a's first-occurrence rule in
`Query::positive_weighted` (and so `Query::Boost`'s doc). Repeated terms fold into one term with
the summed weight, on the one-leaf fast path as everywhere, so there is no speed cost. "One `==>`
on a one-field index scores exactly as today" now holds for every query that names each term once;
a query that repeats a term scores the repeat.

## Revision 4: what changed and why

Codex round 3 (NOT ALIGNED, 1 blocking): numeric scale made signed (`numeric(1,-100)`); a
`retired` index option so storage switchovers have no window where two conflicting indexes error.

Grok round 3 (NOT ALIGNED, 3 blocking): a constant leaf's bound is `max(c, 0)` with explicit AND/OR
and dis-max bound rules; one schema identity (base fingerprint plus discovered-path count), with the
search analyzer and per-field k1/b in the descriptor and `FieldSpec`; the size gate compares today's
configuration, positions-on size reported separately and the default decided by qps and p99. Minor:
stable right-hand sides pushed down, no "filter mask" wording left, every error has a HINT, one
error payload type, logical replication tested in piece 5, jsonb discovery sealed per row, `EXPLAIN`
always names unpushed restrictions.

Codex round 4 (NOT ALIGNED, 1 blocking): the negative-AND bound exception removed (it could
under-bound an enclosing OR); switchover creates the new index retired and flips both flags in one
transaction. Grok round 4: ALIGNED; its notes applied (one schema identity named everywhere,
numeric scale cases in the SQL oracle).

## Revision 3: what changed and why

User direction: features that erode the speed advantage go behind switches with a defined lifecycle
(new section "Feature cost and switches"; the 2% tolerance stated in the anti-goals); the product
should be as simple to adopt as built-in full-text search (new section "How people use it", packaging
in piece 5); TINQL as the only query language, with no `tsquery` compatibility, as in TIN; and the query optimizer
deserves work, not only storage (selectivity function and real costs in 0b; read streams, index-only
output, join-aware top-k, `EXPLAIN` counters, calibration and prewarm in piece 5, renamed "Execution
and scale"; a section on what Postgres lets an extension optimize); and diagnostics designed so AI
agents can unblock themselves (new cross-cutting section: full use of Postgres's error fields, stable
error ids with a docs page each, structured engine errors in contract v2, `jsonb` inspection
functions). Codex round 2
(NOT ALIGNED, 7 blocking): field null masks and three-valued search leaves; negation normal form,
whole residual subtrees and whole-expression recheck through per-row parameters; `Decimal` with
specials and big-integer sums finalized through Postgres's public numeric functions; jsonb defined by
`#>>` with type-purity for typed sub-columns and descriptor ancestry; exhaustive and bounded cursors,
threshold only from k distinct accepted rows directly under `LIMIT`; weights, constant score and
dis-max bounds and unpruned enumeration frozen, execution moved to 0a; `group_by` as a list; search
analyzer and per-field k1/b in the schema; every remaining matrix row mapped or given a disposition;
sort-key count made consistent; cold gate with fresh backends.

Grok round 2 (NOT ALIGNED, 6 blocking; most overlapped Codex's): no pre-score filter mask (the
whole `Pred` is evaluated per block); aggregate repair subtracts only counts, exact sums and count
buckets, the rest reruns; `-0.0` kept; `CollectionStats` extended per field; the bounded threshold is
a full sort tuple; wide pending entries overflow values until one page holds the entry; segments
missing later-discovered jsonb paths read NULL; f64 accumulation of leaf scores; one-field lexicon
keys omit the field number; the analyzer callback gains a position increment; plan state as
Postgres nodes.

## Revision 2: what changed and why

Builder check: foundation builds real column data; which rows are indexed; positions fallback;
gate noise. Codex and Grok round 1 (both NOT ALIGNED): `Visibility::visible` and an aggregate
staleness protocol (counts alone can't support sums or min/max); one predicate tree with three-valued
logic, residuals, kept heap quals and a matcher scan (separate text/filter parts lost SQL OR and
EvalPlanQual); scores summed over matching leaves and per-field statistics over non-NULL rows
(matches TIN and today's scores); per-field bound scale and a one-field fast path (a single ratio
could under-bound); positions model with gaps, extents, overlaps and O(1) skipping (positions are
read in today's lookup); a shared threshold and `CollectionStats` for parallel scans, and score binding
by range-table entry; frozen logical types, NaN, ±0, numeric, infinities, collations, aggregate
result types; sort keys with NULL placement and tiebreakers; a durable schema descriptor with
fingerprints; arrays, JSON paths, ranges and the rest of the matrix mapped to pieces; paired A/B
gates with confidence intervals, swap checks and extra workloads; an independent SQL oracle;
foundation split into engine and extension and given `src/scan.rs` and `src/query.rs`; Scale after
Query shape; corrected `amoptionalkey`/`amsearchnulls` and HOT wording.
