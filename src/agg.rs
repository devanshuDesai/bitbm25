//! Contract v2's aggregates: portable states per group, which the host turns into SQL values with
//! Postgres's own functions.

use std::io;

use crate::{bad_input, Value};

/// One aggregate over a covered column.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Agg {
    /// `count(*)` with `None`, else the column's non-NULL values.
    Count(Option<u16>),
    Sum(u16),
    Min(u16),
    Max(u16),
    Avg(u16),
}

/// One `GROUP BY` key: a column, or an expression over one that the engine computes exactly as
/// Postgres does (errors included: `pushed-expression-error`).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum GroupKey {
    Column(u16),
    /// `date_bin(stride, col, origin)` on a timestamp column, in microseconds.
    DateBin { col: u16, stride_us: i64, origin_us: i64 },
    /// `date_trunc(unit, col)` on a `timestamp` column.
    DateTrunc { col: u16, unit: TruncUnit },
    /// `col::date` on a `timestamp` column.
    ToDate(u16),
    /// `width_bucket(col::float8, low, high, count)`.
    WidthBucket { col: u16, low: f64, high: f64, count: i32 },
    /// `floor((col::float8 - sub) / div)`, then `* div + sub` when `scale_back` (no `sub`: `x / div`).
    FloorDiv { col: u16, sub: Option<f64>, div: f64, scale_back: bool },
    /// `(col - sub) / div` in the column's integer width (Postgres's `int2`/`int4`/`int8` operators).
    IntDiv { col: u16, sub: Option<i64>, div: i64, width: IntWidth },
    /// `coalesce(key, value)`.
    Coalesce(Box<GroupKey>, Value<'static>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntWidth {
    I2,
    I4,
    I8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncUnit {
    Microseconds,
    Milliseconds,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    Decade,
    Century,
    Millennium,
}

impl GroupKey {
    /// The column the key reads.
    pub(crate) fn col(&self) -> u16 {
        match self {
            GroupKey::Column(c) | GroupKey::ToDate(c) => *c,
            GroupKey::DateBin { col, .. } | GroupKey::DateTrunc { col, .. } | GroupKey::WidthBucket { col, .. } | GroupKey::FloorDiv { col, .. } | GroupKey::IntDiv { col, .. } => *col,
            GroupKey::Coalesce(k, _) => k.col(),
        }
    }
}

/// The key `k` gives a row whose column values `value` reads.
pub(crate) fn key_value(k: &GroupKey, value: &dyn Fn(u16) -> Value<'static>) -> io::Result<Value<'static>> {
    match k {
        GroupKey::Column(c) => Ok(value(*c)),
        _ => Err(crate::not_yet(format!("group key {k:?} is not supported yet"))),
    }
}

/// One row per group, in no particular order.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggOutput {
    pub groups: Vec<Group>,
}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// The group-by columns' values (NULLs group together); empty without `group_by`.
    pub key: Vec<Value<'static>>,
    pub rows: u64,
    /// One per aggregate asked for, in order.
    pub states: Vec<AggState>,
}

/// An aggregate's state: what it needs of count, min, max and sum is filled in.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggState {
    /// Non-NULL inputs.
    pub count: u64,
    pub min: Option<Value<'static>>,
    pub max: Option<Value<'static>>,
    /// None when there were no non-NULL inputs.
    pub sum: Option<Sum>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sum {
    /// Integers and numerics: exact.
    Exact(BigSum),
    /// Floats: exactly rounded, specials combined by Postgres's rules.
    Float(f64),
}

/// An exact sum: `(-1)^negative × magnitude × 10^(−scale)`, plus how many NaN and infinite
/// numeric inputs there were.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BigSum {
    pub negative: bool,
    /// Big-endian, no leading zero bytes; empty for zero.
    pub magnitude: Vec<u8>,
    pub scale: i16,
    pub nan: u64,
    pub pos_inf: u64,
    pub neg_inf: u64,
}

impl AggOutput {
    /// Removes `other`'s rows from these groups: counts and exact sums only (anything else must
    /// be recomputed, and fails).
    pub fn subtract(&mut self, other: &AggOutput) -> io::Result<()> {
        let keyed = self.groups.first().or(other.groups.first()).is_some_and(|g| !g.key.is_empty());
        let key = |g: &Group| tuple_bytes(&g.key);
        for o in &other.groups {
            let k = key(o);
            let g = self.groups.iter_mut().find(|g| key(g) == k).ok_or_else(|| bad_input("subtracting a group these aggregates don't have"))?;
            g.rows = g.rows.checked_sub(o.rows).ok_or_else(|| bad_input("subtracting more rows than a group has"))?;
            if g.states.len() != o.states.len() {
                return Err(bad_input("subtracting other aggregates"));
            }
            for (s, x) in g.states.iter_mut().zip(&o.states) {
                if s.min.is_some() || s.max.is_some() || x.min.is_some() || x.max.is_some() || matches!(s.sum, Some(Sum::Float(_))) || matches!(x.sum, Some(Sum::Float(_))) {
                    return Err(bad_input("min, max and float sums don't subtract: compute them again"));
                }
                s.count = s.count.checked_sub(x.count).ok_or_else(|| bad_input("subtracting more values than an aggregate has"))?;
                if let (Some(Sum::Exact(a)), Some(Sum::Exact(b))) = (&mut s.sum, &x.sum) {
                    if a.scale != b.scale {
                        return Err(bad_input("subtracting sums of another scale"));
                    }
                    let mut big = a.big();
                    let mut minus = b.big();
                    minus.neg = !minus.neg && !minus.mag.is_empty();
                    big.add(&minus);
                    let sub = |x: u64, y: u64| x.checked_sub(y).ok_or_else(|| bad_input("subtracting more specials than a sum has"));
                    *a = BigSum { negative: big.neg, magnitude: big.big_endian(), scale: a.scale, nan: sub(a.nan, b.nan)?, pos_inf: sub(a.pos_inf, b.pos_inf)?, neg_inf: sub(a.neg_inf, b.neg_inf)? };
                }
                if s.count == 0 {
                    s.sum = None;
                }
            }
        }
        if keyed {
            self.groups.retain(|g| g.rows > 0);
        }
        Ok(())
    }
}

// ---- Exact accumulators, the engine's and the reference's.

use std::cmp::Ordering;

use crate::value::pg_cmp;
use crate::Decimal;

/// A signed big integer: sign and little-endian u32 limbs, no high zero limbs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Big {
    neg: bool,
    mag: Vec<u32>,
}

impl Big {
    fn mag_add(a: &[u32], b: &[u32]) -> Vec<u32> {
        let (mut out, mut carry) = (Vec::with_capacity(a.len().max(b.len()) + 1), 0u64);
        for i in 0..a.len().max(b.len()) {
            let s = *a.get(i).unwrap_or(&0) as u64 + *b.get(i).unwrap_or(&0) as u64 + carry;
            out.push(s as u32);
            carry = s >> 32;
        }
        if carry > 0 {
            out.push(carry as u32);
        }
        out
    }

    /// a - b, given |a| >= |b|.
    fn mag_sub(a: &[u32], b: &[u32]) -> Vec<u32> {
        let (mut out, mut borrow) = (Vec::with_capacity(a.len()), 0i64);
        for i in 0..a.len() {
            let mut d = a[i] as i64 - *b.get(i).unwrap_or(&0) as i64 - borrow;
            borrow = (d < 0) as i64;
            if d < 0 {
                d += 1 << 32;
            }
            out.push(d as u32);
        }
        Big::trim(out)
    }

    fn trim(mut v: Vec<u32>) -> Vec<u32> {
        while v.last() == Some(&0) {
            v.pop();
        }
        v
    }

    fn mag_cmp(a: &[u32], b: &[u32]) -> Ordering {
        a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
    }

    fn add(&mut self, o: &Big) {
        if self.neg == o.neg {
            self.mag = Big::mag_add(&self.mag, &o.mag);
        } else if Big::mag_cmp(&self.mag, &o.mag) != Ordering::Less {
            self.mag = Big::mag_sub(&self.mag, &o.mag);
        } else {
            self.mag = Big::mag_sub(&o.mag, &self.mag);
            self.neg = o.neg;
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    fn of_i128(v: i128) -> Big {
        let m = v.unsigned_abs();
        Big { neg: v < 0, mag: Big::trim((0..4).map(|k| (m >> (32 * k)) as u32).collect()) }
    }

    fn mul_small(&mut self, k: u32) {
        let mut carry = 0u64;
        for l in &mut self.mag {
            let p = *l as u64 * k as u64 + carry;
            *l = p as u32;
            carry = p >> 32;
        }
        if carry > 0 {
            self.mag.push(carry as u32);
        }
    }

    fn shl(&mut self, bits: u32) {
        let (words, bits) = ((bits / 32) as usize, bits % 32);
        let mut out = vec![0u32; words];
        let mut carry = 0u32;
        for &l in &self.mag {
            out.push(if bits == 0 { l } else { l << bits | carry });
            carry = if bits == 0 { 0 } else { l >> (32 - bits) };
        }
        if carry > 0 {
            out.push(carry);
        }
        self.mag = Big::trim(out);
    }

    fn bits(&self) -> u32 {
        self.mag.last().map_or(0, |&top| 32 * (self.mag.len() as u32 - 1) + (32 - top.leading_zeros()))
    }

    fn bit(&self, i: u32) -> bool {
        self.mag.get((i / 32) as usize).is_some_and(|l| l >> (i % 32) & 1 == 1)
    }

    fn big_endian(&self) -> Vec<u8> {
        let mut b: Vec<u8> = self.mag.iter().rev().flat_map(|l| l.to_be_bytes()).collect();
        while b.first() == Some(&0) {
            b.remove(0);
        }
        b
    }

    /// This value times 2^-1074, rounded to the nearest f64 (ties to even).
    fn to_f64_scaled(&self) -> f64 {
        let n = self.bits();
        let v = if n <= 53 {
            let m = self.mag.iter().rev().fold(0u64, |a, &l| a << 32 | l as u64);
            m as f64 * f64::from_bits(1) // exact: below 2^53 ulps of the smallest subnormal
        } else {
            let shift = n - 53;
            let mut m = (0..53).fold(0u64, |a, k| a << 1 | self.bit(n - 1 - k) as u64);
            let half = self.bit(shift - 1);
            let rest = (0..shift - 1).any(|k| self.bit(k));
            if half && (rest || m & 1 == 1) {
                m += 1;
            }
            // m × 2^(shift − 1074), m at most 2^53
            let e = shift as i32 - 1074;
            m as f64 * 2f64.powi(e.min(1023)) * 2f64.powi((e - e.min(1023)).max(0))
        };
        if self.neg { -v } else { v }
    }
}

/// Sum state of one aggregate over one column kind.
#[derive(Clone, Debug, Default)]
pub(crate) struct Acc {
    count: u64,
    min: Option<(u64, Value<'static>)>,
    max: Option<(u64, Value<'static>)>,
    big: Big,
    float: bool,
    nan: u64,
    pinf: u64,
    ninf: u64,
}

impl Acc {
    /// Adds `v` (row `id`'s); returns the heap bytes the state now keeps for it (a new min or max).
    pub(crate) fn add(&mut self, id: u64, v: &Value<'static>, scale: i16) -> usize {
        if *v == Value::Null {
            return 0;
        }
        let mut kept = 0;
        self.count += 1;
        // the lowest id's value among equals, whatever order rows come in
        let better = |cur: &Option<(u64, Value<'static>)>, want: Ordering| cur.as_ref().is_none_or(|(at, c)| match pg_cmp(v, c) {
            Some(o) if o == want => true,
            Some(Ordering::Equal) => id < *at,
            _ => false,
        });
        if better(&self.min, Ordering::Less) {
            self.min = Some((id, v.clone()));
            kept += heap(v);
        }
        if better(&self.max, Ordering::Greater) {
            self.max = Some((id, v.clone()));
            kept += heap(v);
        }
        match *v {
            Value::Int(i) => self.big.add(&Big::of_i128(i as i128)),
            Value::Numeric(Decimal::Finite { digits, scale: s }) => {
                // values fit their column's scale (`verify` checks stored ones)
                if s <= scale {
                    let mut b = Big::of_i128(digits);
                    for _ in s..scale {
                        b.mul_small(10);
                    }
                    self.big.add(&b);
                }
            }
            Value::Numeric(Decimal::NaN) => self.nan += 1,
            Value::Numeric(Decimal::PosInf) => self.pinf += 1,
            Value::Numeric(Decimal::NegInf) => self.ninf += 1,
            Value::Float(x) => {
                self.float = true;
                if x.is_nan() {
                    self.nan += 1;
                } else if x.is_infinite() {
                    *if x > 0.0 { &mut self.pinf } else { &mut self.ninf } += 1;
                } else if x != 0.0 {
                    // x = m × 2^e exactly, with e ≥ −1074: as an integer count of 2^-1074
                    let bits = x.to_bits();
                    let (exp, frac) = ((bits >> 52 & 0x7ff) as i32, bits & ((1 << 52) - 1));
                    let (m, e) = if exp == 0 { (frac, -1074) } else { (frac | 1 << 52, exp - 1075) };
                    let mut b = Big::of_i128(m as i128);
                    b.shl((e + 1074) as u32);
                    b.neg = x < 0.0;
                    self.big.add(&b);
                }
            }
            _ => {}
        }
        kept
    }

    pub(crate) fn sum(&self, scale: i16) -> Option<Sum> {
        if self.count == 0 {
            return None;
        }
        if self.float {
            let v = if self.nan > 0 || (self.pinf > 0 && self.ninf > 0) {
                f64::NAN
            } else if self.pinf > 0 {
                f64::INFINITY
            } else if self.ninf > 0 {
                f64::NEG_INFINITY
            } else {
                self.big.to_f64_scaled()
            };
            return Some(Sum::Float(v));
        }
        Some(Sum::Exact(BigSum { negative: self.big.neg, magnitude: self.big.big_endian(), scale, nan: self.nan, pos_inf: self.pinf, neg_inf: self.ninf }))
    }
}


// ---- The reference (the oracle's aggregates), with exact arithmetic.

#[cfg(any(test, feature = "oracle"))]
mod reference {
    use std::cmp::Ordering;

    use super::*;
    use crate::oracle::Row;
    use crate::value::pg_eq;
    use crate::Schema;

    /// The reference aggregates of `rows` (the matching ones, ids ascending), grouped by the
    /// `group_by` columns; see `reference_by`.
    pub(crate) fn reference(rows: &[&Row], s: &Schema, aggs: &[Agg], group_by: &[u16]) -> AggOutput {
        let keys: Vec<GroupKey> = group_by.iter().map(|&c| GroupKey::Column(c)).collect();
        reference_by(rows, s, aggs, &keys).expect("column keys compute")
    }

    /// Whether two key values are one group: SQL `GROUP BY`'s equality, NULLs together, arrays
    /// element by element (`array_eq`), ranges by `range_eq`. Written apart from `canon`.
    fn same(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Null, Value::Null) => true,
            (Value::Null, _) | (_, Value::Null) => false,
            (Value::Multi(x), Value::Multi(y)) => x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| same(a, b)),
            (Value::Range(x), Value::Range(y)) => crate::value::range_cmp(x, y) == Ordering::Equal,
            (a, b) => pg_eq(a, b),
        }
    }

    /// The reference aggregates of `rows` (the matching ones, ids ascending), grouped by `keys`,
    /// groups sorted by key tuple (`cmp_tuple`). Without keys there is one group, even over no
    /// rows. Integer and numeric sums are exact; float sums are exact, rounded once. Min and max
    /// keep the lowest id's value among equals, as does a group's key.
    pub(crate) fn reference_by(rows: &[&Row], s: &Schema, aggs: &[Agg], keys: &[GroupKey]) -> io::Result<AggOutput> {
        let scale = |c: u16| crate::column::scale_of(&s.columns[c as usize].kind);
        let mut groups: Vec<(Vec<Value<'static>>, u64, Vec<Acc>)> = Vec::new();
        if keys.is_empty() {
            groups.push((vec![], 0, vec![Acc::default(); aggs.len()]));
        }
        for &r in rows {
            let value = |c: u16| r.values.get(c as usize).cloned().unwrap_or(Value::Null);
            let key = keys.iter().map(|k| key_value(k, &value)).collect::<io::Result<Vec<_>>>()?;
            let at = match groups.iter().position(|g| g.0.len() == key.len() && g.0.iter().zip(&key).all(|(a, b)| same(a, b))) {
                Some(at) => at,
                None => {
                    groups.push((key, 0, vec![Acc::default(); aggs.len()]));
                    groups.len() - 1
                }
            };
            let g = &mut groups[at];
            g.1 += 1;
            for (a, acc) in aggs.iter().zip(&mut g.2) {
                match a {
                    Agg::Count(None) => acc.count += 1,
                    Agg::Count(Some(c)) | Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) => {
                        acc.add(r.id, &value(*c), scale(*c));
                    }
                }
            }
        }
        groups.sort_by(|a, b| cmp_tuple(&a.0, &b.0));
        let groups = groups
            .into_iter()
            .map(|(key, n, accs)| Group { key, rows: n, states: aggs.iter().zip(accs).map(|(a, acc)| state(a, acc, agg_scale(a, &|c| scale(c)))).collect() })
            .collect();
        Ok(AggOutput { groups })
    }

    /// `reference_by` over the unexcluded `rows` that `pred` holds TRUE (the oracle's search).
    pub fn agg_reference_by(rows: &[Row], s: &Schema, pred: &crate::Pred, aggs: &[Agg], keys: &[GroupKey]) -> io::Result<AggOutput> {
        let hits: std::collections::HashSet<u64> = crate::oracle::search(rows, s, pred, &[]).into_iter().map(|x| x.0).collect();
        let mut matched: Vec<&Row> = rows.iter().filter(|r| !r.excluded && hits.contains(&r.id)).collect();
        matched.sort_by_key(|r| r.id);
        reference_by(&matched, s, aggs, keys)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fsum(xs: &[f64]) -> f64 {
                let mut a = Acc::default();
                xs.iter().for_each(|&x| { a.add(0, &Value::Float(x), 0); });
                match a.sum(0) {
                    Some(Sum::Float(v)) => v,
                    s => panic!("{s:?}"),
                }
            }

            #[test]
            fn exact_float_sums() {
                assert_eq!(fsum(&[1e308, 1e308, -1e308]), 1e308);
                assert_eq!(fsum(&[1e16, 1.0, -1e16]), 1.0);
                assert_eq!(fsum(&[0.1; 10]), 1.0);
                assert_eq!(fsum(&[f64::MIN_POSITIVE / 8.0, f64::MIN_POSITIVE / 8.0]), f64::MIN_POSITIVE / 4.0);
                assert_eq!(fsum(&[5e-324, -5e-324]), 0.0);
                assert_eq!(fsum(&[f64::MAX, -1.0]), f64::MAX);
                assert_eq!(fsum(&[0.5, 2f64.powi(-54)]), 0.5, "ties to even");
                assert_eq!(fsum(&[1.0, 2f64.powi(-53)]), 1.0, "a tie rounds to the even mantissa");
                assert_eq!(fsum(&[1.0 + 2f64.powi(-52), 2f64.powi(-53)]), 1.0 + 2f64.powi(-51));
                assert!(fsum(&[f64::INFINITY, f64::NEG_INFINITY]).is_nan());
                assert_eq!(fsum(&[f64::INFINITY, 1.0]), f64::INFINITY);
                assert_eq!(fsum(&[-2.5]), -2.5);
            }


    }
}

#[cfg(any(test, feature = "oracle"))]
pub(crate) use reference::reference;
#[cfg(any(test, feature = "oracle"))]
pub use reference::agg_reference_by;

// ---- The engine's grouping.

/// `v`'s group key bytes: values Postgres holds equal get the same bytes (NaN with NaN, -0.0 with
/// 0.0, 1.0 with 1.00; ranges bound by bound, arrays element by element).
pub(crate) fn canon(v: &Value) -> Vec<u8> {
    let mut b = Vec::new();
    canon_into(v, &mut b);
    b
}

fn canon_into(v: &Value, b: &mut Vec<u8>) {
    match v {
        Value::Float(f) if f.is_nan() => Value::Float(f64::NAN).encode(b),
        Value::Float(f) if *f == 0.0 => Value::Float(0.0).encode(b),
        Value::Numeric(Decimal::Finite { digits, scale }) => {
            let (mut d, mut s) = (*digits, *scale as i32);
            while d != 0 && d % 10 == 0 {
                (d, s) = (d / 10, s - 1);
            }
            if d == 0 {
                s = 0;
            }
            b.push(3);
            b.extend_from_slice(&d.to_le_bytes());
            b.extend_from_slice(&s.to_le_bytes());
        }
        Value::Range(r) if r.flags.empty => b.extend([12, 1]), // every empty range is one
        Value::Range(r) => {
            let f = r.flags;
            b.extend([12, (f.lower_inc as u8) << 1 | (f.upper_inc as u8) << 2 | (f.lower_inf as u8) << 3 | (f.upper_inf as u8) << 4]);
            canon_into(&r.lower, b);
            canon_into(&r.upper, b);
        }
        Value::Multi(els) => {
            b.push(13);
            b.extend((els.len() as u32).to_le_bytes());
            els.iter().for_each(|e| canon_into(e, b));
        }
        v => v.encode(b),
    }
}

/// A key tuple's bytes: each value's `canon` bytes, length-prefixed.
fn tuple_bytes(key: &[Value]) -> Vec<u8> {
    let mut b = Vec::new();
    for v in key {
        let c = canon(v);
        b.extend((c.len() as u32).to_le_bytes());
        b.extend(c);
    }
    b
}

/// The heap bytes a value holds beyond its own size.
pub(crate) fn heap(v: &Value) -> usize {
    match v {
        Value::Keyword(k) => k.len(),
        Value::Range(r) => std::mem::size_of::<crate::RangeValue>() + heap(&r.lower) + heap(&r.upper),
        Value::Multi(els) => els.iter().map(|e| std::mem::size_of::<Value>() + heap(e)).sum(),
        _ => 0,
    }
}

/// The output order of groups: key by key, each in Postgres's order with NULLs last; arrays
/// element by element, then by length (a presentation order: SQL promises none).
pub(crate) fn cmp_tuple(a: &[Value], b: &[Value]) -> Ordering {
    fn one(a: &Value, b: &Value) -> Ordering {
        match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (Value::Multi(x), Value::Multi(y)) => x.iter().zip(y.iter()).map(|(a, b)| one(a, b)).find(|o| o.is_ne()).unwrap_or(x.len().cmp(&y.len())),
            (x, y) => pg_cmp(x, y).unwrap_or(Ordering::Equal),
        }
    }
    a.iter().zip(b).map(|(x, y)| one(x, y)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// The numeric scale an aggregate's sums are at: its column's.
fn agg_scale(a: &Agg, scale: &dyn Fn(u16) -> i16) -> i16 {
    match a {
        Agg::Count(_) => 0,
        Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) => scale(*c),
    }
}

/// The bytes charged per group beyond its key's and states' heap: the map entry, its key bytes
/// twice (the map's and the tuple's), hash table slack.
const GROUP_BYTES: usize = 128;

/// One group while `Search::aggregate_by` runs: the lowest id seen, its key, rows, states.
struct Entry {
    id: u64,
    key: Vec<Value<'static>>,
    rows: u64,
    accs: Vec<Acc>,
}

/// Groups and their accumulators while `Search::aggregate_by` runs, every byte they keep charged
/// against a budget.
pub(crate) struct Groups {
    aggs: Vec<Agg>,
    scales: Vec<i16>, // per aggregate, its column's numeric scale
    keyed: bool,
    map: std::collections::HashMap<Vec<u8>, Entry>,
    used: usize,
    budget: usize,
}

impl Groups {
    pub(crate) fn new(aggs: Vec<Agg>, scale: &dyn Fn(u16) -> i16, keyed: bool, budget: usize) -> Groups {
        let scales = aggs.iter().map(|a| agg_scale(a, scale)).collect();
        Groups { aggs, scales, keyed, map: Default::default(), used: 0, budget }
    }

    /// Adds row `id`, whose group key is `key` and whose column values `value` reads; fails
    /// (`agg-memory-exceeded`) once the states pass the budget.
    pub(crate) fn add(&mut self, id: u64, key: Vec<Value<'static>>, value: &dyn Fn(u16) -> Value<'static>) -> io::Result<()> {
        let n = self.aggs.len();
        let bytes = if self.keyed { tuple_bytes(&key) } else { Vec::new() };
        let mut grew = 0;
        let g = match self.map.entry(bytes) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                grew += GROUP_BYTES + 2 * e.key().len() + key.iter().map(|v| std::mem::size_of::<Value>() + heap(v)).sum::<usize>() + n * std::mem::size_of::<Acc>();
                e.insert(Entry { id, key: key.clone(), rows: 0, accs: vec![Acc::default(); n] })
            }
        };
        if id < g.id {
            (g.id, g.key) = (id, key);
        }
        g.rows += 1;
        for ((a, acc), &scale) in self.aggs.iter().zip(&mut g.accs).zip(&self.scales) {
            match a {
                Agg::Count(None) => acc.count += 1,
                Agg::Count(Some(c)) | Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) => grew += acc.add(id, &value(*c), scale),
            }
        }
        self.used += grew;
        if self.used > self.budget {
            return Err(refusal(io::ErrorKind::OutOfMemory, "agg-memory-exceeded", format!("the aggregate's groups and states passed their budget of {} bytes", self.budget), vec![("used", self.used.to_string()), ("budget", self.budget.to_string())]));
        }
        Ok(())
    }

    /// The output: without a key one group even over no rows; groups sorted by `cmp_tuple`.
    pub(crate) fn finish(mut self) -> AggOutput {
        if !self.keyed && self.map.is_empty() {
            self.map.insert(Vec::new(), Entry { id: 0, key: vec![], rows: 0, accs: vec![Acc::default(); self.aggs.len()] });
        }
        let mut groups: Vec<Entry> = self.map.into_values().collect();
        groups.sort_by(|a, b| cmp_tuple(&a.key, &b.key));
        let (aggs, scales) = (self.aggs, self.scales);
        let groups = groups
            .into_iter()
            .map(|e| Group { key: e.key, rows: e.rows, states: aggs.iter().zip(e.accs).zip(&scales).map(|((a, acc), &scale)| state(a, acc, scale)).collect() })
            .collect();
        AggOutput { groups }
    }
}

/// An error of `kind` carrying `Diagnostic::Refused` with `values`.
pub(crate) fn refusal(kind: io::ErrorKind, id: &'static str, msg: String, values: Vec<(&'static str, String)>) -> io::Error {
    io::Error::new(kind, crate::Diagnostic::Refused { id, construct: msg, span: None, values })
}

/// An aggregate's state from its accumulator: what the aggregate needs of count, min, max, sum.
pub(crate) fn state(a: &Agg, acc: Acc, scale: i16) -> AggState {
    match a {
        Agg::Count(_) => AggState { count: acc.count, ..Default::default() },
        Agg::Sum(_) | Agg::Avg(_) => AggState { count: acc.count, sum: acc.sum(scale), ..Default::default() },
        Agg::Min(_) => AggState { count: acc.count, min: acc.min.map(|m| m.1), ..Default::default() },
        Agg::Max(_) => AggState { count: acc.count, max: acc.max.map(|m| m.1), ..Default::default() },
    }
}

impl BigSum {
    fn big(&self) -> Big {
        let mut mag: Vec<u32> = Vec::new();
        for chunk in self.magnitude.rchunks(4) {
            mag.push(chunk.iter().fold(0u32, |a, &b| a << 8 | b as u32));
        }
        Big { neg: self.negative, mag: Big::trim(mag) }
    }
}
