# Wide numerics: any precision, narrow values untouched

Status: design, engine piece 0a (`found-engine-0a`). The user's decision: numerics of any precision, as
ParadeDB indexes them, only if performance doesn't suffer, and no silent failures. Covering (piece 7)
and the extension (0b) adopt it afterwards.

## Goal

- `numrange` bounds index at any precision. Today Covering refuses an insert past 38 digits
  (`numrange-too-wide`).
- `numeric(p,s)` with p > 38 and unconstrained `numeric` index. Today 0b refuses both at
  `CREATE INDEX` (`numeric-too-wide`, `numeric-needs-typmod`).
- `Decimal` stays exactly as it is: `Copy`, an i128 plus an i16 scale. It is the fast path, and a
  value that fits it never reaches new code: its compares, encodings, summaries and sums are
  today's, byte for byte.

## Representation

A new `Value` variant, used only for a finite, nonzero numeric whose digits at its scale don't fit
an i128:

```rust
pub enum Value<'a> { ..., Numeric(Decimal), WideNumeric(Cow<'a, [u8]>), ... }
```

The bytes are an order-preserving key, followed by the display scale:

| bytes | meaning |
|---|---|
| `[0]` | sign: `0x01` negative, `0x03` positive. Zero, NaN and ±Infinity are never wide. |
| `[1..5]` | the exponent E, with the value equal to 0.d₁d₂…dₙ × 10^E and d₁ ≠ 0. Stored as `(E as u32) ^ 0x8000_0000`, big-endian; every byte inverted when negative. |
| `[5..5+n]` | digits d₁…dₙ, one per byte: `d + 1` when positive (1..=10), `0xFF − (d + 1)` when negative (0xF5..=0xFE). dₙ ≠ 0 (no trailing zeros), 1 ≤ n ≤ 147,456. |
| `[5+n]` | terminator: `0x00` positive, `0xFF` negative. Neither can be a digit byte. |
| `[6+n..8+n]` | display scale (i16, big-endian): the digits after the point Postgres shows (`1.50` has 2). Not part of the order. |

- **Order:** `memcmp` of the key (bytes `[0..6+n]`) is Postgres's numeric order on wide values.
  - The sign byte separates negatives from positives.
  - At one sign, the exponent orders magnitudes first. Then the digits order them, and a shorter
    digit string that is a prefix of a longer one is the smaller magnitude. For a positive number,
    its terminator `0x00` sorts below any digit, so it comes first. For a negative number, its
    terminator `0xFF` sorts above any digit, so the smaller magnitude, the larger value, comes later.
  - Equal keys mean equal values, whatever the display scales (`1e50` = `1.0e50` in Postgres).
- **Limit:** 147,456 digits, Postgres's own (131,072 before the point plus 16,383 after), so any
  value Postgres stores fits. A value is at most 147,464 bytes.
- **Canonical form:** `Value::numeric_from_text` makes a value wide only if its digits at its
  display scale don't fit an i128. Insert and `verify` refuse wide bytes that are malformed (bad
  sign or terminator, a digit byte out of range, a leading or trailing zero digit, n out of range,
  or a length that doesn't match). They also refuse well-formed wide bytes whose value fits a
  `Decimal` at its scale. So inside one fixed-scale column, a value has exactly one form.
- **Decoding:** tag 14, a u32 length, the bytes. The length is checked against the limit and
  against the bytes left before anything is allocated. Malformed bytes are an error, never a panic.

## Comparison (`pg_cmp`)

| Pair | Rule |
|---|---|
| narrow vs narrow | `Decimal::cmp_pg`, unchanged. |
| wide vs wide | `memcmp` of the keys. |
| narrow vs wide | First by class: −Infinity < negative < zero < positive < +Infinity < NaN, with a wide value's class given by its sign byte. At the same class (both negative or both positive), the narrow value's key is built (digits, exponent, trailing zeros dropped) and compared with `memcmp`. This allocates, but only when a wide value is involved. |

This is exact at any scale, including the signed scales `Decimal` allows
(`Finite { digits: 1, scale: -100 }` is 1e100, key exponent 101). Equality is the comparison's
`Equal`, so `=`, `IN`, ranges, `ORDER BY`, min and max all follow.

## Columns, summaries and filters

- **`fits`:** a `Numeric { scale }` column accepts `WideNumeric` when its bytes are well formed and
  canonical, and its display scale is the column's.
- **Ranges:** `Range(Numeric { scale })` takes wide bounds through the same rule.
- **Block summaries:** min and max are `Value`s found with `pg_cmp`, so a block mixing both forms
  is summarized exactly; a summary's min may be narrow and its max wide.
  - `range_truth` compares a filter's constant against them with `pg_cmp`, so a wide constant over
    narrow summaries, or the reverse, is exact.
  - No flag is new. `HAS_NAN` still means a NaN, which is always narrow.
- **Filters:** `Cmp`, `In` and range operators already go through `pg_cmp`. The typed fast path
  (`ColumnData::number`) covers only int, float, date and timestamp, so numerics aren't in it.
  A wide constant against a narrow column is legal: its scale is checked by `constant_fits`, as for
  narrow.
- **Sort keys:** `cmp_values` goes through `pg_cmp`.
- **Group keys** (`canon`): a narrow value keeps today's canonical bytes. A wide value whose
  trailing-zero-free form would fit a `Decimal` takes that `Decimal`'s canonical bytes. That only
  happens in a column without a fixed scale (Covering's `NumericAny`): `1` and `1.0…0` with 40
  zeros group together, as Postgres groups them. Any other wide value takes its key, tagged apart.

## Aggregates

- **Sums** use the existing exact `Big` accumulator at the column's scale S. A wide value adds
  d₁…dₙ × 10^(E − n + S), always an integer because its display scale is S. Its digits are folded
  into a `Big` by multiply-by-10-and-add, then scaled by powers of ten.
- **`BigSum`:** the output format doesn't change. Its magnitude was always unbounded, so hosts
  finalize through `numeric_in` as today.
- **min and max** come from `pg_cmp`, and return the wide `Value`.
- **avg** is the host's `numeric_div(sum, count)`, as today.
- **NaN and ±Infinity** counts are unchanged; specials are never wide.

## API for hosts

- `Value::numeric_from_text(text, scale: Option<i16>) -> Option<Value<'static>>` reads Postgres's
  `numeric_out` text.
  - `Some(s)`: the value at scale `s`. None when a digit lies below it, which is today's
    `rescale` rule.
  - `None`: its own display scale, for an unconstrained column.
  - It returns `Numeric` when the digits fit an i128, else `WideNumeric`. Text with more than
    147,456 digits, or that isn't a number, is None. Hosts refuse that with an id, never silently.
- `Value::numeric_text(&self) -> Option<String>` is the reverse, at the value's scale, for
  `numeric_in`. It covers `Numeric` and `WideNumeric`.

## What Covering (piece 7) and 0b change

- **Covering:**
  - Its `NumericAny` (today only a range's bound kind) accepts `WideNumeric` too, at any display
    scale.
  - `numrange-too-wide` goes away.
  - A bare `NumericAny` column (unconstrained `numeric`) becomes allowed. Its sums need a scale:
    the accumulator keeps the largest display scale seen and rescales the `Big` by 10^Δ when a
    larger one arrives. `BigSum.scale` is that scale.
  - Its PACKED and DICT encodings leave any section holding a wide value PLAIN (numeric columns
    stay PLAIN today anyway).
  - Packed constant compares check the constant isn't wide before taking the code path.
- **0b:**
  - `rescale` returns `Value` through `Value::numeric_from_text(text, Some(scale))` instead of
    failing past an i128.
  - Unconstrained `numeric` maps to `NumericAny`, using `numeric_from_text(text, None)`.
  - `numeric-too-wide` and `numeric-needs-typmod` are dropped. Index-only scans convert back with
    `numeric_text` and `numeric_in`.
  - Text past 147,456 digits can't come from Postgres. If it ever did, it would be an error with an
    id, not a skipped row.
  - Filter constants follow the same path, so a wide constant is exact, not refused.

## Tests (engine)

- **Comparison:** random pairs from a domain mixing narrow values, wide values near and far from the
  i128 boundary (±10^38, ±1.7e38, 38 to 200 digits), signed scales, zero and specials. `pg_cmp` must
  agree with an independent text reference (sign, then integer and fraction digit strings, compared
  as strings). Sort a mixed list by `pg_cmp` and check it against the reference.
- **Round trip:** text → value → text keeps the value, and `numeric_text` keeps the display scale.
  Narrow results equal today's `Decimal`s exactly.
- **Oracle:** `random_rows` draws wide values for numeric columns, so filters (`<`, `=`, `IN`,
  ranges), `ORDER BY`, min and max, and sums agree with the oracle across blocks that mix both
  forms. Sums are also checked against a text-decimal reference sum written in the test.
- **Crafted bytes:** every malformed form above, a length past the limit, and a length past the
  bytes left. Each must be an error from decode, insert and `verify`: never a panic, never an
  allocation past what the bytes justify. A resealed segment holding them must fail `verify_deep`.
- **Summaries:** one block with narrow min and wide max (and the reverse), under filters whose
  constants land on, between and beyond them.

## Why performance doesn't suffer

- **No new code for narrow values.** `Decimal` keeps its layout, encoding (tag 3) and comparison.
  The new code is extra `match` arms on the `Value` tag, a jump that doesn't move, plus a new
  decode tag. A narrow-only column's bytes are identical to today's, so its decode, summaries,
  filters and sums run today's instructions.
- **No change outside numerics.** The one-leaf search path (no columns) doesn't change.
- **Wide values cost only themselves:**
  - decoding allocates and validates O(n);
  - wide-vs-wide compares are one `memcmp`;
  - narrow-vs-wide compares build one key;
  - sums fold O(n) digits.
- **Proof by instruction counts:**
  - the one-leaf gate;
  - covered narrow-numeric workloads (filter, order, sum) before vs after: at most +0.5% allowed;
  - the same workloads over a wide numeric column, reported separately.
