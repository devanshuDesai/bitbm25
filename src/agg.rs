//! Contract v2's aggregates: portable states per group, which the host turns into SQL values with
//! Postgres's own functions.

use std::io;

use crate::{bad_input, Value};

/// One aggregate over a covered column.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Agg {
    /// `count(*)` with `None`, else the column's non-NULL values.
    Count(Option<u16>),
    Sum(u16),
    Min(u16),
    Max(u16),
    Avg(u16),
    /// `count(DISTINCT col)`: `AggState::distinct` (and `count`, the same number); equality is
    /// Postgres's (NaN = NaN, -0.0 = 0.0, 1.0 = 1.00).
    CountDistinct(u16),
    /// `sum(DISTINCT col)`: the sum of the distinct values (`sum`), their count (`distinct` and
    /// `count`, so `avg` finalizes as `sum / count` as for 0a's `Avg`).
    SumDistinct(u16),
    /// `avg(DISTINCT col)`: as `SumDistinct`; the host divides.
    AvgDistinct(u16),
    /// `bool_and`, `every`: `AggState::bools`.
    BoolAnd(u16),
    BoolOr(u16),
    /// `count`, exact Σx and Σx² (`AggState::moments`) of an Int or Numeric column: what
    /// Postgres's `stddev_*` and `var_*` states hold, for the host to finalize with Postgres's own
    /// functions.
    Moments(u16),
    /// Value counts (`AggState::buckets`): every bucket, count descending then key ascending;
    /// an array row counts once in each distinct non-NULL element's bucket; NULL rows are the
    /// bucket keyed `Value::Null`.
    Facet(u16),
    /// `agg FILTER (WHERE pred)`: the aggregate over the rows `pred` holds TRUE.
    Filtered(Box<Agg>, crate::Pred),
    /// `percentile_cont` (`cont`, over Int, Float, Numeric as float8) or `percentile_disc` (any
    /// orderable scalar kind) at each fraction: `AggState::percentiles`, one per fraction (empty
    /// for a group without non-NULL inputs). A fraction outside [0, 1] or NaN fails such a group
    /// with `pushed-expression-error` (cause `percentile-out-of-range`).
    Percentile { col: u16, fractions: Vec<f64>, cont: bool },
    /// `array_agg(col ORDER BY order)` and its `[1:n]` slice (`limit`): `AggState::values` in
    /// `order` then id ascending, NULL inputs kept.
    Collect { col: u16, order: Vec<crate::SortKey>, limit: Option<usize> },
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

/// Whether key `k` applies to a column of `spec`: an expression's input kind, and a `Coalesce`
/// constant of the key's output kind.
pub fn key_fits(k: &GroupKey, spec: &crate::ColumnSpec) -> bool {
    use crate::ColumnKind as K;
    let scalar = !spec.multi;
    match k {
        GroupKey::Column(_) => true,
        GroupKey::DateBin { .. } => scalar && matches!(spec.kind, K::Timestamp | K::TimestampTz),
        GroupKey::DateTrunc { .. } | GroupKey::ToDate(_) => scalar && spec.kind == K::Timestamp,
        GroupKey::WidthBucket { .. } | GroupKey::FloorDiv { .. } => scalar && matches!(spec.kind, K::Float | K::Int),
        GroupKey::IntDiv { .. } => scalar && spec.kind == K::Int,
        GroupKey::Coalesce(inner, c) => key_fits(inner, spec) && output_fits(inner, spec, c),
    }
}

/// Whether `c` is a value of the kind key `k` outputs (NULL always is).
fn output_fits(k: &GroupKey, spec: &crate::ColumnSpec, c: &Value) -> bool {
    *c == Value::Null
        || match k {
            GroupKey::Column(_) => crate::column::fits(spec, c),
            GroupKey::DateBin { .. } | GroupKey::DateTrunc { .. } => matches!(c, Value::Time(_)),
            GroupKey::ToDate(_) => matches!(c, Value::Date(_)),
            GroupKey::WidthBucket { .. } | GroupKey::IntDiv { .. } => matches!(c, Value::Int(_)),
            GroupKey::FloorDiv { .. } => matches!(c, Value::Float(_)),
            GroupKey::Coalesce(inner, _) => output_fits(inner, spec, c),
        }
}

/// The key `k` gives a row whose column values `value` reads: what Postgres computes for that
/// row, or the error it raises there (`pushed-expression-error`, with the cause and the function).
/// Every expression is strict: a NULL input is a NULL key, before any check.
pub(crate) fn key_value(k: &GroupKey, value: &dyn Fn(u16) -> Value<'static>) -> io::Result<Value<'static>> {
    if let GroupKey::Coalesce(inner, c) = k {
        return Ok(match key_value(inner, value)? {
            Value::Null => c.clone(),
            x => x,
        });
    }
    let v = value(k.col());
    if v == Value::Null {
        return Ok(Value::Null);
    }
    let float = |v: &Value| match *v {
        Value::Float(x) => Ok(x),
        Value::Int(x) => Ok(x as f64), // i8tod, i4tod: the nearest double
        _ => Err(crate::bad_input(format!("{k:?} reads a number, not {v:?}"))),
    };
    let time = |v: &Value| match *v {
        Value::Time(t) => Ok(t),
        _ => Err(crate::bad_input(format!("{k:?} reads a timestamp, not {v:?}"))),
    };
    Ok(match k {
        GroupKey::Column(_) => v,
        GroupKey::Coalesce(..) => unreachable!("answered above"),
        GroupKey::DateBin { stride_us, origin_us, .. } => Value::Time(keys::date_bin(time(&v)?, *stride_us, *origin_us)?),
        GroupKey::DateTrunc { unit, .. } => Value::Time(keys::date_trunc(*unit, time(&v)?)?),
        GroupKey::ToDate(_) => Value::Date(keys::to_date(time(&v)?)?),
        GroupKey::WidthBucket { low, high, count, .. } => Value::Int(keys::width_bucket(float(&v)?, *low, *high, *count)? as i64),
        GroupKey::FloorDiv { sub, div, scale_back, .. } => Value::Float(keys::floor_div(float(&v)?, *sub, *div, *scale_back)?),
        GroupKey::IntDiv { sub, div, width, .. } => match v {
            Value::Int(x) => Value::Int(keys::int_div(x, *sub, *div, *width)?),
            v => return Err(crate::bad_input(format!("{k:?} reads an integer, not {v:?}"))),
        },
    })
}

/// Group-key expressions as Postgres 17 and 18 compute them (`timestamp.c`, `date.c`,
/// `float.c`, `float.h`, `int.c`, `int8.c`), errors included.
pub(crate) mod keys {
    use std::io;

    use super::refusal;
    use crate::IntWidth;
    use crate::TruncUnit;

    const USECS_PER_DAY: i64 = 86_400_000_000;
    const MIN_TIMESTAMP: i64 = -211_813_488_000_000_000; // 4714-11-24 BC
    const END_TIMESTAMP: i64 = 9_223_371_331_200_000_000; // 294277-01-01
    const NOBEGIN: i64 = i64::MIN;
    const NOEND: i64 = i64::MAX;

    /// `pushed-expression-error` with its cause and the Postgres function raising it.
    pub(crate) fn raise(cause: &'static str, function: &'static str) -> io::Error {
        refusal(io::ErrorKind::InvalidInput, "pushed-expression-error", format!("{function} raised {cause} on a stored value"), vec![("cause", cause.to_string()), ("function", function.to_string())])
    }

    fn valid(t: i64) -> bool {
        (MIN_TIMESTAMP..END_TIMESTAMP).contains(&t)
    }

    fn finite(t: i64) -> bool {
        t != NOBEGIN && t != NOEND
    }

    /// Days since 2000-01-01 as (year, month, day), proleptic Gregorian, astronomical years (0 is
    /// 1 BC), as `j2date`.
    fn civil(days: i64) -> (i64, i64, i64) {
        let z = days + 10_957 + 719_468; // days since 0000-03-01
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (yoe + era * 400 + (m <= 2) as i64, m, d)
    }

    /// (year, month, day) as days since 2000-01-01, as `date2j`.
    fn days(y: i64, m: i64, d: i64) -> i64 {
        let y = y - (m <= 2) as i64;
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let mp = if m > 2 { m - 3 } else { m + 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468 - 10_957
    }

    /// `timestamp_bin` (and `timestamptz_bin`, the same arithmetic in UTC).
    pub(crate) fn date_bin(t: i64, stride: i64, origin: i64) -> io::Result<i64> {
        if !finite(t) {
            return Ok(t);
        }
        if !finite(origin) {
            return Err(raise("origin-infinite", "date_bin"));
        }
        if stride <= 0 {
            return Err(raise("stride-not-positive", "date_bin"));
        }
        let diff = t.checked_sub(origin).ok_or_else(|| raise("interval-out-of-range", "date_bin"))?;
        let modulo = diff % stride;
        let mut result = origin + (diff - modulo);
        if modulo < 0 {
            result = result.checked_sub(stride).filter(|r| valid(*r)).ok_or_else(|| raise("timestamp-out-of-range", "date_bin"))?;
        }
        Ok(result)
    }

    /// `timestamp_trunc`.
    pub(crate) fn date_trunc(unit: TruncUnit, t: i64) -> io::Result<i64> {
        if !finite(t) {
            return Ok(t);
        }
        if !valid(t) {
            return Err(raise("timestamp-out-of-range", "date_trunc"));
        }
        let (day, mut time) = (t.div_euclid(USECS_PER_DAY), t.rem_euclid(USECS_PER_DAY));
        let (mut y, mut m, mut d) = civil(day);
        let (mut hour, mut min, mut sec, mut fsec) = (time / 3_600_000_000, time / 60_000_000 % 60, time / 1_000_000 % 60, time % 1_000_000);
        use TruncUnit as U;
        if unit == U::Week {
            let monday = day - (day + 5).rem_euclid(7); // 2000-01-01 was a Saturday
            (y, m, d) = civil(monday);
            (hour, min, sec, fsec) = (0, 0, 0, 0);
        } else {
            // the fall-through chain of `timestamp_trunc`, C's truncating division kept
            if unit == U::Millennium {
                y = if y > 0 { ((y + 999) / 1000) * 1000 - 999 } else { -((999 - (y - 1)) / 1000) * 1000 + 1 };
            }
            if matches!(unit, U::Millennium | U::Century) {
                y = if y > 0 { ((y + 99) / 100) * 100 - 99 } else { -((99 - (y - 1)) / 100) * 100 + 1 };
            }
            if unit == U::Decade {
                y = if y > 0 { (y / 10) * 10 } else { -((8 - (y - 1)) / 10) * 10 };
            }
            let level = match unit {
                U::Millennium | U::Century | U::Decade | U::Year => 7,
                U::Quarter => 6,
                U::Month => 5,
                U::Day => 4,
                U::Hour => 3,
                U::Minute => 2,
                U::Second => 1,
                U::Milliseconds | U::Microseconds | U::Week => 0,
            };
            if level >= 7 {
                m = 1;
            }
            if level >= 6 {
                m = 3 * ((m - 1) / 3) + 1;
            }
            if level >= 5 {
                d = 1;
            }
            if level >= 4 {
                hour = 0;
            }
            if level >= 3 {
                min = 0;
            }
            if level >= 2 {
                sec = 0;
            }
            if level >= 1 {
                fsec = 0;
            }
            if unit == U::Milliseconds {
                fsec = fsec / 1000 * 1000;
            }
        }
        time = ((hour * 60 + min) * 60 + sec) * 1_000_000 + fsec;
        let out = days(y, m, d) as i128 * USECS_PER_DAY as i128 + time as i128;
        i64::try_from(out).ok().filter(|t| valid(*t)).ok_or_else(|| raise("timestamp-out-of-range", "date_trunc"))
    }

    /// `timestamp_date`: ±infinity to the date infinities, else the day.
    pub(crate) fn to_date(t: i64) -> io::Result<i32> {
        match t {
            NOBEGIN => Ok(i32::MIN),
            NOEND => Ok(i32::MAX),
            t if !valid(t) => Err(raise("timestamp-out-of-range", "date")),
            t => Ok(t.div_euclid(USECS_PER_DAY) as i32),
        }
    }

    /// `width_bucket_float8`.
    pub(crate) fn width_bucket(x: f64, b1: f64, b2: f64, count: i32) -> io::Result<i32> {
        let f = "width_bucket";
        if count <= 0 {
            return Err(raise("count-not-positive", f));
        }
        if x.is_nan() || b1.is_nan() || b2.is_nan() {
            return Err(raise("nan-operand", f));
        }
        if b1.is_infinite() || b2.is_infinite() {
            return Err(raise("bounds-infinite", f));
        }
        let over = || count.checked_add(1).ok_or_else(|| raise("integer-out-of-range", f));
        // C's `int32 = count * double`: truncation toward zero, saturating as Rust's cast is
        let inner = |num: f64, den: f64, half_num: f64, half_den: f64| {
            let q = if !den.is_infinite() { num / den } else { half_num / half_den };
            let mut r = (count as f64 * q) as i32;
            if r >= count {
                r = count - 1;
            }
            r + 1
        };
        Ok(if b1 < b2 {
            if x < b1 {
                0
            } else if x >= b2 {
                over()?
            } else {
                inner(x - b1, b2 - b1, x / 2.0 - b1 / 2.0, b2 / 2.0 - b1 / 2.0)
            }
        } else if b1 > b2 {
            if x > b1 {
                0
            } else if x <= b2 {
                over()?
            } else {
                inner(b1 - x, b1 - b2, b1 / 2.0 - x / 2.0, b1 / 2.0 - b2 / 2.0)
            }
        } else {
            return Err(raise("bounds-equal", f));
        })
    }

    fn mi(a: f64, b: f64) -> io::Result<f64> {
        let r = a - b;
        if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
            return Err(raise("float-overflow", "float8mi"));
        }
        Ok(r)
    }

    fn pl(a: f64, b: f64) -> io::Result<f64> {
        let r = a + b;
        if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
            return Err(raise("float-overflow", "float8pl"));
        }
        Ok(r)
    }

    fn mul(a: f64, b: f64) -> io::Result<f64> {
        let r = a * b;
        if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
            return Err(raise("float-overflow", "float8mul"));
        }
        if r == 0.0 && a != 0.0 && b != 0.0 {
            return Err(raise("float-underflow", "float8mul"));
        }
        Ok(r)
    }

    fn div(a: f64, b: f64) -> io::Result<f64> {
        if b == 0.0 && !a.is_nan() {
            return Err(raise("division-by-zero", "float8div"));
        }
        let r = a / b;
        if r.is_infinite() && !a.is_infinite() {
            return Err(raise("float-overflow", "float8div"));
        }
        if r == 0.0 && a != 0.0 && !b.is_infinite() {
            return Err(raise("float-underflow", "float8div"));
        }
        Ok(r)
    }

    /// `floor((x - sub) / div)` (`floor(x / div)` without `sub`), then `* div + sub` when
    /// `scale_back`: Tantivy's histogram key in Postgres's float8 operators.
    pub(crate) fn floor_div(x: f64, sub: Option<f64>, d: f64, scale_back: bool) -> io::Result<f64> {
        let a = match sub {
            Some(o) => mi(x, o)?,
            None => x,
        };
        let k = div(a, d)?.floor();
        if !scale_back {
            return Ok(k);
        }
        let k = mul(k, d)?;
        match sub {
            Some(o) => pl(k, o),
            None => Ok(k),
        }
    }

    /// `(x - sub) / div` in Postgres's integer operators of `width`.
    pub(crate) fn int_div(x: i64, sub: Option<i64>, d: i64, width: IntWidth) -> io::Result<i64> {
        let (lo, hi, mi, dv) = match width {
            IntWidth::I2 => (i16::MIN as i64, i16::MAX as i64, "int2mi", "int2div"),
            IntWidth::I4 => (i32::MIN as i64, i32::MAX as i64, "int4mi", "int4div"),
            IntWidth::I8 => (i64::MIN, i64::MAX, "int8mi", "int8div"),
        };
        let fits = |v: i128| (lo as i128..=hi as i128).contains(&v);
        if !fits(x as i128) {
            return Err(raise("integer-out-of-range", mi));
        }
        let a = match sub {
            Some(o) => {
                let r = x as i128 - o as i128;
                if !fits(r) {
                    return Err(raise("integer-out-of-range", mi));
                }
                r
            }
            None => x as i128,
        };
        if d == 0 {
            return Err(raise("division-by-zero", dv));
        }
        let r = a / d as i128; // truncates toward zero, as C
        if !fits(r) {
            return Err(raise("integer-out-of-range", dv));
        }
        Ok(r as i64)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::Diagnostic;

        fn ts(y: i64, m: i64, d: i64) -> i64 {
            days(y, m, d) * USECS_PER_DAY
        }

        fn cause(r: io::Result<impl std::fmt::Debug>) -> String {
            let e = r.unwrap_err();
            match crate::diagnostic(&e) {
                Some(Diagnostic::Refused { id: "pushed-expression-error", values, .. }) => values[0].1.clone(),
                d => panic!("{d:?}"),
            }
        }

        #[test]
        fn calendar() {
            assert_eq!(days(2000, 1, 1), 0);
            assert_eq!(civil(0), (2000, 1, 1));
            assert_eq!(civil(-1), (1999, 12, 31));
            assert_eq!(civil(days(-4713, 11, 24)), (-4713, 11, 24));
            assert_eq!(days(-4713, 11, 24) * USECS_PER_DAY, MIN_TIMESTAMP);
            assert_eq!(days(294_277, 1, 1) * USECS_PER_DAY, END_TIMESTAMP);
            for d in [-2_000_000, -1, 0, 59, 60, 366, 3_000_000] {
                let (y, m, dd) = civil(d);
                assert_eq!(days(y, m, dd), d);
            }
        }

        #[test]
        fn date_trunc_is_postgres() {
            use TruncUnit as U;
            let t = |u, x| date_trunc(u, x).unwrap();
            assert_eq!(t(U::Century, ts(2000, 6, 1)), ts(1901, 1, 1));
            assert_eq!(t(U::Millennium, ts(2001, 1, 1)), ts(2001, 1, 1));
            assert_eq!(t(U::Millennium, ts(2000, 12, 31)), ts(1001, 1, 1));
            assert_eq!(t(U::Decade, ts(-5, 6, 1)), ts(-10, 1, 1)); // 6 BC → 11 BC, timestamp_trunc's rule
            assert_eq!(t(U::Century, ts(0, 6, 1)), ts(-99, 1, 1)); // 1 BC → 100 BC
            assert_eq!(t(U::Week, ts(2026, 12, 6) + 5), ts(2026, 11, 30));
            assert_eq!(t(U::Week, ts(2026, 11, 30)), ts(2026, 11, 30));
            assert_eq!(t(U::Quarter, ts(2026, 8, 15) + 1), ts(2026, 7, 1));
            assert_eq!(t(U::Month, ts(2024, 2, 29) + 7), ts(2024, 2, 1));
            assert_eq!(t(U::Year, ts(2024, 2, 29)), ts(2024, 1, 1));
            assert_eq!(t(U::Hour, ts(2024, 2, 29) + 3_723_000_001), ts(2024, 2, 29) + 3_600_000_000);
            assert_eq!(t(U::Minute, -1), -60_000_000);
            assert_eq!(t(U::Second, -1), -1_000_000);
            assert_eq!(t(U::Milliseconds, -1), -1000);
            assert_eq!(t(U::Microseconds, -1), -1);
            assert_eq!(t(U::Day, -1), -USECS_PER_DAY);
            assert_eq!(t(U::Day, i64::MAX), i64::MAX);
            assert_eq!(t(U::Year, i64::MIN), i64::MIN);
            assert_eq!(t(U::Week, MIN_TIMESTAMP + 1), MIN_TIMESTAMP); // JD 0 is a Monday
            assert_eq!(cause(date_trunc(U::Month, MIN_TIMESTAMP)), "timestamp-out-of-range");
            assert_eq!(cause(date_trunc(U::Millennium, MIN_TIMESTAMP)), "timestamp-out-of-range");
        }

        #[test]
        fn to_date_and_date_bin() {
            assert_eq!(to_date(-1).unwrap(), -1);
            assert_eq!(to_date(USECS_PER_DAY).unwrap(), 1);
            assert_eq!((to_date(i64::MIN).unwrap(), to_date(i64::MAX).unwrap()), (i32::MIN, i32::MAX));
            let q = 900_000_000;
            assert_eq!(date_bin(-1, q, 0).unwrap(), -q);
            assert_eq!(date_bin(q + 1, q, 7).unwrap(), 7);
            assert_eq!(date_bin(i64::MAX, q, i64::MIN).unwrap(), i64::MAX);
            assert_eq!(cause(date_bin(5, q, i64::MIN)), "origin-infinite");
            assert_eq!(cause(date_bin(5, 0, 0)), "stride-not-positive");
            assert_eq!(cause(date_bin(END_TIMESTAMP - 1, q, MIN_TIMESTAMP)), "interval-out-of-range");
            assert_eq!(cause(date_bin(MIN_TIMESTAMP + 1, 1_000_000_000_000_000, 0)), "timestamp-out-of-range");
        }

        #[test]
        fn width_bucket_is_postgres() {
            assert_eq!(width_bucket(5.35, 0.024, 10.06, 5).unwrap(), 3);
            assert_eq!(width_bucket(5.35, 10.06, 0.024, 5).unwrap(), 3);
            assert_eq!(width_bucket(f64::INFINITY, 0.0, 1.0, 5).unwrap(), 6);
            assert_eq!(width_bucket(f64::NEG_INFINITY, 0.0, 1.0, 5).unwrap(), 0);
            assert_eq!(width_bucket(1.0, 0.0, 1.0, 5).unwrap(), 6);
            assert_eq!(width_bucket(0.0, -1e308, 1e308, 10).unwrap(), 6);
            assert_eq!(cause(width_bucket(f64::NAN, 1.0, 1.0, 0)), "count-not-positive"); // checked first
            assert_eq!(cause(width_bucket(f64::NAN, 0.0, 1.0, 5)), "nan-operand");
            assert_eq!(cause(width_bucket(0.5, 1.0, 1.0, 5)), "bounds-equal");
            assert_eq!(cause(width_bucket(0.5, 0.0, f64::INFINITY, 5)), "bounds-infinite");
            assert_eq!(cause(width_bucket(2.0, 0.0, 1.0, i32::MAX)), "integer-out-of-range");
        }

        #[test]
        fn histograms_and_integer_division() {
            assert_eq!(floor_div(-7.5, Some(1.0), 5.0, true).unwrap(), -9.0);
            assert_eq!(floor_div(-7.5, Some(1.0), 5.0, false).unwrap(), -2.0);
            assert_eq!(floor_div(7.5, None, 5.0, false).unwrap(), 1.0);
            assert!(floor_div(f64::NAN, Some(1.0), 0.0, true).unwrap().is_nan());
            assert_eq!(cause(floor_div(1.0, None, 0.0, false)), "division-by-zero");
            assert_eq!(cause(floor_div(1e308, None, 0.1, false)), "float-overflow");
            assert_eq!(cause(floor_div(1e-320, None, 1e10, false)), "float-underflow");
            assert_eq!(cause(floor_div(-1e308, Some(1e308), 1.0, false)), "float-overflow");
            assert_eq!(int_div(-7, None, 2, IntWidth::I4).unwrap(), -3);
            assert_eq!(int_div(7, Some(-3), -4, IntWidth::I8).unwrap(), -2);
            assert_eq!(cause(int_div(i32::MIN as i64, None, -1, IntWidth::I4)), "integer-out-of-range");
            assert_eq!(cause(int_div(-32768, Some(1), 1, IntWidth::I2)), "integer-out-of-range");
            assert_eq!(cause(int_div(i64::MIN, None, -1, IntWidth::I8)), "integer-out-of-range");
            assert_eq!(cause(int_div(5, None, 0, IntWidth::I8)), "division-by-zero");
        }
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
    /// `Min` and `Max`'s; a float sum's (`Sum`, `Avg` and their `DISTINCT`) carries both too, in
    /// Postgres's order (-Infinity < finite < Infinity < NaN), for a host's overflow rules.
    pub min: Option<Value<'static>>,
    pub max: Option<Value<'static>>,
    /// None when there were no non-NULL inputs.
    pub sum: Option<Sum>,
    /// How many distinct non-NULL inputs (the `DISTINCT` aggregates).
    pub distinct: Option<u64>,
    /// Σx and Σx² (`Moments`): Σx at the sum's scale (the column's; for `NumericAny` the largest
    /// display scale among the finite inputs, from 0), Σx² at twice it; both carry the NaN and
    /// infinity counts. None without non-NULL inputs.
    pub moments: Option<(Sum, Sum)>,
    /// `Moments`: the finite inputs at Σx's scale, the largest display scale among them
    /// (Postgres's `maxScaleCount`; every finite input, for a fixed-scale column).
    pub max_scale_count: u64,
    /// Whether some input was TRUE, and whether some was FALSE (`BoolAnd`, `BoolOr`).
    pub bools: Option<(bool, bool)>,
    /// `Facet`'s buckets.
    pub buckets: Vec<(Value<'static>, u64)>,
    /// `Percentile`'s values, one per fraction (`Float` for `cont`).
    pub percentiles: Vec<Value<'static>>,
    /// `Collect`'s values, in order.
    pub values: Vec<Value<'static>>,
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
        let key = |g: &Group| tuple_bytes(&g.key);
        for o in &other.groups {
            let k = key(o);
            let g = self.groups.iter_mut().find(|g| key(g) == k).ok_or_else(|| bad_input("subtracting a group these aggregates don't have"))?;
            g.rows = g.rows.checked_sub(o.rows).ok_or_else(|| bad_input("subtracting more rows than a group has"))?;
            if g.states.len() != o.states.len() {
                return Err(bad_input("subtracting other aggregates"));
            }
            for (s, x) in g.states.iter_mut().zip(&o.states) {
                let whole = |t: &AggState| t.min.is_some() || t.max.is_some() || matches!(t.sum, Some(Sum::Float(_))) || t.distinct.is_some() || t.moments.is_some() || t.bools.is_some() || !t.percentiles.is_empty() || !t.values.is_empty();
                if whole(s) || whole(x) {
                    return Err(bad_input("min, max, float sums, distinct values, moments and bools don't subtract: compute them again"));
                }
                for (v, n) in &x.buckets {
                    let c = canon(v);
                    let b = s.buckets.iter_mut().find(|b| canon(&b.0) == c).ok_or_else(|| bad_input("subtracting a bucket this facet doesn't have"))?;
                    b.1 = b.1.checked_sub(*n).ok_or_else(|| bad_input("subtracting more rows than a bucket has"))?;
                }
                s.buckets.retain(|b| b.1 > 0);
                // count descending, key ascending again, so the host's `top` cuts the right ones
                s.buckets.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| cmp_tuple(std::slice::from_ref(&x.0), std::slice::from_ref(&y.0))));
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
    /// |a| + |b| into a new vector (`add_signed`'s reference in tests).
    #[cfg(test)]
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

    /// a - b, given |a| >= |b| (as `mag_add`).
    #[cfg(test)]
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
        self.add_signed(o.neg, &o.mag);
    }

    /// Adds `v` (no limbs made for it).
    fn add_i128(&mut self, v: i128) {
        let m = v.unsigned_abs();
        let limbs = [m as u32, (m >> 32) as u32, (m >> 64) as u32, (m >> 96) as u32];
        let n = 4 - limbs.iter().rev().take_while(|&&l| l == 0).count();
        self.add_signed(v < 0, &limbs[..n]);
    }

    /// Adds ±`b` (limbs as `mag`'s) in place: `mag_add` and `mag_sub` without a new vector.
    fn add_signed(&mut self, neg: bool, b: &[u32]) {
        let a = &mut self.mag;
        if self.neg == neg {
            if a.len() < b.len() {
                a.resize(b.len(), 0);
            }
            let mut carry = 0u64;
            for (i, x) in a.iter_mut().enumerate() {
                if i >= b.len() && carry == 0 {
                    break;
                }
                let s = *x as u64 + *b.get(i).unwrap_or(&0) as u64 + carry;
                (*x, carry) = (s as u32, s >> 32);
            }
            if carry > 0 {
                a.push(carry as u32);
            }
        } else {
            // the smaller magnitude from the larger, which gives the sign
            let flip = Big::mag_cmp(a, b) == Ordering::Less;
            if flip {
                a.resize(b.len(), 0);
                self.neg = neg;
            }
            let mut borrow = 0i64;
            for (i, x) in a.iter_mut().enumerate() {
                let y = *b.get(i).unwrap_or(&0) as i64;
                if i >= b.len() && borrow == 0 {
                    break;
                }
                let d = if flip { y - *x as i64 } else { *x as i64 - y } - borrow;
                borrow = (d < 0) as i64;
                *x = (d + (borrow << 32)) as u32;
            }
            while a.last() == Some(&0) {
                a.pop();
            }
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    fn of_i128(v: i128) -> Big {
        let m = v.unsigned_abs();
        Big { neg: v < 0, mag: Big::trim((0..4).map(|k| (m >> (32 * k)) as u32).collect()) }
    }

    fn mul(&self, o: &Big) -> Big {
        let mut out = vec![0u32; self.mag.len() + o.mag.len()];
        for (i, &a) in self.mag.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in o.mag.iter().enumerate() {
                let t = out[i + j] as u64 + a as u64 * b as u64 + carry;
                out[i + j] = t as u32;
                carry = t >> 32;
            }
            let mut k = i + o.mag.len();
            while carry > 0 {
                let t = out[k] as u64 + carry;
                out[k] = t as u32;
                carry = t >> 32;
                k += 1;
            }
        }
        let mag = Big::trim(out);
        Big { neg: self.neg != o.neg && !mag.is_empty(), mag }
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
    frange: Option<(f64, f64)>, // the least and greatest finite float folded in
    ext: Option<Box<Ext>>, // what the aggregates beyond count, sum, min and max keep
    corrupt: bool, // a value the sum can't take at the column's scale (only from unverified bytes)
}

/// Wide numerics' share of a sum: base-10⁹ limbs at the column's scale, little-endian; once
/// normalized every limb but the top one is in [0, 10⁹), the top one in (−10⁹, 10⁹) with the
/// sum's sign. A value adds at most ±(10⁹ − 1) to each limb, so the limbs carry only when the sum
/// is read or rescaled, or every 9 × 10⁹ adds (9 × 10⁹ × 10⁹ < i64::MAX): linear in each value's
/// digits whatever the signs. A running-scale sum (`NumericAny`) keeps every value here, at its
/// running scale (and a running-scale `Moments` its Σx², in `Ext::run_square`, at twice it).
#[derive(Clone, Debug, Default)]
struct WideSum {
    limbs: Vec<i64>,
    adds: u64,
    scale: i16,  // a running-scale sum's: the largest display scale so far (from 0)
    at_max: u64, // ... and how many finite inputs had it (Postgres's maxScaleCount)
}

/// Postgres's largest display scale (`NUMERIC_DSCALE_MAX`): an unconstrained numeric's is in
/// 0..=16383.
const MAX_DSCALE: i16 = 16_383;

/// `m`'s decimal digits, ASCII, in `buf` (std's formatting: a u128 past u64 is split by 10^19,
/// not divided digit by digit).
fn ascii(m: u128, buf: &mut [u8; 39]) -> &[u8] {
    use std::io::Write;
    let n = {
        let mut w = &mut buf[..];
        write!(w, "{m}").expect("39 digits hold a u128");
        39 - w.len()
    };
    &buf[..n]
}

/// The scale `Acc` is handed for a `NumericAny` column's sums: none fixed, the running one.
pub(crate) const RUNNING: i16 = i16::MIN;

/// The scale an aggregate over a column of `kind` sums at: its own, or `RUNNING`.
pub(crate) fn sum_scale(kind: &crate::ColumnKind) -> i16 {
    match kind {
        crate::ColumnKind::NumericAny => RUNNING,
        k => crate::column::scale_of(k),
    }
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

    /// Carries: every limb but the top one into [0, 10⁹); the top one keeps the sign, and only
    /// what lies past ±10⁹ carries out of it (so a negative sum doesn't grow a limb each time).
    fn normalize(&mut self) {
        const B: i64 = 1_000_000_000;
        let (mut carry, mut i) = (0i64, 0);
        while i < self.limbs.len() || carry != 0 {
            if i == self.limbs.len() {
                self.limbs.push(0);
            }
            let v = self.limbs[i] + carry;
            let top = i + 1 == self.limbs.len() && v.abs() < B;
            (self.limbs[i], carry) = if top { (v, 0) } else { (v.rem_euclid(B), v.div_euclid(B)) };
            i += 1;
        }
        self.adds = 0;
    }

    /// Times 10^`d`: whole limbs shifted in, the rest a multiply (normalized limbs are below 10⁹
    /// in magnitude: times 10⁸ fits an i64), normalized again.
    fn shift(&mut self, d: usize) {
        if self.limbs.is_empty() {
            return;
        }
        self.normalize();
        self.limbs.splice(0..0, std::iter::repeat_n(0, d / 9));
        let m = Self::POW10[d % 9];
        self.limbs.iter_mut().for_each(|l| *l *= m);
        self.normalize();
    }

    /// Adds (ASCII `digits`)² × 10^`zeros`: the square of the value's own digits in base 10⁹
    /// (O(n²) in them, nothing in the sum's width), then added as `add` adds a value.
    fn add_square(&mut self, digits: &[u8], zeros: usize) {
        const B: u128 = 1_000_000_000;
        let a: Vec<u128> = digits.rchunks(9).map(|c| c.iter().fold(0, |x, &d| x * 10 + (d - b'0') as u128)).collect();
        let mut p = vec![0u128; 2 * a.len()];
        for (i, x) in a.iter().enumerate() {
            for (j, y) in a.iter().enumerate() {
                p[i + j] += x * y;
            }
        }
        let mut carry = 0;
        for q in &mut p {
            (*q, carry) = ((*q + carry) % B, (*q + carry) / B);
        }
        let mut text = Vec::with_capacity(9 * p.len());
        for &q in p.iter().rev() {
            text.extend((0..9).rev().map(|k| b'0' + (q / 10u128.pow(k) % 10) as u8));
        }
        let first = text.iter().position(|&c| c != b'0').unwrap_or(text.len());
        if first < text.len() {
            self.add(false, &text[first..], zeros);
        }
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

/// The states of the aggregates beyond count, sum, min and max.
#[derive(Clone, Debug, Default)]
pub(crate) struct Ext {
    seen: std::collections::HashSet<Vec<u8>>,                            // DISTINCT: canonical bytes
    square: Big,                                                         // Moments: Σx² (at a fixed scale)
    run_square: WideSum,                                                 // ... at a running scale: its limbs
    bools: (bool, bool),                                                 // any TRUE, any FALSE
    buckets: std::collections::HashMap<Vec<u8>, (u64, Value<'static>, u64)>, // Facet: lowest id, its value, rows
    vals: Vec<Value<'static>>,                                           // Percentile: the inputs (`cont`: the first whose cast failed)
    floats: Vec<f64>,                                                    // percentile_cont: the inputs cast to float8
    code_counts: std::collections::HashMap<(u32, u64), u64>,             // Facet over dictionary codes: (part, code) → rows
    code_seen: std::collections::HashSet<(u32, u64)>,                    // count(DISTINCT) over dictionary codes
    row_codes: Vec<u64>,                                                 // a row's distinct codes (reused)
    items: Vec<(crate::SortTuple, Value<'static>)>,                      // Collect: order tuple, value
}

impl Acc {
    /// Adds `v` (row `id`): counted, compared for min and max, and with `sum` (the column's
    /// scale or `RUNNING`, for the aggregates that sum) folded into the sum; returns how the heap
    /// bytes the state keeps changed (a new min or max replacing the old, a sum's cold share).
    /// The reference's; the engine keeps only what each aggregate outputs (`keep`, `sum_in`).
    #[cfg(any(test, feature = "oracle"))]
    pub(crate) fn add(&mut self, id: u64, v: &Value<'static>, sum: Option<i16>) -> isize {
        if *v == Value::Null {
            return 0;
        }
        self.count += 1;
        let kept = self.extreme(id, v, Ordering::Less) + self.extreme(id, v, Ordering::Greater);
        kept + sum.map_or(0, |scale| self.fold(v, scale))
    }

    /// `add` for `min` (`want` Less) or `max` (Greater): `v` counted and kept only as that one.
    pub(crate) fn keep(&mut self, id: u64, v: &Value<'static>, want: Ordering) -> isize {
        if *v == Value::Null {
            return 0;
        }
        self.count += 1;
        self.extreme(id, v, want)
    }

    /// `add` for the aggregates that sum: `v` counted and folded into the sum, no min or max kept.
    pub(crate) fn sum_in(&mut self, v: &Value<'static>, scale: i16) -> isize {
        if *v == Value::Null {
            return 0;
        }
        self.count += 1;
        self.fold(v, scale)
    }

    /// Non-NULL `v` (row `id`) as the min (`want` Less) or the max (Greater) if it is one: the
    /// lowest id's value among equals, whatever order rows come in. Returns how the heap bytes
    /// the state keeps changed.
    fn extreme(&mut self, id: u64, v: &Value<'static>, want: Ordering) -> isize {
        let cur = if want == Ordering::Less { &mut self.min } else { &mut self.max };
        let better = cur.as_ref().is_none_or(|(at, c)| match pg_cmp(v, c) {
            Some(o) if o == want => true,
            Some(Ordering::Equal) => id < *at,
            _ => false,
        });
        if !better {
            return 0;
        }
        let kept = heap(v) as isize - cur.as_ref().map_or(0, |m| heap(&m.1)) as isize;
        *cur = Some((id, v.clone()));
        kept
    }

    /// A float sum's least and greatest input in Postgres's order (-Infinity < finite <
    /// Infinity < NaN), for a host's overflow checks (`float8pl`, `float8_accum`); none for other
    /// sums.
    fn float_range(&self) -> (Option<Value<'static>>, Option<Value<'static>>) {
        if !self.float || self.count == 0 {
            return (None, None);
        }
        let (lo, hi) = self.frange.unzip();
        let min = if self.ninf > 0 { f64::NEG_INFINITY } else { lo.unwrap_or(if self.pinf > 0 { f64::INFINITY } else { f64::NAN }) };
        let max = if self.nan > 0 { f64::NAN } else if self.pinf > 0 { f64::INFINITY } else { hi.unwrap_or(f64::NEG_INFINITY) };
        (Some(Value::Float(min)), Some(Value::Float(max)))
    }

    /// Non-NULL `v` folded into the sum at `scale` (the column's, or `RUNNING`); returns the heap
    /// bytes the sum grew by.
    fn fold(&mut self, v: &Value<'static>, scale: i16) -> isize {
        let mut kept = 0;
        match *v {
            Value::Int(i) => self.big.add_i128(i as i128),
            Value::Numeric(Decimal::Finite { digits, scale: s }) => {
                // values fit their column's scale (`fits`, `verify`); one that doesn't is an error
                if s <= scale {
                    // at the sum's scale: in an i128 when it fits (no limbs made), else limb by limb
                    match 10i128.checked_pow((scale as i32 - s as i32) as u32).and_then(|p| digits.checked_mul(p)) {
                        Some(x) => self.big.add_i128(x),
                        None => {
                            let mut b = Big::of_i128(digits);
                            for _ in s..scale {
                                b.mul_small(10);
                            }
                            self.big.add(&b);
                        }
                    }
                } else {
                    kept += self.add_running(digits, s, scale);
                }
            }
            Value::WideNumeric(ref w) => kept += self.add_wide(w, scale),
            Value::Numeric(Decimal::NaN) => self.nan += 1,
            Value::Numeric(Decimal::PosInf) => self.pinf += 1,
            Value::Numeric(Decimal::NegInf) => self.ninf += 1,
            Value::Float(x) => {
                self.float = true;
                if x.is_finite() {
                    let x = x + 0.0; // -0.0 as 0.0: which of equal values a DISTINCT keeps is arbitrary
                    self.frange = Some(self.frange.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
                }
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

    fn ext(&mut self) -> (&mut Ext, isize) {
        let new = self.ext.is_none();
        (self.ext.get_or_insert_with(Default::default), if new { std::mem::size_of::<Ext>() as isize } else { 0 })
    }

    /// `v` exactly, at `scale`, as a big integer: an int, or a finite numeric's digits rescaled.
    fn exact(v: &Value, scale: i16) -> Option<Big> {
        match *v {
            Value::Int(i) => Some(Big::of_i128(i as i128)),
            Value::Numeric(Decimal::Finite { digits, scale: s }) if s <= scale => {
                let mut b = Big::of_i128(digits);
                for _ in s..scale {
                    b.mul_small(10);
                }
                Some(b)
            }
            Value::WideNumeric(ref w) => Acc::wide_exact(w, scale),
            _ => None,
        }
    }

    /// A wide numeric at `scale` as a big integer; None if a digit lies below it (which `add`
    /// marks corrupt).
    #[cold]
    #[inline(never)]
    fn wide_exact(w: &[u8], scale: i16) -> Option<Big> {
        let (neg, digits, exp, _) = crate::value::wide_parts(w)?;
        let zeros = usize::try_from(exp as i64 - digits.len() as i64 + scale as i64).ok()?;
        let mut d = WideSum::default();
        d.add(neg, &digits, zeros);
        Some(d.big())
    }

    /// A running-scale `Moments`' share of Σx²: `v`'s square, from its own digits, into decimal
    /// limbs at twice the running scale (which `add` raised to `v`'s); returns the heap it grew by.
    #[cold]
    #[inline(never)]
    fn add_running_square(&mut self, v: &Value) -> isize {
        let made = self.ext().1;
        let before = self.cold_bytes();
        let Some(s) = self.wide.as_ref().filter(|_| !self.corrupt).map(|w| w.scale as i64) else { return made };
        let sq = &mut self.ext.as_mut().expect("made above").run_square;
        // every value here is at most at the running scale (a value past it is corrupt)
        match *v {
            Value::Numeric(Decimal::Finite { digits, scale: d }) if digits != 0 => sq.add_square(ascii(digits.unsigned_abs(), &mut [0; 39]), 2 * (s - d as i64) as usize),
            Value::WideNumeric(ref b) => {
                if let Some((_, digits, exp, _)) = crate::value::wide_parts(b) {
                    sq.add_square(&digits, 2 * (exp as i64 - digits.len() as i64 + s) as usize);
                }
            }
            _ => {}
        }
        made + self.cold_bytes() as isize - before as isize
    }

    /// `Facet(c)` or `CountDistinct(c)` over a dictionary-coded column: the row's codes in part
    /// `part`, counted by code (settled into values by `settle`). None when `codes` says the column
    /// isn't dictionary-coded there (the value path then).
    pub(crate) fn take_codes(&mut self, a: &Agg, part: u32, codes: &mut dyn FnMut(&mut dyn FnMut(Option<u64>)) -> Option<bool>) -> Option<isize> {
        let (e, mut kept) = self.ext();
        let mut row = std::mem::take(&mut e.row_codes);
        row.clear();
        let present = codes(&mut |k| {
            if let Some(k) = k {
                row.push(k);
            }
        });
        let Some(present) = present else {
            self.ext.as_mut().expect("made above").row_codes = row;
            return None;
        };
        let e = self.ext.as_mut().expect("made above");
        match a {
            Agg::Facet(_) => {
                if present {
                    self.count += 1;
                    row.sort_unstable();
                    row.dedup(); // an array row counts once per distinct element
                    for &k in &row {
                        let n = e.code_counts.entry((part, k)).or_insert_with(|| {
                            kept += 48;
                            0
                        });
                        *n += 1;
                    }
                } else {
                    let c = canon(&Value::Null);
                    let b = e.buckets.entry(c).or_insert_with(|| {
                        kept += 64;
                        (u64::MAX, Value::Null, 0)
                    });
                    b.2 += 1;
                }
            }
            _ => {
                // count(DISTINCT): a scalar column's code, NULLs skipped
                for &k in &row {
                    if e.code_seen.insert((part, k)) {
                        kept += 48;
                    }
                }
            }
        }
        e.row_codes = row;
        Some(kept)
    }

    /// Codes counted by `take_codes` as values: each (part, code) decoded once and merged by its
    /// canonical bytes into the value path's state.
    fn settle(&mut self, a: &Agg, col: u16, decode: &dyn Fn(u32, u16, u64) -> Value<'static>) {
        let Some(e) = self.ext.as_mut() else { return };
        for ((part, k), n) in std::mem::take(&mut e.code_counts) {
            let v = decode(part, col, k);
            let b = e.buckets.entry(canon(&v)).or_insert_with(|| (u64::MAX, v, 0));
            b.2 += n;
        }
        let mut new = 0;
        for (part, k) in std::mem::take(&mut e.code_seen) {
            if e.seen.insert(canon(&decode(part, col, k))) {
                new += 1;
            }
        }
        if matches!(a, Agg::CountDistinct(_)) {
            self.count += new;
        }
    }

    /// Adds row `id`'s input `v` to aggregate `a` (its FILTERs already passed); returns the heap
    /// bytes the state now keeps for it.
    pub(crate) fn take(&mut self, a: &Agg, id: u64, v: &Value<'static>, scale: i16, sort: &dyn Fn(&crate::SortKey) -> crate::SortValue) -> isize {
        match a {
            Agg::Count(None) => {
                self.count += 1;
                0
            }
            Agg::Count(Some(_)) => {
                self.count += (*v != Value::Null) as u64;
                0
            }
            Agg::Min(_) => self.keep(id, v, Ordering::Less),
            Agg::Max(_) => self.keep(id, v, Ordering::Greater),
            Agg::Sum(_) | Agg::Avg(_) => self.sum_in(v, scale),
            Agg::Filtered(inner, _) => self.take(inner, id, v, scale, sort),
            Agg::Collect { order, limit, .. } => {
                self.count += (*v != Value::Null) as u64;
                let (e, mut kept) = self.ext();
                let t = crate::SortTuple { keys: order.iter().map(sort).collect(), id };
                let bytes = |t: &crate::SortTuple, v: &Value| (64 + heap(v) + t.keys.iter().map(|k| match k { crate::SortValue::Value(x) => 32 + heap(x), _ => 8 }).sum::<usize>()) as isize;
                kept += bytes(&t, v);
                e.items.push((t, v.clone()));
                if let Some(n) = *limit {
                    // at most twice the limit held; what is cut is given back
                    if e.items.len() >= n.max(1).saturating_mul(2) {
                        e.items.sort_by(|a, b| crate::cmp_tuples(order, &a.0, &b.0));
                        kept -= e.items[n.min(e.items.len())..].iter().map(|(t, v)| bytes(t, v)).sum::<isize>();
                        e.items.truncate(n);
                    }
                }
                kept
            }
            _ if *v == Value::Null && !matches!(a, Agg::Facet(_)) => 0,
            Agg::Percentile { cont, .. } => {
                self.count += 1;
                let (e, kept) = self.ext();
                // percentile_cont casts as it reads, as Postgres's transition does: a double is
                // kept, or the first value whose cast fails (raised again by `state`) and nothing
                // after it
                let x = match *cont {
                    true if !e.vals.is_empty() => return kept,
                    true => to_float(v).ok(),
                    false => None,
                };
                match x {
                    Some(x) => {
                        e.floats.push(x);
                        kept + std::mem::size_of::<f64>() as isize
                    }
                    None => {
                        e.vals.push(v.clone());
                        kept + (std::mem::size_of::<Value>() + heap(v)) as isize
                    }
                }
            }
            Agg::CountDistinct(_) | Agg::SumDistinct(_) | Agg::AvgDistinct(_) => {
                let c = canon(v);
                let (e, mut kept) = self.ext();
                if e.seen.contains(&c) {
                    return kept;
                }
                kept += c.len() as isize + 48;
                e.seen.insert(c);
                kept + match a {
                    Agg::CountDistinct(_) => {
                        self.count += 1;
                        0
                    }
                    _ => self.sum_in(v, scale),
                }
            }
            Agg::BoolAnd(_) | Agg::BoolOr(_) => {
                self.count += 1;
                let b = *v == Value::Bool(true);
                let (e, kept) = self.ext();
                e.bools.0 |= b;
                e.bools.1 |= !b;
                kept
            }
            Agg::Moments(_) => {
                let kept = self.sum_in(v, scale);
                if scale == RUNNING {
                    return kept + self.add_running_square(v);
                }
                let x = Acc::exact(v, scale);
                let (e, mut more) = self.ext();
                if let Some(x) = x {
                    let mut sq = std::mem::take(&mut e.square);
                    let had = sq.mag.capacity(); // its limbs grow in place: what they hold
                    sq.add(&x.mul(&x));
                    more += 4 * (sq.mag.capacity() as isize - had as isize);
                    e.square = sq;
                }
                kept + more
            }
            Agg::Facet(_) => {
                let (e, mut kept) = self.ext();
                let mut bucket = |x: &Value<'static>| {
                    let c = canon(x);
                    let grew = (c.len() + heap(x) + 64) as isize;
                    let b = e.buckets.entry(c).or_insert_with(|| {
                        kept += grew;
                        (id, x.clone(), 0)
                    });
                    b.2 += 1;
                    if id < b.0 {
                        (b.0, b.1) = (id, x.clone());
                    }
                };
                match v {
                    Value::Null => bucket(&Value::Null),
                    Value::Multi(els) => {
                        let mut row = std::collections::HashSet::new();
                        for x in els.iter().filter(|x| **x != Value::Null) {
                            if row.insert(canon(x)) {
                                bucket(x);
                            }
                        }
                    }
                    x => bucket(x),
                }
                if *v != Value::Null {
                    self.count += 1;
                }
                kept
            }
        }
    }

    /// A wide numeric's share of the sum, out of line so narrow sums keep `add` small; returns
    /// the heap it grew by.
    #[cold]
    #[inline(never)]
    fn add_wide(&mut self, w: &[u8], scale: i16) -> isize {
        let before = self.cold_bytes();
        match crate::value::wide_parts(w) {
            // a running-scale sum's values have Postgres's display scales (`of_kind`)
            Some((neg, digits, exp, dscale)) if scale != RUNNING || (0..=MAX_DSCALE).contains(&dscale) => {
                let scale = match scale {
                    RUNNING => self.raise(dscale),
                    s => s,
                };
                match usize::try_from(exp as i64 - digits.len() as i64 + scale as i64) {
                    Ok(zeros) => self.wide.get_or_insert_default().add(neg, &digits, zeros),
                    Err(_) => self.corrupt = true,
                }
            }
            _ => self.corrupt = true,
        }
        self.cold_bytes() as isize - before as isize
    }

    /// A narrow numeric past the sum's scale: in a running-scale sum (`RUNNING`) its digits go to
    /// the decimal limbs at the running scale, raised to the value's display scale first; in any
    /// other, or at a display scale no unconstrained numeric has, a value its column can't hold.
    /// Returns the heap it grew by.
    #[cold]
    #[inline(never)]
    fn add_running(&mut self, digits: i128, s: i16, scale: i16) -> isize {
        if scale != RUNNING || !(0..=MAX_DSCALE).contains(&s) {
            self.corrupt = true;
            return 0;
        }
        let before = self.cold_bytes();
        let at = self.raise(s);
        if digits != 0 {
            self.wide.as_mut().expect("raised").add(digits < 0, ascii(digits.unsigned_abs(), &mut [0; 39]), (at - s) as usize);
        }
        self.cold_bytes() as isize - before as isize
    }

    /// A running-scale sum meets a finite value of display scale `d`: when `d` is the largest yet,
    /// the sum is raised to it first (its limbs times 10^Δ, a running-scale Σx²'s times 10^2Δ);
    /// the inputs at the largest scale are counted. Returns the running scale.
    fn raise(&mut self, d: i16) -> i16 {
        let w = self.wide.get_or_insert_default();
        if d == w.scale {
            w.at_max += 1;
        } else if d > w.scale {
            let delta = (d - w.scale) as usize;
            w.shift(delta);
            if let Some(e) = self.ext.as_mut() {
                e.run_square.shift(2 * delta);
            }
            (w.scale, w.at_max) = (d, 1);
        }
        w.scale
    }

    /// The heap a sum's cold share holds beyond `Acc`: the box, the limbs, Σx² (binary, or a
    /// running scale's limbs).
    fn cold_bytes(&self) -> usize {
        let w = self.wide.as_ref().map_or(0, |w| std::mem::size_of::<WideSum>() + 8 * w.limbs.capacity());
        w + self.ext.as_ref().map_or(0, |e| 4 * e.square.mag.capacity() + 8 * e.run_square.limbs.capacity())
    }

    /// A sum's scale and whether it is the column's (`BigSum::fixed_scale`): `scale`, or for a
    /// running-scale sum the largest display scale among its finite inputs (0 without one).
    fn sum_scale(&self, scale: i16) -> (i16, bool) {
        match scale {
            RUNNING => (self.wide.as_ref().map_or(0, |w| w.scale), false),
            s => (s, true),
        }
    }

    /// Whether a value the sum can't take came in: past its column's scale, wide bytes that
    /// don't parse; for a running-scale sum (which keeps everything in its decimal limbs),
    /// anything in the binary share (a value at a scale no `NumericAny` value has).
    pub(crate) fn is_corrupt(&self, scale: i16) -> bool {
        self.corrupt || (scale == RUNNING && !self.big.mag.is_empty())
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
        let (scale, fixed_scale) = self.sum_scale(scale);
        Some(Sum::Exact(BigSum { negative: big.neg, magnitude: big.big_endian(), scale, nan: self.nan, pos_inf: self.pinf, neg_inf: self.ninf, fixed_scale }))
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
        reference_by(rows, s, aggs, &keys, &Default::default()).expect("column keys compute")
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
    /// keep the lowest id's value among equals, as does a group's key and a facet bucket's.
    pub(crate) fn reference_by(rows: &[&Row], s: &Schema, aggs: &[Agg], keys: &[GroupKey], scores: &std::collections::HashMap<u64, f64>) -> io::Result<AggOutput> {
        let all: Vec<Row> = rows.iter().map(|r| (*r).clone()).collect();
        let scale = |c: u16| s.columns.get(c as usize).map_or(0, |c| sum_scale(&c.kind));
        // each aggregate's FILTERs: the ids each holds TRUE (the oracle's search over every row)
        let passes: Vec<Vec<std::collections::HashSet<u64>>> = aggs.iter().map(|a| filters(a).into_iter().map(|p| crate::oracle::search(&all, s, p, &[]).into_iter().map(|x| x.0).collect()).collect()).collect();
        let mut groups: Vec<(Vec<Value<'static>>, Vec<&Row>)> = Vec::new();
        if keys.is_empty() {
            groups.push((vec![], vec![]));
        }
        for &r in rows {
            let value = |c: u16| r.values.get(c as usize).cloned().unwrap_or(Value::Null);
            let key = keys.iter().map(|k| key_value(k, &value)).collect::<io::Result<Vec<_>>>()?;
            match groups.iter_mut().find(|g| g.0.len() == key.len() && g.0.iter().zip(&key).all(|(a, b)| same(a, b))) {
                Some(g) => g.1.push(r),
                None => groups.push((key, vec![r])),
            }
        }
        groups.sort_by(|a, b| cmp_tuple(&a.0, &b.0));
        let groups = groups
            .into_iter()
            .map(|(key, members)| {
                let states = aggs
                    .iter()
                    .zip(&passes)
                    .map(|(a, pass)| -> io::Result<AggState> {
                        let base = { let mut b = a; while let Agg::Filtered(x, _) = b { b = x; } b };
                        let col = input(base);
                        let sc = col.map_or(0, scale);
                        let rs: Vec<&Row> = members.iter().copied().filter(|r| pass.iter().all(|ids| ids.contains(&r.id))).collect();
                        let vals: Vec<(u64, Value<'static>)> = rs.iter().map(|r| (r.id, col.and_then(|c| r.values.get(c as usize).cloned()).unwrap_or(Value::Null))).collect();
                        let nonnull: Vec<&(u64, Value<'static>)> = vals.iter().filter(|v| v.1 != Value::Null).collect();
                        let acc_of = |vs: &[&(u64, Value<'static>)]| {
                            let mut acc = Acc::default();
                            let summing = matches!(base, Agg::Sum(_) | Agg::Avg(_) | Agg::SumDistinct(_) | Agg::AvgDistinct(_) | Agg::Moments(_));
                            vs.iter().for_each(|(id, v)| { acc.add(*id, v, summing.then_some(sc)); });
                            match acc.is_corrupt(sc) {
                                true => Err(crate::refused(io::ErrorKind::InvalidData, "index-corrupt", "a numeric value doesn't fit its column's scale", None)),
                                false => Ok(acc),
                            }
                        };
                        Ok(match base {
                            Agg::Count(None) => AggState { count: rs.len() as u64, ..Default::default() },
                            Agg::Count(_) | Agg::Sum(_) | Agg::Avg(_) | Agg::Min(_) | Agg::Max(_) => state(base, acc_of(&nonnull)?, sc)?,
                            Agg::Percentile { fractions, cont, .. } => AggState { count: nonnull.len() as u64, percentiles: percentiles(nonnull.iter().map(|v| v.1.clone()).collect(), fractions, *cont)?, ..Default::default() },
                            Agg::Collect { order, limit, .. } => {
                                // order by the oracle's scores (f64) and values, then id
                                let mut items: Vec<(&Row, Value<'static>)> = rs.iter().map(|r| (*r, col.and_then(|c| r.values.get(c as usize).cloned()).unwrap_or(Value::Null))).collect();
                                items.sort_by(|x, y| {
                                    order.iter().map(|k| match *k {
                                        crate::SortKey::Score => scores.get(&y.0.id).unwrap_or(&0.0).total_cmp(scores.get(&x.0.id).unwrap_or(&0.0)),
                                        crate::SortKey::Column { col, desc, nulls_first } => crate::cmp_values(x.0.values.get(col as usize).unwrap_or(&Value::Null), y.0.values.get(col as usize).unwrap_or(&Value::Null), desc, nulls_first),
                                    }).find(|o| o.is_ne()).unwrap_or(x.0.id.cmp(&y.0.id))
                                });
                                items.truncate(limit.unwrap_or(usize::MAX));
                                AggState { count: nonnull.len() as u64, values: items.into_iter().map(|x| x.1).collect(), ..Default::default() }
                            }
                            Agg::CountDistinct(_) | Agg::SumDistinct(_) | Agg::AvgDistinct(_) => {
                                let mut distinct: Vec<&(u64, Value<'static>)> = Vec::new();
                                for v in &nonnull {
                                    if !distinct.iter().any(|d| same(&d.1, &v.1)) {
                                        distinct.push(v);
                                    }
                                }
                                let acc = acc_of(&distinct)?;
                                let (sum, (min, max)) = if matches!(base, Agg::CountDistinct(_)) { (None, (None, None)) } else { (acc.sum(sc), acc.float_range()) };
                                AggState { count: distinct.len() as u64, distinct: Some(distinct.len() as u64), sum, min, max, ..Default::default() }
                            }
                            Agg::BoolAnd(_) | Agg::BoolOr(_) => {
                                let any = |b: bool| nonnull.iter().any(|v| v.1 == Value::Bool(b));
                                AggState { count: nonnull.len() as u64, bools: (!nonnull.is_empty()).then(|| (any(true), any(false))), ..Default::default() }
                            }
                            Agg::Moments(_) => {
                                let acc = acc_of(&nonnull)?;
                                // every square at twice the sum's scale (a running one: the
                                // largest display scale of the finite inputs, from 0)
                                let (at, fixed_scale) = acc.sum_scale(sc);
                                let mut sq = Big::default();
                                for (_, v) in &nonnull {
                                    if let Some(x) = Acc::exact(v, at) {
                                        sq.add(&x.mul(&x));
                                    }
                                }
                                let moments = acc.sum(sc).map(|x| (x, Sum::Exact(BigSum { negative: false, magnitude: sq.big_endian(), scale: at * 2, nan: acc.nan, pos_inf: acc.pinf, neg_inf: acc.ninf, fixed_scale })));
                                // Postgres's maxScaleCount: the finite inputs at the largest display scale
                                let dscale = |v: &Value| match v {
                                    Value::Int(_) => Some(0),
                                    Value::Numeric(Decimal::Finite { scale, .. }) => Some((*scale).max(0)),
                                    Value::WideNumeric(w) => crate::value::wide_parts(w).map(|p| p.3.max(0)),
                                    _ => None,
                                };
                                let finite: Vec<i16> = nonnull.iter().filter_map(|v| dscale(&v.1)).collect();
                                let top = finite.iter().copied().max().unwrap_or(0);
                                let max_scale_count = finite.iter().filter(|&&d| sc != RUNNING || d == top).count() as u64;
                                AggState { count: nonnull.len() as u64, moments, max_scale_count, ..Default::default() }
                            }
                            Agg::Facet(_) => {
                                let mut buckets: Vec<(Value<'static>, u64)> = Vec::new();
                                let mut count = |x: &Value<'static>| match buckets.iter_mut().find(|b| same(&b.0, x)) {
                                    Some(b) => b.1 += 1,
                                    None => buckets.push((x.clone(), 1)),
                                };
                                for (_, v) in &vals {
                                    match v {
                                        Value::Multi(els) => {
                                            let mut row: Vec<&Value> = Vec::new();
                                            for x in els.iter().filter(|x| **x != Value::Null) {
                                                if !row.iter().any(|y| same(y, x)) {
                                                    row.push(x);
                                                    count(x);
                                                }
                                            }
                                        }
                                        v => count(v),
                                    }
                                }
                                buckets.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| cmp_tuple(std::slice::from_ref(&x.0), std::slice::from_ref(&y.0))));
                                AggState { count: nonnull.len() as u64, buckets, ..Default::default() }
                            }
                            Agg::Filtered(..) => unreachable!("unwrapped above"),
                        })
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(Group { key, rows: members.len() as u64, states })
            })
            .collect::<io::Result<_>>()?;
        Ok(AggOutput { groups })
    }

    /// `reference_by` over the unexcluded `rows` that `pred` holds TRUE (the oracle's search).
    pub fn agg_reference_by(rows: &[Row], s: &Schema, pred: &crate::Pred, aggs: &[Agg], keys: &[GroupKey]) -> io::Result<AggOutput> {
        let hits: std::collections::HashMap<u64, f64> = crate::oracle::search(rows, s, pred, &[]).into_iter().collect();
        let mut matched: Vec<&Row> = rows.iter().filter(|r| !r.excluded && hits.contains_key(&r.id)).collect();
        matched.sort_by_key(|r| r.id);
        reference_by(&matched, s, aggs, keys, &hits)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fsum(xs: &[f64]) -> f64 {
                let mut a = Acc::default();
                xs.iter().for_each(|&x| { a.add(0, &Value::Float(x), Some(0)); });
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

/// A finite decimal's group bytes: tag 3, then digits and scale with trailing zeros dropped (zero
/// at scale 0).
fn canon_decimal(digits: i128, scale: i32, b: &mut Vec<u8>) {
    let (mut d, mut s) = (digits, scale);
    match i64::try_from(d) {
        // the common width, divided as an i64
        Ok(mut x) => {
            while x != 0 && x % 10 == 0 {
                (x, s) = (x / 10, s - 1);
            }
            d = x as i128;
        }
        Err(_) => {
            while d != 0 && d % 10 == 0 {
                (d, s) = (d / 10, s - 1);
            }
        }
    }
    if d == 0 {
        s = 0;
    }
    b.push(3);
    b.extend_from_slice(&d.to_le_bytes());
    b.extend_from_slice(&s.to_le_bytes());
}

pub(crate) fn canon_into(v: &Value, b: &mut Vec<u8>) {
    match v {
        Value::Float(f) if f.is_nan() => Value::Float(f64::NAN).encode(b),
        Value::Float(f) if *f == 0.0 => Value::Float(0.0).encode(b),
        Value::Numeric(Decimal::Finite { digits, scale }) => canon_decimal(*digits, *scale as i32, b),
        // A wide value a Decimal holds (trailing zeros dropped) groups with that Decimal; any other
        // takes its order key after two 0xFF bytes, which no tag (a decimal's is 3) starts with.
        Value::WideNumeric(w) => match crate::value::wide_as_decimal(w) {
            Some((d, s)) => canon_decimal(d, s, b),
            None => {
                b.extend([0xFF, 0xFF]);
                b.extend_from_slice(&w[..w.len().saturating_sub(2)]);
            }
        },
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
    tuple_into(key, &mut b);
    b
}

fn tuple_into(key: &[Value], b: &mut Vec<u8>) {
    for v in key {
        let at = b.len();
        b.extend([0; 4]);
        canon_into(v, b);
        let n = (b.len() - at - 4) as u32;
        b[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
}

/// The heap bytes a value holds beyond its own size.
pub(crate) fn heap(v: &Value) -> usize {
    match v {
        Value::Keyword(k) => k.len(),
        Value::WideNumeric(w) => w.len(),
        Value::Range(r) => std::mem::size_of::<crate::RangeValue>() + heap(&r.lower) + heap(&r.upper),
        Value::Multi(els) => els.iter().map(|e| std::mem::size_of::<Value>() + heap(e)).sum(),
        _ => 0,
    }
}

/// The output order of groups: key by key, each in Postgres's order with NULLs last; arrays
/// element by element, then by length (a presentation order: SQL promises none).
#[inline]
pub(crate) fn cmp_tuple(a: &[Value], b: &[Value]) -> Ordering {
    if let ([x], [y]) = (a, b) {
        return cmp_key(x, y); // one key: no tuple walk (a sort of many groups)
    }
    a.iter().zip(b).map(|(x, y)| cmp_key(x, y)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// One key's order in `cmp_tuple`.
#[inline]
fn cmp_key(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x.cmp(y), // as `pg_cmp`, without its call (a sort of many groups)
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Multi(x), Value::Multi(y)) => x.iter().zip(y.iter()).map(|(a, b)| cmp_key(a, b)).find(|o| o.is_ne()).unwrap_or(x.len().cmp(&y.len())),
        (x, y) => pg_cmp(x, y).unwrap_or(Ordering::Equal),
    }
}

/// The numeric scale an aggregate's sums are at: its column's.
fn agg_scale(a: &Agg, scale: &dyn Fn(u16) -> i16) -> i16 {
    input(a).map_or(0, scale)
}

/// The column an aggregate reads (none for `count(*)`).
pub(crate) fn input(a: &Agg) -> Option<u16> {
    match a {
        Agg::Count(c) => *c,
        Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) | Agg::CountDistinct(c) | Agg::SumDistinct(c) | Agg::AvgDistinct(c) | Agg::BoolAnd(c) | Agg::BoolOr(c) | Agg::Moments(c) | Agg::Facet(c) => Some(*c),
        Agg::Filtered(inner, _) => input(inner),
        Agg::Percentile { col, .. } | Agg::Collect { col, .. } => Some(*col),
    }
}

/// Whether aggregate `a` runs in the engine over a column of `spec`.
pub fn agg_fits(a: &Agg, spec: &crate::ColumnSpec) -> bool {
    use crate::ColumnKind as K;
    let scalar = !spec.multi && !matches!(spec.kind, K::Range(_));
    match a {
        Agg::Count(_) => true,
        Agg::Sum(_) | Agg::Avg(_) | Agg::SumDistinct(_) | Agg::AvgDistinct(_) => scalar && matches!(spec.kind, K::Int | K::Float | K::Numeric { .. } | K::NumericAny),
        Agg::Min(_) | Agg::Max(_) | Agg::CountDistinct(_) => scalar,
        Agg::BoolAnd(_) | Agg::BoolOr(_) => scalar && spec.kind == K::Bool,
        Agg::Moments(_) => scalar && matches!(spec.kind, K::Int | K::Numeric { .. } | K::NumericAny),
        Agg::Facet(_) => matches!(spec.kind, K::Keyword | K::Int | K::Bool | K::Date | K::Timestamp | K::TimestampTz | K::Uuid),
        Agg::Filtered(inner, _) => agg_fits(inner, spec),
        Agg::Percentile { cont: true, .. } => scalar && matches!(spec.kind, K::Int | K::Float | K::Numeric { .. } | K::NumericAny),
        Agg::Percentile { cont: false, .. } => !spec.multi,
        Agg::Collect { .. } => true,
    }
}

/// The aggregate under its FILTERs.
pub(crate) fn base_agg(mut a: &Agg) -> &Agg {
    while let Agg::Filtered(inner, _) = a {
        a = inner;
    }
    a
}

/// How deeply FILTERs nest around the aggregate.
pub(crate) fn agg_depth(mut a: &Agg) -> usize {
    let mut d = 0;
    while let Agg::Filtered(inner, _) = a {
        (a, d) = (inner, d + 1);
    }
    d
}

/// How deeply `coalesce` nests around the key.
pub(crate) fn key_depth(mut k: &GroupKey) -> usize {
    let mut d = 0;
    while let GroupKey::Coalesce(inner, _) = k {
        (k, d) = (inner, d + 1);
    }
    d
}

/// Whether a `Collect` orders by score.
pub(crate) fn orders_by_score(a: &Agg) -> bool {
    match a {
        Agg::Collect { order, .. } => order.contains(&crate::SortKey::Score),
        Agg::Filtered(inner, _) => orders_by_score(inner),
        _ => false,
    }
}

/// The columns a `Collect` orders by.
pub(crate) fn order_columns(a: &Agg) -> Vec<u16> {
    match a {
        Agg::Collect { order, .. } => order.iter().filter_map(|k| match k { crate::SortKey::Column { col, .. } => Some(*col), _ => None }).collect(),
        Agg::Filtered(inner, _) => order_columns(inner),
        _ => Vec::new(),
    }
}

/// The FILTER predicates an aggregate sits under, outermost first.
pub(crate) fn filters(a: &Agg) -> Vec<&crate::Pred> {
    match a {
        Agg::Filtered(inner, p) => std::iter::once(p).chain(filters(inner)).collect(),
        _ => Vec::new(),
    }
}

/// The bytes charged per group beyond its key's and states' heap (and its key bytes, charged
/// twice: kept, and the buffer's slack): its entry, its index slot, table slack.
const GROUP_BYTES: usize = 128;

/// One group while `Search::aggregate_by` runs: the lowest id seen, its key, rows, states, and
/// (an indexed group's) where its key bytes are in `Groups::key_bytes`.
struct Entry {
    id: u64,
    key: Vec<Value<'static>>,
    rows: u64,
    accs: Vec<Acc>,
    bytes: std::ops::Range<usize>,
}

/// `Groups::index`'s hasher: its keys are hashes already (of a key's bytes, hashed once a row).
#[derive(Default)]
struct Prehashed(u64);

impl std::hash::Hasher for Prehashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("the index hashes only its u64 keys")
    }
    fn write_u64(&mut self, h: u64) {
        self.0 = h;
    }
}

/// A row's group key as `Groups::add` takes it: its values, or (every key of a kind whose equal
/// values are one value) its canonical bytes and how to make the values for a new group.
pub(crate) enum KeyIn<'k> {
    Values(&'k mut Vec<Value<'static>>),
    Bytes(&'k [u8], &'k dyn Fn() -> Vec<Value<'static>>),
}

/// Groups and their accumulators while `Search::aggregate_by` runs, every byte they keep charged
/// against a budget.
pub(crate) struct Groups {
    aggs: Vec<Agg>,
    scales: Vec<i16>, // per aggregate, its column's numeric scale
    keyed: bool,
    hasher: std::collections::hash_map::RandomState,
    // the groups by their key's hash, so a new group costs one hash of its bytes, as a row of an
    // old one does; a key whose hash an earlier group's key has is in `spill`, by its bytes. (The
    // groups are the maps' values: kept in a Vec, LTO inlined `[Value]`'s drop into `Value`'s,
    // and every `Value` dropped anywhere, a range filter's per row, cost 4 instructions more.)
    index: std::collections::HashMap<u64, Entry, std::hash::BuildHasherDefault<Prehashed>>,
    spill: std::collections::HashMap<Vec<u8>, Entry>,
    key_bytes: Vec<u8>,    // the indexed groups' key bytes, end to end
    single: Option<Entry>, // the one group without keys
    scratch: Vec<u8>,      // a row's key bytes
    group_bytes: usize,    // what a new group takes beyond its key: entry, states, final outputs
    used: usize,
    budget: usize,
}

impl Groups {
    pub(crate) fn new(aggs: Vec<Agg>, scale: &dyn Fn(u16) -> i16, keyed: bool, budget: usize) -> Groups {
        let scales = aggs.iter().map(|a| agg_scale(a, scale)).collect();
        // each percentile's output values, one per fraction, per group
        let outputs: usize = aggs.iter().map(|a| match base_agg(a) { Agg::Percentile { fractions, .. } => fractions.len() * std::mem::size_of::<Value>(), _ => 0 }).sum();
        let group_bytes = GROUP_BYTES.saturating_add(aggs.len().saturating_mul(std::mem::size_of::<Acc>())).saturating_add(outputs);
        Groups { aggs, scales, keyed, hasher: Default::default(), index: Default::default(), spill: Default::default(), key_bytes: Vec::new(), single: None, scratch: Vec::new(), group_bytes, used: 0, budget }
    }

    /// Charges `bytes` kept beside the groups (FILTER masks, scores) to the budget.
    pub(crate) fn charge(&mut self, bytes: usize) -> io::Result<()> {
        self.used = self.used.saturating_add(bytes);
        self.check()
    }

    fn check(&self) -> io::Result<()> {
        if self.used > self.budget {
            return Err(refusal(io::ErrorKind::OutOfMemory, "agg-memory-exceeded", format!("the aggregate's groups and states passed their budget of {} bytes", self.budget), vec![("used", self.used.to_string()), ("budget", self.budget.to_string())]));
        }
        Ok(())
    }

    /// Adds row `id`, whose group key is `key` and whose column values `value` reads; fails
    /// (`agg-memory-exceeded`) once the states pass the budget.
    /// `key` is taken (left empty, its buffer kept for the next row).
    pub(crate) fn add(&mut self, id: u64, part: u32, key: KeyIn, value: &dyn Fn(u16) -> Value<'static>, pass: &dyn Fn(usize) -> bool, score: &dyn Fn(u64) -> f32, codes: &dyn Fn(u16, &mut dyn FnMut(Option<u64>)) -> Option<bool>) -> io::Result<()> {
        let n = self.aggs.len();
        let mut grew: isize = 0;
        let g = if !self.keyed {
            // one group: no hashing
            if self.single.is_none() {
                self.reserve(self.group_bytes)?;
            }
            self.single.get_or_insert_with(|| Entry { id, key: Vec::new(), rows: 0, accs: vec![Acc::default(); n], bytes: 0..0 })
        } else {
            // the key's canonical bytes into a reused buffer (one key: no tuple framing), or as
            // given; hashed once, a new group's bytes copied out once
            let mut scratch = std::mem::take(&mut self.scratch);
            let bytes: &[u8] = match &key {
                KeyIn::Values(key) => {
                    scratch.clear();
                    match &key[..] {
                        [one] => canon_into(one, &mut scratch),
                        _ => tuple_into(key, &mut scratch),
                    }
                    &scratch
                }
                KeyIn::Bytes(b, _) => b,
            };
            let h = std::hash::BuildHasher::hash_one(&self.hasher, bytes);
            // its group: under its hash, in `spill` (another key has that hash), or none yet
            let g = match self.index.get_mut(&h) {
                Some(e) if self.key_bytes[e.bytes.clone()] == *bytes => e,
                other if other.is_some() && self.spill.contains_key(bytes) => self.spill.get_mut(bytes).expect("found"),
                other => {
                    let collided = other.is_some();
                    let made = match &key {
                        KeyIn::Values(key) => (*key).clone(),
                        KeyIn::Bytes(_, make) => make(),
                    };
                    // charged before it is kept (a key whose hash another has: its bytes again, in `spill`)
                    let spilled = if collided { GROUP_BYTES + bytes.len() } else { 0 };
                    let need = self.group_bytes + 2 * bytes.len() + made.iter().map(|v| std::mem::size_of::<Value>() + heap(v)).sum::<usize>() + spilled;
                    self.reserve(need)?;
                    let mut e = Entry { id, key: made, rows: 0, accs: vec![Acc::default(); n], bytes: 0..0 };
                    match collided {
                        true => self.spill.entry(bytes.to_vec()).or_insert(e),
                        false => {
                            let at = self.key_bytes.len();
                            self.key_bytes.extend_from_slice(bytes);
                            e.bytes = at..self.key_bytes.len();
                            self.index.entry(h).or_insert(e)
                        }
                    }
                }
            };
            self.scratch = scratch;
            g
        };
        if id < g.id {
            g.id = id;
            // the lowest id's key (a key given as bytes is of kinds whose equal values are one)
            if let KeyIn::Values(key) = &key {
                g.key.clone_from(key);
            }
        }
        if let KeyIn::Values(key) = key {
            key.clear();
        }
        g.rows += 1;
        for (i, ((a, acc), &scale)) in self.aggs.iter().zip(&mut g.accs).zip(&self.scales).enumerate() {
            match a {
                // 0a's aggregates, straight (the common case), each keeping only what it outputs
                Agg::Count(None) => acc.count += 1,
                Agg::Count(Some(c)) => acc.count += (value(*c) != Value::Null) as u64,
                Agg::Min(c) => grew += acc.keep(id, &value(*c), Ordering::Less),
                Agg::Max(c) => grew += acc.keep(id, &value(*c), Ordering::Greater),
                Agg::Sum(c) | Agg::Avg(c) => grew += acc.sum_in(&value(*c), scale),
                // a dictionary-coded column: counted by code
                // (a FILTERed one is `Agg::Filtered`, below; `pass` guards this arm anyway)
                Agg::Facet(c) | Agg::CountDistinct(c) if pass(i) && acc.take_codes(a, part, &mut |f| codes(*c, f)).map(|k| grew += k).is_some() => {}
                a if pass(i) => {
                    let sort = |k: &crate::SortKey| match *k {
                        crate::SortKey::Score => crate::SortValue::Score(score(id)),
                        crate::SortKey::Column { col, .. } => crate::SortValue::Value(value(col)),
                    };
                    grew += acc.take(a, id, &input(a).map_or(Value::Null, value), scale, &sort);
                }
                _ => {}
            }
        }
        self.used = if grew >= 0 { self.used.saturating_add(grew as usize) } else { self.used.saturating_sub(grew.unsigned_abs()) };
        self.check()
    }

    /// Charges `bytes` before they are allocated: past the budget, nothing is.
    fn reserve(&mut self, bytes: usize) -> io::Result<()> {
        if self.used.saturating_add(bytes) > self.budget {
            self.used = self.used.saturating_add(bytes);
            return self.check();
        }
        self.used += bytes;
        Ok(())
    }

    /// The output: without a key one group even over no rows; groups sorted by `cmp_tuple`.
    pub(crate) fn finish(mut self, decode: &dyn Fn(u32, u16, u64) -> Value<'static>) -> io::Result<AggOutput> {
        if self.aggs.iter().any(|a| matches!(a, Agg::Facet(_) | Agg::CountDistinct(_))) {
            for e in self.single.iter_mut().chain(self.index.values_mut()).chain(self.spill.values_mut()) {
                for (a, acc) in self.aggs.iter().zip(&mut e.accs) {
                    if let Agg::Facet(c) | Agg::CountDistinct(c) = a {
                        acc.settle(a, *c, decode);
                    }
                }
            }
        }
        let mut groups: Vec<Entry> = self.index.into_values().chain(self.spill.into_values()).collect();
        if !self.keyed {
            groups.push(self.single.take().unwrap_or_else(|| Entry { id: 0, key: vec![], rows: 0, accs: vec![Acc::default(); self.aggs.len()], bytes: 0..0 }));
        }
        groups.sort_by(|a, b| cmp_tuple(&a.key, &b.key));
        let (aggs, scales) = (self.aggs, self.scales);
        // each state pushed as it is made (an `AggState` is large: no iterator adapters moving it)
        let mut out = Vec::with_capacity(groups.len());
        for e in groups {
            let mut states = Vec::with_capacity(aggs.len());
            for ((a, acc), &scale) in aggs.iter().zip(e.accs).zip(&scales) {
                // a corrupt accumulator is found as the output is built: no pass of its own
                if acc.is_corrupt(scale) {
                    return Err(crate::refused(io::ErrorKind::InvalidData, "index-corrupt", "a numeric value doesn't fit its column's scale", None));
                }
                states.push(state(a, acc, scale)?);
            }
            out.push(Group { key: e.key, rows: e.rows, states });
        }
        Ok(AggOutput { groups: out })
    }
}

/// An error of `kind` carrying `Diagnostic::Refused` with `values`.
pub(crate) fn refusal(kind: io::ErrorKind, id: &'static str, msg: String, values: Vec<(&'static str, String)>) -> io::Error {
    io::Error::new(kind, crate::Diagnostic::Refused { id, construct: msg, span: None, values })
}

/// An aggregate's state from its accumulator: what the aggregate needs of it.
pub(crate) fn state(a: &Agg, mut acc: Acc, scale: i16) -> io::Result<AggState> {
    if let Agg::Filtered(inner, _) = a {
        return state(inner, acc, scale);
    }
    // what the aggregates beyond count, sum, min and max kept: none is built for those (an empty
    // `Ext` seeds four hash tables), per group
    let kept = acc.ext.take();
    let ext = move || kept.map(|b| *b).unwrap_or_default();
    Ok(match a {
        Agg::Filtered(..) => unreachable!("answered above"),
        Agg::Percentile { fractions, cont: false, .. } => AggState { count: acc.count, percentiles: percentiles(ext().vals, fractions, false)?, ..Default::default() },
        Agg::Percentile { fractions, cont: true, .. } => {
            let ext = ext();
            if let Some(v) = ext.vals.first() {
                return Err(to_float(v).expect_err("its cast failed as it was read"));
            }
            AggState { count: acc.count, percentiles: percentiles_cont(ext.floats, fractions)?, ..Default::default() }
        }
        Agg::Collect { order, .. } => {
            let mut items = ext().items;
            items.sort_by(|a, b| crate::cmp_tuples(order, &a.0, &b.0));
            if let Agg::Collect { limit: Some(n), .. } = a {
                items.truncate(*n);
            }
            AggState { count: acc.count, values: items.into_iter().map(|x| x.1).collect(), ..Default::default() }
        }
        Agg::Count(_) => AggState { count: acc.count, ..Default::default() },
        Agg::Sum(_) | Agg::Avg(_) => {
            let (min, max) = acc.float_range();
            AggState { count: acc.count, sum: acc.sum(scale), min, max, ..Default::default() }
        }
        Agg::Min(_) => AggState { count: acc.count, min: acc.min.map(|m| m.1), ..Default::default() },
        Agg::Max(_) => AggState { count: acc.count, max: acc.max.map(|m| m.1), ..Default::default() },
        Agg::CountDistinct(_) | Agg::SumDistinct(_) | Agg::AvgDistinct(_) => {
            let (sum, (min, max)) = if matches!(a, Agg::CountDistinct(_)) { (None, (None, None)) } else { (acc.sum(scale), acc.float_range()) };
            AggState { count: acc.count, distinct: Some(acc.count), sum, min, max, ..Default::default() }
        }
        Agg::BoolAnd(_) | Agg::BoolOr(_) => AggState { count: acc.count, bools: (acc.count > 0).then_some(ext().bools), ..Default::default() },
        Agg::Moments(_) => {
            let (s, fixed_scale) = acc.sum_scale(scale);
            let ext = ext();
            let square = if scale == RUNNING { ext.run_square.big() } else { ext.square };
            let moments = acc.sum(scale).map(|x| {
                let sq = BigSum { negative: false, magnitude: square.big_endian(), scale: s.saturating_mul(2), nan: acc.nan, pos_inf: acc.pinf, neg_inf: acc.ninf, fixed_scale };
                (x, Sum::Exact(sq))
            });
            let max_scale_count = match scale {
                RUNNING => acc.wide.as_ref().map_or(0, |w| w.at_max),
                _ => acc.count - acc.nan - acc.pinf - acc.ninf,
            };
            AggState { count: acc.count, moments, max_scale_count, ..Default::default() }
        }
        Agg::Facet(_) => {
            let mut buckets: Vec<(Value<'static>, u64)> = ext().buckets.into_values().map(|(_, v, n)| (v, n)).collect();
            buckets.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| cmp_tuple(std::slice::from_ref(&x.0), std::slice::from_ref(&y.0))));
            AggState { count: acc.count, buckets, ..Default::default() }
        }
    })
}

/// A value as `float8` (`percentile_cont`'s input cast): ints and finite numerics to the nearest
/// double (`i8tod`, `numeric_float8`), the specials to theirs.
fn to_float(v: &Value) -> io::Result<f64> {
    // `numeric_float8` goes through `float8in`: a value past the doubles, or a nonzero one that
    // rounds to zero, is out of range (22003), the error naming the numeric's text
    let range = |x: f64| match x.is_infinite() || x == 0.0 {
        true => Err(refusal(io::ErrorKind::InvalidInput, "pushed-expression-error", "numeric_float8 raised float-out-of-range on a stored value".into(), vec![("cause", "float-out-of-range".into()), ("function", "numeric_float8".into()), ("value", v.numeric_text().unwrap_or_default())])),
        false => Ok(x),
    };
    Ok(match *v {
        Value::Int(i) => i as f64,
        Value::Float(x) => x,
        Value::Numeric(Decimal::Finite { digits: 0, .. }) => 0.0,
        Value::Numeric(Decimal::Finite { digits, scale }) => range(format!("{digits}e{}", -(scale as i32)).parse().map_err(|_| bad_input(format!("{v:?} as float8")))?)?,
        // never zero: its digits, correctly rounded (Rust's parse, as `strtod`)
        Value::WideNumeric(ref w) => match crate::value::wide_parts(w) {
            Some((neg, digits, exp, _)) => range(format!("{}{}e{}", if neg { "-" } else { "" }, String::from_utf8_lossy(&digits), exp as i64 - digits.len() as i64).parse().map_err(|_| bad_input(format!("{v:?} as float8")))?)?,
            None => return Err(crate::refused(io::ErrorKind::InvalidData, "index-corrupt", "malformed wide numeric bytes", None)),
        },
        Value::Numeric(Decimal::NaN) => f64::NAN,
        Value::Numeric(Decimal::PosInf) => f64::INFINITY,
        Value::Numeric(Decimal::NegInf) => f64::NEG_INFINITY,
        Value::Null | Value::Bool(_) | Value::Uuid(_) | Value::Date(_) | Value::Time(_) | Value::Keyword(_) | Value::Range(_) | Value::Multi(_) => return Err(bad_input(format!("percentile_cont reads a number, not {v:?}"))),
    })
}

/// How the server's C compiler built `percentile_cont`'s two multiply-adds (orderedsetaggs.c:
/// `percentile * (n - 1) - first_row`, bit 1, and float8_lerp's `loval + pct * (hival - loval)`,
/// bit 2): with one rounding where it contracts them into a fused multiply-add (aarch64 builds
/// do), else two. The host asks its server (`set_percentile_fma`); unset, two roundings.
static PERCENTILE_FMA: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets how `percentile_cont` rounds, as the server's own does (see `PERCENTILE_FMA`).
pub fn set_percentile_fma(proportion: bool, lerp: bool) {
    PERCENTILE_FMA.store(proportion as u8 | (lerp as u8) << 1, std::sync::atomic::Ordering::Relaxed);
}

/// `percentile_cont_float8_final` / `percentile_disc_final` (and their array forms) over the
/// group's non-NULL inputs `vals`; no inputs, no values. `cont` casts every input first, as
/// Postgres's transition does before the final function checks the fractions.
pub(crate) fn percentiles(mut vals: Vec<Value<'static>>, fractions: &[f64], cont: bool) -> io::Result<Vec<Value<'static>>> {
    if cont {
        return percentiles_cont(vals.iter().map(to_float).collect::<io::Result<_>>()?, fractions);
    }
    if vals.is_empty() {
        return Ok(Vec::new());
    }
    in_range(fractions, "percentile_disc")?;
    // Postgres's order; among equals (-0.0 and 0.0, 1.0 and 1.00) by bytes, so the answer is one
    // function of the inputs (Postgres's own then depends on row order, as for min and max)
    let bytes = |v: &Value| { let mut b = Vec::new(); v.encode(&mut b); b };
    vals.sort_unstable_by(|a, b| pg_cmp(a, b).unwrap_or(Ordering::Equal).then_with(|| bytes(a).cmp(&bytes(b))));
    let n = vals.len() as f64;
    Ok(fractions.iter().map(|&p| vals[((p * n).ceil() as usize).max(1) - 1].clone()).collect())
}

/// A fraction outside [0, 1] (or NaN) fails the group, as `function`'s final function raises.
fn in_range(fractions: &[f64], function: &'static str) -> io::Result<()> {
    match fractions.iter().find(|p| !(0.0..=1.0).contains(*p)) {
        Some(p) => Err(refusal(io::ErrorKind::InvalidInput, "pushed-expression-error", format!("percentile value {p} is not between 0 and 1"), vec![("cause", "percentile-out-of-range".into()), ("function", function.into())])),
        None => Ok(()),
    }
}

/// `percentile_cont` over the inputs cast to float8.
pub(crate) fn percentiles_cont(xs: Vec<f64>, fractions: &[f64]) -> io::Result<Vec<Value<'static>>> {
    percentiles_cont_rounded(xs, fractions, PERCENTILE_FMA.load(std::sync::atomic::Ordering::Relaxed))
}

/// `percentiles_cont` with its roundings `fma` (bits as `PERCENTILE_FMA`).
fn percentiles_cont_rounded(mut xs: Vec<f64>, fractions: &[f64], fma: u8) -> io::Result<Vec<Value<'static>>> {
    if xs.is_empty() {
        return Ok(Vec::new());
    }
    in_range(fractions, "percentile_cont")?;
    // Postgres's order (NaN last); -0.0 and 0.0 by their bytes, as `percentiles` orders equals
    xs.sort_unstable_by(|a, b| pg_cmp(&Value::Float(*a), &Value::Float(*b)).unwrap_or(Ordering::Equal).then_with(|| a.to_bits().to_le_bytes().cmp(&b.to_bits().to_le_bytes())));
    let n = xs.len() as i64;
    Ok(fractions
        .iter()
        .map(|&p| {
            let at = p * (n - 1) as f64;
            let (first, second) = (at.floor() as usize, at.ceil() as usize);
            let lo = xs[first];
            if first == second {
                return Value::Float(lo);
            }
            let hi = xs[second];
            let proportion = if fma & 1 != 0 { p.mul_add((n - 1) as f64, -(first as f64)) } else { at - first as f64 };
            Value::Float(if fma & 2 != 0 { proportion.mul_add(hi - lo, lo) } else { lo + proportion * (hi - lo) })
        })
        .collect())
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

    /// `percentile_cont` rounds as the server's build does: 0.3 of 30 rows interpolates by
    /// 0.6999999999999993 with two roundings and 0.6999999999999997 with one; float8_lerp of
    /// (0.1, 0.2) at 0.1 is 0.11000000000000001 with two and 0.11 with one.
    #[test]
    fn percentile_cont_roundings() {
        let thirty: Vec<f64> = (0..30).map(|g| (g >= 9) as i64 as f64).collect();
        for (fma, proportion, lerp) in [(0, 0.6999999999999993, 0.11000000000000001), (3, 0.6999999999999997, 0.11)] {
            assert_eq!(percentiles_cont_rounded(thirty.clone(), &[0.3], fma).unwrap(), [Value::Float(proportion)]);
            assert_eq!(percentiles_cont_rounded(vec![0.1, 0.2], &[0.1], fma).unwrap(), [Value::Float(lerp)]);
        }
    }

    fn num(t: &str, scale: i16) -> Value<'static> {
        Value::numeric_from_text(t, Some(scale)).unwrap()
    }

    /// `Big::add` (in place) and `add_i128` give what the allocating `mag_add` and `mag_sub` gave,
    /// sign and limbs: up to five limbs, either sign, zero, carries and borrows through each limb.
    #[test]
    fn big_adds_in_place() {
        let old = |a: &Big, o: &Big| {
            let mut r = a.clone();
            if r.neg == o.neg {
                r.mag = Big::mag_add(&r.mag, &o.mag);
            } else if Big::mag_cmp(&r.mag, &o.mag) != Ordering::Less {
                r.mag = Big::mag_sub(&r.mag, &o.mag);
            } else {
                (r.mag, r.neg) = (Big::mag_sub(&o.mag, &r.mag), o.neg);
            }
            r.neg &= !r.mag.is_empty();
            (r.neg, r.mag)
        };
        let limbs = [0u32, 1, 7, 0x8000_0000, u32::MAX];
        let mut vals = Vec::new();
        for n in 0..=5 {
            for &l in &limbs {
                for &top in &limbs[1..] {
                    for neg in [false, true] {
                        let mut mag = vec![l; n];
                        if let Some(t) = mag.last_mut() {
                            *t = top;
                        }
                        vals.push(Big { neg: neg && n > 0, mag });
                    }
                }
            }
        }
        for a in &vals {
            for b in &vals {
                let mut got = a.clone();
                got.add(b);
                assert_eq!((got.neg, got.mag), old(a, b), "{a:?} + {b:?}");
            }
            for v in [0, 1, -1, 7 << 40, -(1 << 64), 1 << 96, u32::MAX as i128, i128::MAX, i128::MIN, i128::MIN + 1] {
                let mut got = a.clone();
                got.add_i128(v);
                assert_eq!((got.neg, got.mag), old(a, &Big::of_i128(v)), "{a:?} + {v}");
            }
        }
    }

    /// Keys whose hashes collide stay two groups: the later one is found by its bytes (`spill`).
    #[test]
    fn colliding_key_hashes_stay_apart() {
        let mut g = Groups::new(vec![Agg::Count(None)], &|_| 0, true, usize::MAX);
        let add = |g: &mut Groups, id: u64, k: i64| g.add(id, 0, KeyIn::Values(&mut vec![Value::Int(k)]), &|_| Value::Null, &|_| true, &|_| 0.0, &|_, _| None).unwrap();
        let hash = |g: &Groups, k: i64| {
            let mut b = Vec::new();
            canon_into(&Value::Int(k), &mut b);
            std::hash::BuildHasher::hash_one(&g.hasher, &b[..])
        };
        add(&mut g, 1, 10);
        add(&mut g, 2, 99);
        // 99's group under 20's hash, as if theirs were one
        let e = g.index.remove(&hash(&g, 99)).unwrap();
        g.index.insert(hash(&g, 20), e);
        for (id, k) in [(3, 20), (4, 20), (5, 10)] {
            add(&mut g, id, k);
        }
        assert_eq!(g.spill.len(), 1);
        let out = g.finish(&|_, _, _| Value::Null).unwrap();
        let got: Vec<_> = out.groups.iter().map(|x| (x.key.clone(), x.rows)).collect();
        assert_eq!(got, [(vec![Value::Int(10)], 2), (vec![Value::Int(20)], 2), (vec![Value::Int(99)], 1)]);
    }

    /// A value the sum can't take at its column's scale (only from bytes `verify` refuses) fails
    /// the aggregate, never drops out of it; `count`, `min` and `max` don't fold at all.
    #[test]
    fn unsummable_values_are_errors() {
        for v in [Value::Numeric(Decimal::Finite { digits: 15, scale: 1 }), num(&format!("1{}.5", "0".repeat(45)), 1)] {
            let run = |aggs: Vec<Agg>| {
                let mut g = Groups::new(aggs, &|_| 0, false, usize::MAX);
                let mut key = Vec::new();
                g.add(1, 0, KeyIn::Values(&mut key), &|_| v.clone(), &|_| true, &|_| 0.0, &|_, _| None).unwrap();
                g.finish(&|_, _, _| Value::Null)
            };
            assert!(run(vec![Agg::Sum(0)]).is_err(), "{v:?}");
            assert!(run(vec![Agg::Count(Some(0)), Agg::Min(0), Agg::Max(0)]).is_ok(), "{v:?}");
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

    fn dec(digits: i128, scale: i16) -> Value<'static> {
        Value::Numeric(Decimal::Finite { digits, scale })
    }

    /// What `take` returns for a running-scale `Moments` adds up to the heap its state holds,
    /// through rescales and values far below the running scale (16,383, then 0, then 5).
    #[test]
    fn running_moments_charge_what_they_hold() {
        let mut acc = Acc::default();
        let charged: isize = [dec(1, 16383), dec(-7, 0), dec(12345, 5)].iter().enumerate().map(|(i, v)| acc.take(&Agg::Moments(0), i as u64, v, RUNNING, &|_| unreachable!())).sum();
        assert_eq!(charged, (std::mem::size_of::<Ext>() + acc.cold_bytes()) as isize);
    }

    /// A negative running-scale sum keeps its length through every rescale (the top limb carries
    /// the sign), and its value: −5 + Σ 10^−s for s in 1..=300.
    #[test]
    fn negative_running_sums_stay_short() {
        let mut acc = Acc::default();
        acc.add(0, &dec(-5, 0), Some(RUNNING));
        for s in 1..=300i16 {
            acc.add(s as u64, &dec(1, s), Some(RUNNING));
        }
        let n = acc.wide.as_ref().unwrap().limbs.len();
        assert!(n <= 300 / 9 + 2, "{n} limbs");
        // 5 × 10^300 − (10^300 − 1) / 9, negative
        let (mut want, mut ones) = (Big::of_i128(5), Big::default());
        for _ in 0..300 {
            want.mul_small(10);
            ones.mul_small(10);
            ones.add(&Big::of_i128(1));
        }
        ones.neg = true;
        want.add(&ones);
        let Some(Sum::Exact(s)) = acc.sum(RUNNING) else { panic!() };
        assert_eq!((s.negative, s.magnitude, s.scale), (true, want.big_endian(), 300));
    }

    /// An unconstrained numeric's display scale is in 0..=16383: one outside it (only from corrupt
    /// bytes) fails a running-scale sum.
    #[test]
    fn running_sums_refuse_impossible_scales() {
        for (s, corrupt) in [(20000, true), (16384, true), (-1, true), (16383, false), (0, false)] {
            let mut acc = Acc::default();
            acc.add(1, &dec(1, s), Some(RUNNING));
            assert_eq!(acc.is_corrupt(RUNNING), corrupt, "{s}");
        }
    }
}
