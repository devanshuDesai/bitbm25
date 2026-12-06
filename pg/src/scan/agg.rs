//! Aggregates in the index (spec "SQL surface pushed down"; plan Task 13): which `GROUP BY` keys
//! and aggregates the aggregate scan computes, the plan it carries (`AggScan`), its cost, and the
//! finalization of the engine's states into Postgres's values. The scan node is `count.rs`.
//!
//! The scan's tuple is its keys and its distinct `Aggref`s (ruling A1): Postgres evaluates every
//! target expression over them above the scan, and `HAVING` is the scan's own qual.

use std::io;

use bitbm25::{Agg, AggState, BigSum, ColumnKind, Decimal, GroupKey, IntWidth, Sum, TruncUnit, Value};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use crate::descriptor::Descriptor;
use crate::diag::{raise_engine, Diag, EngineAt};
use crate::scan::plan::Private;
use crate::scan::pred::{covered_column, deparse, deterministic, is_c_collation, strip, Col, Rule};

/// Whether the aggregate scan may be planned (`bitbm25.enable_aggregate_scan`, Task 14).
pub(crate) fn enabled() -> bool {
    true
}

/// One entry of the aggregate scan's tuple (ruling A1).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Item {
    Key(KeyPlan),
    Agg(AggPlan),
}

/// A `GROUP BY` key and its Postgres type.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeyPlan {
    pub(crate) key: GroupKey,
    pub(crate) ty: pg_sys::Oid,
    pub(crate) typmod: i32,
}

/// An aggregate: the engine's, how its state becomes Postgres's value, Postgres's result type,
/// and its input's type (InvalidOid for `count(*)`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AggPlan {
    pub(crate) agg: Agg,
    pub(crate) fin: Fin,
    pub(crate) result: pg_sys::Oid,
    pub(crate) input: pg_sys::Oid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fin {
    Rows,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    CountDistinct,
    SumDistinct,
    AvgDistinct,
    BoolAnd,
    BoolOr,
}

const FINS: [Fin; 11] = [Fin::Rows, Fin::Count, Fin::Sum, Fin::Avg, Fin::Min, Fin::Max, Fin::CountDistinct, Fin::SumDistinct, Fin::AvgDistinct, Fin::BoolAnd, Fin::BoolOr];
const UNITS: [TruncUnit; 13] = [
    TruncUnit::Microseconds,
    TruncUnit::Milliseconds,
    TruncUnit::Second,
    TruncUnit::Minute,
    TruncUnit::Hour,
    TruncUnit::Day,
    TruncUnit::Week,
    TruncUnit::Month,
    TruncUnit::Quarter,
    TruncUnit::Year,
    TruncUnit::Decade,
    TruncUnit::Century,
    TruncUnit::Millennium,
];
const WIDTHS: [IntWidth; 3] = [IntWidth::I2, IntWidth::I4, IntWidth::I8];

/// The aggregate scan's plan: its tuple, in order (keys first, then aggregates).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AggScan {
    pub(crate) items: Vec<Item>,
}

/// Why an aggregate isn't pushed: the rule and the part of the statement it names.
pub(crate) struct NotPushed {
    pub(crate) rule: Rule,
    pub(crate) what: String,
}

// ---- the plan as bytes (one bytea Const in custom_private) ----

fn key_out(o: &mut Vec<u8>, k: &GroupKey) {
    let col = |o: &mut Vec<u8>, c: &u16| o.extend_from_slice(&c.to_le_bytes());
    match k {
        GroupKey::Column(c) => {
            o.push(0);
            col(o, c)
        }
        GroupKey::DateBin { col: c, stride_us, origin_us } => {
            o.push(1);
            col(o, c);
            o.extend_from_slice(&stride_us.to_le_bytes());
            o.extend_from_slice(&origin_us.to_le_bytes());
        }
        GroupKey::DateTrunc { col: c, unit } => {
            o.push(2);
            col(o, c);
            o.push(UNITS.iter().position(|u| u == unit).expect("a unit") as u8);
        }
        GroupKey::ToDate(c) => {
            o.push(3);
            col(o, c)
        }
        GroupKey::WidthBucket { col: c, low, high, count } => {
            o.push(4);
            col(o, c);
            o.extend_from_slice(&low.to_bits().to_le_bytes());
            o.extend_from_slice(&high.to_bits().to_le_bytes());
            o.extend_from_slice(&count.to_le_bytes());
        }
        GroupKey::FloorDiv { col: c, sub, div, scale_back } => {
            o.push(5);
            col(o, c);
            o.push(sub.is_some() as u8);
            o.extend_from_slice(&sub.unwrap_or(0.0).to_bits().to_le_bytes());
            o.extend_from_slice(&div.to_bits().to_le_bytes());
            o.push(*scale_back as u8);
        }
        GroupKey::IntDiv { col: c, sub, div, width } => {
            o.push(6);
            col(o, c);
            o.push(sub.is_some() as u8);
            o.extend_from_slice(&sub.unwrap_or(0).to_le_bytes());
            o.extend_from_slice(&div.to_le_bytes());
            o.push(WIDTHS.iter().position(|w| w == width).expect("a width") as u8);
        }
        GroupKey::Coalesce(inner, v) => {
            o.push(7);
            key_out(o, inner);
            crate::row::value_out(o, v);
        }
        k => unreachable!("a group key recognition never makes: {k:?}"),
    }
}

fn agg_out(o: &mut Vec<u8>, a: &Agg) {
    let (tag, col) = match a {
        Agg::Count(None) => (0, None),
        Agg::Count(Some(c)) => (1, Some(c)),
        Agg::Sum(c) => (2, Some(c)),
        Agg::Min(c) => (3, Some(c)),
        Agg::Max(c) => (4, Some(c)),
        Agg::Avg(c) => (5, Some(c)),
        Agg::CountDistinct(c) => (6, Some(c)),
        Agg::SumDistinct(c) => (7, Some(c)),
        Agg::AvgDistinct(c) => (8, Some(c)),
        Agg::BoolAnd(c) => (9, Some(c)),
        Agg::BoolOr(c) => (10, Some(c)),
        a => unreachable!("an aggregate recognition never makes: {a:?}"),
    };
    o.push(tag);
    if let Some(c) = col {
        o.extend_from_slice(&c.to_le_bytes());
    }
}

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn take(&mut self, n: usize) -> &[u8] {
        let (h, t) = self.0.split_at(n);
        self.0 = t;
        h
    }
    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().unwrap())
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().unwrap())
    }
    fn i64(&mut self) -> i64 {
        i64::from_le_bytes(self.take(8).try_into().unwrap())
    }
    fn f64(&mut self) -> f64 {
        f64::from_bits(self.i64() as u64)
    }
}

fn key_in(r: &mut R) -> GroupKey {
    match r.u8() {
        0 => GroupKey::Column(r.u16()),
        1 => GroupKey::DateBin { col: r.u16(), stride_us: r.i64(), origin_us: r.i64() },
        2 => GroupKey::DateTrunc { col: r.u16(), unit: UNITS[r.u8() as usize] },
        3 => GroupKey::ToDate(r.u16()),
        4 => GroupKey::WidthBucket { col: r.u16(), low: r.f64(), high: r.f64(), count: r.u32() as i32 },
        5 => {
            let (col, has) = (r.u16(), r.u8() != 0);
            let sub = r.f64();
            GroupKey::FloorDiv { col, sub: has.then_some(sub), div: r.f64(), scale_back: r.u8() != 0 }
        }
        6 => {
            let (col, has) = (r.u16(), r.u8() != 0);
            let sub = r.i64();
            GroupKey::IntDiv { col, sub: has.then_some(sub), div: r.i64(), width: WIDTHS[r.u8() as usize] }
        }
        _ => {
            let inner = key_in(r);
            GroupKey::Coalesce(Box::new(inner), crate::row::value_in(&mut r.0, 0).expect("a constant this encoding wrote"))
        }
    }
}

fn agg_in(r: &mut R) -> Agg {
    match r.u8() {
        0 => Agg::Count(None),
        1 => Agg::Count(Some(r.u16())),
        2 => Agg::Sum(r.u16()),
        3 => Agg::Min(r.u16()),
        4 => Agg::Max(r.u16()),
        5 => Agg::Avg(r.u16()),
        6 => Agg::CountDistinct(r.u16()),
        7 => Agg::SumDistinct(r.u16()),
        8 => Agg::AvgDistinct(r.u16()),
        9 => Agg::BoolAnd(r.u16()),
        _ => Agg::BoolOr(r.u16()),
    }
}

impl AggScan {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(&(self.items.len() as u16).to_le_bytes());
        for item in &self.items {
            match item {
                Item::Key(k) => {
                    o.push(0);
                    key_out(&mut o, &k.key);
                    o.extend_from_slice(&k.ty.to_u32().to_le_bytes());
                    o.extend_from_slice(&k.typmod.to_le_bytes());
                }
                Item::Agg(a) => {
                    o.push(1);
                    agg_out(&mut o, &a.agg);
                    o.push(a.fin as u8);
                    o.extend_from_slice(&a.result.to_u32().to_le_bytes());
                    o.extend_from_slice(&a.input.to_u32().to_le_bytes());
                }
            }
        }
        o
    }

    pub(crate) fn decode(b: &[u8]) -> AggScan {
        let mut r = R(b);
        let items = (0..r.u16())
            .map(|_| match r.u8() {
                0 => Item::Key(KeyPlan { key: key_in(&mut r), ty: pg_sys::Oid::from(r.u32()), typmod: r.u32() as i32 }),
                _ => Item::Agg(AggPlan { agg: agg_in(&mut r), fin: FINS[r.u8() as usize], result: pg_sys::Oid::from(r.u32()), input: pg_sys::Oid::from(r.u32()) }),
            })
            .collect();
        AggScan { items }
    }

    /// The engine's keys, in tuple order.
    pub(crate) fn keys(&self) -> Vec<GroupKey> {
        self.items.iter().filter_map(|i| if let Item::Key(k) = i { Some(k.key.clone()) } else { None }).collect()
    }

    /// The aggregates, in tuple order.
    pub(crate) fn aggs(&self) -> Vec<&AggPlan> {
        self.items.iter().filter_map(|i| if let Item::Agg(a) = i { Some(a) } else { None }).collect()
    }
}

// ---- recognition ----

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

unsafe fn args(l: *mut pg_sys::List) -> Vec<*mut pg_sys::Node> {
    // SAFETY: a List of nodes.
    unsafe { PgList::<pg_sys::Node>::from_pg(l).iter_ptr().collect() }
}

/// A non-NULL `Const` (ruling A3: a `Param` leaves the aggregate to Postgres).
unsafe fn constant(n: *mut pg_sys::Node) -> Option<*mut pg_sys::Const> {
    // SAFETY: a node read by its tag.
    unsafe {
        let n = strip(n);
        (tag(n) == pg_sys::NodeTag::T_Const && !(*n.cast::<pg_sys::Const>()).constisnull).then(|| n.cast())
    }
}

unsafe fn const_f64(n: *mut pg_sys::Node) -> Option<f64> {
    // SAFETY: a float8 Const's by-value datum.
    unsafe { constant(n).filter(|&c| (*c).consttype == pg_sys::FLOAT8OID).map(|c| f64::from_bits((*c).constvalue.value() as u64)) }
}

unsafe fn const_int(n: *mut pg_sys::Node) -> Option<i64> {
    // SAFETY: an integer Const's by-value datum.
    unsafe {
        let c = constant(n)?;
        let d = (*c).constvalue.value();
        match (*c).consttype {
            pg_sys::INT2OID => Some(d as i16 as i64),
            pg_sys::INT4OID => Some(d as i32 as i64),
            pg_sys::INT8OID => Some(d as i64),
            _ => None,
        }
    }
}

/// `timestamp_trunc`'s unit: the text downcased and decoded by Postgres's own `DecodeUnits`.
unsafe fn trunc_unit(n: *mut pg_sys::Node) -> Option<TruncUnit> {
    // SAFETY: a text Const; Postgres's own unit decoding, as timestamp_trunc calls it.
    unsafe {
        let c = constant(n).filter(|&c| (*c).consttype == pg_sys::TEXTOID)?;
        let s = pg_sys::text_to_cstring((*c).constvalue.cast_mut_ptr());
        let low = pg_sys::downcase_truncate_identifier(s, std::ffi::CStr::from_ptr(s).to_bytes().len() as i32, false);
        let mut val = 0;
        if pg_sys::DecodeUnits(0, low, &mut val) != pg_sys::UNITS as i32 {
            return None;
        }
        Some(match val as u32 {
            pg_sys::DTK_MICROSEC => TruncUnit::Microseconds,
            pg_sys::DTK_MILLISEC => TruncUnit::Milliseconds,
            pg_sys::DTK_SECOND => TruncUnit::Second,
            pg_sys::DTK_MINUTE => TruncUnit::Minute,
            pg_sys::DTK_HOUR => TruncUnit::Hour,
            pg_sys::DTK_DAY => TruncUnit::Day,
            pg_sys::DTK_WEEK => TruncUnit::Week,
            pg_sys::DTK_MONTH => TruncUnit::Month,
            pg_sys::DTK_QUARTER => TruncUnit::Quarter,
            pg_sys::DTK_YEAR => TruncUnit::Year,
            pg_sys::DTK_DECADE => TruncUnit::Decade,
            pg_sys::DTK_CENTURY => TruncUnit::Century,
            pg_sys::DTK_MILLENNIUM => TruncUnit::Millennium,
            _ => return None,
        })
    }
}

/// The result width of Postgres's integer `-` and `/` operators (cross-type ones included).
fn int_width(func: u32, div: bool) -> Option<IntWidth> {
    use pg_sys::*;
    Some(match (func, div) {
        (F_INT2DIV, true) | (F_INT2MI, false) => IntWidth::I2,
        (F_INT4DIV | F_INT24DIV | F_INT42DIV, true) | (F_INT4MI | F_INT24MI | F_INT42MI, false) => IntWidth::I4,
        (F_INT8DIV | F_INT28DIV | F_INT82DIV | F_INT48DIV | F_INT84DIV, true) | (F_INT8MI | F_INT28MI | F_INT82MI | F_INT48MI | F_INT84MI, false) => IntWidth::I8,
        _ => return None,
    })
}

/// An `OpExpr`'s function and its two arguments.
unsafe fn op2(n: *mut pg_sys::Node) -> Option<(u32, *mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: a node read by its tag.
    unsafe {
        let n = strip(n);
        if tag(n) != pg_sys::NodeTag::T_OpExpr {
            return None;
        }
        let a = args((*n.cast::<pg_sys::OpExpr>()).args);
        (a.len() == 2).then(|| (pg_sys::get_opcode((*n.cast::<pg_sys::OpExpr>()).opno).to_u32(), a[0], a[1]))
    }
}

/// A `FuncExpr`'s function and arguments.
unsafe fn func(n: *mut pg_sys::Node) -> Option<(u32, Vec<*mut pg_sys::Node>)> {
    // SAFETY: as above.
    unsafe {
        let n = strip(n);
        (tag(n) == pg_sys::NodeTag::T_FuncExpr).then(|| ((*n.cast::<pg_sys::FuncExpr>()).funcid.to_u32(), args((*n.cast::<pg_sys::FuncExpr>()).args)))
    }
}

/// What recognition reads: the planner's rel and the chosen index, its descriptor and schema.
struct Cx<'a> {
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    index: *mut pg_sys::IndexOptInfo,
    desc: &'a Descriptor,
    columns: Vec<bitbm25::ColumnSpec>,
}

impl Cx<'_> {
    /// `rule`, naming `n` as the statement writes it.
    unsafe fn no(&self, rule: Rule, n: *mut pg_sys::Node) -> NotPushed {
        // SAFETY: a planner expression of the rel.
        NotPushed { rule, what: unsafe { deparse(self.root, self.rel, n) } }
    }

    /// The covered column `n` is (keyword jsonb sub-columns included, B7); otherwise `rule`
    /// naming `whole` (an uncovered column is said so), or the typed jsonb sub-column refusal.
    unsafe fn column(&self, n: *mut pg_sys::Node, whole: *mut pg_sys::Node, rule: Rule) -> Result<Col, NotPushed> {
        // SAFETY: the planner's structures and an expression of the rel.
        unsafe {
            match covered_column(self.root, self.rel, self.index, self.desc, n) {
                Ok(c) if c.json_typed => Err(NotPushed { rule, what: "typed jsonb sub-column".into() }),
                Ok(c) if c.bound.is_none() => Ok(c),
                Err(Rule::UncoveredColumn) if tag(strip(n)) == pg_sys::NodeTag::T_Var => Err(self.no(Rule::UncoveredColumn, whole)),
                Err(r @ (Rule::JsonPathNotIndexed | Rule::NumericJsonCast)) => Err(self.no(r, whole)),
                _ => Err(self.no(rule, whole)),
            }
        }
    }

    /// `width_bucket`'s and the floor forms' operand: a Float column, or an Int (or float4)
    /// column cast to float8 (`i2tod`, `i4tod`, `i8tod`, `ftod`; never `numeric_float8`, B4).
    unsafe fn float_operand(&self, n: *mut pg_sys::Node, whole: *mut pg_sys::Node) -> Result<Col, NotPushed> {
        // SAFETY: as above.
        unsafe {
            let no = || self.no(Rule::GroupKeyUnsupported, whole);
            match func(n) {
                Some((pg_sys::F_FLOAT8_INT2 | pg_sys::F_FLOAT8_INT4 | pg_sys::F_FLOAT8_INT8, a)) if a.len() == 1 => {
                    let c = self.column(a[0], whole, Rule::GroupKeyUnsupported)?;
                    if c.kind == ColumnKind::Int { Ok(c) } else { Err(no()) }
                }
                Some((pg_sys::F_FLOAT8_FLOAT4, a)) if a.len() == 1 => self.column(a[0], whole, Rule::GroupKeyUnsupported),
                Some(_) => Err(no()),
                None if pg_sys::exprType(n) == pg_sys::FLOAT8OID => self.column(n, whole, Rule::GroupKeyUnsupported),
                None => Err(no()),
            }
        }
    }

    /// `floor(a / i)` with `a` = `x - o` or `x`: (column, o, i).
    unsafe fn floor_of(&self, n: *mut pg_sys::Node, whole: *mut pg_sys::Node) -> Result<(Col, Option<f64>, f64), NotPushed> {
        // SAFETY: as above.
        unsafe {
            let no = || self.no(Rule::GroupKeyUnsupported, whole);
            let Some((pg_sys::F_FLOOR_FLOAT8, a)) = func(n) else { return Err(no()) };
            let Some((pg_sys::F_FLOAT8DIV, num, den)) = a.first().and_then(|&d| op2(d)) else { return Err(no()) };
            let i = const_f64(den).ok_or_else(no)?;
            match op2(num) {
                Some((pg_sys::F_FLOAT8MI, x, o)) => Ok((self.float_operand(x, whole)?, Some(const_f64(o).ok_or_else(no)?), i)),
                _ => Ok((self.float_operand(num, whole)?, None, i)),
            }
        }
    }

    /// The engine key for GROUP BY expression `e` (within `whole`), and the column it reads.
    unsafe fn key(&self, e: *mut pg_sys::Node, whole: *mut pg_sys::Node) -> Result<(GroupKey, Col), NotPushed> {
        // SAFETY: planner expressions read by their tags; Consts of the types checked.
        unsafe {
            let no = || self.no(Rule::GroupKeyUnsupported, whole);
            let e = strip(e);
            if tag(e) == pg_sys::NodeTag::T_CoalesceExpr {
                let a = args((*e.cast::<pg_sys::CoalesceExpr>()).args);
                return match a[..] {
                    [inner] => self.key(inner, whole),
                    [inner, c] => {
                        let (k, col) = self.key(inner, whole)?;
                        let c = constant(c).filter(|&c| (*c).consttype == pg_sys::exprType(inner)).ok_or_else(no)?;
                        let v = coalesce_value(&k, &col, c).ok_or_else(no)?;
                        Ok((GroupKey::Coalesce(Box::new(k), v), col))
                    }
                    _ => Err(no()),
                };
            }
            if let Some((f, a)) = func(e) {
                return match f {
                    pg_sys::F_DATE_BIN_INTERVAL_TIMESTAMP_TIMESTAMP | pg_sys::F_DATE_BIN_INTERVAL_TIMESTAMPTZ_TIMESTAMPTZ if a.len() == 3 => {
                        // a stride Postgres refuses on every finite row (months, infinite, past i64
                        // microseconds) stays with it; a non-positive one the engine raises as it does
                        let stride = constant(a[0]).ok_or_else(no)?;
                        let iv = (*stride).constvalue.cast_mut_ptr::<pg_sys::Interval>();
                        let us = ((*iv).day as i64).checked_mul(86_400_000_000).and_then(|d| d.checked_add((*iv).time));
                        let (Some(stride_us), 0) = (us, (*iv).month) else { return Err(no()) };
                        let origin = constant(a[2]).ok_or_else(no)?;
                        let c = self.column(a[1], whole, Rule::GroupKeyUnsupported)?;
                        Ok((GroupKey::DateBin { col: c.col, stride_us, origin_us: (*origin).constvalue.value() as i64 }, c))
                    }
                    pg_sys::F_DATE_TRUNC_TEXT_TIMESTAMP if a.len() == 2 => {
                        let unit = trunc_unit(a[0]).ok_or_else(no)?;
                        let c = self.column(a[1], whole, Rule::GroupKeyUnsupported)?;
                        Ok((GroupKey::DateTrunc { col: c.col, unit }, c))
                    }
                    pg_sys::F_DATE_TIMESTAMP if a.len() == 1 => {
                        let c = self.column(a[0], whole, Rule::GroupKeyUnsupported)?;
                        Ok((GroupKey::ToDate(c.col), c))
                    }
                    pg_sys::F_WIDTH_BUCKET_FLOAT8_FLOAT8_FLOAT8_INT4 if a.len() == 4 => {
                        let (low, high) = (const_f64(a[1]).ok_or_else(no)?, const_f64(a[2]).ok_or_else(no)?);
                        let count = constant(a[3]).filter(|&c| (*c).consttype == pg_sys::INT4OID).ok_or_else(no)?;
                        let c = self.float_operand(a[0], whole)?;
                        Ok((GroupKey::WidthBucket { col: c.col, low, high, count: (*count).constvalue.value() as i32 }, c))
                    }
                    pg_sys::F_FLOOR_FLOAT8 => {
                        let (c, sub, div) = self.floor_of(e, whole)?;
                        Ok((GroupKey::FloorDiv { col: c.col, sub, div, scale_back: false }, c))
                    }
                    _ => Err(no()),
                };
            }
            if let Some((f, l, r)) = op2(e).filter(|o| matches!(o.0, pg_sys::F_FLOAT8PL | pg_sys::F_FLOAT8MUL) || int_width(o.0, true).is_some()) {
                return match f {
                    // floor((x - o) / i) * i + o
                    pg_sys::F_FLOAT8PL => {
                        let Some((pg_sys::F_FLOAT8MUL, fl, i2)) = op2(l) else { return Err(no()) };
                        let (c, sub, div) = self.floor_of(fl, whole)?;
                        let same = |a: Option<f64>, b: Option<f64>| a.map(f64::to_bits) == b.map(f64::to_bits);
                        if sub.is_none() || !same(sub, const_f64(r)) || !same(Some(div), const_f64(i2)) {
                            return Err(no());
                        }
                        Ok((GroupKey::FloorDiv { col: c.col, sub, div, scale_back: true }, c))
                    }
                    // floor(x / i) * i
                    pg_sys::F_FLOAT8MUL => {
                        let (c, sub, div) = self.floor_of(l, whole)?;
                        if sub.is_some() || const_f64(r).map(f64::to_bits) != Some(div.to_bits()) {
                            return Err(no());
                        }
                        Ok((GroupKey::FloorDiv { col: c.col, sub, div, scale_back: true }, c))
                    }
                    // col / c and (col - c1) / c2, both operators of one result width
                    f => {
                        let width = int_width(f, true).expect("filtered above");
                        let div = const_int(r).ok_or_else(no)?;
                        let (x, sub) = match op2(l) {
                            Some((m, x, o)) if int_width(m, false) == Some(width) => (x, Some(const_int(o).ok_or_else(no)?)),
                            Some(_) => return Err(no()),
                            None => (l, None),
                        };
                        let c = self.column(x, whole, Rule::GroupKeyUnsupported)?;
                        Ok((GroupKey::IntDiv { col: c.col, sub, div, width }, c))
                    }
                };
            }
            let c = self.column(e, whole, Rule::GroupKeyUnsupported)?;
            Ok((GroupKey::Column(c.col), c))
        }
    }

    /// The key plan of GROUP BY clause `sgc`, whose expression is `e`.
    unsafe fn key_plan(&self, e: *mut pg_sys::Node, sgc: *mut pg_sys::SortGroupClause) -> Result<KeyPlan, NotPushed> {
        // SAFETY: the planner's clause and expression.
        unsafe {
            let (key, c) = self.key(e, e)?;
            let ty = pg_sys::exprType(e);
            // grouped by the type's own equality, under a deterministic collation (keywords)
            let coll = pg_sys::exprCollation(e);
            if !deterministic(coll) {
                return Err(self.no(Rule::NondeterministicCollation, e));
            }
            if crate::scan::pred::btree_cmp((*sgc).eqop, ty) != Some(bitbm25::CmpOp::Eq) {
                return Err(self.no(Rule::NonDefaultOperator, e));
            }
            if !bitbm25::key_fits(&key, &self.columns[c.col as usize]) {
                return Err(self.no(Rule::GroupKeyUnsupported, e));
            }
            Ok(KeyPlan { key, ty, typmod: pg_sys::exprTypmod(e) })
        }
    }

    /// The aggregate plan of `a`, and its argument (None for `count(*)`).
    unsafe fn agg_plan(&self, a: *mut pg_sys::Aggref) -> Result<(AggPlan, Option<*mut pg_sys::Node>), NotPushed> {
        // SAFETY: an Aggref of the statement.
        unsafe {
            let whole = a.cast::<pg_sys::Node>();
            let no = |rule| self.no(rule, whole);
            if (*a).aggkind != pg_sys::AGGKIND_NORMAL as std::ffi::c_char || (*a).agglevelsup != 0 || !(*a).aggorder.is_null() || !(*a).aggfilter.is_null() || !(*a).aggdirectargs.is_null() {
                return Err(no(Rule::AggregateUnsupported));
            }
            let f = (*a).aggfnoid.to_u32();
            let distinct = !(*a).aggdistinct.is_null();
            let result = (*a).aggtype;
            if f == pg_sys::F_COUNT_ && (*a).aggstar {
                return Ok((AggPlan { agg: Agg::Count(None), fin: Fin::Rows, result, input: pg_sys::InvalidOid }, None));
            }
            let Some(fin) = fin_of(f, distinct) else { return Err(no(Rule::AggregateUnsupported)) };
            let args = PgList::<pg_sys::TargetEntry>::from_pg((*a).args);
            let [arg] = args.iter_ptr().map(|t| (*t).expr.cast::<pg_sys::Node>()).collect::<Vec<_>>()[..] else { return Err(no(Rule::AggregateUnsupported)) };
            let c = self.column(arg, whole, Rule::AggregateUnsupported)?;
            let coll = (*a).inputcollid;
            if c.kind == ColumnKind::Keyword {
                // equality by bytes only under a deterministic collation; order only under C
                if fin == Fin::CountDistinct && !deterministic(coll) {
                    return Err(no(Rule::NondeterministicCollation));
                }
                if matches!(fin, Fin::Min | Fin::Max) && !is_c_collation(coll) {
                    return Err(no(Rule::KeywordOrderNeedsCCollation));
                }
            }
            let agg = match fin {
                Fin::Count => Agg::Count(Some(c.col)),
                Fin::Sum => Agg::Sum(c.col),
                Fin::Avg => Agg::Avg(c.col),
                Fin::Min => Agg::Min(c.col),
                Fin::Max => Agg::Max(c.col),
                Fin::CountDistinct => Agg::CountDistinct(c.col),
                Fin::SumDistinct => Agg::SumDistinct(c.col),
                Fin::AvgDistinct => Agg::AvgDistinct(c.col),
                Fin::BoolAnd => Agg::BoolAnd(c.col),
                Fin::BoolOr => Agg::BoolOr(c.col),
                Fin::Rows => unreachable!("count(*) has no argument"),
            };
            if !bitbm25::agg_fits(&agg, &self.columns[c.col as usize]) {
                return Err(no(Rule::AggregateUnsupported));
            }
            Ok((AggPlan { agg, fin, result, input: pg_sys::exprType(arg) }, Some(arg)))
        }
    }
}

/// The finalization of aggregate function `f` (`pg_catalog`'s, by oid), if part A computes it.
#[rustfmt::skip]
fn fin_of(f: u32, distinct: bool) -> Option<Fin> {
    use pg_sys::*;
    Some(match f {
        F_COUNT_ANY => if distinct { Fin::CountDistinct } else { Fin::Count },
        F_SUM_INT2 | F_SUM_INT4 | F_SUM_INT8 | F_SUM_FLOAT4 | F_SUM_FLOAT8 | F_SUM_NUMERIC => if distinct { Fin::SumDistinct } else { Fin::Sum },
        F_AVG_INT2 | F_AVG_INT4 | F_AVG_INT8 | F_AVG_FLOAT4 | F_AVG_FLOAT8 | F_AVG_NUMERIC => if distinct { Fin::AvgDistinct } else { Fin::Avg },
        // (DISTINCT changes none of these)
        F_MIN_INT2 | F_MIN_INT4 | F_MIN_INT8 | F_MIN_FLOAT4 | F_MIN_FLOAT8 | F_MIN_NUMERIC | F_MIN_DATE | F_MIN_TIMESTAMP | F_MIN_TIMESTAMPTZ | F_MIN_TEXT => Fin::Min,
        F_MAX_INT2 | F_MAX_INT4 | F_MAX_INT8 | F_MAX_FLOAT4 | F_MAX_FLOAT8 | F_MAX_NUMERIC | F_MAX_DATE | F_MAX_TIMESTAMP | F_MAX_TIMESTAMPTZ | F_MAX_TEXT => Fin::Max,
        F_BOOL_AND | F_EVERY => Fin::BoolAnd,
        F_BOOL_OR => Fin::BoolOr,
        _ => return None,
    })
}

/// `coalesce(key, c)`'s constant as a value of the key's output: of the column's kind for a
/// column (a numeric only at the column's display scale, M4; an array of the stored shape), the
/// key expression's otherwise. None when it can't be represented exactly.
unsafe fn coalesce_value(k: &GroupKey, col: &Col, c: *mut pg_sys::Const) -> Option<Value<'static>> {
    // SAFETY: a non-NULL Const of the key's type.
    unsafe {
        let (d, t) = ((*c).constvalue, (*c).consttype);
        match k {
            GroupKey::Column(_) if col.multi => crate::row::array_values(d, &col.kind).filter(|v| v.1).map(|v| Value::Multi(v.0.into())),
            GroupKey::Column(_) => {
                if let ColumnKind::Numeric { scale } = col.kind {
                    let text = pgrx::direct_function_call::<&std::ffi::CStr>(pg_sys::numeric_out, &[Some(d)])?.to_string_lossy().into_owned();
                    let frac = text.split_once('.').map_or(0, |(_, f)| f.len());
                    if !matches!(text.as_str(), "NaN" | "Infinity" | "-Infinity") && frac != scale.max(0) as usize {
                        return None;
                    }
                }
                crate::row::value_exact(d, t, &col.kind)
            }
            GroupKey::DateBin { .. } | GroupKey::DateTrunc { .. } => Some(Value::Time(d.value() as i64)),
            GroupKey::ToDate(_) => Some(Value::Date(d.value() as i32)),
            GroupKey::WidthBucket { .. } | GroupKey::IntDiv { .. } => const_int(c.cast()).map(Value::Int),
            GroupKey::FloorDiv { .. } => const_f64(c.cast()).map(Value::Float),
            GroupKey::Coalesce(inner, _) => coalesce_value(inner, col, c),
            _ => None,
        }
    }
}

/// The scan's tuple from the statement's targets and HAVING (ruling A1): every `Aggref`, once,
/// outside the subexpressions equal to a key; Err with the first other column reference.
unsafe fn tuple_aggrefs(roots: &[*mut pg_sys::Node], keys: &[*mut pg_sys::Node]) -> Result<Vec<*mut pg_sys::Aggref>, *mut pg_sys::Node> {
    struct W<'k> {
        keys: &'k [*mut pg_sys::Node],
        aggs: Vec<*mut pg_sys::Aggref>,
        bad: *mut pg_sys::Node,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a W.
        unsafe {
            if node.is_null() {
                return false;
            }
            let w = &mut *cx.cast::<W>();
            if w.keys.iter().any(|&k| pg_sys::equal(k.cast(), node.cast())) {
                return false;
            }
            match tag(node) {
                pg_sys::NodeTag::T_Aggref => {
                    if !w.aggs.iter().any(|&a| pg_sys::equal(a.cast(), node.cast())) {
                        w.aggs.push(node.cast());
                    }
                    false
                }
                pg_sys::NodeTag::T_Var | pg_sys::NodeTag::T_PlaceHolderVar | pg_sys::NodeTag::T_GroupingFunc | pg_sys::NodeTag::T_WindowFunc => {
                    w.bad = node;
                    true
                }
                _ => pg_sys::expression_tree_walker_impl(node, Some(walk), cx),
            }
        }
    }
    let mut w = W { keys, aggs: Vec::new(), bad: std::ptr::null_mut() };
    for &r in roots {
        // SAFETY: as above.
        if unsafe { walk(r, (&mut w as *mut W).cast()) } {
            return Err(w.bad);
        }
    }
    Ok(w.aggs)
}

/// Whether every filter whose value's conversion can fail (on a numeric column, a numeric array, a
/// numrange: a value not at the column's scale, a bound over 38 digits) has a `Const` value that
/// converts as the scan converts it (`pred::const_converts`): the engine's tree is then exact
/// without a heap recheck. Other kinds take any value expression.
pub(crate) unsafe fn exact_filters(p: &crate::scan::pred::PlanPred, index: pg_sys::Oid, exprs: &PgList<pg_sys::Node>) -> bool {
    use crate::scan::pred::{FilterKind, PlanPred};
    // SAFETY: the planner's expressions; the index's descriptor.
    unsafe {
        match p {
            PlanPred::And(v) | PlanPred::Or(v) => v.iter().all(|c| exact_filters(c, index, exprs)),
            PlanPred::Not(c) => exact_filters(c, index, exprs),
            PlanPred::Filter { kind, col, arg, .. } => {
                let rel = PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE);
                let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
                let k = desc.column_kind(*col);
                let elem = match &k {
                    ColumnKind::Range(inner) => &**inner,
                    k => k,
                };
                // (IsNull and the range tests have no value)
                if !matches!(elem, ColumnKind::Numeric { .. } | ColumnKind::NumericAny) || matches!(kind, FilterKind::IsNull | FilterKind::Test(_)) {
                    return true;
                }
                exprs.get_ptr(*arg as usize).is_some_and(|e| crate::scan::pred::const_converts(p, e, &desc) == Some(true))
            }
            _ => true,
        }
    }
}

/// The Row-mode bitbm25 paths of `rel`, bare or under the projection `apply_scanjoin_target_to_paths`
/// puts above them whenever the grouping input target differs from the rel's (B2).
unsafe fn row_paths(rel: *mut pg_sys::RelOptInfo) -> Vec<*mut pg_sys::CustomPath> {
    // SAFETY: the planner's paths, read by their tags.
    unsafe {
        PgList::<pg_sys::Path>::from_pg((*rel).pathlist)
            .iter_ptr()
            .filter_map(|p| {
                let p = if tag(p.cast()) == pg_sys::NodeTag::T_ProjectionPath { (*p.cast::<pg_sys::ProjectionPath>()).subpath } else { p };
                let ours = tag(p.cast()) == pg_sys::NodeTag::T_CustomPath
                    && (*p.cast::<pg_sys::CustomPath>()).methods == &raw const crate::scan::plan::PATH_METHODS
                    && Private::from_list((*p.cast::<pg_sys::CustomPath>()).custom_private).mode == crate::scan::plan::Mode::Row;
                ours.then(|| p.cast())
            })
            .collect()
    }
}

/// The note `n` in every Row-mode path's `Private` (EXPLAIN prints it) and as a planner warning.
unsafe fn note(paths: &[*mut pg_sys::CustomPath], n: NotPushed) {
    let text = format!("{} ({})", n.what, n.rule.message());
    crate::scan::plan::warn(format!("aggregate not pushed down: {text}"));
    // SAFETY: our paths' private lists, whose first element is the Private.
    unsafe {
        for &cp in paths {
            let old = PgList::<pg_sys::Node>::from_pg((*cp).custom_private);
            let mut p = Private::from_list((*cp).custom_private);
            p.agg_note = text.clone();
            let mut l = PgList::<pg_sys::Node>::from_pg(p.to_list());
            for i in 1..old.len() {
                l.push(old.get_ptr(i).unwrap());
            }
            (*cp).custom_private = l.into_pg();
        }
    }
}

unsafe fn node_list(v: &[*mut pg_sys::Node]) -> *mut pg_sys::List {
    let mut l = PgList::<pg_sys::Node>::new();
    v.iter().for_each(|&n| l.push(n));
    l.into_pg()
}

/// The `create_upper_paths_hook`'s work at `UPPERREL_GROUP_AGG`: beside Postgres's aggregation, an
/// aggregate scan that computes the statement's keys and aggregates in the index, when the query
/// is one table whose restrictions the tree holds entirely and exactly (no residual: row-level
/// security's quals are residuals; no typed jsonb filter; constants exact), and every key and
/// aggregate is one the engine computes as Postgres does. Otherwise the note says why.
pub(crate) unsafe fn create_group_paths(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo) {
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let parse = (*root).parse;
        if (*parse).commandType != pg_sys::CmdType::CMD_SELECT
            || !(*parse).groupingSets.is_null()
            || !(*parse).distinctClause.is_null()
            || (*parse).hasWindowFuncs
            || (*parse).hasTargetSRFs
            || (*input).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL
            || (*(*(*root).simple_rte_array.add((*input).relid as usize))).inh
            || !enabled()
        {
            return;
        }
        let paths = row_paths(input);
        let Some(&cp) = paths.first() else { return };
        let mut private = Private::from_list((*cp).custom_private);
        if private.tree.pred.has_residual() || private.tree.pred.has_json_typed_filter() {
            return;
        }
        // a numeric filter whose value isn't a constant exact at the column's scale would be True
        // in the engine's tree (Postgres rechecks it, but this scan has no heap qual): no path
        let scan_exprs = PgList::<pg_sys::Node>::from_pg(PgList::<pg_sys::Node>::from_pg((*cp).custom_private).get_ptr(1).unwrap_or(std::ptr::null_mut()).cast());
        if !exact_filters(&private.tree.pred, private.index, &scan_exprs) {
            return;
        }
        let Some(info) = PgList::<pg_sys::IndexOptInfo>::from_pg((*input).indexlist).iter_ptr().find(|&i| (*i).indexoid == private.index) else { return };
        let rel = PgRelation::with_lock(private.index, pg_sys::NoLock as pg_sys::LOCKMODE);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let cx = Cx { root, rel: input, index: info, desc: &desc, columns: desc.engine_schema().columns };
        let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG as usize];
        let planned = (|| -> Result<Option<(AggScan, Vec<*mut pg_sys::Node>, Vec<Option<*mut pg_sys::Node>>)>, NotPushed> {
            // 1. the keys, in GROUP BY order
            let (mut items, mut key_exprs) = (Vec::new(), Vec::new());
            for sgc in PgList::<pg_sys::SortGroupClause>::from_pg((*parse).groupClause).iter_ptr() {
                let e = pg_sys::get_sortgroupclause_expr(sgc, (*parse).targetList).cast::<pg_sys::Node>();
                items.push(Item::Key(cx.key_plan(e, sgc)?));
                key_exprs.push(e);
            }
            // 2. the tuple: the keys, then each Aggref of the targets and HAVING
            let mut roots: Vec<*mut pg_sys::Node> = args((*target).exprs);
            roots.push((*parse).havingQual);
            let aggrefs = tuple_aggrefs(&roots, &key_exprs).map_err(|bad| cx.no(Rule::GroupKeyUnsupported, bad))?;
            if items.is_empty() && aggrefs.is_empty() {
                return Ok(None); // a degenerate grouping: nothing to compute
            }
            // 3. each aggregate
            let mut agg_args = Vec::new();
            for &a in &aggrefs {
                let (plan, arg) = cx.agg_plan(a)?;
                items.push(Item::Agg(plan));
                agg_args.push(arg);
            }
            let mut tuple = key_exprs;
            tuple.extend(aggrefs.iter().map(|&a| a.cast::<pg_sys::Node>()));
            Ok(Some((AggScan { items }, tuple, agg_args)))
        })();
        let (scan, tuple, agg_args) = match planned {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(n) => return note(&paths, n),
        };
        let nkeys = scan.keys().len();
        // 4. cost and memory: Postgres's own group estimates and column widths
        let rows = (*input).rows.max(1.0);
        let rte = *(*root).simple_rte_array.add((*input).relid as usize);
        let width = |e: *mut pg_sys::Node| -> f64 {
            let s = strip(e);
            let w = if tag(s) == pg_sys::NodeTag::T_Var && (*s.cast::<pg_sys::Var>()).varno as u32 == (*input).relid { pg_sys::get_attavgwidth((*rte).relid, (*s.cast::<pg_sys::Var>()).varattno) } else { 0 };
            (if w > 0 { w } else { pg_sys::get_typavgwidth(pg_sys::exprType(e), pg_sys::exprTypmod(e)) }) as f64
        };
        let groups_of = |exprs: &[*mut pg_sys::Node]| if exprs.is_empty() { 1.0 } else { pg_sys::estimate_num_groups(root, node_list(exprs), rows, std::ptr::null_mut(), std::ptr::null_mut()).max(1.0) };
        let groups = groups_of(&tuple[..nkeys]);
        let mut bytes = groups * (96.0 + tuple[..nkeys].iter().map(|&k| width(k)).sum::<f64>());
        for (plan, arg) in scan.aggs().iter().zip(&agg_args) {
            bytes += match (plan.fin, arg) {
                (Fin::CountDistinct | Fin::SumDistinct | Fin::AvgDistinct, Some(arg)) => {
                    let mut by = tuple[..nkeys].to_vec();
                    by.push(*arg);
                    groups_of(&by) * (width(*arg) + 48.0)
                }
                _ => groups * 64.0,
            };
        }
        if bytes > pg_sys::work_mem as f64 * 1024.0 {
            return note(&paths, NotPushed { rule: Rule::AggregateUnsupported, what: format!("estimated state of {} bytes exceeds work_mem", bytes as u64) });
        }
        let est = crate::scan::cost::estimate(root, input, info, crate::scan::plan::tree_restrictions(input, &private.tree));
        // (no per-row charge for the aggregates and keys: Postgres's Agg charges its transition
        // and grouping work per row above its scan, and the engine's replaces it, so the same
        // charge here would only tie this path with the row scan where no page is all-visible)
        let cost = crate::scan::cost::count(&est, input) + groups * pg_sys::cpu_tuple_cost;
        // 5. the path: the scan's Private (no keys, no scores), the heap, the rel, the plan, the
        // tuple's expressions, HAVING, and the scan's values (indexed expressions NULLed: this
        // scan reads no row)
        let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
        (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
        (*p).path.parent = output;
        (*p).path.pathtarget = target;
        (*p).path.rows = if nkeys == 0 { 1.0 } else { groups };
        (*p).path.startup_cost = cost;
        (*p).path.total_cost = cost;
        (private.keys, private.key_names, private.scores, private.k) = (Vec::new(), Vec::new(), Vec::new(), -1);
        let mut list = PgList::<pg_sys::Node>::from_pg(private.to_list());
        list.push(pg_sys::makeInteger((*rte).relid.to_u32() as i64 as _).cast());
        list.push(pg_sys::makeInteger((*input).relid as i64 as _).cast());
        let bytes = scan.encode();
        list.push(pg_sys::makeConst(pg_sys::BYTEAOID, -1, pg_sys::InvalidOid, -1, bytes.as_slice().into_datum().unwrap(), false, false).cast());
        list.push(node_list(&tuple).cast());
        list.push(pg_sys::copyObjectImpl((*parse).havingQual.cast()).cast());
        let leaf_keys: std::collections::BTreeSet<u16> = private.tree.leaves.iter().map(|l| l.key).collect();
        let values: Vec<*mut pg_sys::Node> = scan_exprs.iter_ptr().enumerate().map(|(i, e)| if leaf_keys.contains(&(i as u16)) { pg_sys::makeNullConst(pg_sys::TEXTOID, -1, pg_sys::InvalidOid).cast() } else { e }).collect();
        list.push(node_list(&values).cast());
        (*p).custom_private = list.into_pg();
        (*p).methods = &raw const crate::scan::count::PATH_METHODS;
        pg_sys::add_path(output, p.cast());
    }
}

// ---- execution: the budget, errors, and Postgres's values ----

/// The engine's memory budget for one aggregate run: four times `work_mem` (spec "Cost and
/// memory": an estimate low by up to four times still completes).
pub(crate) fn budget() -> usize {
    // SAFETY: a plain read of the GUC.
    let kb = unsafe { pg_sys::work_mem }.max(0) as usize;
    kb.saturating_mul(1024).saturating_mul(4)
}

/// Whether an aggregate subtracts exactly (counts, integer and numeric sums at their column's
/// scale, facets): then rows VACUUM excluded during a run are subtracted rather than run again.
pub(crate) fn subtractable(a: &Agg, desc: &Descriptor) -> bool {
    match a {
        Agg::Count(_) | Agg::Facet(_) => true,
        Agg::Sum(c) | Agg::Avg(c) => matches!(desc.column_kind(*c), ColumnKind::Int | ColumnKind::Numeric { .. }),
        Agg::Filtered(inner, _) => subtractable(inner, desc),
        _ => false,
    }
}

/// Whether `e` is an engine `pushed-expression-error`.
pub(crate) fn expression_error(e: &io::Error) -> bool {
    matches!(bitbm25::diagnostic(e), Some(bitbm25::Diagnostic::Refused { id: "pushed-expression-error", .. }))
}

const EXPRESSION_HINT: &str = "The pushed GROUP BY expression or aggregate raised this on a stored value, as Postgres would on that row; check the data or the expression.";

/// Postgres's SQLSTATE and primary message for a pushed expression's error, by the engine's cause
/// and the Postgres function raising it (float.c, int.c, int8.c, timestamp.c, date.c of 17 and 18).
fn expression_message(cause: &str, function: &str) -> Option<(PgSqlErrorCode, &'static str)> {
    use PgSqlErrorCode::*;
    // (22008 is ERRCODE_DATETIME_VALUE_OUT_OF_RANGE; pgrx names it by its alias)
    let datetime = ERRCODE_DATETIME_FIELD_OVERFLOW;
    Some(match cause {
        "division-by-zero" => (ERRCODE_DIVISION_BY_ZERO, "division by zero"),
        "float-overflow" => (ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"),
        "float-underflow" => (ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: underflow"),
        "integer-out-of-range" if function.starts_with("int2") => (ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "smallint out of range"),
        "integer-out-of-range" if function.starts_with("int8") => (ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"),
        "integer-out-of-range" => (ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"),
        "nan-operand" => (ERRCODE_INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION, "operand, lower bound, and upper bound cannot be NaN"),
        "count-not-positive" => (ERRCODE_INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION, "count must be greater than zero"),
        "bounds-equal" => (ERRCODE_INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION, "lower bound cannot equal upper bound"),
        "bounds-infinite" => (ERRCODE_INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION, "lower and upper bounds must be finite"),
        "timestamp-out-of-range" | "date-out-of-range" => (datetime, "timestamp out of range"),
        "stride-not-positive" => (datetime, "stride must be greater than zero"),
        "origin-infinite" => (datetime, "origin out of range"),
        "interval-out-of-range" => (datetime, "interval out of range"),
        _ => return None,
    })
}

/// Raises an error of `aggregate_by` as Postgres's: `agg-memory-exceeded` with the size needed,
/// `pushed-expression-error` with Postgres's own SQLSTATE and message for its cause; anything else
/// as any engine error.
pub(crate) fn raise_aggregate_error(e: io::Error) -> ! {
    if let Some(bitbm25::Diagnostic::Refused { id, values, .. }) = bitbm25::diagnostic(&e) {
        let value = |k: &str| values.iter().find(|v| v.0 == k).map(|v| v.1.as_str()).unwrap_or("");
        match *id {
            "agg-memory-exceeded" => {
                let used: u64 = value("used").parse().unwrap_or(0);
                Diag::new("agg-memory-exceeded", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("bitbm25 aggregate needs more memory than its budget of {} bytes (4 × work_mem)", value("budget")))
                    .detail(format!("{used} bytes in use when the budget was passed"))
                    .hint(format!("SET work_mem = '{}kB' or more, or SET bitbm25.enable_aggregate_scan = off.", used.div_ceil(4096)))
                    .raise()
            }
            "pushed-expression-error" => {
                if let Some((code, message)) = expression_message(value("cause"), value("function")) {
                    Diag::new("pushed-expression-error", code, message).detail(format!("cause = {}, function = {}", value("cause"), value("function"))).hint(EXPRESSION_HINT).raise()
                }
            }
            _ => {}
        }
    }
    raise_engine(e, EngineAt::Other)
}

fn overflow() -> ! {
    pgrx::ereport!(PgLogLevel::ERROR, PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow");
    unreachable!()
}

/// An exact sum's decimal text (Postgres's numeric input), with NaN and infinities by its rules.
fn big_text(b: &BigSum) -> String {
    if b.nan > 0 || (b.pos_inf > 0 && b.neg_inf > 0) {
        return "NaN".into();
    }
    if b.pos_inf > 0 {
        return "Infinity".into();
    }
    if b.neg_inf > 0 {
        return "-Infinity".into();
    }
    // the magnitude's decimal digits: repeated division by 10 (sums are short)
    let mut m = b.magnitude.clone();
    let mut digits = Vec::new();
    while m.iter().any(|&x| x != 0) {
        let mut rem = 0u32;
        for x in m.iter_mut() {
            let cur = rem * 256 + *x as u32;
            *x = (cur / 10) as u8;
            rem = cur % 10;
        }
        digits.push(b'0' + rem as u8);
    }
    if digits.is_empty() {
        digits.push(b'0');
    }
    digits.reverse();
    let mut s = String::from_utf8(digits).unwrap();
    if b.scale > 0 {
        let sc = b.scale as usize;
        if s.len() <= sc {
            s = format!("{}{s}", "0".repeat(sc - s.len() + 1));
        }
        s.insert(s.len() - sc, '.');
    } else if b.scale < 0 && s != "0" {
        s.push_str(&"0".repeat((-b.scale) as usize));
    }
    if b.negative && s.trim_start_matches(['0', '.']).is_empty() == false {
        s.insert(0, '-');
    }
    s
}

unsafe fn call(f: unsafe fn(pg_sys::FunctionCallInfo) -> pg_sys::Datum, args: &[pg_sys::Datum]) -> pg_sys::Datum {
    // SAFETY: a builtin called with arguments of its types.
    unsafe { pgrx::direct_function_call_as_datum(f, &args.iter().map(|&d| Some(d)).collect::<Vec<_>>()).expect("a non-NULL result") }
}

unsafe fn numeric_of(text: &str) -> pg_sys::Datum {
    let c = std::ffi::CString::new(text).unwrap();
    // SAFETY: numeric_in(cstring, oid, typmod).
    unsafe { call(pg_sys::numeric_in, &[pg_sys::Datum::from(c.as_ptr()), pg_sys::Datum::from(pg_sys::InvalidOid), pg_sys::Datum::from(-1i32)]) }
}

/// A float aggregate result, after Postgres's overflow rule: an infinite result from finite
/// inputs raises `value out of range: overflow`.
fn checked_float(f: f64, st: &AggState) -> f64 {
    let finite = |v: &Option<Value>| matches!(v, Some(Value::Float(x)) if x.is_finite());
    if f.is_infinite() && finite(&st.min) && finite(&st.max) {
        overflow();
    }
    f
}

/// Aggregate `a`'s value from its state: (datum, is NULL). The counts come first (zero included,
/// M6); any other aggregate of no input is NULL.
pub(crate) unsafe fn finalize(a: &AggPlan, st: &AggState) -> (pg_sys::Datum, bool) {
    // SAFETY: Postgres's own functions over datums of their types.
    unsafe {
        let null = (pg_sys::Datum::from(0), true);
        match a.fin {
            Fin::Rows | Fin::Count | Fin::CountDistinct => (pg_sys::Datum::from(st.count as i64), false),
            _ if st.count == 0 => null,
            Fin::Sum | Fin::Avg | Fin::SumDistinct | Fin::AvgDistinct => {
                let avg = matches!(a.fin, Fin::Avg | Fin::AvgDistinct);
                match st.sum.as_ref() {
                    None => null,
                    Some(Sum::Exact(b)) => {
                        let n = numeric_of(&big_text(b));
                        if avg {
                            let count = call(pg_sys::int8_numeric, &[pg_sys::Datum::from(st.count as i64)]);
                            (call(pg_sys::numeric_div, &[n, count]), false)
                        } else if a.result == pg_sys::INT8OID {
                            (call(pg_sys::numeric_int8, &[n]), false)
                        } else {
                            (n, false)
                        }
                    }
                    Some(Sum::Float(f)) => {
                        let f = checked_float(*f, st);
                        if avg {
                            ((f / st.count as f64).into_datum().unwrap(), false)
                        } else if a.result == pg_sys::FLOAT4OID {
                            let g = f as f32;
                            if g.is_infinite() && f.is_finite() {
                                overflow();
                            }
                            (g.into_datum().unwrap(), false)
                        } else {
                            (f.into_datum().unwrap(), false)
                        }
                    }
                }
            }
            Fin::Min => st.min.as_ref().map_or(null, |v| value_datum(v, a.input)),
            Fin::Max => st.max.as_ref().map_or(null, |v| value_datum(v, a.input)),
            Fin::BoolAnd => st.bools.map_or(null, |(_, any_false)| (pg_sys::Datum::from(!any_false), false)),
            Fin::BoolOr => st.bools.map_or(null, |(any_true, _)| (pg_sys::Datum::from(any_true), false)),
        }
    }
}

/// A group key's value as a datum of its type: arrays through `construct_md_array` (NULL
/// elements kept), ranges through `range_serialize` of the type's range info, the rest as their
/// scalar types.
pub(crate) unsafe fn key_datum(k: &KeyPlan, v: &Value) -> (pg_sys::Datum, bool) {
    // SAFETY: datums built as their types' input would.
    unsafe {
        match v {
            Value::Multi(vs) => {
                let elem = pg_sys::get_element_type(k.ty);
                let (mut len, mut byval, mut align) = (0i16, false, 0 as std::ffi::c_char);
                pg_sys::get_typlenbyvalalign(elem, &mut len, &mut byval, &mut align);
                let (mut datums, mut nulls): (Vec<pg_sys::Datum>, Vec<bool>) = vs.iter().map(|x| value_datum(x, elem)).unzip();
                let (mut dims, mut lbs) = ([vs.len() as i32], [1i32]);
                let a = pg_sys::construct_md_array(datums.as_mut_ptr(), nulls.as_mut_ptr(), 1, dims.as_mut_ptr(), lbs.as_mut_ptr(), elem, len as i32, byval, align);
                (pg_sys::Datum::from(a), false)
            }
            Value::Range(r) => {
                let tc = pg_sys::lookup_type_cache(k.ty, pg_sys::TYPECACHE_RANGE_INFO as i32);
                let sub = (*(*tc).rngelemtype).type_id;
                let f = r.flags;
                let bound = |v: &Value, lower: bool, infinite: bool, inclusive: bool| pg_sys::RangeBound { val: if infinite || f.empty { pg_sys::Datum::from(0) } else { value_datum(v, sub).0 }, infinite, inclusive, lower };
                let (mut lo, mut hi) = (bound(&r.lower, true, f.lower_inf, f.lower_inc), bound(&r.upper, false, f.upper_inf, f.upper_inc));
                (pg_sys::Datum::from(pg_sys::range_serialize(tc, &mut lo, &mut hi, f.empty, std::ptr::null_mut())), false)
            }
            v => value_datum(v, k.ty),
        }
    }
}

/// An engine value as a datum of Postgres type `t` (the column's): (datum, is NULL).
unsafe fn value_datum(v: &Value, t: pg_sys::Oid) -> (pg_sys::Datum, bool) {
    // SAFETY: datums built as their types' input would.
    unsafe {
        let d = match (v, t) {
            (Value::Null, _) => return (pg_sys::Datum::from(0), true),
            (Value::Int(i), pg_sys::INT2OID) => pg_sys::Datum::from(*i as i16),
            (Value::Int(i), pg_sys::INT4OID) => pg_sys::Datum::from(*i as i32),
            (Value::Int(i), _) => pg_sys::Datum::from(*i),
            (Value::Float(f), pg_sys::FLOAT4OID) => (*f as f32).into_datum().unwrap(),
            (Value::Float(f), _) => f.into_datum().unwrap(),
            (Value::Numeric(d), _) => numeric_of(&match d {
                Decimal::NaN => "NaN".to_string(),
                Decimal::PosInf => "Infinity".to_string(),
                Decimal::NegInf => "-Infinity".to_string(),
                Decimal::Finite { digits, scale } => {
                    let b = BigSum { negative: *digits < 0, magnitude: digits.unsigned_abs().to_be_bytes().iter().copied().skip_while(|&x| x == 0).collect(), scale: *scale, ..Default::default() };
                    big_text(&b)
                }
            }),
            (Value::Bool(b), _) => pg_sys::Datum::from(*b),
            (Value::Date(d), _) => pg_sys::Datum::from(*d),
            (Value::Time(t), _) => pg_sys::Datum::from(*t),
            (Value::Uuid(u), _) => pgrx::Uuid::from_bytes(*u).into_datum().unwrap(),
            (Value::Keyword(k), _) => String::from_utf8_lossy(k).as_ref().into_datum().unwrap(),
            // (no column of an index holds one until piece 7 lifts the unconstrained-numeric refusal)
            (Value::WideNumeric(_), _) => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "a wide numeric aggregate value, which no pg_bitbm25 column holds yet").raise(),
            _ => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("an aggregate value {v:?} of no column type")).raise(),
        };
        (d, false)
    }
}
