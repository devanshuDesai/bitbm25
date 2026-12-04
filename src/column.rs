//! Covered columns in a segment: each row's value in row order, and a summary per 64-row block.
//!
//! The one encoding so far (`PLAIN`) keeps each row's value in `Value`'s own byte encoding, found
//! through a u64 offset per row, and per block the count of NULL rows, flags, and the least and
//! greatest non-NULL value (of every element, for arrays) in Postgres's order. Piece 7 adds
//! encodings under new tags; the format carries the tag per section.

use std::io;

use crate::value::pg_cmp;
use crate::{invalid, Arr, ColumnKind, ColumnSpec, Decimal, Value};


/// Summary flags.
pub(crate) const HAS_NAN: u8 = 1; // a float or numeric NaN among the values
pub(crate) const HAS_EMPTY: u8 = 2; // an empty array
pub(crate) const HAS_NULL_ELEMENT: u8 = 4; // a NULL element in an array

/// One covered column of a segment.
pub(crate) struct ColumnData {
    pub(crate) spec: ColumnSpec,
    pub(crate) impure: bool,
    offs: Arr<u64>,     // per row and one more: where each row's value starts in `vals`
    vals: Arr<u8>,      // each row's value, encoded
    sum_offs: Arr<u64>, // per block and one more, into `sums`
    sums: Arr<u8>,      // per block: NULL rows (u8), flags (u8), least value, greatest value
    range: std::sync::OnceLock<Option<(Value<'static>, Value<'static>)>>, // see `range`
    stride: usize, // every row's value this many bytes (a fixed-width kind, no NULL), else 0
}

/// A row's value as `ColumnData::number` reads it.
pub(crate) enum Number {
    Null,
    Int(i64), // int, date, timestamp
    Float(f64),
    Other,
}

/// A block's summary.
pub(crate) struct Summary {
    pub(crate) nulls: u8,
    pub(crate) flags: u8,
    pub(crate) min: Value<'static>, // Null if the block has no non-NULL value
    pub(crate) max: Value<'static>,
}

/// Whether `v` (not NULL) is a value of `kind`.
fn of_kind(kind: &ColumnKind, v: &Value) -> bool {
    match (kind, v) {
        (ColumnKind::Int, Value::Int(_)) | (ColumnKind::Float, Value::Float(_)) | (ColumnKind::Bool, Value::Bool(_)) | (ColumnKind::Uuid, Value::Uuid(_)) => true,
        (ColumnKind::Date, Value::Date(_)) | (ColumnKind::Timestamp | ColumnKind::TimestampTz, Value::Time(_)) | (ColumnKind::Keyword, Value::Keyword(_)) => true,
        (ColumnKind::Numeric { scale }, Value::Numeric(d)) => !matches!(d, Decimal::Finite { scale: s, .. } if s != scale),
        (ColumnKind::NumericAny, Value::Numeric(_)) => true,
        (ColumnKind::Range(inner), Value::Range(r)) => {
            let bound = |v: &Value, inf: bool| (inf && *v == Value::Null) || (!inf && of_kind(inner, v)) || r.flags.empty;
            bound(&r.lower, r.flags.lower_inf) && bound(&r.upper, r.flags.upper_inf)
        }
        _ => false,
    }
}

/// Whether `v` may be stored in a column of `spec`: NULL, or a value of its kind (an array of
/// them, NULLs allowed, for a multi-valued column).
pub(crate) fn fits(spec: &ColumnSpec, v: &Value) -> bool {
    match (spec.multi, v) {
        (_, Value::Null) => true,
        (true, Value::Multi(els)) => els.iter().all(|e| *e == Value::Null || of_kind(&spec.kind, e)),
        (false, _) if spec.kind == ColumnKind::NumericAny => false, // only inside a range
        (false, v) => of_kind(&spec.kind, v),
        (true, _) => false,
    }
}

/// Whether a filter's constant `v` suits a column of `spec`: NULL, a value of its kind, or for a
/// range column an element of the range's kind; for arrays, an array of them too.
pub(crate) fn constant_fits(spec: &ColumnSpec, v: &Value) -> bool {
    let one = |v: &Value| *v == Value::Null || of_kind(&spec.kind, v) || matches!(&spec.kind, ColumnKind::Range(inner) if of_kind(inner, v));
    match v {
        Value::Multi(els) => spec.multi && els.iter().all(one),
        v => one(v),
    }
}

/// The header's tag for a kind: the range of a kind is 16 + that kind's.
pub(crate) fn kind_tag(kind: &ColumnKind) -> u16 {
    match kind {
        ColumnKind::Int => 1,
        ColumnKind::Float => 2,
        ColumnKind::Numeric { .. } => 3,
        ColumnKind::Bool => 4,
        ColumnKind::Uuid => 5,
        ColumnKind::Date => 6,
        ColumnKind::Timestamp => 7,
        ColumnKind::TimestampTz => 8,
        ColumnKind::Keyword => 9,
        ColumnKind::NumericAny => 10,
        ColumnKind::Range(inner) => 16 + kind_tag(inner),
    }
}

pub(crate) fn kind_of(tag: u16, scale: i16) -> io::Result<ColumnKind> {
    Ok(match tag {
        1 => ColumnKind::Int,
        2 => ColumnKind::Float,
        3 => ColumnKind::Numeric { scale },
        4 => ColumnKind::Bool,
        5 => ColumnKind::Uuid,
        6 => ColumnKind::Date,
        7 => ColumnKind::Timestamp,
        8 => ColumnKind::TimestampTz,
        9 => ColumnKind::Keyword,
        t @ 17..=26 => ColumnKind::Range(Box::new(if t == 26 { ColumnKind::NumericAny } else { kind_of(t - 16, scale)? })),
        t => return Err(invalid(format!("column kind tag {t} is not one this build reads"))),
    })
}

pub(crate) fn scale_of(kind: &ColumnKind) -> i16 {
    match kind {
        ColumnKind::Numeric { scale } => *scale,
        ColumnKind::Range(inner) => scale_of(inner),
        _ => 0,
    }
}

impl ColumnData {
    /// A column of `values`, one per row in row order (each one `fits` checked).
    pub(crate) fn build(spec: ColumnSpec, impure: bool, values: &[Value<'static>]) -> ColumnData {
        let (mut offs, mut vals) = (Vec::with_capacity(values.len() + 1), Vec::new());
        for v in values {
            offs.push(vals.len() as u64);
            v.encode(&mut vals);
        }
        offs.push(vals.len() as u64);
        let (mut sum_offs, mut sums) = (Vec::new(), Vec::new());
        let ranges = matches!(spec.kind, ColumnKind::Range(_)); // their filters go row by row
        for block in values.chunks(64) {
            sum_offs.push(sums.len() as u64);
            let (mut nulls, mut flags) = (0u8, 0u8);
            let (mut min, mut max): (Option<&Value>, Option<&Value>) = (None, None);
            // every non-NULL value of the block, elements of arrays apart
            let mut seen: Vec<&Value> = Vec::new();
            for v in block {
                match v {
                    Value::Null => nulls += 1,
                    Value::Multi(els) => {
                        if els.is_empty() {
                            flags |= HAS_EMPTY;
                        }
                        for e in els.iter() {
                            match e {
                                Value::Null => flags |= HAS_NULL_ELEMENT,
                                e => seen.push(e),
                            }
                        }
                    }
                    v => seen.push(v),
                }
            }
            for v in seen {
                if matches!(v, Value::Float(f) if f.is_nan()) || *v == Value::Numeric(Decimal::NaN) {
                    flags |= HAS_NAN;
                }
                if !ranges {
                    if min.is_none_or(|m| pg_cmp(v, m) == Some(std::cmp::Ordering::Less)) {
                        min = Some(v);
                    }
                    if max.is_none_or(|m| pg_cmp(v, m) == Some(std::cmp::Ordering::Greater)) {
                        max = Some(v);
                    }
                }
            }
            sums.extend([nulls, flags]);
            min.unwrap_or(&Value::Null).encode(&mut sums);
            max.unwrap_or(&Value::Null).encode(&mut sums);
        }
        sum_offs.push(sums.len() as u64);
        ColumnData::new(spec, impure, offs.into(), vals.into(), sum_offs.into(), sums.into())
    }

    /// A column from its sections, checked to fit `rows`.
    pub(crate) fn open(spec: ColumnSpec, impure: bool, offs: Arr<u64>, vals: Arr<u8>, sum_offs: Arr<u64>, sums: Arr<u8>, rows: usize) -> io::Result<ColumnData> {
        // O(1), as opening a segment is; `check` reads every byte. Bytes never checked read as
        // NULLs or empty summaries, never a panic.
        let ok = |o: &Arr<u64>, n: usize, len: usize| o.len() == n + 1 && o[0] == 0 && o[n] as usize == len;
        if !ok(&offs, rows, vals.len()) || !ok(&sum_offs, rows.div_ceil(64), sums.len()) {
            return Err(invalid("a column's sections don't fit its rows"));
        }
        Ok(ColumnData::new(spec, impure, offs, vals, sum_offs, sums))
    }

    fn new(spec: ColumnSpec, impure: bool, offs: Arr<u64>, vals: Arr<u8>, sum_offs: Arr<u64>, sums: Arr<u8>) -> ColumnData {
        // a value of these kinds is its tag and a fixed-width number, or a 1-byte NULL: if the
        // values take `width` bytes a row, none is NULL
        let width = match (&spec.kind, spec.multi) {
            (ColumnKind::Int | ColumnKind::Float | ColumnKind::Timestamp | ColumnKind::TimestampTz, false) => 9,
            (ColumnKind::Date, false) => 5,
            _ => 0,
        };
        let rows = offs.len().saturating_sub(1);
        let stride = if width != 0 && vals.len() == rows * width { width } else { 0 };
        ColumnData { spec, impure, offs, vals, sum_offs, sums, range: Default::default(), stride }
    }

    /// The bytes of item `i` (a row's value, a block's summary); empty if the offsets are corrupt.
    fn slice<'s>(data: &'s [u8], offs: &[u64], i: usize) -> &'s [u8] {
        offs.get(i..i + 2).and_then(|o| data.get(o[0] as usize..o[1] as usize)).unwrap_or(&[])
    }

    /// The least and greatest values of the whole column, from its block summaries (once), when
    /// no row is NULL and no array is empty or holds a NULL: else `None`.
    pub(crate) fn range(&self) -> Option<&(Value<'static>, Value<'static>)> {
        self.range
            .get_or_init(|| {
                let mut out: Option<(Value, Value)> = None;
                for b in 0..self.sum_offs.len().saturating_sub(1) {
                    let s = self.summary(b as u32);
                    if s.nulls != 0 || s.flags & (HAS_EMPTY | HAS_NULL_ELEMENT) != 0 || s.min == Value::Null {
                        return None;
                    }
                    out = Some(match out {
                        None => (s.min, s.max),
                        Some((lo, hi)) => (if pg_cmp(&s.min, &lo)?.is_lt() { s.min } else { lo }, if pg_cmp(&s.max, &hi)?.is_gt() { s.max } else { hi }),
                    });
                }
                out
            })
            .as_ref()
    }

    pub(crate) fn rows(&self) -> usize {
        self.offs.len() - 1
    }

    /// Row `row`'s value.
    pub(crate) fn value(&self, row: usize) -> Value<'static> {
        let mut b = ColumnData::slice(&self.vals, &self.offs, row);
        Value::decode(&mut b).unwrap_or(Value::Null) // checked by `verify`; a corrupt value reads NULL
    }

    /// Row `row`'s value when it is NULL or a fixed-width number (int, date, timestamp, float),
    /// read straight from its bytes: what filters compare without decoding a `Value`.
    #[inline]
    pub(crate) fn number(&self, row: usize) -> Number {
        let b = match self.stride {
            0 => ColumnData::slice(&self.vals, &self.offs, row),
            w => self.vals.get(row * w..row * w + w).unwrap_or(&[]),
        };
        let at = |n: usize| b.get(1..1 + n);
        match b.first() {
            Some(0) | None => Number::Null,
            Some(1) | Some(10) => at(8).map_or(Number::Other, |x| Number::Int(i64::from_le_bytes(x.try_into().expect("8 bytes")))),
            Some(9) => at(4).map_or(Number::Other, |x| Number::Int(i32::from_le_bytes(x.try_into().expect("4 bytes")) as i64)),
            Some(2) => at(8).map_or(Number::Other, |x| Number::Float(f64::from_bits(u64::from_le_bytes(x.try_into().expect("8 bytes"))))),
            _ => Number::Other,
        }
    }

    pub(crate) fn is_null(&self, row: usize) -> bool {
        ColumnData::slice(&self.vals, &self.offs, row).first().is_none_or(|&t| t == 0) // `Value::Null`'s tag
    }

    /// Block `b`'s summary.
    pub(crate) fn summary(&self, b: u32) -> Summary {
        let s = ColumnData::slice(&self.sums, &self.sum_offs, b as usize);
        let mut rest = s.get(2..).unwrap_or(&[]);
        let min = Value::decode(&mut rest).unwrap_or(Value::Null);
        let max = Value::decode(&mut rest).unwrap_or(Value::Null);
        Summary { nulls: s.first().copied().unwrap_or(0), flags: s.get(1).copied().unwrap_or(0), min, max }
    }

    /// Its sections' bytes: offsets, values, summary offsets, summaries.
    pub(crate) fn sections(&self) -> [&[u8]; 4] {
        [crate::as_bytes(&self.offs), &self.vals, crate::as_bytes(&self.sum_offs), &self.sums]
    }

    /// `check`, then the column built again from its values: the same bytes, summaries included
    /// (which filters trust to skip blocks), as `verify_deep` checks.
    pub(crate) fn check_deep(&self) -> io::Result<()> {
        self.check()?;
        let values: Vec<Value<'static>> = (0..self.rows()).map(|r| self.value(r)).collect();
        let again = ColumnData::build(self.spec.clone(), self.impure, &values);
        if again.sections() != self.sections() {
            return Err(invalid("a column's summaries are corrupt"));
        }
        Ok(())
    }

    /// Every value decodes, as `verify` checks.
    pub(crate) fn check(&self) -> io::Result<()> {
        // every value at least its tag byte, every summary its two counts: offsets rise
        if !self.offs.windows(2).all(|w| w[0] < w[1]) || !self.sum_offs.windows(2).all(|w| w[0].saturating_add(2) <= w[1]) {
            return Err(invalid("a column's offsets are corrupt"));
        }
        for row in 0..self.rows() {
            let mut b = ColumnData::slice(&self.vals, &self.offs, row);
            match Value::decode(&mut b) {
                Ok(v) if b.is_empty() && fits(&self.spec, &v) => {}
                _ => return Err(invalid(format!("row {row}'s value in a column is corrupt"))),
            }
        }
        for blk in 0..self.sum_offs.len() - 1 {
            let mut b = &ColumnData::slice(&self.sums, &self.sum_offs, blk)[2..];
            let two = Value::decode(&mut b).and_then(|_| Value::decode(&mut b));
            if two.is_err() || !b.is_empty() {
                return Err(invalid(format!("block {blk}'s summary in a column is corrupt")));
            }
        }
        Ok(())
    }
}

/// Refuses a value that doesn't fit its column.
pub(crate) fn check_value(col: usize, spec: &ColumnSpec, v: &Value) -> io::Result<()> {
    if fits(spec, v) {
        Ok(())
    } else {
        Err(crate::refuse("value-out-of-range", format!("column {col} is {:?}{}; {v:?} doesn't fit it", spec.kind, if spec.multi { "[]" } else { "" })))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::oracle::{random_rows, Row};
    use crate::seg::Index;
    use crate::{AllVisible, Analyzer, BuildOptions, Builder, ColumnKind as K, ColumnSpec, FieldSpec, Part, Schema, SchemaId, Segment, TextValue, Value};

    fn schema() -> Schema {
        let kinds = [K::Int, K::Float, K::Numeric { scale: 3 }, K::Bool, K::Uuid, K::Date, K::Timestamp, K::TimestampTz, K::Keyword, K::Range(Box::new(K::Int)), K::Range(Box::new(K::Numeric { scale: 3 }))];
        let mut cols: Vec<ColumnSpec> = kinds.iter().map(|k| ColumnSpec::new(k.clone(), false)).collect();
        cols.extend(kinds.iter().take(9).map(|k| ColumnSpec::new(k.clone(), true)));
        Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], cols)
    }

    fn build(s: &Schema, rows: &[Row]) -> Segment {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let t: Vec<&str> = r.texts[0].as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect());
            b.add_row(r.id, &[r.texts[0].as_ref().map(|_| TextValue::Many(&t))], &r.values).unwrap();
        }
        b.finish().unwrap()
    }

    fn bytes(v: &Value) -> Vec<u8> {
        let mut b = Vec::new();
        v.encode(&mut b);
        b
    }

    /// (id, each column's value as bytes), by id.
    fn values(idx: &Index) -> Vec<(u64, Vec<Vec<u8>>)> {
        let mut out: Vec<_> = (0..idx.rows()).map(|r| (idx.id(r), idx.columns.iter().map(|c| bytes(&c.value(r))).collect())).collect();
        out.sort();
        out
    }

    fn want(rows: &[Row]) -> Vec<(u64, Vec<Vec<u8>>)> {
        let mut out: Vec<_> = rows.iter().map(|r| (r.id, r.values.iter().map(bytes).collect())).collect();
        out.sort();
        out
    }

    #[test]
    fn round_trip() {
        let s = schema();
        let rows = random_rows(41, &s, 3_000);
        let seg = build(&s, &rows);
        assert_eq!(values(seg.index()), want(&rows));
        let mut b = Vec::new();
        seg.index().write_to(&mut b).unwrap();
        let words: Vec<u64> = b.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        struct W(Vec<u64>);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                crate::as_bytes(&self.0)
            }
        }
        let again = Segment::from_bytes(Arc::new(W(words))).unwrap();
        again.verify().unwrap();
        assert_eq!(values(again.index()), want(&rows));
        assert_eq!(again.info().columns, s.columns.len() as u16);
        // a value of the wrong kind is refused, and nothing is added
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut bad = Builder::new(o).unwrap();
        assert!(bad.add_row(1, &[None], &[Value::Float(1.0)]).is_err());
        assert!(bad.add_row(1, &[None], &[Value::Int(1), Value::Float(1.0), Value::Numeric(crate::Decimal::Finite { digits: 1, scale: 2 })]).is_err());
        assert_eq!(bad.rows(), 0);
    }

    /// A column of `rows` rows from raw section bytes, or the error opening or checking it gives;
    /// reading every row's value and every block's summary must not panic either way.
    fn raw(rows: usize, offs: Vec<u64>, vals: Vec<u8>, sum_offs: Vec<u64>, sums: Vec<u8>) -> std::io::Result<()> {
        let spec = ColumnSpec::new(K::Int, true);
        let c = super::ColumnData::open(spec, false, offs.into(), vals.into(), sum_offs.into(), sums.into(), rows)?;
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (0..rows).for_each(|r| drop(c.value(r)));
            (0..rows.div_ceil(64) as u32).for_each(|b| drop(c.summary(b)));
        }));
        assert!(read.is_ok(), "reading a corrupt column panicked");
        c.check()
    }

    fn good_sum() -> Vec<u8> {
        let mut s = vec![0u8, 0];
        Value::Int(1).encode(&mut s);
        Value::Int(2).encode(&mut s);
        s
    }

    #[test]
    fn corrupt_columns_are_errors() {
        use std::io::ErrorKind::InvalidData;
        let int = |v: i64| {
            let mut b = Vec::new();
            Value::Multi(vec![Value::Int(v)].into()).encode(&mut b);
            b
        };
        let one = int(1);
        let s = good_sum();
        assert!(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, s.len() as u64], s.clone()).is_ok());
        let kind = |r: std::io::Result<()>| r.err().map(|e| e.kind());
        // nested arrays, far deeper than any column holds
        let mut deep = Vec::new();
        for _ in 0..100_000 {
            deep.extend([13u8, 1, 0, 0, 0]);
        }
        deep.push(0);
        assert_eq!(kind(raw(1, vec![0, deep.len() as u64], deep, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // a value of another kind than the column's (a keyword in an int array column)
        let mut kw = Vec::new();
        Value::Multi(vec![Value::Keyword(b"x".as_slice().into())].into()).encode(&mut kw);
        assert_eq!(kind(raw(1, vec![0, kw.len() as u64], kw, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // an array that claims more elements than there are bytes
        let huge = vec![13u8, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(kind(raw(1, vec![0, 5], huge, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // summaries: too short, a value missing, a value too many
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, 1], vec![0])), Some(InvalidData));
        let missing = s[..s.len() - 9].to_vec();
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, missing.len() as u64], missing)), Some(InvalidData));
        let mut extra = s.clone();
        Value::Int(3).encode(&mut extra);
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, extra.len() as u64], extra)), Some(InvalidData));
        // offsets that go backwards, or leave a row empty
        let two = [int(1), int(2)].concat();
        assert_eq!(kind(raw(2, vec![0, 12, 10], two.clone(), vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        assert_eq!(kind(raw(2, vec![0, 0, 10], two.clone(), vec![0, s.len() as u64], s.clone())), Some(InvalidData));
    }

    #[test]
    fn deep_sort_tuples_are_errors() {
        let mut b = vec![0u8; 8];
        b.extend(1u16.to_le_bytes());
        b.push(1);
        for _ in 0..100_000 {
            b.extend([12u8, 0]); // ranges inside ranges
        }
        assert!(crate::SortTuple::from_bytes(&b).is_err());
    }

    #[test]
    fn merge_equals_rebuild() {
        let s = schema();
        let rows = random_rows(42, &s, 3_000);
        let parts: Vec<Part> = rows
            .chunks(1_000)
            .map(|c| {
                let seg = build(&s, c);
                let ex = seg.exclude(None, |id| id % 5 == 0).unwrap();
                Part::new(seg, Some(ex))
            })
            .collect();
        let views: Vec<crate::SegView> = parts.iter().map(|p| (p.segment.index(), &p.exclusion.as_ref().unwrap().bits[..])).collect();
        let merged = crate::merge(&views).unwrap();
        let live: Vec<Row> = rows.iter().filter(|r| r.id % 5 != 0).cloned().collect();
        assert_eq!(values(&merged), want(&live));
        let rebuilt = build(&s, &live);
        for (a, b) in merged.columns.iter().zip(&rebuilt.index().columns) {
            for blk in 0..merged.blocks() {
                let (x, y) = (a.summary(blk), b.summary(blk));
                assert_eq!((x.nulls, x.flags), (y.nulls, y.flags));
            }
        }
        let n = crate::Search::new(vec![Part::new(Segment(Arc::new(merged)), None)], crate::Pred::True).unwrap().count(&mut AllVisible).unwrap();
        assert_eq!(n, live.len() as u64);
    }
}
