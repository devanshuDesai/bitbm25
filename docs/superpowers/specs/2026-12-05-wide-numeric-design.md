# Wide numerics: any precision, narrow values untouched

Status: design r6, engine piece 0a (`found-engine-0a`). The user's decision: numerics of any
precision, as ParadeDB indexes them, only if performance doesn't suffer, and no silent failures.
Covering (piece 7) and the extension (0b) adopt it afterwards. Review history is at the end.

## Goal

- `numrange` bounds index at any precision. Today Covering refuses an insert past 38 digits
  (`numrange-too-wide`).
- `numeric(p,s)` with p > 38 and unconstrained `numeric` index. Today 0b refuses both at
  `CREATE INDEX` (`numeric-too-wide`, `numeric-needs-typmod`).
- `Decimal` stays exactly as it is: `Copy`, an i128 plus an i16 scale. It is the fast path, and a
  value that fits it never reaches new code: its compares, encodings, summaries and sums are
  today's, byte for byte. The one place a narrow value meets new code is a comparison with a wide
  value in the same expression. That comparison doesn't allocate (see Comparison).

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
| `[5..5+n]` | digits d₁…dₙ, one per byte: `d + 1` when positive (1..=10), `0xFF − (d + 1)` when negative (0xF5..=0xFE). dₙ ≠ 0 (no trailing zeros). |
| `[5+n]` | terminator: `0x00` positive, `0xFF` negative. Neither can be a digit byte. |
| `[6+n..8+n]` | display scale D (i16, big-endian): the digits after the point Postgres shows (`1.50` has 2). Not part of the order. |

- **Order:** `memcmp` of the key (bytes `[0..6+n]`) is Postgres's numeric order on wide values.
  - The sign byte separates negatives from positives.
  - At one sign, the exponent orders magnitudes first. Then the digits order them, and a shorter
    digit string that is a prefix of a longer one is the smaller magnitude. For a positive number,
    its terminator `0x00` sorts below any digit, so it comes first. For a negative number, its
    terminator `0xFF` sorts above any digit, so the smaller magnitude, the larger value, comes later.
  - Equal keys mean equal values, whatever the display scales (`1e50` = `1.0e50` in Postgres).
- **Bounds:** Postgres's own limits, part of the format and checked wherever wide bytes come in
  (decode, `fits`, `verify`, `numeric_from_text`):
  - integer digits E ≤ 131,072;
  - fraction digits n − E ≤ 16,383, so E ≥ −16,382 and n ≤ 147,455;
  - display scale D in [−1000, 16,383], with D ≥ n − E (no digit below the display scale).
  - Every Postgres value fits. A value is at most 147,463 bytes. Every derived size is bounded by
    these limits: text, the integer at a scale, sum limbs.
  - `wide_parse`, the one check under decode, `fits` and `verify`, enforces them. So
    `numeric_text` and the sum's rescaling never meet a value outside them; they refuse one rather
    than building it.
  - Refusals: decode and `verify` give `InvalidData` (`index-corrupt`); insert gives
    `value-out-of-range`; `numeric_from_text` gives None. Never a panic or an outsized allocation.
    (The security review of be95e20 found this gap: 1e2000000000 as crafted bytes would have made
    `numeric_text` or a sum allocate without bound.)
- **Canonical form:** a value is wide only if its digits at its display scale don't fit an i128.
  `numeric_from_text` makes only canonical values.
  - Canonical form depends only on the bytes, since the display scale is in them. So `wide_parse`
    checks it, and every entry point enforces it: decode, insert, `verify`, `SortTuple::from_bytes`
    and summaries.
  - The check: the integer at D has E + D digits. If E + D ≤ 38 the value isn't canonical. If it is
    exactly 39, the digits are compared with i128's bound for its sign, at most 39 bytes, O(1).
    The bounds aren't symmetric: a positive integer is wide only above i128::MAX (2^127 − 1), a
    negative one only below i128::MIN (−2^127). So −2^127 stays a `Decimal` and has no wide form.
  - So a value has exactly one form at a given scale. This is also what makes the comparison
    shortcut below sound.
  - Malformed bytes are refused too: bad sign or terminator, a digit byte out of range, a leading
    or trailing zero digit, a length that doesn't match, or a bound broken.
- **Decoding:** tag 14, a u32 length, the bytes. The length is checked against 147,463 and against
  the bytes left before anything is copied. Malformed bytes are an error, never a panic.
- **Format version:** tag 14 is part of segment format 7, which no release has shipped (`main` is
  at format 6, and this branch line introduced 7). So no released reader meets it. If format 7
  ships before this lands, tag 14 moves to format 8, so an older reader fails at open with
  `Incompatible` rather than mid-decode.

## Comparison (`pg_cmp`)

| Pair | Rule |
|---|---|
| narrow vs narrow | `Decimal::cmp_pg`, unchanged. |
| wide vs wide | `memcmp` of the keys. |
| narrow vs wide | First by class: −Infinity < negative < zero < positive < +Infinity < NaN, with a wide value's class given by its sign byte. Within a sign, two steps. **Shortcut:** if the Decimal's scale equals the wide value's display scale, the wide value has the larger magnitude, because its digits there pass every i128 of its sign (the canonical form). So when positive the wide value is greater, and when negative it is smaller. **Otherwise:** the Decimal's key is built in a `[u8; 45]` stack buffer, exactly as a wide value's key is encoded. First come the sign byte and the exponent bytes. The exponent is `ilog10(|digits|) + 1 − scale`, computed in i32. The bytes are biased, and every byte after the sign is inverted when negative. Those 5 bytes are `memcmp`ed against `wide[0..5]`. Only if they tie are the digits (trailing zeros dropped) and the terminator written to `buf[5..5+m]`, and that slice alone, digits and terminator and no further, is `memcmp`ed against the wide key's `[5..6+n]`. A negative sign's reversal is in the encoding, so the comparison is the encoding's. Nothing allocates. Dropping the trailing zeros is what makes narrow `1.0` equal wide `1.000…0`, as `canon` groups them. |

This is exact at any scale, including the signed scales `Decimal` allows
(`Finite { digits: 1, scale: -100 }` is 1e100, key exponent 101). Equality is the comparison's
`Equal`, so `=`, `IN`, ranges, `ORDER BY`, min and max all follow.

Mixed columns are the only place a narrow row pays anything. Those are columns holding at least
one wide value, or a wide constant compared with narrow rows. There the cost is an exponent
compare per pair: no allocation, and no digit walk unless the exponents tie.

## Columns, summaries and filters

- **`fits`:** a `Numeric { scale }` column accepts `WideNumeric` when its bytes are well formed,
  within the bounds and canonical, and its display scale is the column's.
- **Ranges:** `Range(Numeric { scale })` takes wide bounds through the same rule.
- **Block summaries:** min and max are `Value`s found with `pg_cmp`, so a block mixing both forms
  is summarized exactly; a summary's min may be narrow and its max wide.
  - `range_truth` compares a filter's constant against them with `pg_cmp`, so a wide constant over
    narrow summaries, or the reverse, is exact.
  - No flag is new. `HAS_NAN` still means a NaN, which is always narrow.
- **Filters:** `Cmp`, `In` and range operators already go through `pg_cmp`. The typed fast path
  (`ColumnData::number`) covers only int, float, date and timestamp, so numerics aren't in it.
  A wide constant needs the column's scale (`constant_fits`), as a narrow one does.
- **Sort keys:** `cmp_values` goes through `pg_cmp`. A `SortTuple` holding a wide key can be up to
  147 KB; see piece 5 below.
- **Group keys** (`canon`):
  - A narrow value keeps today's canonical bytes.
  - A wide value that a `Decimal` would hold once its trailing zeros are dropped takes that
    `Decimal`'s canonical bytes. The scale is computed in i32, as `canon` computes it. This can
    happen in any column (1e40 in `numeric(50,2)` maps to (1, −40)). That's harmless where no
    narrow value equals it, and it is what makes `1` and `1.0…0` (40 zeros) group together in an
    unconstrained column, as Postgres groups them.
  - Any other wide value takes `0xFF 0xFF` and then its key.
  - The two kinds never collide. A `Decimal`'s canonical bytes are 20 long and end in the top two
    bytes of an i32 scale in [−131,071, 32,767]: `00 00`, `FF FF` or `FE FF`. A 20-byte wide entry
    ends in its last digit, which is nonzero, and the terminator: `[02..0A] 00` or `[F5..FD] FF`.
    No pair is in both sets.

## Aggregates

- **Only `sum` and `avg` fold values into the sum.**
  - Today `Acc::add` folds every aggregate's values into `Big`, `count`, `min` and `max` included.
    Those pass scale 0, and today's `if s <= scale` skip hides the mismatch.
  - `Acc` now learns whether it sums. `count` counts, `min` and `max` compare, and only `sum` and
    `avg` fold.
  - This removes an allocating `Big` add per row from narrow `count`, `min` and `max`: a narrow win.
- **Sums: exact, linear in the digits, narrow path unchanged.**
  - Narrow values add to the existing `Big`, as today.
  - Wide values add to a second accumulator: base-10⁹ limbs held as i64 and aligned at the
    column's scale S.
    - A value adds ±d₁…dₙ × 10^(E − n + S), O(n) per value whatever the signs. Its digits are
      split at the limbs' own 10⁹ boundaries (counted from the scale S), so each limb gains at most
      ±(10⁹ − 1) per value. Carries wait until normalization; they aren't dropped.
    - The limbs are normalized when the sum is read, or after 9 × 10⁹ adds counted from the last
      normalization: 9 × 10⁹ × (10⁹ − 1) stays under i64::MAX.
    - They are also normalized before any rescale and before combining workers. A rescale by 10^Δ
      is then a shift by Δ/9 whole limbs and a multiply by 10^(Δ mod 9) of normalized limbs, which
      stays under 10¹⁷. Multiplying limbs that carry pending adds would overflow.
    - The accumulator is an `Option<Box<_>>`. Its limbs live on the heap only once a wide value
      arrives, but the pointer adds one word to every `Acc`, int columns' included. The
      high-cardinality `GROUP BY` workload in the gate measures that word.
  - When the sum is read, once per group, the decimal limbs are converted to binary and added to
    the `Big`. That costs O(m²) in the sum's digit count m, once, not per row.
  - The `BigSum` output format doesn't change. Its magnitude was always unbounded.
- **No silent skips:**
  - A value that can't be summed at the column's scale is counted as corrupt, and
    `Search::aggregate` fails with `index-corrupt`. That means a digit below the scale, or wide
    bytes that don't parse.
  - Today's `if s <= scale` skip becomes the same error. `fits` and `verify` make both unreachable
    for stored values.
- **min and max** come from `pg_cmp`, and return the wide `Value`.
- **Display scale among equal values:** values can be equal yet show different display scales
  (`1.0` and `1.00`), but only in unconstrained columns. Where several such values meet, the engine
  keeps the lowest id's. Postgres's choice depends on row order. This covers min and max, group
  keys, `percentile_disc` and DISTINCT representatives, and is documented once for all of them, as
  an exception like the sign of a zero for floats.
- **avg** is the host's `numeric_div(sum, count)`, as today.
- **NaN and ±Infinity** counts are unchanged; specials are never wide.

## API for hosts

- `Value::numeric_from_text(text, scale: Option<i16>) -> Option<Value<'static>>` reads Postgres's
  `numeric_out` text.
  - `Some(s)`: the value at scale `s`. None when a digit lies below it, which is today's
    `rescale` rule.
  - `None`: its own display scale, for an unconstrained column.
  - It returns `Numeric` when the digits fit an i128, else `WideNumeric`. Text outside the bounds,
    or that isn't a number, is None. Hosts refuse that with an id, never silently.
- `Value::numeric_text(&self) -> Option<String>` is the reverse, at the value's display scale, for
  `numeric_in`. It covers `Numeric` and `WideNumeric`.

## What Covering (piece 7) changes

- **Kinds:**
  - `NumericAny` becomes a bare column kind too: unconstrained `numeric`.
  - `kind_of`, `scale_of`, `fits`, `constant_fits`, summaries and sort keys learn it. Its tag 10 is
    already reserved.
  - Its values, narrow and wide, have a display scale D in [0, 16,383] (Postgres's display scales
    are never negative). Wide ones are in canonical form at D.
- **`numrange-too-wide` goes away.** Range bounds of `NumericAny` take wide values by the same rule.
- **Sums over `NumericAny`:**
  - The accumulator keeps a running scale: the largest display scale seen.
    - When a value with a larger display scale arrives, the scale is raised first. The `Big` and the
      normalized decimal limbs are rescaled by 10^Δ, and only then is the value folded at the new
      scale, × 10^(E − n + S).
    - A value is corrupt only if it has a digit below its own display scale. (`scale_of` gives a
      `NumericAny` column no fixed scale; `Acc` is handed the running one.)
    - `BigSum.scale` is the final running scale, which is Postgres's sum display scale.
  - Subtracting such sums fails closed (`subtract` errors, and the host recomputes), because
    removing rows can lower the largest display scale.
    - The mechanism fails closed by default. `BigSum` gains `fixed_scale: bool`. The engine sets it
      true for every sum but `NumericAny`'s: integer sums and `Numeric { scale }` sums. `Acc::sum`
      learns the column kind for this. `subtract` refuses unless both sides have it, and its
      result keeps it true, so a repaired sum can be repaired again. The oracle's sums set it alike.
    - A `BigSum` built with `..Default::default()` (0b builds them that way) has it false, so it
      can't subtract. That is an error the host sees, never a wrong display scale.
    - Combining sums (piece 5's workers) ANDs the flag.
  - Combining piece 5's workers rescales to the larger scale.
- **Moments (Σx²):**
  - The square of a wide value needs a Big × Big multiply.
  - Every square, narrow or wide, is aligned at one accumulator scale: twice the largest display
    scale seen. It is rescaled by 10^Δ as the sum's is.
  - Example: 1.5² at scale 2 and 2.25² at scale 4 add as 22500 + 50625 at scale 4, which is
    7.3125.
- **Percentile radix keys** are one key for every numeric, so values of mixed scales and forms
  interleave correctly:
  - finite nonzero values take the wide key form (sign `01`/`03`, exponent, digits, terminator),
    with narrow ones built on the stack;
  - −Infinity takes `00`, zero `02`, +Infinity `04` and NaN `05`;
  - a fixed-scale column may keep today's i128 key as a fast path only when no segment of it holds
    a wide value, because keys from different segments are merged and compared with each other.
    Covering's encoding header records per section whether a wide value is present, and the fast
    path needs that clear in every segment the query reads. A section without the flag counts as
    possibly holding a wide value, so the fast path is off for it.
- **`percentile_cont`'s float8 cast** follows `numeric_float8` and `float8in`: correctly rounded,
  and 22003 on overflow (1e400) and on underflow to zero (1e−400). Rust's `parse::<f64>` returns
  0.0 for the latter, so it is checked.
- **DISTINCT sets and array-element group keys** go through `canon`.
- **Encodings:** PACKED takes numeric columns whose digits fit an i64, and a wide value never does,
  so a section holding one stays PLAIN or DICT. Packed constant compares check that the constant is
  narrow before taking the code path.

## What 0b changes

- **Narrow conversion is unchanged.** `rescale` keeps its i128 parse and calls
  `Value::numeric_from_text(text, Some(scale))` only when that parse fails. Narrow inserts run
  today's instructions. 0b's gate adds an insert into a narrow numeric column to prove it.
- **Unconstrained `numeric`** maps to `NumericAny` through `numeric_from_text(text, None)`, once
  Covering ships the bare kind. `numeric-needs-typmod` is dropped then. `numeric-too-wide` is
  dropped now.
- **Pending rows:** `row.rs`'s `value_out`/`value_in` encoding takes tag 14 with the same checks
  and length cap. Today `value_out` raises `row_error`, so every insert of a wide row would fail.
- **Results:** every reader of a `Value` from the engine learns `WideNumeric`, converting through
  `numeric_text` and `numeric_in`:
  - `count.rs`'s `value_datum`, for aggregate min and max, which today raises `internal`;
  - group keys (`GROUP BY` and facets);
  - index-only column reads;
  - sort-key tuples handed back for `ORDER BY`;
  - range bounds of `numrange` columns.

  A finalizer that matches only `Decimal` must error with an id, never drop a result.
  - `big_text` converts a `BigSum` by dividing by 10⁹ per pass, linear per output digit group,
    rather than by 10 per digit.
- **Descriptors:** `kind_out`/`kind_in` learn `NumericAny`.
- **Filter constants** follow the same conversion, so a wide constant is exact, not refused.
  `::numeric` casts of jsonb stay residual, as today.
- **Piece 5's shared threshold** holds a `SortTuple`. A wide sort key can make it up to 147 KB:
  either size the slot for it, or skip pruning by threshold when the tuple doesn't fit. Never
  truncate it.

## Tests (engine)

- **Comparison:** random pairs from a domain mixing narrow values, wide values near and far from the
  i128 boundary, signed scales, zero, specials and the extremes of the bounds. `pg_cmp` must agree
  with an independent text reference.
  - The reference compares by class first: −Infinity, negative, zero, positive, +Infinity, NaN.
  - Within a sign it compares magnitudes. It strips leading zeros from the integer digits and
    trailing zeros from the fraction digits. Then it compares the integer digits by length and then
    digit by digit, then the fraction digits, where a prefix is smaller.
  - It reverses that magnitude order when both values are negative.
  - So 99 < 100, −100 < −99, −1.55 < −1.5, −1.55e40 < −1.5e40, and 1.5 = 1.50.
  - A mixed list sorted by `pg_cmp` must match the reference.
- **Round trip:** text → value → text keeps the value and the display scale. Narrow results equal
  today's `Decimal`s exactly. Text outside the bounds is None.
- **Oracle:** the domain of numeric columns draws wide values. Filters (`<`, `=`, `IN`, ranges),
  `ORDER BY`, min, max and sums must agree with the oracle across blocks that mix both forms. Sums
  are also checked against a text-decimal sum written in the test, independent of `Big`.
- **Crafted bytes:** every malformed form, every bound broken (E = i32::MAX, too many fraction
  digits, D below n − E), a length past the limit, and a length past the bytes left. Each must be
  an error from decode, insert and `verify`: never a panic, never an allocation past what the
  bytes justify. A resealed segment holding them fails `verify_deep`.
- **Summaries:** one block with a narrow min and a wide max, and the reverse, under filters whose
  constants land on, between and beyond them.
- **No silent skips:** an aggregate over a crafted unsummable value errors.
- **`count`, `min` and `max`** over numeric columns of any scale don't fold (no error at scale > 0).
- **Sums with signs:** a sum mixing large positive and negative wide values matches the text
  reference.

## Why performance doesn't suffer

- **No new code for narrow values.** `Decimal` keeps its layout, encoding (tag 3) and comparison.
  The new code is extra `match` arms on the `Value` tag, a jump that doesn't move, plus a new
  decode tag and a new sum accumulator that stays empty. A narrow-only column's bytes are
  identical to today's, so its decode, summaries, filters, sorts and sums run today's
  instructions.
- **Mixed columns:** a narrow row costs one exponent compare per comparison with a wide value, with
  no allocation.
- **Wide values cost only themselves:**
  - decoding allocates and validates O(n);
  - wide-vs-wide compares are one `memcmp`;
  - sums are O(n) per value plus one conversion per group.
- **Proof by instruction counts:**
  - the one-leaf gate;
  - covered narrow-numeric workloads before vs after, at most +0.5% allowed: filter, `IN`, order,
    sum, min/max, and a high-cardinality `GROUP BY` for the `Acc` size;
  - the same workloads over a wide numeric column, reported separately.

## Review history

- **Security review of be95e20 (the work-in-progress commit).** Same finding as r1's blocker:
  exponent and scale unchecked. Folded into the bounds above.
- **r1 → r2.** The Claude stand-in reviewed in Codex's place (Codex at its usage limit): NOT
  ALIGNED, 1 blocking, 5 important, 2 minor. Folded in:
  - blocking: exponent and display-scale bounds;
  - important:
    - allocation-free narrow-vs-wide compares;
    - linear sums in base-10⁹ limbs;
    - NumericAny sum scale and subtract;
    - the full Covering and 0b lists;
  - minor:
    - 0b's narrow path stays on its i128 parse;
    - canon in i32;
    - the MAX digits off-by-one (147,455).

  Hand checks of the byte format passed: 1e100, −123.450, prefixes, the i128 boundary, 1e−16383.
- **Grok r1 (on r1): NOT ALIGNED, 1 blocking, 5 important, 1 minor.** Most of it r2 already holds:
  - the bounds;
  - the narrow ingest path;
  - text-reference sums and errors for failed folds;
  - the canon prefix.

  Added in r2:
  - the format-version rule;
  - the readers 0b must teach;
  - the comparison reference spelled out (99 < 100, 1.5 = 1.50);
  - jsonb casts stay residual.

  Not taken: rescaling in `subtract` for unconstrained sums. It keeps the value exact, but shows the
  display scale of the rows before the subtract (3.00 where Postgres shows 3), a silent
  difference. So subtracting `NumericAny` sums fails closed and the host recomputes.
- **Stand-in r2 (on r2): NOT ALIGNED, 0 blocking, 3 important, 5 minor.** Folded in as r3:
  - important:
    - only `sum`/`avg` fold, since otherwise `count` over a scale-2 column would error;
    - one radix key for every numeric;
    - the `scale_from_data` marker that makes `NumericAny` subtract fail closed;
  - minor:
    - the canonical check moved into `wide_parse`;
    - the stack buffer in key form (trailing zeros dropped);
    - i64 limbs without carries in an `Option<Box<_>>`;
    - canon's ending argument restated for an i32 scale;
    - the scale range for narrow `NumericAny` values;
    - the float8 underflow;
    - the display-scale exception stated once.

  The frozen tables in the parity-foundation spec (Logical types; `Value`) are updated with the
  implementation.
- **Grok r2 (on r3): NOT ALIGNED, 2 blocking, 5 important, 1 minor.** Folded in as r4:
  - blocking:
    - the narrow-vs-wide compare is the encoding's memcmp, sign included, so a negative pair can't
      come out in magnitude order; the shortcut's direction is stated per sign;
    - the canonical check uses i128's bound for each sign, so −2^127 stays narrow;
  - important:
    - only the written bytes are compared;
    - sum digits are split at limb boundaries, so the i64 budget holds;
    - the percentile fast path is forbidden once any segment holds a wide value;
    - `fixed_scale` makes subtract fail closed even for default-built sums, and combine ANDs it;
    - moments are aligned at twice the largest display scale;
  - minor: the narrow exponent is computed in i32.

  The text reference already reverses magnitude order for negatives.
- **Stand-in r3 (on r4): NOT ALIGNED, 1 important, 3 minor. With the important one folded in, it
  called the note aligned.** Folded in as r5:
  - important: normalize before every rescale and before combining, then shift by whole limbs plus
    a multiply of normalized limbs;
  - minor:
    - `fixed_scale` is true for every sum but `NumericAny`'s, and survives subtract;
    - the compare writes the sign and exponent first and the digits only on a tie, so the cost text
      holds;
    - canon's scale interval;
    - the fast path's flag default.
- **Grok r3 (on r5), the last round: NOT ALIGNED, 3 important, 2 minor.** All of them are
  precision fixes to the text; none changes the design. Folded in as r6:
  - important:
    - the tie compare's slices (digits and terminator against `wide[5..6+n]`);
    - a `NumericAny` sum raises its running scale before folding;
    - the text reference's negative reversal spelled out, with negative examples;
  - minor:
    - the parity-foundation tables updated (Logical types and `Value`);
    - the `Acc` word stated.

  After three rounds the stand-in called the note aligned once r5's change was in, and Grok's last
  findings are all wording. The review closes at r6.
