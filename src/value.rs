//! Contract v2's data model: the values a covered column holds, how fields and columns are
//! declared at build, and the error payload hosts read (`docs/superpowers/specs/
//! 2026-12-03-parity-foundation-design.md`, "Contract v2" and "Logical types").

use std::borrow::Cow;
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

impl Value<'_> {
    pub fn into_owned(self) -> Value<'static> {
        match self {
            Value::Null => Value::Null,
            Value::Int(v) => Value::Int(v),
            Value::Float(v) => Value::Float(v),
            Value::Numeric(v) => Value::Numeric(v),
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
    /// The field whose lengths order rows. `None` only for an index's first build, which picks
    /// the field with the largest average length and reports it (`SegmentInfo::order_field`).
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

    /// Reads a value `encode` wrote from the front of `b`, advancing it.
    pub(crate) fn decode(b: &mut &[u8]) -> io::Result<Value<'static>> {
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
                Value::Keyword(Cow::Owned(take(b, n)?.to_vec()))
            }
            12 => {
                let f = take(b, 1)?[0];
                let flags = RangeFlags { empty: f & 1 != 0, lower_inc: f & 2 != 0, upper_inc: f & 4 != 0, lower_inf: f & 8 != 0, upper_inf: f & 16 != 0 };
                let (lower, upper) = (Value::decode(b)?, Value::decode(b)?);
                Value::Range(Box::new(RangeValue { lower, upper, flags }))
            }
            13 => {
                let n = u32::from_le_bytes(arr(b)?) as usize;
                let vs = (0..n).map(|_| Value::decode(b)).collect::<io::Result<Vec<_>>>()?;
                Value::Multi(Cow::Owned(vs))
            }
            t => return Err(bad_input(format!("unknown value tag {t}"))),
        })
    }
}
