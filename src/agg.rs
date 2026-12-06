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
    /// The scale is the column's (integers, `numeric(p,s)`), not the data's: only such sums
    /// subtract. False by default, so a sum built elsewhere refuses to subtract rather than show
    /// another display scale.
    pub fixed_scale: bool,
}

impl AggOutput {
    /// Removes `other`'s rows from these groups: counts and exact sums only (anything else must
    /// be recomputed, and fails).
    pub fn subtract(&mut self, other: &AggOutput) -> io::Result<()> {
        let keyed = self.groups.first().or(other.groups.first()).is_some_and(|g| !g.key.is_empty());
        let key = |g: &Group| g.key.first().map_or_else(Vec::new, canon);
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
                    if !a.fixed_scale || !b.fixed_scale {
                        return Err(bad_input("a sum whose scale comes from its values doesn't subtract: compute it again"));
                    }
                    let mut big = a.big();
                    let mut minus = b.big();
                    minus.neg = !minus.neg && !minus.mag.is_empty();
                    big.add(&minus);
                    let sub = |x: u64, y: u64| x.checked_sub(y).ok_or_else(|| bad_input("subtracting more specials than a sum has"));
                    *a = BigSum { negative: big.neg, magnitude: big.big_endian(), scale: a.scale, nan: sub(a.nan, b.nan)?, pos_inf: sub(a.pos_inf, b.pos_inf)?, neg_inf: sub(a.neg_inf, b.neg_inf)?, fixed_scale: true };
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
    wide: Option<Box<WideSum>>, // wide numerics' share of the sum, once one arrives
    float: bool,
    nan: u64,
    pinf: u64,
    ninf: u64,
    corrupt: bool, // a value the sum can't take at the column's scale (only from unverified bytes)
}

/// Wide numerics' share of a sum: base-10⁹ limbs at the column's scale, little-endian. A value
/// adds at most ±(10⁹ − 1) to each limb, so the limbs carry only when the sum is read, or every
/// 9 × 10⁹ adds (9 × 10⁹ × 10⁹ < i64::MAX): linear in each value's digits whatever the signs.
#[derive(Clone, Debug, Default)]
struct WideSum {
    limbs: Vec<i64>,
    adds: u64,
}

impl WideSum {
    const POW10: [i64; 9] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000, 100_000_000];

    /// Adds ±(ASCII `digits`) × 10^`zeros`.
    fn add(&mut self, neg: bool, digits: &[u8], zeros: usize) {
        let top = (zeros + digits.len() - 1) / 9;
        if self.limbs.len() <= top {
            self.limbs.resize(top + 1, 0);
        }
        // from the least significant digit, a limb's digits summed before it is touched
        let sign = if neg { -1 } else { 1 };
        let (mut pos, mut limb, mut part) = (zeros, zeros / 9, 0i64);
        for &c in digits.iter().rev() {
            if pos / 9 != limb {
                self.limbs[limb] += sign * part;
                (limb, part) = (pos / 9, 0);
            }
            part += (c - b'0') as i64 * Self::POW10[pos % 9];
            pos += 1;
        }
        self.limbs[limb] += sign * part;
        self.adds += 1;
        if self.adds >= 9_000_000_000 {
            self.normalize();
        }
    }

    /// Carries: every limb but the top one back in [0, 10⁹).
    fn normalize(&mut self) {
        let mut carry = 0i64;
        for l in &mut self.limbs {
            let v = *l + carry;
            (*l, carry) = (v.rem_euclid(1_000_000_000), v.div_euclid(1_000_000_000));
        }
        if carry != 0 {
            self.limbs.push(carry); // the top limb keeps the sign, and any size an i64 holds
        }
        self.adds = 0;
    }

    /// The sum as a binary integer, once (O(m²) in its digits).
    fn big(&self) -> Big {
        let mut b = Big::default();
        for &l in self.limbs.iter().rev() {
            b.mul_small(1_000_000_000);
            b.add(&Big::of_i128(l as i128));
        }
        b
    }
}

impl Acc {
    /// Adds `v` (row `id`): counted, compared for min and max, and with `sum` (the column's
    /// scale, for `sum` and `avg` only) folded into the sum.
    pub(crate) fn add(&mut self, id: u64, v: &Value<'static>, sum: Option<i16>) {
        if *v == Value::Null {
            return;
        }
        self.count += 1;
        // the lowest id's value among equals, whatever order rows come in
        let better = |cur: &Option<(u64, Value<'static>)>, want: Ordering| cur.as_ref().is_none_or(|(at, c)| match pg_cmp(v, c) {
            Some(o) if o == want => true,
            Some(Ordering::Equal) => id < *at,
            _ => false,
        });
        if better(&self.min, Ordering::Less) {
            self.min = Some((id, v.clone()));
        }
        if better(&self.max, Ordering::Greater) {
            self.max = Some((id, v.clone()));
        }
        let Some(scale) = sum else { return };
        match *v {
            Value::Int(i) => self.big.add(&Big::of_i128(i as i128)),
            Value::Numeric(Decimal::Finite { digits, scale: s }) => {
                // values fit their column's scale (`fits`, `verify`); one that doesn't is an error
                if s <= scale {
                    let mut b = Big::of_i128(digits);
                    for _ in s..scale {
                        b.mul_small(10);
                    }
                    self.big.add(&b);
                } else {
                    self.corrupt = true;
                }
            }
            Value::WideNumeric(ref w) => self.add_wide(w, scale),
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
    }

    /// A wide numeric's share of the sum, out of line so narrow sums keep `add` small.
    #[cold]
    #[inline(never)]
    fn add_wide(&mut self, w: &[u8], scale: i16) {
        match crate::value::wide_parts(w) {
            Some((neg, digits, exp, _)) => match usize::try_from(exp as i64 - digits.len() as i64 + scale as i64) {
                Ok(zeros) => self.wide.get_or_insert_default().add(neg, &digits, zeros),
                Err(_) => self.corrupt = true,
            },
            None => self.corrupt = true,
        }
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
        // the wide share, if any, joins a copy; narrow-only sums read the accumulator as is
        let joined = self.wide.as_ref().map(|w| {
            let mut big = self.big.clone();
            big.add(&w.big());
            big
        });
        let big = joined.as_ref().unwrap_or(&self.big);
        Some(Sum::Exact(BigSum { negative: big.neg, magnitude: big.big_endian(), scale, nan: self.nan, pos_inf: self.pinf, neg_inf: self.ninf, fixed_scale: true }))
    }

    /// Whether a value couldn't be summed (`Groups::finish` fails then).
    pub(crate) fn corrupt(&self) -> bool {
        self.corrupt
    }
}


// ---- The reference (the oracle's aggregates), with exact arithmetic.

#[cfg(any(test, feature = "oracle"))]
mod reference {
    use std::cmp::Ordering;

    use super::*;
    use crate::oracle::Row;
    use crate::value::{pg_cmp, pg_eq};
    use crate::Schema;

    /// The reference aggregates of `rows` (the matching ones, ids ascending), grouped by the
    /// `group_by` columns (none or one), groups sorted by key (NULL last). Without `group_by` there is
    /// one group, even over no rows. Integer and numeric sums are exact; float sums are exact, rounded
    /// once. Min and max keep the lowest id's value among equals, as does a group's key.
    pub(crate) fn reference(rows: &[&Row], s: &Schema, aggs: &[Agg], group_by: &[u16]) -> AggOutput {
        assert!(group_by.len() <= 1, "the reference groups by one column at most");
        let col = |a: &Agg| match a.clone() {
            Agg::Count(c) => c,
            Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) => Some(c),
        };
        let scale = |c: u16| match &s.columns[c as usize].kind {
            crate::ColumnKind::Numeric { scale } => *scale,
            _ => 0,
        };
        // groups in order of first appearance: (key, rows, one Acc per aggregate)
        let mut groups: Vec<(Value<'static>, u64, Vec<Acc>)> = Vec::new();
        if group_by.is_empty() {
            groups.push((Value::Null, 0, vec![Acc::default(); aggs.len()]));
        }
        for &r in rows {
            let key = group_by.first().map_or(Value::Null, |&c| r.values.get(c as usize).cloned().unwrap_or(Value::Null));
            let at = if group_by.is_empty() {
                0
            } else {
                match groups.iter().position(|g| (g.0 == Value::Null && key == Value::Null) || pg_eq(&g.0, &key)) {
                    Some(at) => at,
                    None => {
                        groups.push((key, 0, vec![Acc::default(); aggs.len()]));
                        groups.len() - 1
                    }
                }
            };
            let g = &mut groups[at];
            g.1 += 1;
            for (a, acc) in aggs.iter().zip(&mut g.2) {
                match col(a) {
                    None => acc.count += 1,
                    Some(c) => acc.add(r.id, &r.values.get(c as usize).cloned().unwrap_or(Value::Null), matches!(a, Agg::Sum(_) | Agg::Avg(_)).then(|| scale(c))),
                }
            }
        }
        groups.sort_by(|a, b| match (&a.0, &b.0) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (x, y) => pg_cmp(x, y).unwrap_or(Ordering::Equal),
        });
        let groups = groups
            .into_iter()
            .map(|(key, n, accs)| Group {
                key: if group_by.is_empty() { vec![] } else { vec![key] },
                rows: n,
                states: aggs
                    .iter()
                    .zip(accs)
                    .map(|(a, acc)| match a.clone() {
                        Agg::Count(_) => AggState { count: acc.count, ..Default::default() },
                        Agg::Sum(c) | Agg::Avg(c) => AggState { count: acc.count, sum: acc.sum(scale(c)), ..Default::default() },
                        Agg::Min(_) => AggState { count: acc.count, min: acc.min.map(|m| m.1), ..Default::default() },
                        Agg::Max(_) => AggState { count: acc.count, max: acc.max.map(|m| m.1), ..Default::default() },
                    })
                    .collect(),
            })
            .collect();
        AggOutput { groups }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fsum(xs: &[f64]) -> f64 {
                let mut a = Acc::default();
                xs.iter().for_each(|&x| a.add(0, &Value::Float(x), Some(0)));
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

// ---- The engine's grouping.

/// `v`'s group key bytes: values Postgres holds equal get the same bytes (NaN with NaN, -0.0 with
/// 0.0, 1.0 with 1.00).
/// A finite decimal's group bytes: digits and scale with trailing zeros dropped (zero at scale 0).
fn canon_decimal(digits: i128, scale: i32, b: &mut Vec<u8>) {
    let (mut d, mut s) = (digits, scale);
    while d != 0 && d % 10 == 0 {
        (d, s) = (d / 10, s - 1);
    }
    if d == 0 {
        s = 0;
    }
    b.extend_from_slice(&d.to_le_bytes());
    b.extend_from_slice(&s.to_le_bytes());
}

fn canon(v: &Value) -> Vec<u8> {
    let mut b = Vec::new();
    match v {
        Value::Float(f) if f.is_nan() => Value::Float(f64::NAN).encode(&mut b),
        Value::Float(f) if *f == 0.0 => Value::Float(0.0).encode(&mut b),
        Value::Numeric(Decimal::Finite { digits, scale }) => canon_decimal(*digits, *scale as i32, &mut b),
        // A wide value a Decimal holds (trailing zeros dropped) groups with that Decimal; any other
        // takes its order key after two 0xFF bytes. A Decimal's bytes above are 20 long and end in
        // the top two bytes of an i32 scale in [−131,071, 32,767]: 00 00, FF FF or FE FF. A
        // 20-byte wide entry ends in its last digit (nonzero) and terminator: [02..0A] 00 or
        // [F5..FD] FF. No pair is both, so no wide entry meets a Decimal's.
        Value::WideNumeric(w) => match crate::value::wide_as_decimal(w) {
            Some((d, s)) => canon_decimal(d, s, &mut b),
            None => {
                b.extend([0xFF, 0xFF]);
                b.extend_from_slice(&w[..w.len().saturating_sub(2)]);
            }
        },
        v => v.encode(&mut b),
    }
    b
}

/// Groups and their accumulators while `Search::aggregate` runs.
pub(crate) struct Groups {
    aggs: Vec<Agg>,
    scales: Vec<i16>, // per aggregate, its column's numeric scale
    keyed: bool,
    map: std::collections::HashMap<Vec<u8>, (u64, Value<'static>, u64, Vec<Acc>)>, // lowest id, its key, rows, states
}

impl Groups {
    pub(crate) fn new(aggs: Vec<Agg>, scales: Vec<i16>, keyed: bool) -> Groups {
        Groups { aggs, scales, keyed, map: Default::default() }
    }

    /// Adds row `id`, whose group key is `key` and whose column values `value` reads.
    pub(crate) fn add(&mut self, id: u64, key: Value<'static>, value: &dyn Fn(u16) -> Value<'static>) {
        let n = self.aggs.len();
        let g = self.map.entry(if self.keyed { canon(&key) } else { Vec::new() }).or_insert_with(|| (id, key.clone(), 0, vec![Acc::default(); n]));
        if id < g.0 {
            (g.0, g.1) = (id, key);
        }
        g.2 += 1;
        for ((a, acc), &scale) in self.aggs.iter().zip(&mut g.3).zip(&self.scales) {
            match a {
                Agg::Count(None) => acc.count += 1,
                Agg::Count(Some(c)) | Agg::Min(c) | Agg::Max(c) => acc.add(id, &value(*c), None),
                Agg::Sum(c) | Agg::Avg(c) => acc.add(id, &value(*c), Some(scale)),
            }
        }
    }

    /// The output: without a key one group even over no rows; groups sorted by key, NULL last.
    /// Fails if a value couldn't be summed at its column's scale (only bytes `verify` refuses).
    pub(crate) fn finish(mut self) -> io::Result<AggOutput> {
        if self.map.values().any(|g| g.3.iter().any(Acc::corrupt)) {
            return Err(crate::refused(io::ErrorKind::InvalidData, "index-corrupt", "a numeric value doesn't fit its column's scale", None));
        }
        if !self.keyed && self.map.is_empty() {
            self.map.insert(Vec::new(), (0, Value::Null, 0, vec![Acc::default(); self.aggs.len()]));
        }
        let mut groups: Vec<_> = self.map.into_values().collect();
        groups.sort_by(|a, b| match (&a.1, &b.1) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (x, y) => pg_cmp(x, y).unwrap_or(Ordering::Equal),
        });
        let (aggs, scales, keyed) = (self.aggs, self.scales, self.keyed);
        let groups = groups
            .into_iter()
            .map(|(_, key, rows, accs)| Group {
                key: if keyed { vec![key] } else { vec![] },
                rows,
                states: aggs.iter().zip(accs).zip(&scales).map(|((a, acc), &scale)| state(a, acc, scale)).collect(),
            })
            .collect();
        Ok(AggOutput { groups })
    }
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

#[cfg(test)]
mod wide_tests {
    use super::*;

    fn num(t: &str, scale: i16) -> Value<'static> {
        Value::numeric_from_text(t, Some(scale)).unwrap()
    }

    /// A value the sum can't take at its column's scale (only from bytes `verify` refuses) fails
    /// the aggregate, never drops out of it; `count`, `min` and `max` don't fold at all.
    #[test]
    fn unsummable_values_are_errors() {
        for v in [Value::Numeric(Decimal::Finite { digits: 15, scale: 1 }), num(&format!("1{}.5", "0".repeat(45)), 1)] {
            let mut g = Groups::new(vec![Agg::Sum(0)], vec![0], false);
            g.add(1, Value::Null, &|_| v.clone());
            assert!(g.finish().is_err(), "{v:?}");
            let mut g = Groups::new(vec![Agg::Count(Some(0)), Agg::Min(0), Agg::Max(0)], vec![0, 0, 0], false);
            g.add(1, Value::Null, &|_| v.clone());
            assert!(g.finish().is_ok(), "{v:?}");
        }
    }

    /// Wide sums carry late: one huge value, then many alternating ±10^40 values, cost each
    /// value's own digits, and come out exact.
    #[test]
    fn wide_sums_with_mixed_signs() {
        let mut acc = Acc::default();
        acc.add(0, &num(&format!("1{}", "0".repeat(5_000)), 0), Some(0));
        for i in 0..2_000u64 {
            let t = format!("{}1{}", if i % 2 == 0 { "" } else { "-" }, "0".repeat(40));
            acc.add(i + 1, &num(&t, 0), Some(0));
        }
        acc.add(9_999, &num(&format!("-{}", "9".repeat(60)), 0), Some(0));
        let Some(Sum::Exact(s)) = acc.sum(0) else { panic!() };
        // 10^5000 − (10^60 − 1)
        let mut want = Big::of_i128(1);
        for _ in 0..5_000 {
            want.mul_small(10);
        }
        let mut minus = Big::of_i128(1);
        for _ in 0..60 {
            minus.mul_small(10);
        }
        minus.add(&Big::of_i128(-1));
        minus.neg = true;
        want.add(&minus);
        assert_eq!((s.negative, s.magnitude), (false, want.big_endian()));
    }
}
