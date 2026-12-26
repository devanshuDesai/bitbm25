//! Contract v2's data model: the values a covered column holds, how fields and columns are
//! declared at build, and the error payload hosts read (`docs/superpowers/specs/
//! 2026-12-03-parity-foundation-design.md`, "Contract v2" and "Logical types").

use std::borrow::Cow;
use std::cmp::Ordering;
use std::io;
use std::ops::Range;

use crate::{bad_input, Analyzer, Incompatible, Params};

/// One value of a covered column, in the engine's own encoding of the Postgres types it stands
/// for. `Value<'static>` is the owned form.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> {
    Null,
    /// int2, int4, int8.
    Int(i64),
    /// float4, float8: `-0.0` kept, every NaN one NaN.
    Float(f64),
    Numeric(Decimal),
    /// A finite, nonzero numeric whose digits at its scale don't fit a `Decimal`'s i128: an
    /// order-preserving key (memcmp is Postgres's order) and its display scale. Made by
    /// `Value::numeric_from_text`; see docs/superpowers/specs/2026-12-05-wide-numeric-design.md.
    WideNumeric(Cow<'a, [u8]>),
    Bool(bool),
    Uuid([u8; 16]),
    /// Days since 2000-01-01, Postgres's own; ±infinity as `i32::MIN` / `i32::MAX`.
    Date(i32),
    /// Microseconds since 2000-01-01 (UTC for timestamptz), Postgres's own; ±infinity as
    /// `i64::MIN` / `i64::MAX`.
    Time(i64),
    Keyword(Cow<'a, [u8]>),
    Range(Box<RangeValue<'a>>),
    /// The values of a multi-valued (array) column.
    Multi(Cow<'a, [Value<'a>]>),
}

impl Value<'static> {
    /// This owned value under any lifetime (`Value` is invariant in it): no bytes are copied.
    pub(crate) fn shorten<'a>(self) -> Value<'a> {
        match self {
            Value::Null => Value::Null,
            Value::Int(v) => Value::Int(v),
            Value::Float(v) => Value::Float(v),
            Value::Numeric(v) => Value::Numeric(v),
            Value::WideNumeric(v) => Value::WideNumeric(Cow::Owned(v.into_owned())),
            Value::Bool(v) => Value::Bool(v),
            Value::Uuid(v) => Value::Uuid(v),
            Value::Date(v) => Value::Date(v),
            Value::Time(v) => Value::Time(v),
            Value::Keyword(v) => Value::Keyword(Cow::Owned(v.into_owned())),
            Value::Range(r) => {
                let RangeValue { lower, upper, flags } = *r;
                Value::Range(Box::new(RangeValue { lower: lower.shorten(), upper: upper.shorten(), flags }))
            }
            Value::Multi(vs) => Value::Multi(Cow::Owned(vs.into_owned().into_iter().map(Value::shorten).collect())),
        }
    }
}

impl Value<'_> {
    /// This value, its bytes borrowed: no keyword or wide numeric is copied.
    pub(crate) fn borrowed(&self) -> Value<'_> {
        match self {
            Value::WideNumeric(v) => Value::WideNumeric(Cow::Borrowed(v)),
            Value::Keyword(v) => Value::Keyword(Cow::Borrowed(v)),
            v => v.clone().into_owned().shorten(),
        }
    }

    pub fn into_owned(self) -> Value<'static> {
        match self {
            Value::Null => Value::Null,
            Value::Int(v) => Value::Int(v),
            Value::Float(v) => Value::Float(v),
            Value::Numeric(v) => Value::Numeric(v),
            Value::WideNumeric(v) => Value::WideNumeric(Cow::Owned(v.into_owned())),
            Value::Bool(v) => Value::Bool(v),
            Value::Uuid(v) => Value::Uuid(v),
            Value::Date(v) => Value::Date(v),
            Value::Time(v) => Value::Time(v),
            Value::Keyword(v) => Value::Keyword(Cow::Owned(v.into_owned())),
            Value::Range(r) => {
                let RangeValue { lower, upper, flags } = *r;
                Value::Range(Box::new(RangeValue { lower: lower.into_owned(), upper: upper.into_owned(), flags }))
            }
            Value::Multi(vs) => Value::Multi(Cow::Owned(vs.into_owned().into_iter().map(Value::into_owned).collect())),
        }
    }
}

/// `k` as the text of a pattern or a filter's constant, which every term, block or row is compared
/// with. No bytes are borrowed from a static: an empty `Vec`'s address is unmapped, and glibc's
/// AVX-512 `memcmp` takes 52 ns to compare no bytes there on Zen 4, against 1.6 at a mapped one
/// (`bench/empty_compares.rs`).
pub(crate) fn keyword<'a>(k: impl Into<Cow<'a, [u8]>>) -> Cow<'static, [u8]> {
    static NOTHING: [u8; 1] = [0];
    match k.into() {
        k if k.is_empty() => Cow::Borrowed(&NOTHING[..0]),
        k => Cow::Owned(k.into_owned()),
    }
}

/// A Postgres `numeric`: `digits × 10^(−scale)`, scale signed (Postgres allows −1000..1000, so
/// `numeric(1,-100)` holds `1e100`), or one of its specials.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decimal {
    Finite { digits: i128, scale: i16 },
    NaN,
    PosInf,
    NegInf,
}

/// A range value: bounds in the scalar kind of its column. An infinite bound's value is `Null`.
#[derive(Clone, Debug, PartialEq)]
pub struct RangeValue<'a> {
    pub lower: Value<'a>,
    pub upper: Value<'a>,
    pub flags: RangeFlags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeFlags {
    pub empty: bool,
    pub lower_inc: bool,
    pub upper_inc: bool,
    pub lower_inf: bool,
    pub upper_inf: bool,
}

/// The logical kind of a covered column (the spec's frozen table).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    Int,
    Float,
    /// `numeric(p, s)`; every value is given at this scale.
    Numeric { scale: i16 },
    Bool,
    Uuid,
    Date,
    Timestamp,
    TimestampTz,
    Keyword,
    /// A range over a scalar kind.
    Range(Box<ColumnKind>),
    /// `numeric` with no fixed scale (unconstrained `numeric`, `numrange`'s bounds): each value
    /// carries its own display scale, in 0..=16383.
    NumericAny,
}

/// How a covered column is declared at build.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSpec {
    pub kind: ColumnKind,
    /// An array column: each row's value is `Value::Multi`.
    pub multi: bool,
}

impl ColumnSpec {
    pub fn new(kind: ColumnKind, multi: bool) -> ColumnSpec {
        ColumnSpec { kind, multi }
    }
}

/// Where dropped tokens and array element boundaries leave positions (TIN's `position_gaps`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PositionGaps {
    /// Dropped tokens take no position; array elements follow on (today's stream).
    #[default]
    Collapse,
    /// Each dropped token keeps its position; array elements are 100 positions apart.
    Preserve,
}

/// How a text field is declared at build.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct FieldSpec {
    pub analyzer: Analyzer,
    /// The analyzer queries on this field go through, when not `analyzer`. Stored for the host,
    /// which analyzes query text.
    pub search_analyzer: Option<Analyzer>,
    pub params: Params,
    pub positions: bool,
    pub gaps: PositionGaps,
}

impl FieldSpec {
    /// Default k1 and b, no positions, `Collapse`.
    pub fn new(analyzer: Analyzer) -> FieldSpec {
        FieldSpec { analyzer, search_analyzer: None, params: Params::default(), positions: false, gaps: PositionGaps::Collapse }
    }
}

/// The identity of the schema a segment was built under: a fingerprint of everything but
/// discovered jsonb paths, and how many of those there were.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SchemaId {
    pub base: u64,
    pub paths: u32,
}

/// An index's fields and columns, by schema index, as the host's descriptor holds them: what a
/// builder builds, and what searches and merges take as current (`Search::with_schema`).
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct Schema {
    pub id: SchemaId,
    pub fields: Vec<FieldSpec>,
    pub columns: Vec<ColumnSpec>,
    /// The field whose lengths order rows. `None` for an index's first build, which picks the field
    /// with the largest average length and reports it (`SegmentInfo::order_field`): a builder over
    /// its rows, `Merge::as_one_build` over all its parts'. A host that never records it leaves each
    /// later builder to pick its own; every other merge keeps its first part's.
    pub order_field: Option<u16>,
}

impl Schema {
    pub fn new(id: SchemaId, fields: Vec<FieldSpec>, columns: Vec<ColumnSpec>) -> Schema {
        Schema { id, fields, columns, order_field: None }
    }
}

/// SQL's three truth values: a leaf's result for a row (`Cursor::leaves`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Truth {
    True,
    False,
    Unknown,
}

/// One row's value of a text field: a string, or an array's elements (NULL elements left out).
#[derive(Clone, Copy, Debug)]
pub enum TextValue<'a> {
    One(&'a str),
    Many(&'a [&'a str]),
}

/// The structured payload of an engine error (`io::Error::get_ref`), so a host fills its error
/// fields without parsing messages.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Diagnostic {
    /// Bytes in a format this build doesn't read: rebuild.
    Incompatible(Incompatible),
    /// A refused input: a stable `id` (never reworded), the construct refused, where it is in the
    /// query text if it came from one, and the values that explain it.
    Refused { id: &'static str, construct: String, span: Option<Range<usize>>, values: Vec<(&'static str, String)> },
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Diagnostic::Incompatible(i) => i.fmt(f),
            Diagnostic::Refused { id, construct, .. } => write!(f, "{construct} ({id})"),
        }
    }
}

impl std::error::Error for Diagnostic {}

impl Value<'_> {
    /// Appends this value's bytes: a tag byte, then fixed-width little-endian fields; keywords and
    /// arrays as a u32 length and their contents; ranges as a flags byte and both bounds.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Value::Null => out.push(0),
            Value::Int(v) => {
                out.push(1);
                out.extend(v.to_le_bytes());
            }
            Value::Float(v) => {
                out.push(2);
                out.extend(v.to_bits().to_le_bytes());
            }
            Value::Numeric(d) => match *d {
                Decimal::Finite { digits, scale } => {
                    out.push(3);
                    out.extend(digits.to_le_bytes());
                    out.extend(scale.to_le_bytes());
                }
                Decimal::NaN => out.push(4),
                Decimal::PosInf => out.push(5),
                Decimal::NegInf => out.push(6),
            },
            Value::WideNumeric(v) => {
                out.push(14);
                out.extend((v.len() as u32).to_le_bytes());
                out.extend_from_slice(v);
            }
            Value::Bool(v) => out.extend([7, *v as u8]),
            Value::Uuid(v) => {
                out.push(8);
                out.extend(v);
            }
            Value::Date(v) => {
                out.push(9);
                out.extend(v.to_le_bytes());
            }
            Value::Time(v) => {
                out.push(10);
                out.extend(v.to_le_bytes());
            }
            Value::Keyword(v) => {
                out.push(11);
                out.extend((v.len() as u32).to_le_bytes());
                out.extend(v.iter());
            }
            Value::Range(r) => {
                let f = r.flags;
                out.push(12);
                out.push(f.empty as u8 | (f.lower_inc as u8) << 1 | (f.upper_inc as u8) << 2 | (f.lower_inf as u8) << 3 | (f.upper_inf as u8) << 4);
                r.lower.encode(out);
                r.upper.encode(out);
            }
            Value::Multi(vs) => {
                out.push(13);
                out.extend((vs.len() as u32).to_le_bytes());
                vs.iter().for_each(|v| v.encode(out));
            }
        }
    }

    /// How many bytes `encode` writes.
    pub(crate) fn encoded_len(&self) -> usize {
        match self {
            Value::Null | Value::Numeric(Decimal::NaN | Decimal::PosInf | Decimal::NegInf) => 1,
            Value::Int(_) | Value::Float(_) | Value::Time(_) => 9,
            Value::Numeric(Decimal::Finite { .. }) => 19,
            Value::Bool(_) => 2,
            Value::Uuid(_) => 17,
            Value::Date(_) => 5,
            Value::Keyword(k) => 5 + k.len(),
            Value::WideNumeric(w) => 5 + w.len(),
            Value::Range(r) => 2 + r.lower.encoded_len() + r.upper.encoded_len(),
            Value::Multi(vs) => 5 + vs.iter().map(Value::encoded_len).sum::<usize>(),
        }
    }

    /// `encode` into a writer, a keyword's bytes passed straight through; returns the length.
    pub(crate) fn write_to(&self, w: &mut dyn io::Write) -> io::Result<usize> {
        match self {
            Value::Keyword(k) => {
                w.write_all(&[11])?;
                w.write_all(&(k.len() as u32).to_le_bytes())?;
                w.write_all(k)?;
                Ok(5 + k.len())
            }
            Value::Multi(vs) => {
                w.write_all(&[13])?;
                w.write_all(&(vs.len() as u32).to_le_bytes())?;
                let mut n = 5;
                for v in vs.iter() {
                    n += v.write_to(w)?;
                }
                Ok(n)
            }
            v => {
                let mut b = Vec::with_capacity(32);
                v.encode(&mut b);
                w.write_all(&b)?;
                Ok(b.len())
            }
        }
    }

    /// Reads a value `encode` wrote from the front of `b`, advancing it. Nesting is bounded by what
    /// a column holds (an array of ranges of scalars), so corrupt bytes can't exhaust the stack, and
    /// no array is allocated for more elements than there are bytes left.
    pub(crate) fn decode(b: &mut &[u8]) -> io::Result<Value<'static>> {
        Value::decode_at(b, 2, |k: &[u8]| Cow::Owned(k.to_vec()))
    }

    /// `decode`, keywords borrowed from `b`.
    pub(crate) fn decode_ref<'b>(b: &mut &'b [u8]) -> io::Result<Value<'b>> {
        Value::decode_at(b, 2, Cow::Borrowed)
    }

    /// The value at the front of `b`, each keyword's bytes kept as `kw` makes them (copied, or
    /// borrowed from `b`).
    #[inline(never)] // as 7b39232's (recursive): callers' inlining stays as it was
    fn decode_at<'b, 'o, K: Fn(&'b [u8]) -> Cow<'o, [u8]> + Copy>(b: &mut &'b [u8], depth: u32, kw: K) -> io::Result<Value<'o>> {
        fn take<'b>(b: &mut &'b [u8], n: usize) -> io::Result<&'b [u8]> {
            if b.len() < n {
                return Err(bad_input("truncated value bytes"));
            }
            let (head, rest) = b.split_at(n);
            *b = rest;
            Ok(head)
        }
        fn arr<const N: usize>(b: &mut &[u8]) -> io::Result<[u8; N]> {
            Ok(take(b, N)?.try_into().expect("N bytes"))
        }
        Ok(match take(b, 1)?[0] {
            0 => Value::Null,
            1 => Value::Int(i64::from_le_bytes(arr(b)?)),
            2 => Value::Float(f64::from_bits(u64::from_le_bytes(arr(b)?))),
            3 => Value::Numeric(Decimal::Finite { digits: i128::from_le_bytes(arr(b)?), scale: i16::from_le_bytes(arr(b)?) }),
            4 => Value::Numeric(Decimal::NaN),
            5 => Value::Numeric(Decimal::PosInf),
            6 => Value::Numeric(Decimal::NegInf),
            7 => Value::Bool(take(b, 1)?[0] != 0),
            8 => Value::Uuid(arr(b)?),
            9 => Value::Date(i32::from_le_bytes(arr(b)?)),
            10 => Value::Time(i64::from_le_bytes(arr(b)?)),
            11 => {
                let n = u32::from_le_bytes(arr(b)?) as usize;
                Value::Keyword(kw(take(b, n)?))
            }
            12 | 13 if depth == 0 => return Err(bad_input("value bytes nested too deep")),
            12 => {
                let f = take(b, 1)?[0];
                let flags = RangeFlags { empty: f & 1 != 0, lower_inc: f & 2 != 0, upper_inc: f & 4 != 0, lower_inf: f & 8 != 0, upper_inf: f & 16 != 0 };
                let (lower, upper) = (Value::decode_at(b, depth - 1, kw)?, Value::decode_at(b, depth - 1, kw)?);
                Value::Range(Box::new(RangeValue { lower, upper, flags }))
            }
            13 => {
                let n = u32::from_le_bytes(arr(b)?) as usize;
                if n > b.len() {
                    return Err(bad_input("value bytes claim more elements than they hold"));
                }
                // reserved at once (each element takes at least a byte, checked above): an
                // array never grows by doubling (F8)
                let mut vs = Vec::with_capacity(n);
                for _ in 0..n {
                    vs.push(Value::decode_at(b, depth - 1, kw)?);
                }
                Value::Multi(Cow::Owned(vs))
            }
            // its bytes copied or borrowed as a keyword's are (F8)
            14 => Value::WideNumeric(kw(take_wide(b)?)),
            t => return Err(bad_input(format!("unknown value tag {t}"))),
        })
    }
}

// ---- Wide numerics: docs/superpowers/specs/2026-12-05-wide-numeric-design.md

/// A wide numeric's bytes (after its tag), validated: out of line, so narrow decoding stays as it
/// was. The length is checked against the limit and the bytes left before anything is copied.
#[cold]
#[inline(never)]
fn take_wide<'b>(b: &mut &'b [u8]) -> io::Result<&'b [u8]> {
    let (len, rest) = b.split_first_chunk::<4>().ok_or_else(|| bad_input("truncated value bytes"))?;
    let n = u32::from_le_bytes(*len) as usize;
    if n > MAX_WIDE_BYTES || n > rest.len() {
        return Err(bad_input("wide numeric bytes too long"));
    }
    let (w, rest) = rest.split_at(n);
    if wide_parse(w).is_none() {
        return Err(bad_input("malformed wide numeric bytes"));
    }
    *b = rest;
    Ok(w)
}

/// Postgres's numeric limits, which bound every wide value: digits before the point (the
/// exponent), digits after it, and the display scale.
const MAX_WIDE_EXP: i64 = 131_072;
const MAX_WIDE_FRACTION: i64 = 16_383;
const WIDE_DSCALE: std::ops::RangeInclusive<i64> = -1000..=16_383;
/// Most digits a wide numeric holds: 131,072 before the point and 16,383 after.
pub(crate) const MAX_WIDE_DIGITS: usize = 147_455;
/// Most bytes one takes: sign, exponent, digits, terminator, display scale.
pub(crate) const MAX_WIDE_BYTES: usize = MAX_WIDE_DIGITS + 8;

/// The bytes of ±0.d₁…dₙ × 10^exp at display scale `dscale`; `digits` are ASCII, the first and
/// last nonzero.
pub(crate) fn wide_bytes(neg: bool, digits: &[u8], exp: i32, dscale: i16) -> Vec<u8> {
    let flip = |x: u8| if neg { !x } else { x };
    let mut b = Vec::with_capacity(digits.len() + 8);
    b.push(if neg { 0x01 } else { 0x03 });
    b.extend(((exp as u32) ^ 0x8000_0000).to_be_bytes().map(flip));
    b.extend(digits.iter().map(|&d| flip(d - b'0' + 1)));
    b.push(flip(0));
    b.extend(dscale.to_be_bytes());
    b
}

/// Wide bytes as the format allows them: their sign and digit count, else None. Well formed
/// (sign, digit bytes, no leading or trailing zero digit, terminator), within Postgres's limits
/// (the exponent, the fraction digits, the display scale, which shows every digit), and
/// canonical: the integer at the display scale passes an i128 of its sign, so a value has one
/// form. Every way wide bytes come in (decode, insert, `verify`) goes through here.
pub(crate) fn wide_parse(b: &[u8]) -> Option<(bool, usize)> {
    let n = b.len().checked_sub(8)?;
    if n == 0 || n > MAX_WIDE_DIGITS {
        return None;
    }
    let neg = match b[0] {
        0x01 => true,
        0x03 => false,
        _ => return None,
    };
    let flip = |x: u8| if neg { !x } else { x };
    let digits = &b[5..5 + n];
    // digit bytes 1..=10 (0..9), the first and last not a zero, then the terminator
    let formed = flip(b[5 + n]) == 0 && digits.iter().all(|&x| (1..=10).contains(&flip(x))) && flip(digits[0]) != 1 && flip(digits[n - 1]) != 1;
    if !formed {
        return None;
    }
    let exp = (u32::from_be_bytes([b[1], b[2], b[3], b[4]].map(flip)) ^ 0x8000_0000) as i32 as i64;
    let dscale = i16::from_be_bytes([b[6 + n], b[7 + n]]) as i64;
    let within = exp <= MAX_WIDE_EXP && n as i64 - exp <= MAX_WIDE_FRACTION && WIDE_DSCALE.contains(&dscale) && dscale >= n as i64 - exp;
    // canonical: the integer at the display scale has exp + dscale digits; 39 of them are
    // compared with i128's bound for the sign (−2^127 is narrow, 2^127 wide)
    let canonical = match exp + dscale {
        ..=38 => false,
        39 => {
            let bound = if neg { b"170141183460469231731687303715884105728" } else { b"170141183460469231731687303715884105727" };
            let digit = |i: usize| digits.get(i).map_or(0, |&x| flip(x) - 1);
            (0..39).map(digit).cmp(bound.iter().map(|c| c - b'0')).is_gt()
        }
        _ => true,
    };
    (within && canonical).then_some((neg, n))
}

/// The part of well-formed wide bytes that orders them (all but the display scale).
fn wide_key(b: &[u8]) -> &[u8] {
    &b[..b.len().saturating_sub(2)]
}

/// Well-formed wide bytes' parts: sign, ASCII digits, exponent, display scale.
pub(crate) fn wide_parts(b: &[u8]) -> Option<(bool, Vec<u8>, i32, i16)> {
    let (neg, n) = wide_parse(b)?;
    let flip = |x: u8| if neg { !x } else { x };
    let exp = (u32::from_be_bytes([b[1], b[2], b[3], b[4]].map(flip)) ^ 0x8000_0000) as i32;
    let digits = b[5..5 + n].iter().map(|&x| flip(x) - 1 + b'0').collect();
    Some((neg, digits, exp, i16::from_be_bytes([b[6 + n], b[7 + n]])))
}

/// `pg_cmp` where a wide numeric takes part: out of line, so the narrow arms stay as they were.
#[cold]
#[inline(never)]
fn cmp_wide(a: &Value, b: &Value) -> Option<Ordering> {
    Some(match (a, b) {
        (Value::WideNumeric(a), Value::WideNumeric(b)) => wide_key(a).cmp(wide_key(b)),
        (Value::Numeric(a), Value::WideNumeric(b)) => cmp_narrow_wide(a, b),
        (Value::WideNumeric(a), Value::Numeric(b)) => cmp_narrow_wide(b, a).reverse(),
        _ => return None,
    })
}

/// A narrow numeric against a wide one, with no allocation: by class (−Infinity, negative,
/// zero, positive, +Infinity, NaN); within a sign, at the wide value's own display scale the wide
/// value is the larger in magnitude (its canonical form passes every i128); else by the order
/// keys: the narrow value's sign and exponent bytes first, its digits only when those tie.
fn cmp_narrow_wide(a: &Decimal, w: &[u8]) -> Ordering {
    let neg = w.first() == Some(&0x01);
    let class = match *a {
        Decimal::NegInf => 0,
        Decimal::Finite { digits, .. } => 2 + digits.signum() as i8,
        Decimal::PosInf => 4,
        Decimal::NaN => 5,
    };
    let Decimal::Finite { digits, scale } = *a else { return class.cmp(&if neg { 1 } else { 3 }) };
    match class.cmp(&if neg { 1 } else { 3 }) {
        Ordering::Equal => {}
        c => return c,
    }
    let flip = |x: u8| if neg { !x } else { x };
    let dscale = w.len().checked_sub(2).and_then(|at| w.get(at..)).map(|d| i16::from_be_bytes([d[0], d[1]]));
    if dscale == Some(scale) {
        return if neg { Ordering::Greater } else { Ordering::Less };
    }
    // the narrow key in a stack buffer: sign, exponent; digits (trailing zeros dropped) and the
    // terminator only on a tie
    let m = digits.unsigned_abs();
    let exp = m.ilog10() as i32 + 1 - scale as i32;
    let mut key = [0u8; 45];
    key[0] = w[0];
    key[1..5].copy_from_slice(&((exp as u32) ^ 0x8000_0000).to_be_bytes().map(flip));
    match key[..5].cmp(w.get(..5).unwrap_or(&[])) {
        Ordering::Equal => {}
        c => return c,
    }
    let mut ds = [0u8; 39];
    let (mut v, mut at) = (m, 39);
    while v > 0 {
        at -= 1;
        ds[at] = (v % 10) as u8;
        v /= 10;
    }
    let ds = &ds[at..];
    let ds = &ds[..ds.iter().rposition(|&d| d != 0).map_or(0, |p| p + 1)];
    for (k, &d) in key[5..].iter_mut().zip(ds) {
        *k = flip(d + 1);
    }
    key[5 + ds.len()] = flip(0);
    key[5..6 + ds.len()].cmp(wide_key(w).get(5..).unwrap_or(&[]))
}

/// Whether wide bytes are a value of a `Numeric { scale }` column: as the format allows them
/// (`wide_parse`), at that display scale.
pub(crate) fn wide_fits(b: &[u8], scale: i16) -> bool {
    wide_parse(b).is_some() && b.len() >= 2 && i16::from_be_bytes([b[b.len() - 2], b[b.len() - 1]]) == scale
}

/// Wide bytes whose value, trailing zeros dropped, a `Decimal` holds: its digits and scale (in
/// i32, as `canon` computes scales).
pub(crate) fn wide_as_decimal(b: &[u8]) -> Option<(i128, i32)> {
    if wide_parse(b)?.1 > 39 {
        return None; // more digits than an i128 holds: no digit string is built
    }
    let (neg, digits, exp, _) = wide_parts(b)?;
    let d: i128 = format!("{}{}", if neg { "-" } else { "" }, std::str::from_utf8(&digits).ok()?).parse().ok()?;
    Some((d, digits.len() as i32 - exp))
}

impl Value<'static> {
    /// A numeric from Postgres's `numeric_out` text: `NaN`, `Infinity`, `-Infinity`, or an
    /// optional `-`, digits and an optional `.` and digits. At scale `scale` (None: the text's own
    /// display scale, for an unconstrained column): `Numeric` when the digits there fit an i128,
    /// else `WideNumeric`. None for other text, a digit below the scale, or more significant
    /// digits than Postgres holds (`MAX_WIDE_DIGITS`): a host refuses those, never drops them.
    pub fn numeric_from_text(text: &str, scale: Option<i16>) -> Option<Value<'static>> {
        match text {
            "NaN" => return Some(Value::Numeric(Decimal::NaN)),
            "Infinity" => return Some(Value::Numeric(Decimal::PosInf)),
            "-Infinity" => return Some(Value::Numeric(Decimal::NegInf)),
            _ => {}
        }
        if text.len() > 2 * MAX_WIDE_DIGITS {
            return None;
        }
        let (neg, body) = text.strip_prefix('-').map_or((false, text), |b| (true, b));
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        if int.is_empty() || !digits(int) || !digits(frac) || (body.contains('.') && frac.is_empty()) {
            return None;
        }
        let scale = match scale {
            Some(s) => s,
            None => i16::try_from(frac.len()).ok()?,
        };
        // the digits at the scale: zeros added, or zeros (only) cut
        let mut all = format!("{int}{frac}");
        let (have, want) = (frac.len() as i64, scale as i64);
        if want >= have {
            all.extend(std::iter::repeat_n('0', (want - have) as usize));
        } else {
            let keep = all.len().saturating_sub((have - want) as usize);
            if !all[keep..].bytes().all(|b| b == b'0') {
                return None;
            }
            all.truncate(keep);
        }
        let all = all.trim_start_matches('0');
        // narrow wherever an i128 holds the digits (at most 39 of them, the sign's own range)
        if all.len() <= 39 {
            if let Ok(d) = format!("{}{}", if neg { "-" } else { "" }, if all.is_empty() { "0" } else { all }).parse::<i128>() {
                return Some(Value::Numeric(Decimal::Finite { digits: d, scale }));
            }
        }
        let sig = all.trim_end_matches('0');
        let exp = all.len() as i64 - scale as i64;
        if sig.len() > MAX_WIDE_DIGITS || exp > MAX_WIDE_EXP || sig.len() as i64 - exp > MAX_WIDE_FRACTION || !WIDE_DSCALE.contains(&(scale as i64)) {
            return None; // past Postgres's limits
        }
        let w = wide_bytes(neg, sig.as_bytes(), exp as i32, scale);
        wide_parse(&w).map(|_| Value::WideNumeric(Cow::Owned(w)))
    }
}

impl Value<'_> {
    /// A numeric's text for Postgres's `numeric_in`, at its scale: `Numeric` and `WideNumeric`
    /// (None for other kinds).
    pub fn numeric_text(&self) -> Option<String> {
        let (neg, abs, scale) = match self {
            Value::Numeric(Decimal::NaN) => return Some("NaN".into()),
            Value::Numeric(Decimal::PosInf) => return Some("Infinity".into()),
            Value::Numeric(Decimal::NegInf) => return Some("-Infinity".into()),
            Value::Numeric(Decimal::Finite { digits, scale }) => (*digits < 0, digits.unsigned_abs().to_string(), *scale as i64),
            Value::WideNumeric(b) => {
                // within the bounds (`wide_parse`): the display scale shows every digit, and the
                // zeros after them are at most Postgres's 131,072 + 16,383
                let (neg, digits, exp, dscale) = wide_parts(b)?;
                let zeros = usize::try_from(exp as i64 - digits.len() as i64 + dscale as i64).ok()?;
                (neg, format!("{}{}", String::from_utf8(digits).ok()?, "0".repeat(zeros)), dscale as i64)
            }
            _ => return None,
        };
        let mut t = String::from(if neg { "-" } else { "" });
        if scale <= 0 {
            t.push_str(&abs);
            if abs != "0" {
                t.extend(std::iter::repeat_n('0', (-scale) as usize));
            }
        } else {
            let padded = format!("{abs:0>width$}", width = scale as usize + 1);
            let (i, f) = padded.split_at(padded.len() - scale as usize);
            t.push_str(i);
            t.push('.');
            t.push_str(f);
        }
        Some(t)
    }
}

impl Value<'_> {
    /// SQL order of two non-NULL values of the same kind, as Postgres's default btree operators
    /// give it: NaN equals NaN and sorts above every other float, numerics exact, keywords
    /// bytewise (Postgres's order under `C`). None for NULL, for values of different kinds, and
    /// for arrays. For a host that keeps its own order over values, such as key ranges.
    pub fn pg_cmp(&self, other: &Value) -> Option<Ordering> {
        pg_cmp(self, other)
    }
}

/// SQL order of two non-NULL values of the same kind, as Postgres's default btree operators give
/// it (the spec's frozen table): NaN equals NaN and sorts above every other float, `-0.0` equals
/// `0.0`; numerics are exact, `-Infinity` < finite < `+Infinity` < `NaN`; keywords bytewise;
/// ranges by `range_cmp`. None for NULL, for values of different kinds, and for arrays.
pub(crate) fn pg_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    Some(match (a, b) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => match (a.is_nan(), b.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => a.partial_cmp(b).expect("neither is NaN"),
        },
        (Value::Numeric(a), Value::Numeric(b)) => a.cmp_pg(b),
        (Value::WideNumeric(_), _) | (_, Value::WideNumeric(_)) => return cmp_wide(a, b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
        (Value::Date(a), Value::Date(b)) => a.cmp(b),
        (Value::Time(a), Value::Time(b)) => a.cmp(b),
        (Value::Keyword(a), Value::Keyword(b)) => a.cmp(b),
        (Value::Range(a), Value::Range(b)) => range_cmp(a, b),
        _ => return None,
    })
}

/// One bound of a range, as `rangetypes.c` compares them.
pub(crate) struct Bound<'a, 'v> {
    pub(crate) val: &'a Value<'v>,
    pub(crate) inf: bool,
    pub(crate) inc: bool,
    pub(crate) lower: bool,
}

pub(crate) fn lower<'a, 'v>(r: &'a RangeValue<'v>) -> Bound<'a, 'v> {
    Bound { val: &r.lower, inf: r.flags.lower_inf, inc: r.flags.lower_inc, lower: true }
}

pub(crate) fn upper<'a, 'v>(r: &'a RangeValue<'v>) -> Bound<'a, 'v> {
    Bound { val: &r.upper, inf: r.flags.upper_inf, inc: r.flags.upper_inc, lower: false }
}

/// `range_cmp_bounds`: an infinite lower bound first, an infinite upper last; at equal values an
/// inclusive lower before an exclusive one, an exclusive upper before an inclusive one.
pub(crate) fn cmp_bounds(a: &Bound, b: &Bound) -> Ordering {
    let side = |x: &Bound| if x.lower { Ordering::Less } else { Ordering::Greater };
    match (a.inf, b.inf) {
        (true, true) => return if a.lower == b.lower { Ordering::Equal } else { side(a) },
        (true, false) => return side(a),
        (false, true) => return side(b).reverse(),
        _ => {}
    }
    match cmp(a.val, b.val) {
        Ordering::Equal => match (a.inc, b.inc) {
            (false, false) if a.lower == b.lower => Ordering::Equal,
            (false, false) | (false, true) => side(a).reverse(),
            (true, false) => side(b),
            (true, true) => Ordering::Equal,
        },
        o => o,
    }
}

/// `range_cmp`: empty ranges first, then by lower bound, then by upper bound.
pub(crate) fn range_cmp(a: &RangeValue, b: &RangeValue) -> Ordering {
    match (a.flags.empty, b.flags.empty) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => cmp_bounds(&lower(a), &lower(b)).then_with(|| cmp_bounds(&upper(a), &upper(b))),
    }
}

/// `pg_cmp` says equal.
pub(crate) fn pg_eq(a: &Value, b: &Value) -> bool {
    pg_cmp(a, b) == Some(Ordering::Equal)
}

impl Decimal {
    /// Postgres's numeric order, exact at any scale.
    pub(crate) fn cmp_pg(&self, o: &Decimal) -> Ordering {
        // -Inf, then negatives, zero, positives, +Inf, NaN
        let class = |d: &Decimal| match *d {
            Decimal::NegInf => 0,
            Decimal::Finite { digits, .. } => 2 + digits.signum() as i8,
            Decimal::PosInf => 4,
            Decimal::NaN => 5,
        };
        match class(self).cmp(&class(o)) {
            Ordering::Equal => {}
            c => return c,
        }
        let (Decimal::Finite { digits: a, scale: sa }, Decimal::Finite { digits: b, scale: sb }) = (*self, *o) else { return Ordering::Equal };
        if sa == sb {
            return a.cmp(&b);
        }
        // the one of fewer fraction digits brought to the other's scale; both have one sign here
        // (or are both zero), so where that passes an i128 (10^d alone may) its magnitude is past
        // the other's and the sign decides
        let (x, y, swapped) = if sa < sb { (a, b, false) } else { (b, a, true) };
        let c = match 10i128.checked_pow((sb as i32 - sa as i32).unsigned_abs()).and_then(|p| x.checked_mul(p)) {
            Some(x) => x.cmp(&y),
            None => x.signum().cmp(&0),
        };
        if swapped { c.reverse() } else { c }
    }
}

/// Whether range `col` stands in `op` to `arg` (a range, or for `Contains` also an element of
/// the range's kind), under Postgres's range semantics: an empty range overlaps nothing, is
/// contained by every range and contains only empty ranges.
pub(crate) fn range_op(op: crate::RangeOp, col: &RangeValue, arg: &Value) -> bool {
    use crate::RangeOp;
    match (op, arg) {
        (RangeOp::Overlaps, Value::Range(r)) => overlaps(col, r),
        (RangeOp::Contains, Value::Range(r)) => contains(col, r),
        (RangeOp::ContainedBy, Value::Range(r)) => contains(r, col),
        (RangeOp::Contains, x) => !col.flags.empty && lower_at_most(col, x) && upper_at_least(col, x),
        (_, Value::Range(r)) if col.flags.empty || r.flags.empty => false,
        (RangeOp::Left, Value::Range(r)) => cmp_bounds(&upper(col), &lower(r)).is_lt(),
        (RangeOp::Right, Value::Range(r)) => cmp_bounds(&lower(col), &upper(r)).is_gt(),
        (RangeOp::NotRight, Value::Range(r)) => cmp_bounds(&upper(col), &upper(r)).is_le(),
        (RangeOp::NotLeft, Value::Range(r)) => cmp_bounds(&lower(col), &lower(r)).is_ge(),
        (RangeOp::Adjacent, Value::Range(r)) => adjacent(&upper(col), &lower(r)) || adjacent(&upper(r), &lower(col)),
        _ => false,
    }
}

/// `bounds_adjacent` for stored ranges: an upper and a lower bound at the same finite value,
/// exactly one inclusive (discrete kinds are canonical `[)`, so nothing lies between them either).
fn adjacent(up: &Bound, lo: &Bound) -> bool {
    !up.inf && !lo.inf && cmp(up.val, lo.val).is_eq() && up.inc != lo.inc
}

/// `lower(r)` or `upper(r)`: NULL for an empty range or an infinite bound.
pub(crate) fn bound_value<'a, 'v>(r: &'a RangeValue<'v>, upper: bool) -> &'a Value<'v> {
    let inf = if upper { r.flags.upper_inf } else { r.flags.lower_inf };
    if r.flags.empty || inf {
        &Value::Null
    } else if upper {
        &r.upper
    } else {
        &r.lower
    }
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    pg_cmp(a, b).unwrap_or(Ordering::Equal) // ponytail: kinds are checked when the filter is planned
}

/// The range's lower bound admits `x` from below.
fn lower_at_most(r: &RangeValue, x: &Value) -> bool {
    r.flags.lower_inf || match cmp(&r.lower, x) {
        Ordering::Less => true,
        Ordering::Equal => r.flags.lower_inc,
        Ordering::Greater => false,
    }
}

fn upper_at_least(r: &RangeValue, x: &Value) -> bool {
    r.flags.upper_inf || match cmp(&r.upper, x) {
        Ordering::Greater => true,
        Ordering::Equal => r.flags.upper_inc,
        Ordering::Less => false,
    }
}

/// `a`'s lower bound is at or before `b`'s upper bound, so some point can be in both.
fn lower_before_upper(a: &RangeValue, b: &RangeValue) -> bool {
    a.flags.lower_inf || b.flags.upper_inf || match cmp(&a.lower, &b.upper) {
        Ordering::Less => true,
        Ordering::Equal => a.flags.lower_inc && b.flags.upper_inc,
        Ordering::Greater => false,
    }
}

fn overlaps(a: &RangeValue, b: &RangeValue) -> bool {
    !a.flags.empty && !b.flags.empty && lower_before_upper(a, b) && lower_before_upper(b, a)
}

/// `a` contains every point of `b`.
fn contains(a: &RangeValue, b: &RangeValue) -> bool {
    if b.flags.empty {
        return true;
    }
    if a.flags.empty {
        return false;
    }
    let lower = a.flags.lower_inf || (!b.flags.lower_inf && match cmp(&a.lower, &b.lower) {
        Ordering::Less => true,
        Ordering::Equal => a.flags.lower_inc || !b.flags.lower_inc,
        Ordering::Greater => false,
    });
    let upper = a.flags.upper_inf || (!b.flags.upper_inf && match cmp(&a.upper, &b.upper) {
        Ordering::Greater => true,
        Ordering::Equal => a.flags.upper_inc || !b.flags.upper_inc,
        Ordering::Less => false,
    });
    lower && upper
}

/// The reference truth of filter `f` over a row whose covered columns hold `row_values` (missing
/// ones are NULL), from the spec's frozen table; `None` is UNKNOWN. The oracle's, separate from the
/// scan's per-block fast paths.
#[cfg(any(test, feature = "oracle"))]
pub(crate) fn filter_truth(f: &crate::Filter, row_values: &[Value]) -> Option<bool> {
    use crate::{CmpOp, Filter, RangeOp};
    let or = |a: Option<bool>, b: Option<bool>| match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    // `v op c` for one non-NULL scalar value; a NULL constant is UNKNOWN
    let cmp_one = |v: &Value, op: CmpOp, c: &Value| -> Option<bool> {
        let o = pg_cmp(v, c)?;
        Some(match op {
            CmpOp::Eq => o == Ordering::Equal,
            CmpOp::Ne => o != Ordering::Equal,
            CmpOp::Lt => o == Ordering::Less,
            CmpOp::Le => o != Ordering::Greater,
            CmpOp::Gt => o == Ordering::Greater,
            CmpOp::Ge => o != Ordering::Less,
        })
    };
    // a scalar directly; an array as `= ANY`: TRUE if an element is, else UNKNOWN if one is NULL or
    // UNKNOWN, else FALSE (an empty array is FALSE)
    let any = |v: &Value, test: &dyn Fn(&Value) -> Option<bool>| -> Option<bool> {
        match v {
            Value::Null => None,
            Value::Multi(els) => els.iter().fold(Some(false), |t, e| or(t, if *e == Value::Null { None } else { test(e) })),
            v => test(v),
        }
    };
    let col = match f {
        Filter::Cmp { col, .. } | Filter::In { col, .. } | Filter::Prefix { col, .. } | Filter::RangeOp { col, .. } | Filter::IsNull(col) => *col,
        Filter::ArrayAll { col, .. } | Filter::ArrayOp { col, .. } | Filter::RangeBound { col, .. } | Filter::RangeTest { col, .. } => *col,
    };
    let v = row_values.get(col as usize).unwrap_or(&Value::Null);
    match f {
        Filter::IsNull(_) => Some(*v == Value::Null),
        Filter::Cmp { op, value, .. } => any(v, &|e| cmp_one(e, *op, value)),
        Filter::In { values, .. } if values.is_empty() => Some(false),
        Filter::In { values, .. } => any(v, &|e| values.iter().fold(Some(false), |t, c| or(t, cmp_one(e, CmpOp::Eq, c)))),
        Filter::Prefix { prefix, .. } => any(v, &|e| match e {
            Value::Keyword(k) => Some(k.starts_with(prefix)),
            _ => None,
        }),
        Filter::RangeOp { op: RangeOp::Overlaps, value: Value::Multi(arg), .. } => match v {
            // arrayoverlap: NULL elements on either side are skipped
            Value::Multi(els) => Some(els.iter().any(|e| *e != Value::Null && arg.iter().any(|a| pg_eq(e, a)))),
            _ => None,
        },
        Filter::RangeOp { op, value, .. } => match v {
            Value::Range(r) if *value != Value::Null => Some(range_op(*op, r, value)),
            _ => None,
        },
        // ALL: FALSE if an element is, else UNKNOWN if one is NULL or UNKNOWN, else TRUE
        Filter::ArrayAll { op, value, .. } => match v {
            Value::Multi(els) => els.iter().fold(Some(true), |t, e| match (t, if *e == Value::Null { None } else { cmp_one(e, *op, value) }) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }),
            _ => None,
        },
        Filter::ArrayOp { op, values: Some(c), .. } => match v {
            Value::Multi(els) => {
                let has = |set: &[Value], e: &Value| *e != Value::Null && set.iter().any(|x| pg_eq(x, e));
                Some(match op {
                    crate::ArrayOp::Contains => c.iter().all(|x| has(els, x)),
                    crate::ArrayOp::ContainedBy => els.iter().all(|e| has(c, e)),
                    crate::ArrayOp::Equals => els.len() == c.len() && els.iter().zip(c).all(|(a, b)| (*a == Value::Null && *b == Value::Null) || pg_eq(a, b)),
                })
            }
            _ => None,
        },
        Filter::ArrayOp { values: None, .. } => None,
        Filter::RangeBound { upper, op, value, .. } => match v {
            Value::Range(r) => cmp_one(bound_value(r, *upper), *op, value),
            _ => None,
        },
        Filter::RangeTest { test, .. } => match v {
            Value::Range(r) => Some(match test {
                crate::RangeTest::IsEmpty => r.flags.empty,
                crate::RangeTest::LowerInf => !r.flags.empty && r.flags.lower_inf,
                crate::RangeTest::UpperInf => !r.flags.empty && r.flags.upper_inf,
            }),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering::*;

    use super::*;
    use crate::RangeOp;

    fn dec(digits: i128, scale: i16) -> Value<'static> {
        Value::Numeric(Decimal::Finite { digits, scale })
    }

    fn range(lower: Option<i64>, upper: Option<i64>, lower_inc: bool, upper_inc: bool) -> RangeValue<'static> {
        let flags = RangeFlags { empty: false, lower_inc, upper_inc, lower_inf: lower.is_none(), upper_inf: upper.is_none() };
        RangeValue { lower: lower.map_or(Value::Null, Value::Int), upper: upper.map_or(Value::Null, Value::Int), flags }
    }

    /// `Decimal::cmp_pg` as it was through df7eec8: magnitudes compared as decimal text (the
    /// leading digit's exponent, then the digits less trailing zeros). The reference for the
    /// allocation-free one.
    fn cmp_by_text(x: &Decimal, y: &Decimal) -> Ordering {
        let class = |d: &Decimal| match *d {
            Decimal::NegInf => 0,
            Decimal::Finite { digits, .. } => 2 + digits.signum() as i8,
            Decimal::PosInf => 4,
            Decimal::NaN => 5,
        };
        match class(x).cmp(&class(y)) {
            Ordering::Equal => {}
            c => return c,
        }
        let (Decimal::Finite { digits: a, scale: sa }, Decimal::Finite { digits: b, scale: sb }) = (*x, *y) else { return Ordering::Equal };
        if a == 0 {
            return Ordering::Equal;
        }
        let mag = |d: i128, scale: i16| {
            let s = d.unsigned_abs().to_string();
            (s.len() as i32 - scale as i32, s.trim_end_matches('0').to_string())
        };
        let m = mag(a, sa).cmp(&mag(b, sb));
        if a < 0 { m.reverse() } else { m }
    }

    #[test]
    fn decimal_order_matches_the_text_reference() {
        let p38 = 10i128.pow(38);
        let mut digits = vec![0, 1, 7, 10, 99, 100, 1200, 120_000, 123_456_789, 10i128.pow(18), 10i128.pow(18) + 1, p38 / 10, p38 - 1, p38, p38 + 1];
        digits.extend([i128::MAX, i128::MAX - 1, i128::MAX / 10, 170_141_183_460_469_231_731_687_303_715_884_105, 170_141_183_460_469_231_731_687_303_715_884_100]);
        digits.extend(digits.clone().into_iter().map(|d| -d));
        digits.extend([i128::MIN, i128::MIN + 1, i128::MIN / 10]);
        let scales = [i16::MIN, i16::MIN + 1, -77, -40, -39, -38, -20, -2, -1, 0, 1, 2, 3, 5, 18, 37, 38, 39, 40, 77, i16::MAX - 1, i16::MAX];
        let mut all: Vec<Decimal> = vec![Decimal::NaN, Decimal::PosInf, Decimal::NegInf];
        all.extend(digits.iter().flat_map(|&d| scales.iter().map(move |&s| Decimal::Finite { digits: d, scale: s })));
        let check = |x: &Decimal, y: &Decimal| {
            let got = x.cmp_pg(y);
            assert_eq!(got, cmp_by_text(x, y), "{x:?} vs {y:?}");
            assert_eq!(got, y.cmp_pg(x).reverse(), "{x:?} vs {y:?}: antisymmetric");
        };
        for x in &all {
            for y in &all {
                check(x, y);
            }
        }
        // random pairs: any magnitude, scales near each other or not, and one value written with
        // more trailing zeros (equal)
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..200_000 {
            let mut d = || ((next() as i128) << 64 | next() as i128) >> (next() % 128);
            let (a, b) = (d(), d());
            let (sa, sb) = ((next() % 101) as i16 - 50, (next() % 101) as i16 - 50);
            check(&Decimal::Finite { digits: a, scale: sa }, &Decimal::Finite { digits: b, scale: sb });
            let k = (next() % 6) as u32;
            if let (Some(z), Ok(sz)) = (a.checked_mul(10i128.pow(k)), i16::try_from(sa as i32 + k as i32)) {
                let (x, y) = (Decimal::Finite { digits: a, scale: sa }, Decimal::Finite { digits: z, scale: sz });
                check(&x, &y);
                assert_eq!(x.cmp_pg(&y), Ordering::Equal, "{x:?} = {y:?}");
            }
        }
        // Postgres has no negative zero: -0.000 is 0
        let zero = |t: &str| match Value::numeric_from_text(t, None) {
            Some(Value::Numeric(d)) => d,
            v => panic!("{t}: {v:?}"),
        };
        assert_eq!(zero("-0.000").cmp_pg(&zero("0")), Ordering::Equal);
        assert_eq!(zero("-0").cmp_pg(&Decimal::Finite { digits: 0, scale: i16::MIN }), Ordering::Equal);
    }

    #[test]
    fn edges() {
        let f = Value::Float;
        assert_eq!(pg_cmp(&f(f64::NAN), &f(-f64::NAN)), Some(Equal));
        assert_eq!(pg_cmp(&f(f64::NAN), &f(f64::INFINITY)), Some(Greater));
        assert_eq!(pg_cmp(&f(-0.0), &f(0.0)), Some(Equal));
        assert!(pg_eq(&f(-0.0), &f(0.0)));
        assert_eq!(pg_cmp(&f(1.0), &f(f64::NAN)), Some(Less));

        assert_eq!(pg_cmp(&dec(1, -100), &dec(i128::MAX, 0)), Some(Greater));
        assert_eq!(pg_cmp(&dec(10, 1), &dec(1, 0)), Some(Equal));
        assert_eq!(pg_cmp(&dec(-100, 0), &dec(-1, 0)), Some(Less));
        assert_eq!(pg_cmp(&dec(-1, 5), &dec(0, 0)), Some(Less));
        assert_eq!(pg_cmp(&dec(0, 0), &dec(1, 5)), Some(Less));
        assert_eq!(pg_cmp(&dec(0, 3), &dec(0, -7)), Some(Equal));
        assert_eq!(pg_cmp(&dec(12, 1), &dec(123, 2)), Some(Less));
        assert_eq!(pg_cmp(&dec(-12, 1), &dec(-123, 2)), Some(Greater));
        let (ni, pi, nan) = (Value::Numeric(Decimal::NegInf), Value::Numeric(Decimal::PosInf), Value::Numeric(Decimal::NaN));
        for v in [dec(i128::MIN, -1000), dec(0, 0), dec(i128::MAX, 1000)] {
            assert_eq!(pg_cmp(&ni, &v), Some(Less));
            assert_eq!(pg_cmp(&v, &pi), Some(Less));
        }
        assert_eq!(pg_cmp(&pi, &nan), Some(Less));
        assert_eq!(pg_cmp(&nan, &nan), Some(Equal));
        assert_eq!(pg_cmp(&ni, &ni), Some(Equal));

        assert_eq!(pg_cmp(&Value::Date(i32::MIN), &Value::Date(0)), Some(Less));
        assert_eq!(pg_cmp(&Value::Time(i64::MAX), &Value::Time(0)), Some(Greater));
        assert_eq!(pg_cmp(&Value::Int(i64::MIN), &Value::Int(-1)), Some(Less));
        assert_eq!(pg_cmp(&Value::Bool(false), &Value::Bool(true)), Some(Less));
        assert_eq!(pg_cmp(&Value::Uuid([0xff; 16]), &Value::Uuid([0; 16])), Some(Greater));
        assert_eq!(pg_cmp(&Value::Keyword(Cow::Borrowed(&[0xff])), &Value::Keyword(Cow::Borrowed(b"z"))), Some(Greater));
        assert_eq!(pg_cmp(&Value::Keyword(Cow::Borrowed(b"a")), &Value::Keyword(Cow::Borrowed(b"ab"))), Some(Less));
        // across kinds, and kinds without an order the engine pushes down
        assert_eq!(pg_cmp(&Value::Int(1), &Value::Date(1)), None);
        assert_eq!(pg_cmp(&Value::Null, &Value::Null), None);
        let a = Value::Multi(vec![Value::Int(1)].into());
        assert_eq!(pg_cmp(&a, &a), None);
    }

    #[test]
    fn range_order() {
        let r = |lo: Option<i64>, hi: Option<i64>, li: bool, ui: bool| Value::Range(Box::new(range(lo, hi, li, ui)));
        let empty = Value::Range(Box::new(RangeValue { lower: Value::Null, upper: Value::Null, flags: RangeFlags { empty: true, ..Default::default() } }));
        let lt = |a: &Value, b: &Value| assert_eq!(pg_cmp(a, b), Some(Less), "{a:?} < {b:?}");
        lt(&empty, &r(None, None, false, false));
        lt(&r(None, Some(1), false, false), &r(Some(0), Some(1), true, false));
        lt(&r(Some(1), Some(2), true, false), &r(Some(1), Some(2), false, false));
        lt(&r(Some(1), Some(2), true, false), &r(Some(1), Some(2), true, true));
        lt(&r(Some(1), Some(5), true, true), &r(Some(1), None, true, false));
        lt(&r(Some(1), Some(5), false, false), &r(Some(2), Some(3), true, false));
        assert_eq!(pg_cmp(&empty, &empty), Some(Equal));
        let x = r(Some(1), Some(2), true, false);
        assert_eq!(pg_cmp(&x, &x), Some(Equal));
        let num = |lo: Value<'static>, hi: Value<'static>| Value::Range(Box::new(RangeValue { lower: lo, upper: hi, flags: RangeFlags { lower_inc: true, ..Default::default() } }));
        assert_eq!(pg_cmp(&num(dec(10, 1), dec(2, 0)), &num(dec(100, 2), dec(20, 1))), Some(Equal));
        lt(&num(dec(10, 1), dec(2, 0)), &num(dec(10, 1), Value::Numeric(Decimal::PosInf)));
    }

    #[test]
    fn ranges() {
        let (a, b) = (range(Some(1), Some(5), true, false), range(Some(5), Some(6), true, true));
        let v = |r: &RangeValue<'static>| -> Value<'static> { Value::Range(Box::new(r.clone())) };
        assert!(!range_op(RangeOp::Overlaps, &a, &v(&b)));
        assert!(range_op(RangeOp::Overlaps, &range(Some(1), Some(5), true, true), &v(&b)));
        assert!(range_op(RangeOp::Overlaps, &range(None, None, false, false), &v(&b)));
        let empty = RangeValue { lower: Value::Null, upper: Value::Null, flags: RangeFlags { empty: true, ..Default::default() } };
        for r in [&a, &b, &empty] {
            assert!(!range_op(RangeOp::Overlaps, &empty, &v(r)));
            assert!(!range_op(RangeOp::Overlaps, r, &v(&empty)));
            assert!(range_op(RangeOp::ContainedBy, &empty, &v(r)));
            assert!(range_op(RangeOp::Contains, r, &v(&empty)));
        }
        assert!(!range_op(RangeOp::ContainedBy, &a, &v(&empty)));
        assert!(!range_op(RangeOp::Contains, &empty, &Value::Int(1)));
        let upto3 = range(None, Some(3), false, true);
        assert!(range_op(RangeOp::Contains, &upto3, &Value::Int(3)));
        assert!(range_op(RangeOp::Contains, &upto3, &Value::Int(i64::MIN)));
        assert!(!range_op(RangeOp::Contains, &a, &Value::Int(5)));
        assert!(range_op(RangeOp::Contains, &a, &Value::Int(1)));
        assert!(range_op(RangeOp::Contains, &range(Some(0), Some(6), true, false), &v(&a)));
        assert!(!range_op(RangeOp::Contains, &range(Some(1), Some(6), false, false), &v(&a)), "exclusive lower 1 doesn't hold [1");
        assert!(range_op(RangeOp::ContainedBy, &a, &v(&range(None, Some(5), false, false))));
        assert!(!range_op(RangeOp::ContainedBy, &b, &v(&range(None, Some(6), false, false))), "6] is not within 6)");
    }

    // ---- Wide numerics (docs/superpowers/specs/2026-12-05-wide-numeric-design.md)

    /// An independent reference order on numeric text: specials by class, then sign, then the
    /// integer digits (length, then digit by digit) and the fraction digits (a prefix first).
    fn ref_cmp(a: &str, b: &str) -> Ordering {
        fn parts(t: &str) -> (i8, bool, String, String) {
            match t {
                "-Infinity" => return (0, false, String::new(), String::new()),
                "Infinity" => return (4, false, String::new(), String::new()),
                "NaN" => return (5, false, String::new(), String::new()),
                _ => {}
            }
            let (neg, body) = t.strip_prefix('-').map_or((false, t), |b| (true, b));
            let (i, f) = body.split_once('.').unwrap_or((body, ""));
            let (i, f) = (i.trim_start_matches('0').to_string(), f.trim_end_matches('0').to_string());
            let class = if i.is_empty() && f.is_empty() { 2 } else if neg { 1 } else { 3 };
            (class, neg, i, f)
        }
        let (ca, na, ia, fa) = parts(a);
        let (cb, _, ib, fb) = parts(b);
        if ca != cb || ca != 1 && ca != 3 {
            return ca.cmp(&cb);
        }
        let m = ia.len().cmp(&ib.len()).then_with(|| ia.cmp(&ib)).then_with(|| fa.cmp(&fb));
        if na { m.reverse() } else { m }
    }

    /// Numerics as text, narrow and wide: around the i128 boundary, signed scales, long fractions,
    /// prefixes of each other, zero and the specials.
    fn wide_texts() -> Vec<String> {
        let max = i128::MAX.to_string();
        let mut t: Vec<String> = ["0", "0.000", "1", "1.5", "1.50", "-1", "-1.5", "12.25", "NaN", "Infinity", "-Infinity", "99999999999999999999999999999999999999"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        t.push(max.clone());
        t.push(format!("{}8", &max[..max.len() - 1])); // i128::MAX + 1
        t.push(format!("-{}8", &max[..max.len() - 1])); // i128::MIN
        t.push(format!("-{}9", &max[..max.len() - 1])); // i128::MIN - 1
        t.push(format!("1{}", "0".repeat(100))); // 1e100
        t.push(format!("15{}", "0".repeat(39)));
        t.push(format!("155{}", "0".repeat(38)));
        t.push(format!("-15{}", "0".repeat(39)));
        t.push(format!("-155{}", "0".repeat(38)));
        t.push(format!("1{}.25", "0".repeat(60)));
        t.push(format!("0.{}1", "0".repeat(50)));
        t.push(format!("-0.{}1", "0".repeat(50)));
        t.push(format!("0.{}", "3".repeat(80)));
        t.push(format!("0.{}4", "3".repeat(79)));
        t.push(format!("{}.{}", "7".repeat(45), "1".repeat(45)));
        t.push(format!("-{}.{}", "7".repeat(45), "1".repeat(45)));
        t
    }

    fn num(text: &str) -> Value<'static> {
        Value::numeric_from_text(text, None).unwrap_or_else(|| panic!("{text:?} reads"))
    }

    #[test]
    fn wide_order_matches_a_text_reference() {
        let mut vs: Vec<(String, Value<'static>)> = wide_texts().into_iter().map(|t| (t.clone(), num(&t))).collect();
        // the same numbers as narrow values at signed scales, where they fit
        vs.push(("1".to_string() + &"0".repeat(100), dec(1, -100)));
        vs.push(("150".into(), dec(15, -1)));
        vs.push((format!("-{}", i128::MAX), dec(-i128::MAX, 0)));
        for (ta, a) in &vs {
            for (tb, b) in &vs {
                assert_eq!(pg_cmp(a, b), Some(ref_cmp(ta, tb)), "{ta} vs {tb}");
            }
        }
        assert!(vs.iter().any(|(_, v)| matches!(v, Value::WideNumeric(_))), "the domain has wide values");
    }

    #[test]
    fn numeric_text_round_trips() {
        for t in wide_texts() {
            let v = num(&t);
            assert_eq!(v.numeric_text().as_deref(), Some(t.as_str()), "{t}");
            let mut b = Vec::new();
            v.encode(&mut b);
            assert_eq!(Value::decode(&mut &b[..]).unwrap(), v, "{t}");
        }
        // narrow wherever a Decimal holds the digits at the scale, as today
        assert_eq!(num("1.50"), dec(150, 2));
        assert_eq!(Value::numeric_from_text("1.5", Some(3)), Some(dec(1500, 3)));
        assert_eq!(Value::numeric_from_text("1.25", Some(1)), None, "a digit below the scale");
        assert_eq!(Value::numeric_from_text(&format!("1{}", "0".repeat(100)), Some(-100)), Some(dec(1, -100)));
        assert_eq!(num(&i128::MAX.to_string()), dec(i128::MAX, 0));
        assert_eq!(num(&i128::MIN.to_string()), dec(i128::MIN, 0));
        assert!(matches!(num(&format!("{}0", i128::MAX)), Value::WideNumeric(_)));
        assert_eq!(dec(-5, 3).numeric_text().as_deref(), Some("-0.005"));
        assert_eq!(dec(7, -3).numeric_text().as_deref(), Some("7000"));
        for bad in ["", "-", ".", "1e5", "1.2.3", "+1", " 1", "1-", "--1", "0x10"] {
            assert_eq!(Value::numeric_from_text(bad, None), None, "{bad:?}");
        }
        // Postgres's bounds: 131,072 digits before the point, 16,383 after
        assert!(Value::numeric_from_text(&"9".repeat(131_072), None).is_some());
        assert_eq!(Value::numeric_from_text(&"9".repeat(131_073), None), None, "past Postgres's integer digits");
        assert!(Value::numeric_from_text(&format!("0.{}", "9".repeat(16_383)), None).is_some());
        assert_eq!(Value::numeric_from_text(&format!("0.{}", "9".repeat(16_384)), None), None, "past Postgres's fraction digits");
        assert_eq!(Value::numeric_from_text(&format!("1{}", "0".repeat(131_073)), None), None, "one digit, but past the point's limit");
        // i128 isn't symmetric: −2^127 is narrow, 2^127 wide
        assert!(matches!(num("-170141183460469231731687303715884105728"), Value::Numeric(_)));
        assert!(matches!(num("170141183460469231731687303715884105728"), Value::WideNumeric(_)));
        assert!(matches!(num("-170141183460469231731687303715884105729"), Value::WideNumeric(_)));
        // a narrow value equals its wide form at another display scale
        let (one, wide_one) = (num("1.0"), num(&format!("1.{}", "0".repeat(40))));
        assert!(matches!(wide_one, Value::WideNumeric(_)));
        assert_eq!(pg_cmp(&one, &wide_one), Some(Equal));
        assert_eq!(pg_cmp(&num("-1.0"), &num(&format!("-1.{}", "0".repeat(40)))), Some(Equal));
    }

    #[test]
    fn crafted_wide_bytes_are_errors() {
        let good = match num(&format!("{}.5", "7".repeat(50))) {
            Value::WideNumeric(b) => b.into_owned(),
            v => panic!("{v:?} isn't wide"),
        };
        let frame = |body: &[u8], len: u32| {
            let mut b = vec![14u8];
            b.extend_from_slice(&len.to_le_bytes());
            b.extend_from_slice(body);
            b
        };
        let decodes = |b: &[u8]| Value::decode(&mut &b[..]);
        assert!(decodes(&frame(&good, good.len() as u32)).is_ok());
        // lengths past the bytes, past the limit: errors before any allocation
        assert!(decodes(&frame(&good, good.len() as u32 + 1)).is_err());
        assert!(decodes(&frame(&good, u32::MAX)).is_err());
        let mut bad: Vec<Vec<u8>> = Vec::new();
        let mut each = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = good.clone();
            f(&mut b);
            bad.push(b);
        };
        each(&|b| b[0] = 2); // no zero sign
        each(&|b| b[0] = 0x04);
        each(&|b| b[5] = 1); // a leading zero digit
        each(&|b| b[6] = 0); // a digit byte out of range
        each(&|b| b[6] = 11);
        each(&|b| { let n = b.len(); b[n - 3] = 1; }); // no terminator
        each(&|b| { let n = b.len(); b[n - 4] = 1; }); // a trailing zero digit
        each(&|b| b.truncate(7));
        each(&|b| b.clear());
        each(&|b| b.push(0)); // bytes past the display scale
        // the bounds: the exponent, the fraction digits, the display scale
        each(&|b| b[1..5].copy_from_slice(&((i32::MAX as u32) ^ 0x8000_0000).to_be_bytes()));
        each(&|b| b[1..5].copy_from_slice(&((131_073u32) ^ 0x8000_0000).to_be_bytes()));
        each(&|b| { let n = b.len(); b[n - 2..].copy_from_slice(&0i16.to_be_bytes()); }); // a digit below the display scale
        each(&|b| { let n = b.len(); b[n - 2..].copy_from_slice(&16_384i16.to_be_bytes()); });
        each(&|b| { let n = b.len(); b[n - 2..].copy_from_slice(&(-1001i16).to_be_bytes()); });
        for b in &bad {
            assert!(decodes(&frame(b, b.len() as u32)).is_err(), "{b:?}");
            assert!(!crate::column::fits(&crate::ColumnSpec::new(crate::ColumnKind::Numeric { scale: 1 }, false), &Value::WideNumeric(Cow::Borrowed(b))), "{b:?}");
        }
        // too many fraction digits, though few digits
        let tiny = wide_bytes(false, b"1", -16_383, 16_384);
        assert!(decodes(&frame(&tiny, tiny.len() as u32)).is_err());
        // well formed but not wide (it fits a Decimal at its scale): refused everywhere, so a
        // value has one form; −2^127 is narrow, 2^127 wide
        let narrow = wide_bytes(false, b"15", 2, 1);
        assert!(decodes(&frame(&narrow, narrow.len() as u32)).is_err());
        let min = wide_bytes(true, b"170141183460469231731687303715884105728", 39, 0);
        assert!(decodes(&frame(&min, min.len() as u32)).is_err(), "−2^127 has no wide form");
        let past = wide_bytes(false, b"170141183460469231731687303715884105728", 39, 0);
        assert!(decodes(&frame(&past, past.len() as u32)).is_ok(), "2^127 is wide");
        assert!(!crate::column::fits(&crate::ColumnSpec::new(crate::ColumnKind::Numeric { scale: 1 }, false), &Value::WideNumeric(Cow::Owned(narrow))));
        assert!(crate::column::fits(&crate::ColumnSpec::new(crate::ColumnKind::Numeric { scale: 1 }, false), &Value::WideNumeric(Cow::Owned(good.clone()))));
        assert!(!crate::column::fits(&crate::ColumnSpec::new(crate::ColumnKind::Numeric { scale: 2 }, false), &Value::WideNumeric(Cow::Owned(good))));
    }
}
