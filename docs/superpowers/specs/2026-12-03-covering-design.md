# Piece 7: Covering (column encodings, the full aggregate surface, facets, arrays and ranges)

Date: 2026-12-03. Revision 8 (after review rounds 1 to 5, two coordinator scope items and a stand-in review; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation"), and uses the names of 0a's plan (`docs/superpowers/plans/2026-12-03-foundation-engine.md`
on `found-engine-0a`) and 0b's plan (`docs/superpowers/plans/2026-12-03-foundation-extension.md` on
`found-ext-0b`). Wave 2, built beside pieces 1+2 (Query language) and 6 (Analysis).

Sources. ParadeDB 0.27 docs `docs/reference/aggregates/*`, `docs/reference/filtering/*`,
`docs/reference/full-text/top-k.mdx`, `docs/reference/indexing/*`, its regress tests
(`pg_search/tests/pg_regress/*`), and Tantivy's `src/aggregation/*` and `columnar/*` (all under
`_ext/`), cited [pdb-x] as in `competitor-features.md` §5. TIN has no covering features ([ps-shapes]:
it combines with btree indexes), so ParadeDB is the bar.

## Intent

The foundation makes the index covering: typed, keyword, jsonb, array and range columns stored in
row order with block summaries, filters evaluated inside the scan, column sort keys, and `count`,
`sum`, `min`, `max`, `avg` with zero or one group key. This piece adds the rest of what ParadeDB
does inside its index, as plain SQL pushed down (foundation anti-goal: no second DSL): every SQL
aggregate ParadeDB pushes, the equivalents of every `pdb.agg` bucket and metric, facets beside a
top-k, `GROUP BY` on several keys and on bucketing expressions, array and range operators, jsonb
discovery limits, and compact column encodings. Everything stays **exact**: where ParadeDB
approximates (`cardinality`, `percentiles`, truncated `terms`), we compute the exact SQL answer.

## Goals

1. Every aggregate ParadeDB pushes down ([pdb-agg] overview: `COUNT, SUM, AVG, MIN, MAX, STDDEV,
   VARIANCE, BOOL_AND, BOOL_OR, ARRAY_AGG, STRING_AGG`, `DISTINCT` forms, `FILTER`, `GROUP BY`,
   `HAVING`) runs in the index, with results equal to Postgres's over the heap; the one exception is
   float `stddev`/`variance`, which stay in Postgres (non-goals).
2. Each `pdb.agg` type has a plain-SQL form that runs in the index (mapping table below).
3. Facets beside a top-k in one statement (`agg OVER ()`), computed over all matches while the
   top-k still prunes.
4. Arrays and ranges filter, sort (ranges) and facet with Postgres's semantics.
5. Column storage at least as compact as plain for every column, smaller for typical int, date,
   timestamp and keyword data; no filter or sort slower than with plain encoding.

## Non-goals

- Approximate aggregates (HyperLogLog, DDSketch). The anti-goal forbids approximation; exact
  answers are offered instead and their cost reported.
- Window functions other than an empty `OVER ()`; `ROLLUP`, `CUBE`, `GROUPING SETS`; grouping by
  `LATERAL unnest(...)` elements, which is an aggregate over a join and so piece 5's (counts of
  elements are `bitbm25.facet`, below); `ORDER BY` an array column. These
  run in Postgres above the scan, exactly, without pushdown.
- Float `stddev`/`variance`: Postgres's value is its row-order Youngs-Cramer recurrence, which the
  engine can't reproduce, and the foundation allows a float difference only for `sum`/`avg`; they
  run in Postgres over our row scan (Int and Numeric moments are pushed and exact).
- `percentile_cont` over `interval`; `mode()`; `date_trunc` on `timestamptz` (it depends on the
  session time zone, which the engine does not model).
- Aggregates over joins (piece 5's join-aware work).

## Anti-goals

- Any aggregate whose result can differ from Postgres's beyond the foundation's float rule
  (float sums within the stated ulp bound; `-0.0`/`0.0` sign in min/max).
- A planner path that wins on cost but runs out of memory: every unbounded state has a budget.
- Slower filters or top-k from a new encoding.

## SQL surface pushed down

Everything here is planned by 0b's aggregate mode (`pg/src/scan/agg.rs`, `create_upper_paths_hook`
at `UPPERREL_GROUP_AGG`) and extended by this piece. Its conditions stay 0b's: one base rel, our
scan, no residual (RLS included). Each argument is a covered column (or a jsonb sub-column the
foundation's purity rule allows), unless stated.

| SQL | Kinds | Result |
|---|---|---|
| `count(*)`, `count(col)`, `sum`, `avg`, `min`, `max` | 0a's | 0a's finalization |
| `count(DISTINCT col)`, `sum(DISTINCT col)`, `avg(DISTINCT col)` | all scalar kinds (sum/avg: Int, Float, Numeric); Keyword only under a deterministic collation (the frozen equality rule), else not pushed | exact; equality by `pg_eq` (NaN = NaN, `-0.0` = `0.0`) |
| `bool_and`, `bool_or`, `every` | Bool | exact |
| `stddev`, `stddev_samp`, `stddev_pop`, `variance`, `var_samp`, `var_pop` | Int, Numeric | equal to Postgres's (finalized by Postgres, below) |
| `percentile_cont(f)` and `percentile_cont(f[])` `WITHIN GROUP (ORDER BY col)` | Int, Float, Numeric (cast to float8, as Postgres does) | equal to Postgres's |
| `percentile_disc(f)` and `(f[])` `WITHIN GROUP (ORDER BY col)` | every orderable kind; Keyword only under `C`/`POSIX` collation (the frozen ordering rule) | equal to Postgres's |
| `array_agg(col [ORDER BY keys])`, `string_agg(keyword_col, const [ORDER BY keys])` | all; string: Keyword; a Keyword `ORDER BY` key only under `C`/`POSIX` collation (the frozen ordering rule) | `array_agg` keeps NULL inputs, `string_agg` skips them, as Postgres; equal when `ORDER BY` is total (otherwise Postgres's order is unspecified too) |
| `(array_agg(col ORDER BY keys))[1:n]` | all; keys may include `bitbm25.score(ctid)` | top hits: a bounded heap of n per group; several fields are several such slices with the same total `ORDER BY` (end it with a unique column) |
| `agg(...) FILTER (WHERE p)` | any of the above | `p` must push down whole (leaves and filters) |
| `bitbm25.facet(col [, top int])` (new aggregate, below) | Keyword, Int, Bool, Date, Timestamp(Tz), Uuid, and arrays of those | `jsonb` of value counts |

`GROUP BY` takes **any number** of keys, each one of:

- a covered column of kind Int, Float, Numeric, Bool, Uuid, Date, Timestamp, TimestampTz, Keyword
  (only under a deterministic collation, the frozen equality rule) or Range (equality by `pg_eq`;
  ranges by `range_eq`; NULLs group together), or a multi-valued
  column (whole-array equality, Postgres's `array_eq`, NULL elements equal to each other; each
  element canonicalized as scalar keys are, one NaN, `-0.0` as `0.0`, numerics by value; keyword
  arrays only under a deterministic collation, as for scalar keywords, and the same rule holds for
  the array `=`, `<>`, `@>`, `<@` and `&&` filters this piece lifts from 0b's `MultiValuedColumn`
  residual);
- `date_bin(const interval, col, const origin)` on `timestamp` or `timestamptz` (the stride has no
  months, as Postgres requires);
- `date_trunc(const text, col)` on `timestamp`, for the units `microseconds`, `milliseconds`,
  `second`, `minute`, `hour`, `day`, `week` (ISO, Monday), `month`, `quarter`, `year`, `decade`,
  `century`, `millennium` (Postgres's: centuries and millennia start at year 1, so `date_trunc
  ('century', '2000-06-01')` is `1901-01-01`); `col::date` and `date(col)` on `timestamp`;
- `width_bucket(x, const, const, const)` only when Postgres resolved the `float8` overload (checked
  by function OID), `x` a Float column or `int_col::float8`;
- Tantivy's histogram key `floor((x - o) / i) * i + o`, and its parts `floor((x - o) / i)` and
  `floor(x / i)`, with `o`, `i` constants and `x` a Float column or `int_col::float8`, in IEEE
  arithmetic as Postgres's `float8mi`, `float8div`, `dfloor`, `float8mul`, `float8pl` compute it;
  and `col / const`, `(col - const) / const` on Int (Postgres's integer division, truncating
  toward zero);
- `coalesce(key, const)` over any of these (ParadeDB's `missing`).


Each expression is computed in the engine exactly as Postgres 17 and 18 compute it, ±infinity and
the rows on which Postgres raises an error included (the cause list is closed: division by zero
`22012`, including `float8` division, which Postgres's `float8div` raises rather than returning an
infinity; integer or float overflow `22003`; a NaN `width_bucket` operand `2201G`, its lower bound
equal to its upper bound, an infinite bound, or a count not positive `2201G` (reversed bounds are
valid and give descending buckets, computed as `float.c`'s `width_bucket_float8` does, including its
halved arithmetic when the bound difference overflows); a timestamp or date result out of range,
including a `date_bin` stride or result outside `i64` microseconds, `22008`; a `date_bin` stride that is not positive, or an infinite origin or stride, `22008` (an infinite
source timestamp returns itself before any check, as `timestamp.c` does, so that row never
raises); each with the primary message Postgres's function raises for that
case): the engine returns `Diagnostic::Refused { id:
"pushed-expression-error", values: [("cause", "division-by-zero" | "nan-operand" |
"out-of-range" | ...), ("function", ..)] }`, engine terms with no Postgres concept, and the host
maps each cause to the SQLSTATE and primary message Postgres raises for it (`22012` "division by
zero", `2201G` "operand, lower bound, and upper bound cannot be NaN", ...), adds a HINT saying the
pushed `GROUP BY` expression raised it on a stored value, as Postgres would on that row, and ends
the HINT with the id. The SQL oracle's tables hold ±infinity, NaN and zero divisors so any
divergence is caught. `HAVING`, `ORDER BY` and `LIMIT` over the groups run in Postgres above our
path. A query outside these forms takes Postgres's ordinary aggregation over our row scan, and
`EXPLAIN` always names the rule that stopped it (the foundation's diagnostics rule; 0b's `Rule`,
with new variants `AggregateUnsupported(name)` and `GroupKeyUnsupported`), with a NOTICE as well
under `planner_warnings`. Columns of types outside the frozen kind table (`time`, `timetz`, ...) and
cross-type comparisons stay residual; ParadeDB pushes both, which is recorded as a difference.

**Cost and memory.** Our aggregate and window paths are costed in `pg/src/scan/agg.rs` where they
are created, from the estimated matches and, for groups and distinct states, from Postgres's own
`estimate_num_groups` over the key columns (its multi-column estimate), and for `array_agg` and
`string_agg` from `pg_statistic`'s average width times the estimated rows. When the estimated state
exceeds `work_mem`, the path is not offered and Postgres's own (spilling) aggregation runs instead.
At run time the engine charges every state to the budget passed to `aggregate_by` (the host
always calls `aggregate_by`, even for one key, never 0a's unbudgeted `aggregate` wrapper); the host
passes
four times `work_mem`, so an estimate that was low by up to four times still completes, and past it
the engine returns `agg-memory-exceeded` before any output. (Since 2026-12-24 the host calls
`aggregate_spilling`, which past the budget writes the rows to Postgres's temporary files and makes the
groups from them, a part at a time. A statement with a `==>` in a FILTER is offered the path whatever the
estimate says, since Postgres can't run it.)

### Facets beside a top-k

```sql
SELECT id, title, count(*) OVER () AS total, bitbm25.facet(category) OVER () AS by_category
FROM docs WHERE body ==> 'postgres' AND price < 100
ORDER BY bitbm25.score(ctid) DESC LIMIT 10;
```

An aggregate with an empty `OVER ()` in a statement **without `GROUP BY`**, whose scan is ours, has
no residual, and has a `LIMIT` (not `WITH TIES`), is computed by the engine over **all** rows the
scan matches (Postgres's meaning: the window sees every row before `LIMIT`), while the rows
themselves come from the bounded cursor with `k = LIMIT + OFFSET` (the foundation's rule), so the
top-k still prunes. With `GROUP BY` the window runs over groups, and without a `LIMIT` nothing is
gained, so both run Postgres's WindowAgg as usual. Implementation: a `create_upper_paths_hook` path at `UPPERREL_WINDOW` in
`pg/src/scan/agg.rs` whose scan runs `Search::aggregate_by` once with the same budget as above
(same snapshot, the foundation's aggregate visibility protocol) and then the bounded cursor, emitting the facet values as constant
columns. Allowed inside `OVER ()`: every aggregate above that Postgres accepts as a window function
(not the ordered-set ones). With a residual, or any non-empty window, Postgres's WindowAgg runs as
usual (exact, unpruned).

### `bitbm25.facet`

The one new SQL function, an ordinary aggregate (it works without the index, too, as any
aggregate does): `bitbm25.facet(anyelement) RETURNS jsonb` and `bitbm25.facet(anyelement, top
int)`. It returns `{"buckets": [{"key": v, "count": n}, ...]}` ordered by count descending, then
key ascending (text keys are identified and ordered by their **bytes**, whatever their collation,
array elements included, so two strings a nondeterministic collation calls equal are two buckets
in both implementations; Postgres's btree order for the
other kinds; the same rule inside and outside the index, so both implementations agree), at most
`top` buckets. A bucket's count is the
number of rows holding that value; an array input counts a row once in the bucket of each distinct
non-NULL element it holds (ParadeDB's `terms` on arrays, [pdb-agg] terms "each element counts";
Tantivy counts documents per term). The result is `{"buckets": [...], "other": n, "null": n}`:
`"other"` is the sum of the counts of the buckets past `top` (Elasticsearch's
`sum_other_doc_count`; 0 when `top` is omitted, which means every bucket), so a row can count in
several buckets and in `"other"`; `"null"` is the number of rows whose input is NULL. NULL elements
are ignored, and `'{}'` and `'{NULL}'` add to neither the buckets nor `"null"`. Keys are rendered by the
type's output function. It replaces `pdb.agg('{"terms": ...}')`, and is exact (no
`segment_size` error).

### Mapping from ParadeDB's `pdb.agg`

| `pdb.agg` type ([pdb-agg], Tantivy `agg_req.rs`) | SQL here |
|---|---|
| `terms` (size, order, missing) | `GROUP BY col` with `count(*)` `ORDER BY 2 DESC LIMIT n`, or `bitbm25.facet(col, n)`; `missing` is `coalesce(col, v)` |
| `terms` over array elements with sub-aggregations | `LATERAL unnest(col)` grouping: an aggregate over a join, piece 5's; counts alone are `bitbm25.facet(col)` |
| `multi_terms`, `composite` | `GROUP BY k1, k2 [ORDER BY k1, k2 LIMIT n]`, paginated by a row comparison on the keys |
| `histogram` (interval, offset) | `GROUP BY floor((col::float8 - offset) / interval) * interval + offset` (Tantivy's key) |
| `extended_bounds`, `hard_bounds` | a `WHERE col BETWEEN ...` filter, and `generate_series` for empty buckets |
| `date_histogram` `calendar_interval` (which Tantivy lacks) | `GROUP BY date_trunc('month', ts)` (or `quarter`, `year`, ...) on `timestamp` |
| `min_doc_count: 0` (empty buckets) | a `generate_series` of bucket keys `LEFT JOIN`ed to the pushed aggregate, in Postgres (only bucket keys flow) |
| `date_histogram` (fixed_interval, offset) | `GROUP BY date_bin(interval, col, origin)` |
| `range` (from, to) | `count(*) FILTER (WHERE col >= a AND col < b)`, one per bucket; an open bucket drops its missing side (`col < b`, `col >= a`) |
| `filter` | `agg FILTER (WHERE ...)` |
| `avg`, `sum`, `min`, `max`, `value_count`, `stats` | `avg`, `sum`, `min`, `max`, `count(col)` |
| `extended_stats` | `stddev_*`, `var_*` |
| `percentiles` (DDSketch, approximate) | `percentile_cont(ARRAY[...]) WITHIN GROUP (ORDER BY col)` (exact) |
| `cardinality` (HLL, approximate) | `count(DISTINCT col)` (exact) |
| `top_hits` (sort, size, fields) | `(array_agg(col ORDER BY keys))[1:n]`, one slice per field |
| `GROUP BY DATE(ts)` (ParadeDB's SQL pushdown) | `GROUP BY ts::date` or `date(ts)` on `timestamp` |
| facets `pdb.agg(...) OVER ()` | `agg OVER ()`, `bitbm25.facet(col) OVER ()` |

## Arrays and ranges

Multi-valued columns (arrays of a scalar kind, foundation "The index shape"). Filters pushed down
with Postgres's semantics, three-valued (`Tri`), constants of the element type:

| SQL | TRUE when | UNKNOWN when |
|---|---|---|
| `c op ANY(col)`, op a default btree operator (0a's `Cmp`/`In` on a multi column already evaluate this; the planner maps the SQL with `op` mirrored: `7 < ANY(col)` is `Cmp { op: Gt, value: 7 }`) | some non-NULL element `e` has `c op e` | no element gives TRUE and (some element is NULL, or `c` is NULL and the array is not empty) |
| `c op ALL(col)`, mirrored the same way (`7 < ALL(col)` is `ArrayAll { op: Gt, value: 7 }`) | every element gives TRUE (vacuously on `'{}'`, even when `c` is NULL) | no element gives FALSE and (some element is NULL, or `c` is NULL and the array is not empty) |
| `col && const` | some non-NULL element equals some element of `const` | `const` is NULL (otherwise never: NULLs never match) |
| `col @> const` | every element of `const` equals some element of `col`; a NULL element of `const` matches nothing, so it makes the result FALSE | `const` is NULL (otherwise never) |
| `col <@ const` | the same with the sides swapped | `const` is NULL (otherwise never) |
| `col = const`, `col <> const` (whole array) | element-wise equal with equal dimensions, lengths and lower bounds, NULL elements equal to NULL elements and unequal to anything else (Postgres's `array_eq`; stored arrays are one-dimensional from 1, so a constant of another shape is FALSE for every non-NULL row, and `'{}'` equals only `'{}'`); `<>` is its negation | `const` is NULL (otherwise never) |
| `col IS NULL` | the array itself is NULL (`'{}'` is not NULL) | never |

A NULL array is UNKNOWN for every operator but `IS [NOT] NULL`. Arrays with more than one dimension
or a lower bound other than 1 are refused at insert by 0b's row conversion with a new id,
`array-shape-unsupported` (22023), so element order is the stored order. The array operators other than 0a's `Cmp`/`In`/`Overlaps` evaluate row by row in the
visited blocks.

These truth values are Postgres's own, not a simplification: `array_contain_compare` (behind
`@>`, `<@` and `&&`) treats a NULL element as matching nothing and returns a boolean, and `array_eq`
treats two NULL elements as equal and a NULL against a value as unequal, also returning a boolean
(`src/backend/utils/adt/arrayfuncs.c`); only a NULL argument makes these strict operators NULL. The
SQL oracle checks `ARRAY[1,2] @> ARRAY[1,NULL]` (FALSE) and `'{1,NULL}' = '{1,2}'` (FALSE).

Aggregates over a multi-valued column: `count(col)` (non-NULL arrays) and `bitbm25.facet` (elements)
push down; `min`/`max`/`sum`/`avg` over an array column do not (Postgres's array ordering, rarely
wanted) and run in Postgres. 0a refuses multi-valued and range columns as sort keys, group keys and
aggregate inputs ("piece 7 defines them"); this piece defines them as written here.

Range columns. 0a pushes `&&`, `@>` (range or element) and `<@` with a constant. This piece adds,
with Postgres's range semantics (empty ranges, infinite and exclusive bounds):
`<<`, `>>`, `&<`, `&>`, `-|-`, `=`, `<>`, `<`, `<=`, `>`, `>=` (by `range_cmp`), `isempty(col)`,
`lower_inf(col)`, `upper_inf(col)` (FALSE for an empty range, as Postgres), and
`lower(col)`/`upper(col)` compared with a constant of the element type (NULL for an empty range or
an infinite bound, as Postgres returns). All are strict,
three-valued: a NULL range column makes each of these tests UNKNOWN, and so does `lower(col) op c`
when `lower(col)` is NULL, so `NOT isempty(col)` or `NOT (lower(col) < 5)` never keeps such a row.
None of these range tests uses a block-summary shortcut: 0a's code records no summary for range
columns (`column.rs` leaves range min and max `Null`), so `&&`, `@>` and `<@` also evaluate row by
row in the visited blocks. `count` and `GROUP BY` (by `range_eq`) over a range column push down (Postgres has no `min` or
`max` over ranges). `ORDER BY` a
range column, as any of the three sort keys, uses `range_cmp` (empty first, then lower bounds, then
upper bounds, an infinite bound outermost and, at equal values, an inclusive lower bound before an
exclusive one and an exclusive upper bound before an inclusive one). This piece makes `value::pg_cmp`
order ranges by that rule (0a's returns `None` for ranges, which `cmp_values` in `src/lib.rs` would
read as a tie). Range columns have no block summary, so **a range column as the first sort key
prunes no blocks**: `Scan::block_after` treats a sort key of kind `ColumnKind::Range` as unprunable,
by kind, not by a `Null` summary (0a's code reads a range's missing summary as a NULL best, which
under `NULLS LAST` would skip the block; testing for `Null` instead would also stop all-NULL scalar
blocks from pruning) and the scan keeps a bounded heap over every match. As a second or third key it only breaks
ties, and the first key prunes as usual. That
is exact; it is slower than a scalar column sort, and the workloads measure it.

### `numrange` (moved here from 0b, whose ruling R5 refuses it)

0a's contract fixes one numeric scale per column (`ColumnKind::Numeric { scale }`), and
`numrange`'s subtype is unconstrained `numeric`, so it has none. The foundation promises range
types, so this piece adds it:

- **Kind and values.** A new column kind `ColumnKind::NumericAny` (kind tag 10 in `column.rs`'s
  table; its range form is 26, so `kind_of`'s `17..=25` becomes `17..=26`, and a bare 10 outside a
  range is refused; 0b's `kind_out`/`kind_in` in `pg/src/descriptor.rs` learn the new kind) (0a's `ColumnKind` is
  `#[non_exhaustive]`), used only inside `ColumnKind::Range(Box::new(ColumnKind::NumericAny))`. Each bound is a
  `Value::Numeric(Decimal)` carrying **its own** scale: `Decimal::Finite { digits, scale }` with
  `scale` the value's display scale (so `[1.50,2)` reads back as `[1.50,2)`), `PosInf`/`NegInf`
  for numeric infinities (finite bounds in range terms, distinct from an unbounded side) and `NaN`
  as Postgres stores it. No rescaling happens anywhere.
- **Limit.** A bound whose digits at its display scale (the digit count of `numeric_out`'s text,
  as 0b's `rescale` converts) exceed 38 does not fit `Decimal::Finite` with no rescaling (`1e50`
  needs 51); `numeric` constants that wide stay residual; the row is refused at insert by 0b's row conversion with
    a new id, `numrange-too-wide` (22003), whose HINT says the index stores numrange bounds of up to
    38 digits at their display scale and that an expression column rounding the bounds is the way to index
  wider ones (0a's `value-out-of-range` is about encodings, so its HINT would mislead). Extending `Decimal` to arbitrary size would change the frozen contract, so it is a call
  (below).
- **Storage.** Under `PLAIN` each bound is i128 digits, an i16 scale and a specials byte, plus the
  range flags byte, as 0a stores ranges. `PACKED` does not apply (per-value scales).
- **Comparison.** Bounds compare by exact decimal value across scales (`1.0 = 1.00`), with
  `-Infinity < finite < +Infinity < NaN` as the frozen table says; the comparison never multiplies
  into overflow (integer parts first, then fractions). `range_eq`, `range_cmp`, grouping and
  `DISTINCT` use that value order; a group's output key is its lowest-id row's value, so its
  display scale may differ from the heap's choice, as 0a documents for `-0.0`.
- **Block summaries:** none, as for every range kind; a numrange sort key as the first key prunes
  no blocks.
- **Operators** are exactly the other range kinds': `&&`, `@>` (range or `numeric` element),
  `<@`, and this piece's `<<`, `>>`, `&<`, `&>`, `-|-` (for a continuous subtype, adjacent when the
  two bounds are equal in value and exactly one is inclusive), `=`, `<>`, `<`, `<=`, `>`, `>=` by
  `range_cmp`, `isempty`, `lower_inf`, `upper_inf`, `lower`/`upper` against a `numeric` constant;
  `count`, `GROUP BY` and `ORDER BY` as for other ranges. The constant side may be any
  `numeric` (its own scale), which meets the foundation's "column's own type" rule.

## jsonb discovery limits

The foundation fixes the rule (a path over a limit is never added; a row's paths are discovered
before its entry is sealed); this piece sets the limits: **depth 20** (ParadeDB's, Tantivy
`JSON_DEPTH_LIMIT`) and **1,000 discovered paths per index**. They are constants beside
0b's path discovery (`json_paths` in `pg/src/row.rs`). A path past either is never added; `==>` on it, or a filter on it, stays
residual, with EXPLAIN and `planner_warnings` naming rule `JsonPathNotIndexed` and the HINT to
index the expression `((meta->>'k'))` as its own column. Keys are matched exactly (no dot
expansion: ParadeDB's `expand_dots` has no meaning when a path is a list of keys).

## Engine

All in `src/agg.rs`, `src/column.rs`, `src/pred.rs` and `src/value.rs` unless stated.

- `Agg` (0a, `#[non_exhaustive]`, `Clone` only since 0a dropped `Copy`; this piece also drops `Eq`,
  since `Percentile` holds `f64`s) gains: `CountDistinct(u16)`, `SumDistinct(u16)`,
  `AvgDistinct(u16)`, `BoolAnd(u16)`, `BoolOr(u16)`, `Moments(u16)` (count, exact Σx and Σx² as `BigSum`; Int and
  Numeric only), `Percentile { col, fractions: Vec<f64>,
  cont: bool }`, `Collect { col, order: Vec<SortKey>, limit: Option<usize> }` (array_agg and top
  hits; `SortKey::Score` allowed), `Facet { col, top: Option<u32> }`, and
  `Filtered(Box<Agg>, Pred)`. `AggState` (non-exhaustive) gains the matching fields: `distinct:
  Option<u64>`, `moments: Option<(Sum, Sum)>`, `bools: Option<(bool /*any true*/, bool /*any
  false*/)>` (with `count` of non-NULL inputs, so `bool_and`/`bool_or` are NULL, TRUE or FALSE
  exactly), `percentiles: Vec<Value>`, `values: Vec<Value>`, `buckets: Vec<(Value, u64)>`.
- `GroupKey { Column(u16), DateBin { col, stride_us, origin_us }, DateTrunc { col, unit },
  ToDate(u16), WidthBucket { col, low, high, count }, FloorDiv { col, sub, div, scale_back: bool },
  IntDiv {
  col, sub, div, width: IntWidth /*the column's int2, int4 or int8, so overflow raises where Postgres's does*/ }, Coalesce(Box<GroupKey>, Value) }` and `Search::aggregate_by(&self, aggs:
  &[Agg], keys: &[GroupKey], budget_bytes: usize, vis) -> io::Result<AggOutput>`. 0a's frozen
  `aggregate(aggs, group_by: &[u16], vis)` stays as is and calls it with `Column` keys and no
  budget limit.
- An array constant that is not one-dimensional from 1 is decided by the planner (FALSE for every
  non-NULL stored row, UNKNOWN for NULL), so `ArrayOp` never sees one.
- **Exact selection with bounded memory.** `Percentile` uses radix selection over the column's
  order-preserving key bits: one pass builds a 2^16-bucket histogram of the matching rows' values,
  the next collects only the buckets holding each wanted rank (for `percentile_cont`, rank
  `floor(f·(n−1))` and, when `f·(n−1)` is not an integer, the next one, which may sit in the next
  bucket; with `n = 1`, `f = 0` or `f = 1` only one rank is read), repeating while a bucket is over
  budget. `CountDistinct` over a dictionary-coded keyword column marks codes in a bitset per segment
  (codes are local to a segment's column section), then adds each marked code's bytes to one set
  across segments, so a value present in several parts counts once; a `PLAIN` keyword column
  hashes the bytes; other kinds use a hash set keyed by the value's
  canonical `pg_eq` form (one NaN, `-0.0` as `0.0`). Every state
  is charged against `budget_bytes`; over it, the engine returns `Diagnostic::Refused { id:
  "agg-memory-exceeded" }` before any output.
- **Percentile arithmetic** replicates Postgres's `percentile_cont_float8_final` (row numbers from
  `f·(n−1)`, interpolation `lo + (hi − lo)·(pos − floor(pos))` in f64) and
  `percentile_disc_final`; the result is a `Value`. A group with no input gives NULL; a fraction
  outside `[0, 1]` raises `22003` with Postgres's message when a non-empty group is finalized, as
  Postgres does. `string_agg` is pushed only with a non-NULL constant delimiter. A radix bucket
  whose values are all equal is emitted whole once it can't be split further.
- **MVCC repair** (foundation "Aggregates and MVCC"): only counts, exact (non-distinct) Int and
  Numeric sums, and `Facet` buckets subtract, and `AggOutput::subtract` matches groups by the whole
  key tuple (0a's matches the first key only, enough for its one key). A `Facet` state keeps every
  bucket; `top` is applied only when the result is produced, after any repair, so `"other"` stays
  right; `Filtered(x)` follows `x`; `subtract` fails closed (returns `InvalidInput`, so the host
reruns) whenever a state carries distinct values, moments, percentiles, collected values or
bools, as 0a's already does for min, max and float sums; every other new state
  (`CountDistinct`, `SumDistinct`, `AvgDistinct`, `Moments` (Int and Numeric only), `Percentile`, `Collect`, `BoolAnd`,
  `BoolOr`) reruns.
- **Filters:** 0a already evaluates `Cmp`, `In` and `RangeOp::Overlaps` on a multi column with
  `= ANY` / `&&` semantics, Null constants included; this piece maps the SQL to them and adds
  only what 0a lacks. `Filter` (0a, non-exhaustive) gains `ArrayAll { col, op: CmpOp, value }`,
  `ArrayOp { col, op: ArrayOp, values: Vec<Value> }` with `ArrayOp { Overlaps, Contains,
  ContainedBy, Equals }`, `RangeCmp { col, op: CmpOp, value }`, `RangeBound { col, upper: bool,
  op: CmpOp, value }` and `RangeTest { col, test: RangeTest }`; `RangeOp` gains `Left` (`<<`),
  `Right` (`>>`), `NotRight` (`&<`), `NotLeft` (`&>`) and `Adjacent` (`-|-`). Each evaluates three-valued in `filter_block` (0a's seam in
  `src/scan.rs`), which dispatches to `src/column.rs`.
- **Oracle:** 0a's oracle now delegates filter truth to `value::filter_truth(f, row_values) ->
  Option<bool>` (in `src/value.rs`) and aggregates to `agg::reference(rows, schema, aggs,
  group_by)` (in `src/agg.rs`), both behind `cfg(any(test, feature = "oracle"))` (0a's commit
  "Oracle split by owner"). This piece adds the brute-force reference for every new `Agg`,
  `GroupKey` (through a `reference_by` beside it) and `Filter` there; this piece edits
  nothing in `src/oracle.rs` (piece 1+2 edits its `expand_in` only).

### Column encodings (format 7 tags)

Format 7's column sections carry an encoding tag (0a: `PLAIN = 1`). New tags, chosen per column at
build and merge by the smallest size (ties to the lower tag), so the choice is deterministic:

| Tag | Name | Kinds | Layout |
|---|---|---|---|
| 2 | `PACKED` | Int, Date, Timestamp(Tz), multi-value offsets, and Numeric columns whose every value is finite with digits in i64 (any NaN or infinity, or larger digits, keeps the column `PLAIN`) | per 64-row block, `(v − block_min) / gcd` bit-packed at the block's width (0..64), the subtraction done in i128 (so full-range i64 values and timestamps can't overflow; a block whose span needs more than 64 bits keeps the column `PLAIN`); `block_min` is the block summary's min; `gcd` per column; a block offset table gives O(1) row access |
| 3 | `DICT` | Keyword | the values section holds a front-coded sorted dictionary (blocks of 16 entries with a block index, as the lexicon is) followed by the codes `PACKED` as above, one per value (for a `keyword[]` column, one per element, found through the offsets section); block summaries stay keyword bytes in Postgres order, unchanged. 0a stores keywords as raw bytes under `PLAIN`, so this is where the foundation's "dictionary-coded" keyword columns arrive |
| 4 | `FLOAT_PACKED` | Float | values mapped to the order-preserving u64 of their bits (NaN canonical and greatest, `-0.0` kept, so `-0.0` and `0.0` are adjacent codes) then `PACKED` |

**Where tags live.** A column is four format-7 sections (0a's `S_COL_OFFS`, `S_COL_VALS`,
`S_COL_SUM_OFFS`, `S_COL_SUMS`), each with its own encoding `u16` in the section table. Tags apply
to `S_COL_VALS` (`PACKED`, `DICT`, `FLOAT_PACKED`) and to `S_COL_OFFS` (`PACKED`); the two summary
sections and every non-column section stay `PLAIN`, and summaries keep Postgres-order values. 0a's
`src/seg.rs` stamps `PLAIN` in both part-assembly loops (build and merge) and in the header,
rejects any other tag in `from_bytes` with `invalid`, and opens a column without its tags
(`ColumnData::open`). This piece changes exactly those places: the loops and header write the
tags `column.rs` chose, `from_bytes` accepts a column section's tag only if `column.rs` knows it
and otherwise returns `Diagnostic::Incompatible { what: "column encoding", found: tag, supported }`
(`reindex-required`), and `ColumnData::open`
receives both tags.

Filters and sort keys read packed blocks directly. A comparison with a constant `c` becomes, once
per block, a range test on the packed codes `p` (`v = min + gcd·p`) whose answer equals `pg_cmp`'s:
`v < c` is `p < ceil((c − min)/gcd)`, `v ≤ c` is `p ≤ floor((c − min)/gcd)`, and so on, in exact
integer arithmetic; `v = c` is false for the whole block unless `gcd` divides `c − min`. For keyword codes the
constant is first looked up in that segment's dictionary: its code if present, otherwise the
insertion point between codes, so `=` is false for the section and `<`/`>` use the insertion point;
a prefix or `LIKE 'p%'` filter is the code range of the dictionary entries starting with `p` (the
foundation's "code ranges"), found by two lookups. For
floats, `v = 0.0` is the two codes of `-0.0` and `0.0`, `v = NaN` is the NaN code, and every order
test treats the two zeros as one value. Comparisons then run 64 codes at a time. Encoded columns
are property-tested against `PLAIN` for every operator, kind and edge value (off-grid constants,
both zeros, NaN, extremes). Block summaries are unchanged, so pruning is identical across encodings. NULLs stay where 0a puts
them: a NULL row carries no value code (`PACKED` and `DICT` encode the non-NULL rows only, indexed
through the column's NULL mask, the per-column mask the foundation's format section names), and a
NULL element of an array is marked in the element NULL mask. A reader that meets an unknown tag refuses
the segment with `Incompatible` (`reindex-required`).

### Streaming column merge (scope item from the coordinator)

Codex found that 0a's merge holds every decoded and encoded column value in memory beyond what
`Merge::memory_needed()` reports (a 16 MiB keyword reports about 8 MiB and holds about 64 MiB).
This piece owns column encodings, so it owns the column half of the merge:

- **One column at a time, streamed.** For each column, the merged rows are visited in output order
  and each value is read from its input part's **mapped** bytes (a borrowed slice, never a heap
  copy) and written through a fixed-size buffered writer into the output's column sections in the
  scratch directory (`Merge::scratch`), so no value is ever held whole in memory; a value larger
  than the buffer is copied through it in pieces.
- **Encoding choice without holding values.** A first pass over the merged rows keeps only per-block
  statistics (min, max, gcd, width, null count, flags: a few dozen bytes per 64 rows) and picks the
  tag; the second pass writes. Block summaries of keyword columns keep **references**
  (input part, row) to the block's min and max and copy those values out at write time, again
  through the buffer.
- **`DICT` dictionaries** merge by a k-way merge of the inputs' sorted dictionaries, comparing
  entries in place in the mapped inputs (a front-coded entry as its chain of up to 16 slices),
  writing entries through the buffer, keeping one `u32` code remap and one live bit per input
  dictionary entry, and dropping entries no live row uses (so the output equals a fresh build).
  A `PLAIN` keyword input (every index built before this piece, and any part a build left `PLAIN`)
  has no dictionary: its distinct values come from an in-place sort of references `(part, row,
  element)` compared in the mapped bytes, 12 bytes per value, spilled to scratch in sorted runs
  when that exceeds the budget, then merged with the other inputs' dictionaries the same way.
  `keyword[]` summary references are `(part, row, element)` too.
- **`memory_needed()` is honest and bounded independent of value size:** the column part adds, per
  thread working on a column, the write buffer (1 MiB), `size_of` the real per-block statistics
  struct per 64 rows, the `DICT` remap and live bits (4 bytes and 1 bit per input dictionary entry),
  and for `PLAIN` keyword inputs the reference sort (12 bytes per value, or the run size when it
  spills); nothing proportional to value bytes. Without `scratch`, the column part stays in memory,
  as postings do, and `memory_needed()` says so. This piece edits 0a's `merge_needs` and the column part of `merged` in
  `src/lib.rs` (and the column assembly in `src/seg.rs`) to do so.
- **Test** (`tests/covering.rs`, with a counting global allocator): merging parts that hold 16 MiB
  keywords, a `keyword[]` of many 1 MiB elements, and long `numrange`s, the peak heap stays within
  `memory_needed()` and does not grow with value size (the same peak with 1 MiB and 16 MiB values),
    and the merged segment equals a fresh build of the same rows byte for byte. It runs in release:
  0a's debug-build `verify_deep` (via `ColumnData::check_deep`) rebuilds whole columns, which this
  piece also changes to check block by block.

## Storage and format

Only the encodings above, as tags inside format 7 (the foundation allows tags without a format
bump). No new section, descriptor field or pending-entry change. Indexes built before this piece
read unchanged (`PLAIN`); a merge rewrites with the best encoding.

## Feature class and switches

- Encodings: no switch; chosen automatically; must pass the size and speed gates.
- Aggregate pushdown, facets, array and range filters: **query-only** for indexes that already
  cover the columns (the columns are the storage switch, 0b).
- `bitbm25.enable_aggregate_scan` (GUC, default on; **execution** class): off makes every
  aggregate and facet run in Postgres. It is the escape named in `agg-memory-exceeded`'s HINT.

## Exactness

- Every aggregate equals Postgres's result over the heap under the same snapshot, except float
  sums and averages (exactly rounded, within the foundation's ulp bound of Postgres's row-order
  result), the sign of a zero in float min/max
  (foundation), a `numrange` group key's display scale (see `numrange`), and
  `array_agg`/`string_agg` order among `ORDER BY` ties (unspecified in Postgres
  too; the SQL oracle uses total orders).
- `stddev`/`variance` over Int and Numeric are finalized by **Postgres's own functions**: the
  engine's exact count, Σx and Σx², and every other field those states carry (the largest input
  display scale and how many inputs had it, and the NaN and ±Infinity counts, which the engine
  tracks for both integer and numeric inputs) are written byte for byte as the serialized state Postgres's `numeric_poly_serialize` (int2 and int4, whose aggregates use
  the poly state) or `numeric_serialize` (int8 and numeric: `int8_accum` uses the numeric state,
  since Σx² of bigints overflows int128; `pg_aggregate.dat`) produce, read back with
  `numeric_poly_deserialize`/`numeric_deserialize`, and passed to the matching final functions
  (`numeric_poly_var_samp` and the rest for int2/int4, `numeric_var_samp` and the rest for int8 and
  numeric) by `DirectFunctionCall`. The result is
  Postgres's to the last digit.
- Facets `OVER ()` equal Postgres's window result; the top-k rows equal the unpruned order.
- Encoded columns read back bit for bit equal to plain ones (property test across tags).

## Speed risks and gate workloads

Risks: the tag dispatch in `filter_block` (once per block, never per row); bit-unpacking cost on
filters and column sorts; memory for distinct and percentile states; the window path running an
aggregate pass before the top-k.

Gate: the foundation's workloads must pass, and so must its covered-column workloads (0b's
filtered top-k, column-ordered top-k, count and one-key aggregate runs), paired against the
pre-piece `main` (0a's plain encoding), so an encoding or path that is slower than wave 1's plain
one fails. This piece's own workloads, on the Wikipedia corpus with eight covered columns (int, bigint, timestamptz, float8,
numeric(12,2), keyword, keyword[] , tstzrange), each against pg_search's same feature:

- size: index bytes, plain-only versus with encodings, versus pg_search;
- filtered top-k (`int`, timestamp range, keyword `IN`) and top-k by column, plain versus encoded
  (encoded must not lose: paired ratio ≥ 0.98);
- `GROUP BY keyword` counts (pg_search SQL and `pdb.agg terms`), two-key `GROUP BY`,
  `date_bin` histograms (pg_search `date_histogram`), `count(DISTINCT)` (pg_search `cardinality`,
  approximate), `percentile_cont` (pg_search `percentiles`, approximate), `stddev`;
- facets beside a top 10: `count(*) OVER ()` and `bitbm25.facet(category) OVER ()`
  (pg_search's facets);
- `'x' = ANY(tags)`, `tags && ARRAY[...]`, `during && tstzrange(...)`, `ORDER BY during LIMIT 10`
  (no pruning).

Exact against approximate will often lose on speed. Every ratio below 1.0 against pg_search goes
to the README and to the user with this spec's recommendation, as the foundation requires: ship as
is, because pushdown is query-only and the cost model offers it only when its estimate beats
Postgres's own aggregation over our row scan. Encodings must not lose to plain (paired ratio ≥
0.98) on any workload.

## Tests

- `tests/covering.rs`: every `Agg` and `GroupKey` against the oracle on random rows with NULLs,
  NaN, ±0, ±Infinity, numeric specials and big scales, empty and NULL-element arrays, empty and
  unbounded ranges; three and five group keys; `Filtered` with leaves; the memory budget path;
  `subtract` per state kind; every new `Filter` three-valued under `NOT`.
- Encodings: round-trip per tag and kind, including block widths 0 and 64; filters and sorts equal
  across tags; merge re-encodes deterministically.
- **SQL oracle** for arrays: constants with a lower bound other than 1 (FALSE for every stored
  row), NULL constants, `float8[]` with `NaN` and `-0.0` elements, `@>`/`=` with NULL elements
  (FALSE, as Postgres). `compare` is exact except floats within the ulp bound and numrange values,
  compared with range `=`.
- **SQL oracle** for `numrange`: a column with bounds of mixed scales (`1.0`, `1.00`, `1.5`),
  unbounded and empty ranges, inclusive and exclusive bounds, numeric `±Infinity` bounds, values
  of 38 digits at their display scale, every operator above with constants of other scales, `GROUP BY`,
  and `ORDER BY` on it; `compare` matches numrange group keys
  with range `=` (display scales may differ, as stated above); and an insert of a 39-digit bound,
  which must fail with `numrange-too-wide` while the heap row is not inserted.
- **SQL oracle** (0b's `bench/sql_oracle.py`): `random_stmt` gains statements with every aggregate
  above, `FILTER`, `DISTINCT`, several group keys and each key expression, `OVER ()` facets beside
  `ORDER BY ... LIMIT`, array and range filters, on tables with `int4[]`, `text[]` keywords and
  every range type; `compare` checks exact equality (floats within the ulp bound).
- pg regression and isolation: plan shapes (pushed or not, with `EXPLAIN` naming the rule),
  `agg-memory-exceeded` and the GUC, facets under concurrent updates (the foundation's staleness
  protocol), jsonb path and depth limits.

## Interfaces consumed

From 0a: `Agg`, `AggOutput`, `Group`, `AggState`, `Sum`, `BigSum`, `AggOutput::subtract`,
`Search::aggregate`, `Visibility::visible`, `Filter`, `CmpOp`, `RangeOp`, `Value`, `RangeValue`,
`ColumnKind`, `ColumnSpec { multi }`, `value::pg_cmp`/`pg_eq`, `fn filter_block(&self, b, &Filter)
-> Tri`, `src/column.rs` with `PLAIN = 1` and its tag dispatch, `SortKey`, `Search::bounded`,
`Diagnostic::Refused`. From 0b: the aggregate mode and `HeapVisibility::visible` in
`pg/src/scan/agg.rs`; `PlanPred`, `Rule` (with `MultiValuedColumn`, which this piece lifts) and
`build` in `pg/src/scan/pred.rs`; `Descriptor::with_paths` in `pg/src/descriptor.rs`; `OwnedRow`
conversion in `pg/src/row.rs`; `Diag`/`raise_engine`; `bench/sql_oracle.py`. For `numrange`: from
0a, `ColumnKind` (non-exhaustive, gaining `NumericAny`), `Decimal`, `Decimal::cmp_pg` exact across
scales, `RangeValue` and `range_op`; from 0b, its ruling R5 refusal in `pg/src/descriptor.rs` (this
piece maps `numrange` to `Range(NumericAny)` instead) (0b's `column_kind` refuses it as `numrange-unsupported`); the numrange Datum conversion in
`pg/src/row.rs` is this piece's to write (each bound's own display scale kept). From 0a's oracle
split: `value::filter_truth` and `agg::reference`.

## File ownership (wave 2)

Owns: `src/column.rs`, `src/agg.rs`, `src/pred.rs`, `src/value.rs`, `tests/covering.rs`;
`pg/src/scan/agg.rs`, `pg/src/scan/pred.rs` (all but the leaf parse call in `to_engine`, which is
piece 1+2's), `pg/src/facet.rs` (new: `bitbm25.facet` and the GUC,
registered from one line in `pg/src/lib.rs`), the `numrange` mapping in `pg/src/descriptor.rs` (`column_kind`, `kind_out`, `kind_in`), the
jsonb limits in `pg/src/row.rs`'s `json_paths`/`from_datums` (where 0b discovers paths), its
isolation specs and TAP tests, the docs pages of its ids; the array-shape check and `numrange` conversion in
`pg/src/row.rs`; in open-search-bench, `bench/sql_oracle.py`'s `random_stmt` and `compare` and its
workload files. Edits only these functions in shared files: in `src/scan.rs`, the filter functions
(`filter_block`, `filter_tri`, `filter_col`, `summarized`, `filter_row`) and `Scan::block_after`;
in `src/lib.rs`, `Search::aggregate_by` (new), `cmp_values`, `merge_needs` and the column part
of `merged`, and the validation in `Search::new`
(new filter variants) and `Search::order` (lifting 0a's refusal of range sort keys); in
`src/seg.rs`, the column tag write, open and check named above. Piece 1+2 edits other
functions of `src/scan.rs` and `src/lib.rs` (`Node::eval`, `positional`, `expand`, the `Node`
arms) and nothing in `src/seg.rs` or `src/pred.rs` (0a's `Query::leaf_path` in `src/query.rs`
gates `Search::build`'s fast path and `pred::collapse`); piece 6 adds
only a `mod` line to `src/lib.rs`. In `src/oracle.rs` only piece 1+2's `expand_in` changes; this piece edits nothing there. Each wave-2 piece adds
one `mod` line to `pg/src/lib.rs`; those lines merge trivially.

## Errors

Every HINT ends with its id (foundation, "Diagnostics").

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `agg-memory-exceeded` | 54000 | a distinct, percentile, collect or group state passes its budget | `SET work_mem = '<needed>'` (the needed size is in DETAIL), or `SET bitbm25.enable_aggregate_scan = off` |
| `pushed-expression-error` | Postgres's for the cause (`22012`, `2201G`, `22008`, ...), mapped by the host | a pushed key expression errors on a stored value (division by zero, a NaN `width_bucket` operand, an out-of-range result) | the pushed `GROUP BY` expression raised this on a stored value, as Postgres would on that row; check the data or the expression |
| `numrange-too-wide` | 22003 | inserting a numrange bound over 38 significant digits or with a display scale outside `i16` | index an expression that rounds the bounds, e.g. `numrange(round(lower(col), 6), round(upper(col), 6), '[)')`, or don't cover the column |
| `array-shape-unsupported` | 22023 | inserting a multi-dimensional array or one not based at 1 | store a one-dimensional array starting at 1 (`array_cat('{}', col)` normalizes), or don't index the column |

## Left to the builder

Bit-packing kernels and the block offset table's layout; the radix-selection pass structure; hash
set layout for distinct values; how `agg.rs` lays out per-group states; recognition of built-in
aggregate functions by OID; the facet path's `custom_scan_tlist`.

## Calls made without the user

1. **Exact only.** `count(DISTINCT)` and `percentile_cont` replace ParadeDB's approximate
   cardinality and percentiles; slower where they are slower, and reported.
2. **No `pdb.agg`-style JSON function.** Each type maps to plain SQL; the single new function is
   the aggregate `bitbm25.facet`, needed because SQL has no value-count aggregate for facets
   beside a top-k.
3. **Moments over Int and Numeric are finalized by Postgres's own deserialize and final
   functions**, so they equal Postgres's digits (ParadeDB refuses `STDDEV` on numeric).
4. **jsonb limits are constants** (depth 20, 1,000 paths), not options.
5. **Not pushed:** array sort keys, `date_trunc` on `timestamptz`, `time`/`timetz` columns,
   cross-type comparisons (ParadeDB pushes the last two).
6. **`bitbm25.enable_aggregate_scan`**, an execution-class GUC, default on.
7. **Float `stddev`/`variance` are not pushed** (the foundation's float exception covers only
   `sum`/`avg`); ParadeDB computes them in its own float order.
8. **Range sort keys don't prune** (exact, slower), rather than change 0a's block summary.
9. **`numrange` bounds are limited to 38 digits at their display scale** (refused at insert beyond), because
   widening the frozen `Decimal` is a foundation change. The alternative is a variable-length
   decimal in the contract; the user should choose if 38 digits is too few.

## Revision 2: what changed and why

Grok round 1 (NOT ALIGNED, 14 blocking): NULL scalars under `ANY`/`ALL`; whole-array `=` checks
shape and lower bounds; range sort keys don't prune (0a's summary can't support it); packed
comparisons translated exactly (off-grid constants, both zeros, NaN); float moments correctly
rounded and called out, percentile selection keeps both ranks; MVCC repair lists every state, and
`bool` states get their own field; the `pdb.agg` table rewritten (`floor` histograms,
`width_bucket` only as the float8 overload, `coalesce` for `missing`, empty buckets in Postgres,
several top-hit fields, `ts::date`, `LATERAL unnest` grouping pushed, `time`/`timetz` and
cross-type comparisons residual); `bitbm25.facet` counts defined for arrays; a memory budget on
`aggregate_by` and plan-time costing from `n_distinct` in `agg.rs`; the window path's `k` is
`LIMIT + OFFSET`; pushed-expression errors carry Postgres's SQLSTATE through a `Diagnostic`;
`DISTINCT` on keywords only under deterministic collations; ownership: `Search::new`/`order`
validation added, oracle work moved into `value.rs`/`agg.rs` (done by 0a) so `oracle.rs` is
nobody's; `EXPLAIN` always names an unpushed aggregate's rule. Minors: `Agg` loses `Copy` (done by
0a), `array-shape-unsupported`, NULL handling of `string_agg`/`array_agg`, `PACKED` numeric limits,
`date_trunc` units, `RangeOp` symbols, `ALL` mirroring, the cross-type difference, covered-column
workloads paired against wave 1.

## Revision 3: what changed and why

Grok round 2 (NOT ALIGNED, 9 blocking): the histogram key is Tantivy's full
`floor((x − o)/i)·i + o`; the window path needs no `GROUP BY` and a `LIMIT` (not `WITH TIES`), and
runs `aggregate_by` with the budget; `count(DISTINCT keyword)` merges per-segment codes by their
bytes; `LATERAL unnest` grouping is an aggregate over a join and goes to piece 5 (facets cover
element counts); float `stddev`/`variance` are no longer pushed, so the frozen float rule holds;
keyword group keys need a deterministic collation and keyword `ORDER BY` inside aggregates needs
`C`/`POSIX`; range tests are strict and three-valued with no summary shortcut; the oracle split is
in 0a's code (commit "Oracle split by owner" on `found-engine-0a`: `value::filter_truth`,
`agg::reference`, `Agg` without `Copy`), ahead of its plan text; `pushed-expression-error` carries
engine causes that the host maps to Postgres's SQLSTATE and message, with our HINT and id. Minors:
the facet JSON shape, range sort pruning only as first key and `range_cmp`'s inclusivity, keyword
constants against packed codes, distinct keys canonical under `pg_eq`, percentile ranks at integer
positions, `estimate_num_groups` for costing, calendar and bounded histograms in the mapping.

Coordinator scope addition (after round 2): `numrange`, which 0b refuses (ruling R5), is
specified here: per-value scales in `Decimal` inside `RangeValue` under a new
`ColumnKind::NumericAny`, exact cross-scale comparison, 0a's range summaries, every range operator,
a 38-digit limit refused at insert (a call), and its SQL oracle cases.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 5 blocking), checked against 0a's code on `found-engine-0a`: range
ordering comes from this piece's `pg_cmp` for ranges, and `Scan::block_after` treats a missing
summary as unprunable (0a reads it as NULL, which would skip blocks), both now on this piece's
function list; range columns have no summaries at all, so no range test claims a shortcut; tags are
written, passed and checked at the three places in `src/seg.rs` this piece now owns, and keywords
get one `DICT` tag holding dictionary and codes in one section (0a stores raw bytes); the filter
functions of `src/scan.rs` are listed, since the new `Filter` variants touch every exhaustive match;
keyword `percentile_disc` needs `C`/`POSIX`, and `bitbm25.facet` orders text keys bytewise in both
implementations. Minors: a `Facet` state keeps every bucket and `top` applies after repair;
`subtract` by the whole key tuple; the full numeric serialized state; `numrange-too-wide`; numrange
keys compared with range `=` in the SQL oracle; `lower_inf` of empty; century and millennium; float
division by zero raises as Postgres does; `date_bin` overflow; whole-array `<>`.
Declined: Grok's item 1 (that `@>`, `<@` and `=` on arrays are UNKNOWN when an element is NULL).
Postgres's `array_contain_compare` treats a NULL element as matching nothing and `array_eq` treats
NULLs as equal to NULLs, and both return booleans, so FALSE is Postgres's answer; only a NULL
argument gives NULL, which the table now states.

## Revision 5: what changed and why

Grok round 4 (NOT ALIGNED, 2 blocking): tags are placed on 0a's four column sections (values and
offsets take tags, summaries and non-column sections stay `PLAIN`), `DICT` keeps its dictionary
and codes in the values section, summaries stay Postgres-order values, and the `src/seg.rs` edit
points are named (both assembly loops, the header, `from_bytes`, `ColumnData::open`); multi-valued
group keys and the lifted array filters need a deterministic collation for keyword elements.
Minors: facet text buckets identified by bytes, array keys canonicalized per element, `subtract`
fails closed for the non-subtractable states, the host always budgets, the error cause list closed,
the full serialized moment state for integers too, open range buckets, i128 packing arithmetic,
`DICT` prefix ranges, range sort pruning decided by kind.

## Revision 6: what changed and why

Grok round 5: ALIGNED. Its minors applied: `IntDiv` carries the integer width; non-1-D array
constants decided by the planner; `date_bin` non-positive stride, percentile fraction range, empty
percentile groups and `string_agg` delimiters specified; `Incompatible`'s fields for an unknown
encoding; `NumericAny`'s kind tag; aggregate byte costing; the numrange exactness exception; `Agg`
loses `Eq`; equal-value radix buckets.

Coordinator scope item (after round 5): streaming column merge through scratch, with an
honest `memory_needed()` bounded independent of value size, and a large-value test.

## Revision 8: what changed and why

Claude stand-in review (NOT ALIGNED, 3 blocking), checked against 0a's code and the Postgres 18
source: a `DICT` output from `PLAIN` or mixed keyword inputs sorts `(part, row, element)`
references in place (spilled in sorted runs past the budget) and `memory_needed()` charges it;
int8 moments use `numeric_serialize` and the `numeric_*` final functions, only int2/int4 the poly
state; `width_bucket` accepts reversed bounds and raises only on equal or infinite bounds. Minors:
`date_bin` errors are `22008` and infinite sources return first; no `min`/`max` over ranges (Postgres
has none); the numrange limit counts digits at the display scale; `NumericAny`'s tags and 0b's
descriptor functions; 0b's real file names (`pg/src/descriptor.rs`, `row.rs` `json_paths`); the
streaming test in release with a block-wise `check_deep`; streaming details (element references,
front-coded comparison, live bits, real struct size, no-scratch case); NULLs under packed codes;
the oracle ownership sentence; table breaks.
