//! Covered columns in a segment: each row's value in row order, and a summary per 64-row block.
//!
//! The one encoding so far (`PLAIN`) keeps each row's value in `Value`'s own byte encoding, found
//! through a u64 offset per row, and per block the count of NULL rows, flags, and the least and
//! greatest non-NULL value (of every element, for arrays) in Postgres's order. Piece 7 adds
//! encodings under new tags; the format carries the tag per section.

use std::io;

use crate::value::pg_cmp;
use crate::{bad_input, invalid, Arr, ColumnKind, ColumnSpec, Decimal, Value};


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
}

/// A block's summary.
#[allow(dead_code)] // the summary shortcuts (foundation task 10) read it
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
        t @ 17..=25 => ColumnKind::Range(Box::new(kind_of(t - 16, scale)?)),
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
        ColumnData { spec, impure, offs: offs.into(), vals: vals.into(), sum_offs: sum_offs.into(), sums: sums.into() }
    }

    /// A column from its sections, checked to fit `rows`.
    pub(crate) fn open(spec: ColumnSpec, impure: bool, offs: Arr<u64>, vals: Arr<u8>, sum_offs: Arr<u64>, sums: Arr<u8>, rows: usize) -> io::Result<ColumnData> {
        let ok = |o: &Arr<u64>, n: usize, len: usize| o.len() == n + 1 && o[0] == 0 && o.windows(2).all(|w| w[0] <= w[1]) && o[n] as usize == len;
        if !ok(&offs, rows, vals.len()) || !ok(&sum_offs, rows.div_ceil(64), sums.len()) {
            return Err(invalid("a column's sections don't fit its rows"));
        }
        Ok(ColumnData { spec, impure, offs, vals, sum_offs, sums })
    }

    pub(crate) fn rows(&self) -> usize {
        self.offs.len() - 1
    }

    /// Row `row`'s value.
    pub(crate) fn value(&self, row: usize) -> Value<'static> {
        let mut b = &self.vals[self.offs[row] as usize..self.offs[row + 1] as usize];
        Value::decode(&mut b).unwrap_or(Value::Null) // checked by `verify`; a corrupt value reads NULL
    }

    #[allow(dead_code)] // the aggregates (foundation task 13) read it
    pub(crate) fn is_null(&self, row: usize) -> bool {
        self.vals[self.offs[row] as usize] == 0 // `Value::Null`'s tag
    }

    /// Block `b`'s summary.
    #[allow(dead_code)] // the summary shortcuts (foundation task 10) read it
    pub(crate) fn summary(&self, b: u32) -> Summary {
        let s = &self.sums[self.sum_offs[b as usize] as usize..self.sum_offs[b as usize + 1] as usize];
        let mut rest = &s[2..];
        let min = Value::decode(&mut rest).unwrap_or(Value::Null);
        let max = Value::decode(&mut rest).unwrap_or(Value::Null);
        Summary { nulls: s[0], flags: s[1], min, max }
    }

    /// Its sections' bytes: offsets, values, summary offsets, summaries.
    pub(crate) fn sections(&self) -> [&[u8]; 4] {
        [crate::as_bytes(&self.offs), &self.vals, crate::as_bytes(&self.sum_offs), &self.sums]
    }

    /// Every value decodes, as `verify` checks.
    pub(crate) fn check(&self) -> io::Result<()> {
        for row in 0..self.rows() {
            let mut b = &self.vals[self.offs[row] as usize..self.offs[row + 1] as usize];
            if Value::decode(&mut b).is_err() || !b.is_empty() {
                return Err(invalid(format!("row {row}'s value in a column is corrupt")));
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
        Err(bad_input(format!("column {col} is {:?}{}; {v:?} doesn't fit it", spec.kind, if spec.multi { "[]" } else { "" })))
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
